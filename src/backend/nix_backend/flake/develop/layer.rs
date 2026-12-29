//! A flake development shell as the top layer of the mise environment, for
//! `--flake`. The same steps as `mise nix dev` up to the command:
//! evaluate, realize the inputs, then keep them in place on the host and
//! capture what stdenv setup exports, in the sandbox, as data. The command
//! runs on the host with that environment. Nothing here runs the hook.
use super::super::super::{certificates, roots::NixRoot};
use super::super::build::go;
use super::super::evaluations::Reads;
use super::super::{
    Request, Selection, Settings, SettingsExt, Target, evaluate_with_trees, separate,
};
use super::{DevelopOptions, GoApprovals, Session, prepared, signed_transport, slots};
use crate::config::Config;
use crate::flake::Notice;
use crate::toolset::FlakeEnv;
use jdix_lib::nix::Client;
use jdix_nix_build::{BuildError, DevShellEnv, DevShellPlan};
use jdx_err::{Result, WrapErr};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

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

/// What to prepare a layer for.
pub struct Prepare {
    /// Run the shell's hook in the command, which applies every variable.
    pub hook: bool,
    pub selection: crate::flake::Selection,
    /// Leave a record of the shell for `mise activate` and later commands.
    pub record: bool,
    /// List the variables that are left out even if the last command that prepared this
    /// same shell did.
    pub repeat: bool,
}

/// A layer from the record of an earlier [prepare_layer].
pub struct LastLayer {
    pub layer: FlakeLayer,
    /// Whether preparing it again would certainly give the same shell.
    pub exact: bool,
    /// Whether nothing is known to have changed since.
    pub unchanged: bool,
    /// What the user should know about it.
    pub notices: Vec<Notice>,
}

/// The selected shell as it was last prepared, without evaluating it. The
/// error is why there is none, in words for the user.
pub fn last_layer(
    config: &Config,
    selection: &crate::flake::Selection,
) -> Result<Result<LastLayer, String>> {
    let shell = prepared::Shell::find(config, selection)?;
    let missing = || prepared::not_prepared(&shell);
    let Some(root) = NixRoot::existing()? else {
        return Ok(Err(missing()));
    };
    let path = shell.record(root.path());
    let Some(record) = prepared::Prepared::load_for(&path, &shell) else {
        return Ok(Err(missing()));
    };
    if !record.separate.is_empty() && !separate::can_warn() {
        return Ok(Err(prepared::not_shown(&shell)));
    }
    let Some(hold) = slots::hold(root.path(), record.slot(), &record.drv) else {
        return Ok(Err(missing()));
    };
    prepared::note_use(&path);
    let notices = record.notices(&shell);
    let unchanged = record.is_unchanged(&shell);
    let exact = unchanged && !record.needs_evaluation();
    let (attribute, dir) = (record.attribute.clone(), record.dir.clone());
    let env = record.env(shell.position(selection));
    // What is left out of it was said when it was prepared.
    if let Some(left_out) = prepared::left_out(&attribute, &env.variables) {
        debug!("{left_out}");
    }
    Ok(Ok(LastLayer {
        layer: FlakeLayer {
            env: Arc::new(env),
            hook: None,
            functions: String::new(),
            function_names: Vec::new(),
            attribute,
            dir,
            hold,
            _root: root,
        },
        exact,
        unchanged,
        notices,
    }))
}

