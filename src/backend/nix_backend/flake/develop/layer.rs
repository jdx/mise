//! A flake development shell as one layer of the mise environment, for
//! `--flake`. The same steps as `mise flake develop` up to the command:
//! evaluate, realize the inputs, then keep them in place on the host and
//! capture what stdenv setup exports, in the sandbox, as data. The command
//! runs on the host with that environment. Nothing here runs the hook.
use super::super::super::roots::NixRoot;
use super::super::build::go;
use super::super::{Request, Settings, SettingsExt, Target, evaluate_with_trees};
use super::{DevelopOptions, GoApprovals, Session, signed_transport, slots};
use crate::config::Config;
use crate::toolset::FlakeEnv;
use eyre::{Result, WrapErr};
use mise_pkg::nix::Client;
use mise_pkg_nix_build::{BuildError, DevShellEnv, DevShellPlan};
use std::path::Path;
use std::sync::Arc;

/// A prepared flake layer. Its inputs stay in place until it is dropped,
/// or until the program this process `exec`s exits, after
/// [Self::keep_across_exec].
pub struct FlakeLayer {
    pub env: Arc<FlakeEnv>,
    /// The shell hook, for `--hook`. Running it is the caller's decision.
    pub hook: Option<String>,
    /// stdenv's functions, defined before the hook. Code: never exported.
    pub functions: String,
    /// The selected `devShells` attribute.
    pub attribute: String,
    hold: slots::Hold,
    _root: NixRoot,
}

impl FlakeLayer {
    /// Keep the inputs for the program this process is about to `exec`.
    pub fn keep_across_exec(&self) -> Result<()> {
        Ok(self.hold.inherit()?)
    }
}

/// Evaluate the selected shell, realize its inputs as `mise flake develop`
/// does, keep them in place on the host and capture the environment setup
/// leaves. Every step fails closed. Offline, only recorded inputs are used.
/// With `hook`, the command runs the hook after [super::super::approve_hook]
/// and the layer applies every variable. Otherwise the layer is data only,
/// and variables that carry code are left out and reported.
pub async fn prepare_layer(
    config: Arc<Config>,
    request: Request,
    hook: bool,
) -> Result<FlakeLayer> {
    let build_local = request.downloads;
    let approvals = GoApprovals::default();
    evaluate_with_trees(
        config,
        request,
        Target::DevShell,
        Vec::new(),
        move |root| go::Approvals::for_develop(root, &approvals),
        move |selection, _, project, snapshot, fetched, go| {
            let resolved = selection.into_resolved();
            let root = NixRoot::for_project(&project.root)?;
            let client = Client::default();
            let session = Session {
                #[cfg(target_os = "linux")]
                libraries: None,
                resolved: &resolved,
                fetched,
                go: go.as_ref(),
                data: &crate::dirs::DATA,
                project,
                snapshot,
                root: root.path(),
                cwd: &project.root,
                options: DevelopOptions {
                    build_local,
                    ..Default::default()
                },
            };
            let closure = &resolved.closure;
            let (plan, lease, _) = session.plan(
                &client,
                Settings::get().offline(),
                signed_transport(closure, build_local),
            )?;
            let (hold, env) = slots::acquire(root.path(), &closure.drv_path, |inputs| {
                capture(&plan, root.path(), inputs)
            })
            .wrap_err("preparing the flake development shell")?;
            // The command uses only the kept copy of the inputs.
            drop(lease);
            if !env.dropped.is_empty() {
                debug!("flake shell variables left out: {}", env.dropped.join(", "));
            }
            let code = env.code_bearing();
            if !hook && !code.is_empty() {
                warn!(
                    "flake shell {} sets variables that run code, applied only with --hook: {}",
                    closure.attribute,
                    code.join(", ")
                );
            }
            debug!(
                "flake shell {} uses inputs in {}",
                closure.attribute,
                hold.inputs().display()
            );
            Ok(FlakeLayer {
                env: Arc::new(FlakeEnv {
                    root: anchor(&project.root.join(&project.flake_dir)),
                    variables: env.variables,
                    trusted: hook,
                }),
                hook: env.hook,
                functions: env.functions,
                attribute: closure.attribute.clone(),
                hold,
                _root: root,
            })
        },
    )
    .await
}

/// Where the project's configs start, for the precedence split: the root of
/// the Git worktree that holds the flake, or the flake's own directory
/// outside Git. It depends only on where the flake is, never on whether
/// `--flake=PATH`, a key or discovery selected it.
fn anchor(flake_dir: &Path) -> std::path::PathBuf {
    use std::os::unix::fs::MetadataExt;
    let device = std::fs::metadata(flake_dir).map(|m| m.dev()).ok();
    for dir in flake_dir.ancestors() {
        if std::fs::metadata(dir).map(|m| m.dev()).ok() != device {
            break;
        }
        if std::fs::symlink_metadata(dir.join(".git")).is_ok() {
            return dir.to_path_buf();
        }
    }
    flake_dir.to_path_buf()
}

#[cfg(target_os = "linux")]
fn capture(plan: &DevShellPlan, _root: &Path, inputs: &Path) -> Result<DevShellEnv, BuildError> {
    plan.capture_env_reused(inputs)
}

#[cfg(target_os = "macos")]
fn capture(plan: &DevShellPlan, root: &Path, inputs: &Path) -> Result<DevShellEnv, BuildError> {
    use std::os::unix::fs::PermissionsExt;
    // A short scratch directory for setup's build directory, as for a
    // development command (see super::darwin).
    let scratch = tempfile::Builder::new()
        .prefix(".d")
        .rand_bytes(4)
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(root)?
        .keep();
    let result = plan.capture_env_reused(inputs, &scratch);
    // The runner removes its own tree. Never recurse into leftovers.
    if let Err(err) = std::fs::remove_dir(&scratch) {
        warn!(
            "development shell scratch remains at {}: {err}",
            scratch.display()
        );
    }
    result
}
