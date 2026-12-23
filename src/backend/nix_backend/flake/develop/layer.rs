//! A flake development shell as the top layer of the mise environment, for
//! `--flake`. The same steps as `mise nix dev` up to the command:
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
use jdix_lib::nix::Client;
use jdix_nix_build::{BuildError, DevShellEnv, DevShellPlan};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// A prepared flake layer. Its inputs stay in place until it is dropped and
/// every child started after [Self::share_with_children] has exited.
pub struct FlakeLayer {
    pub env: Arc<FlakeEnv>,
    /// The shell hook, for `--hook`. Running it is the caller's decision.
    pub hook: Option<String>,
    /// stdenv's functions, defined before the hook. Code: never exported.
    pub functions: String,
    /// Names of `functions` as reported by Bash (`declare -F`).
    pub function_names: Vec<String>,
    /// The selected `devShells` attribute.
    pub attribute: String,
    /// The flake's directory, which a hook approval names.
    pub dir: PathBuf,
    hold: slots::Hold,
    _root: NixRoot,
}

impl FlakeLayer {
    /// Keep the inputs for the programs this process starts too, for as
    /// long as any of them keeps the inherited lock, should mise exit first.
    pub fn share_with_children(&self) -> Result<()> {
        Ok(self.hold.inherit()?)
    }

    /// An empty, private directory for the hook launcher's files, removed
    /// when dropped. It is made under the Nix root's private runtime
    /// directory, not `TMPDIR`: the launcher refuses a directory with an
    /// ancestor another user can change, and `TMPDIR` can be one that is
    /// group-writable.
    pub fn launcher_dir(&self) -> Result<tempfile::TempDir> {
        use std::os::unix::fs::PermissionsExt;
        let runtime = self._root.path().join("runtime");
        super::super::runtime::private_dir(&runtime)?;
        Ok(tempfile::Builder::new()
            .prefix("hook-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(runtime)?)
    }
}

/// Evaluate the selected shell, realize its inputs as `mise nix dev`
/// does, keep them in place on the host and capture the environment setup
/// leaves. Every step fails closed. Offline, only recorded inputs are used.
/// With `hook` and a shell that has one, the command runs the hook, which in
/// paranoid mode needs [super::super::approve_hook], and the layer applies
/// every variable.
/// Otherwise the layer is data only, and variables that carry code are left
/// out and reported.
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
            let code: Vec<&str> = env
                .variables
                .keys()
                .map(String::as_str)
                .filter(|name| crate::toolset::flake_layer::needs_hook(name))
                .collect();
            // Only a hook that runs lets code through. Without a hook, --hook
            // allows nothing.
            let runs_hook = hook && env.hook.is_some();
            if hook && !runs_hook {
                debug!("flake shell {} has no shellHook", closure.attribute);
            }
            if !runs_hook && !code.is_empty() {
                warn!(
                    "flake shell {} sets variables that run code or affect what mise trusts, applied only with --hook: {}",
                    closure.attribute,
                    code.join(", ")
                );
            }
            debug!(
                "flake shell {} uses inputs in {}",
                closure.attribute,
                hold.inputs().display()
            );
            let dir = project.root.join(&project.flake_dir);
            Ok(FlakeLayer {
                env: Arc::new(FlakeEnv {
                    root: dir.clone(),
                    shell: closure.drv_path.clone(),
                    variables: env.variables,
                    trusted: runs_hook,
                }),
                hook: env.hook,
                functions: env.functions,
                function_names: env.function_names,
                attribute: closure.attribute.clone(),
                dir,
                hold,
                _root: root,
            })
        },
    )
    .await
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