/// Evaluate the selected shell, realize its inputs as `mise nix dev`
/// does, keep them in place on the host and capture the environment setup
/// leaves. Every step fails closed. Offline, only recorded inputs are used.
/// With [Prepare::hook] and a shell that has one, the command runs the hook, which in
/// paranoid mode needs [super::super::approve_hook], and the layer applies
/// every variable.
/// Otherwise the layer is data only, and variables that carry code are left
/// out and reported.
pub async fn prepare_layer(
    config: Arc<Config>,
    request: Request,
    prepare: Prepare,
) -> Result<FlakeLayer> {
    let Prepare {
        hook,
        selection: selected,
        record,
        repeat,
    } = prepare;
    let started = std::time::SystemTime::now();
    let build_local = request.downloads;
    let approvals = GoApprovals::default();
    evaluate_with_trees(
        config,
        request,
        Target::DevShell,
        Vec::new(),
        move |root| go::Approvals::for_develop(root, &approvals),
        move |selection, _, project, snapshot, (fetched, cache), go| {
            let reads = match &selection {
                Selection::Plain(_, reads) => reads.clone(),
                // What it read is not known, so it is never taken as unchanged.
                Selection::Git(_) => Reads {
                    more: true,
                    ..Default::default()
                },
            };
            let resolved = selection.into_resolved();
            super::super::output::builds::clean(Some(snapshot.nar_hash()));
            let root = NixRoot::for_project(&project.root)?;
            let client = Client::default();
            let session = Session {
                #[cfg(target_os = "linux")]
                libraries: None,
                resolved: &resolved,
                fetched,
                cache,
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
            let name = selected
                .reference
                .split_once('#')
                .map_or("", |(_, name)| name);
            // An installed shell asks the cache for nothing.
            let fetched = AtomicBool::new(false);
            let signed = signed_transport(closure, build_local);
            let (plan, lease, _) = session
                .plan(&client, Settings::get().offline(), |key: &str| {
                    fetched.store(true, Ordering::Relaxed);
                    signed(key)
                })
                .map_err(|error| go::explain_layer(error, project, name))?;
            // Now, since a retry after a later failure fetches nothing any more.
            if fetched.into_inner() {
                certificates::update();
            }
            let (hold, env) = slots::acquire(root.path(), &closure.drv_path, |inputs, fill| {
                capture(&plan, root.path(), inputs, fill)
            })
            .wrap_err("preparing the flake development shell")?;
            // The command uses only the kept copy of the inputs.
            drop(lease);
            if !env.dropped.is_empty() {
                debug!("flake shell variables left out: {}", env.dropped.join(", "));
            }
            // Only a hook that runs lets code through. Without a hook, --hook
            // allows nothing.
            let runs_hook = hook && env.hook.is_some();
            if hook && !runs_hook {
                debug!("flake shell {} has no shellHook", closure.attribute);
            }
            let shell = prepared::Shell::new(project.location(), project.explicit_path, name);
            let path = shell.record(root.path());
            if !runs_hook
                && let Some(left_out) =
                    prepared::left_out(&closure.attribute, &env.variables).map(Notice::from)
                && !crate::flake::already_shown(&left_out)
            {
                // A shell that is evaluated for every command gets here each time.
                let is_known = record
                    && !repeat
                    && prepared::Prepared::load_for(&path, &shell)
                        .is_some_and(|last| last.drv == closure.drv_path);
                match is_known {
                    true => debug!("{}", left_out.text),
                    false => warn!("{}", left_out.text),
                }
            }
            debug!(
                "flake shell {} uses inputs in {}",
                closure.attribute,
                hold.inputs().display()
            );
            let dir = project.root.join(&project.flake_dir);
            let warnings = separate::warnings(project, snapshot);
            if record {
                let source = snapshot.source()?;
                let source = prepared::Source {
                    project,
                    snapshot: source
                        .entries()
                        .map(|(path, _)| PathBuf::from(OsStr::from_bytes(path)))
                        .collect(),
                    reads,
                    started,
                };
                prepared::Prepared::new(
                    &shell,
                    &source,
                    (&closure.drv_path, &closure.attribute, hold.slot()),
                    &env.variables,
                    warnings.clone(),
                )
                .save(&path, &shell)
                .wrap_err("recording the flake development shell")?;
            }
            let position = prepared::position(&dir, &selected);
            Ok(FlakeLayer {
                env: Arc::new(FlakeEnv {
                    root: dir.clone(),
                    shell: closure.drv_path.clone(),
                    variables: env.variables,
                    trusted: runs_hook,
                    position,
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
fn capture(
    plan: &DevShellPlan,
    _root: &Path,
    inputs: &Path,
    fill: slots::Fill,
) -> Result<DevShellEnv, BuildError> {
    match fill {
        slots::Fill::Reusable => plan.capture_env_reused(inputs),
        slots::Fill::Unverified => plan.capture_env_relocated(inputs),
    }
}

#[cfg(target_os = "macos")]
fn capture(
    plan: &DevShellPlan,
    root: &Path,
    inputs: &Path,
    fill: slots::Fill,
) -> Result<DevShellEnv, BuildError> {
    use std::os::unix::fs::PermissionsExt;
    // A short scratch directory for setup's build directory, as for a
    // development command (see super::darwin).
    let scratch = tempfile::Builder::new()
        .prefix(".d")
        .rand_bytes(4)
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(root)?
        .keep();
    let result = match fill {
        slots::Fill::Reusable => plan.capture_env_reused(inputs, &scratch),
        slots::Fill::Unverified => plan.capture_env_relocated(inputs, &scratch),
    };
    // The runner removes its own tree. Never recurse into leftovers.
    if let Err(err) = std::fs::remove_dir(&scratch) {
        warn!(
            "development shell scratch remains at {}: {err}",
            scratch.display()
        );
    }
    result
}
