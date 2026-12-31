//! A flake development shell as the top layer of the mise environment, for
//! `--flake`. The same steps as `mise nix dev` up to the command:
//! evaluate, realize the inputs, then keep them in place on the host and
//! capture what stdenv setup exports, in the sandbox, as data. The command
//! runs on the host with that environment. Nothing here runs the hook.
use super::super::super::{catalog::Immovable, certificates, roots::NixRoot, status};
use super::super::build::{go, local_builds_enabled};
use super::super::evaluations::Reads;
use super::super::project::Location;
use super::super::{
    Request, Selection, Settings, SettingsExt, Target, evaluate_with_trees, parse_reference,
    separate,
};
use super::{DevelopOptions, GoApprovals, Session, prepared, shared, signed_transport, slots};
use crate::config::Config;
use crate::flake::Notice;
use crate::toolset::{FlakeEnv, FlakePosition};
use jdix_lib::nix::Client;
use jdix_nix_build::{BuildError, DevShellEnv, DevShellPlan, SandboxCheck, check_sandbox};
use jdix_relocate::SharedObjects;
use jdx_err::{Report, Result, WrapErr, bail, err};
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
    /// Whether a command may only use it with a warning about its inputs.
    pub needs_warning: bool,
    hold: slots::Hold,
    _root: NixRoot,
}

impl FlakeLayer {
    /// Keep the inputs for the programs this process starts too, for as
    /// long as any of them keeps the inherited lock, should mise exit first.
    pub fn share_with_children(&self) -> Result<()> {
        Ok(self.hold.inherit()?)
    }

    /// The inputs, for a later process to keep in place the same way.
    pub fn inputs(&self) -> slots::Inputs {
        slots::Inputs::new(self._root.path(), &self.hold, &self.env.shell)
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
    pub record: Record,
    /// Use the shell as it was last prepared, without checking its packages, if the
    /// evaluation gives the same one.
    pub reuse: bool,
    /// Build the packages again that no cache has. See [DevelopOptions::rebuild].
    pub rebuild: bool,
    /// For an install or `--flake`: list the variables that are left out even if the last
    /// command that prepared this same shell did. An install also fails if the shell can't
    /// be recorded.
    pub repeat: bool,
}

impl Prepare {
    /// Whether this starts the sandbox in any case. Otherwise only the evaluation shows whether
    /// the shell prepared before can be used, which needs none.
    fn needs_sandbox(&self) -> bool {
        self.hook || !self.reuse
    }
}

/// Whether to leave a record of a shell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Record {
    /// Not of one with its hook, which a record lacks.
    No,
    /// For [last_command_layer]. The command works without it.
    Command,
    /// For [last_layer], as of `mise activate` and later commands.
    Project,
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
    layer_of(&shell, Record::Project, root, selection)
}

/// The shell of a `--flake` as it was last prepared, if preparing it again would certainly
/// give the same one. Anything else, such as a project to trust first, is for
/// [prepare_layer].
pub fn last_command_layer(
    config: &Config,
    selection: &crate::flake::Selection,
) -> Option<LastLayer> {
    let last = || {
        let shell = prepared::Shell::find(config, selection)?;
        let Some(root) = NixRoot::existing()? else {
            return Ok(Err(prepared::not_prepared(&shell)));
        };
        layer_of(&shell, Record::Command, root, selection)
    };
    match last() {
        Ok(Ok(last)) => last.exact.then_some(last),
        Ok(Err(missing)) => {
            debug!("{missing}");
            None
        }
        Err(err) => {
            let reference = &selection.reference;
            debug!("not using the last flake shell of {reference}: {err:#}");
            None
        }
    }
}

/// [forget_command_layers] for the project of the flake that `selection` names, which can be
/// elsewhere. This reads nothing of it.
pub fn forget_selected_command_layers(selection: &crate::flake::Selection) {
    let found = parse_reference(&selection.reference)
        .and_then(|(named, explicit_path, _)| Location::find(named, explicit_path));
    match found {
        Ok(found) => forget_command_layers(&found.flake),
        // The command says so when it prepares the shell.
        Err(err) => debug!(
            "not looking for the shells of {}: {err:#}",
            selection.reference
        ),
    }
}

/// Have the next `--flake` of the project at `dir` prepare its shell, which checks all files.
pub fn forget_command_layers(dir: &Path) {
    match NixRoot::existing() {
        Ok(Some(root)) => prepared::forget_commands(root.path(), dir),
        Ok(None) => {}
        Err(err) => debug!("not looking for the shells of --flake: {err:#}"),
    }
}

fn layer_of(
    shell: &prepared::Shell,
    kind: Record,
    root: NixRoot,
    selection: &crate::flake::Selection,
) -> Result<Result<LastLayer, String>> {
    let missing = || prepared::not_prepared(shell);
    let path = &match kind {
        Record::Command => shell.command_record(root.path()),
        Record::No | Record::Project => shell.record(root.path()),
    };
    let found = prepared::Prepared::load_with(path, shell, |record| {
        let hold = hold_last(kind, root.path(), record)?;
        Some((record.separate.is_empty() || separate::can_warn()).then_some(hold))
    });
    let (record, hold) = match found {
        Some((record, Some(hold))) => (record, hold),
        Some((_, None)) => return Ok(Err(prepared::not_shown(shell))),
        None => return Ok(Err(missing())),
    };
    prepared::note_use(path);
    record.note_build(root.path());
    let mut notices = record.notices(shell);
    let needs_warning = !record.separate.is_empty();
    // With `nix.local_builds` turned off, a shell that needed a local build is refused.
    let conditions = conditions(super::super::system()?, local_builds_enabled(false), None)?;
    let same_conditions = record.is_made_with(&conditions);
    if !same_conditions {
        debug!("flake shell {shell} was not prepared under the conditions {conditions}");
    }
    let unchanged = record.is_unchanged(shell) && same_conditions;
    let exact = unchanged && !record.needs_evaluation();
    let (attribute, dir) = (record.attribute.clone(), record.dir.clone());
    let env = record.env(root.path(), shell.position(selection));
    let left_out = record.left_out(shell, &env);
    match kind {
        // Each command says all of it, since no prompt does.
        Record::Command => notices.extend(left_out),
        // What else is left out of it was said when it was prepared.
        Record::No | Record::Project => {
            notices.extend(record.lost(shell, &env));
            if let Some(left_out) = left_out {
                debug!("{}", left_out.text);
            }
        }
    }
    Ok(Ok(LastLayer {
        layer: FlakeLayer {
            env: Arc::new(env),
            hook: None,
            functions: String::new(),
            function_names: Vec::new(),
            attribute,
            dir,
            needs_warning,
            hold,
            _root: root,
        },
        exact,
        unchanged,
        notices,
    }))
}

/// Hold the inputs of `last`, the record of an earlier command for `kind`. None if they are gone.
fn hold_last(kind: Record, root: &Path, last: &prepared::Prepared) -> Option<slots::Hold> {
    let hold = match kind {
        Record::Command => slots::reuse,
        // The record of a project stays, and the prompt should write nothing.
        Record::No | Record::Project => slots::hold,
    };
    hold(root, last.slot(), &last.drv)
}

/// What the shells that [prepare_layer] makes depend on besides their derivation. A
/// record with other conditions is not used for them. [GoApprovals] are always the default
/// here, which approves nothing.
fn conditions(
    system: &str,
    build_local: bool,
    go: Option<&go::Approvals>,
) -> serde_json::Result<String> {
    use sha2::{Digest, Sha256};
    let conditions = (
        env!("CARGO_PKG_VERSION"),
        jdix_relocate::TRANSFORM_VERSION,
        system,
        build_local,
        go.map(go::Approvals::key),
        super::super::evaluations::READS,
    );
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(
        &conditions,
    )?)))
}

/// Evaluate the selected shell, realize its inputs as `mise nix dev`
/// does, keep them in place on the host and capture the environment setup
/// leaves. Every step fails closed. Offline, only recorded inputs are used.
/// With [Prepare::hook] and a shell that has one, the command runs the hook, which in
/// paranoid mode needs [super::super::approve_hook], and the layer applies
/// every variable.
/// Otherwise the layer is data only, and variables that carry code are left
/// out and reported.
///
/// With [Prepare::reuse], a shell that was prepared before is used as it is if the
/// evaluation gives the same one again, as after an edit it does not depend on. Its
/// packages are not checked then, as for a shell of [last_layer].
pub async fn prepare_layer(
    config: Arc<Config>,
    request: Request,
    prepare: Prepare,
) -> Result<FlakeLayer> {
    let needs_sandbox = prepare.needs_sandbox();
    let Prepare {
        hook,
        selection: selected,
        record,
        reuse,
        rebuild,
        repeat,
    } = prepare;
    let started = std::time::SystemTime::now();
    let build_local = request.local_builds;
    let approvals = GoApprovals::default();
    evaluate_with_trees(
        config,
        request,
        Target::Layer,
        needs_sandbox,
        Vec::new(),
        move |root| go::Approvals::for_develop(root, &approvals),
        move |selection, system, project, snapshot, (fetched, cache), go| {
            let reads = match &selection {
                Selection::Plain(_, reads) => reads.clone(),
                // What it read is not known, so it is never taken as unchanged.
                Selection::Git(_) => Reads {
                    more: true,
                    ..Default::default()
                },
            };
            let resolved = selection.into_resolved();
            let closure = &resolved.closure;
            let name = selected
                .reference
                .split_once('#')
                .map_or("", |(_, name)| name);
            let shell = prepared::Shell::new(project.location(), project.explicit_path, name);
            let conditions = conditions(system, build_local, go.as_ref())?;
            let path_in = |root: &Path| match record {
                Record::Command => shell.command_record(root),
                Record::No | Record::Project => shell.record(root),
            };
            // The same shell as before, if it can be used without preparing it. A command
            // doesn't use the project's: `mise install` can have left that one unchecked, if
            // the project no longer selects it.
            let last = |root: &Path| {
                prepared::Prepared::load_for(&path_in(root), &shell).filter(|last| {
                    let conditions = &conditions;
                    reuse && !hook && last.is_of(&closure.drv_path, &closure.attribute, conditions)
                })
            };
            // Before the cleanup, which removes what nothing used. It in turn needs a root
            // that this process does not hold yet.
            let peeked = NixRoot::peek()?;
            if let Some(last) = last(&peeked) {
                last.note_build(&peeked);
            }
            super::super::runtime::note_uses(&peeked, closure);
            super::super::output::builds::clean(Some(snapshot.nar_hash()));
            let root = NixRoot::for_project(&project.root)?;
            let path = path_in(root.path());
            let source = |reads| -> Result<prepared::Source> {
                let source = snapshot.source()?;
                Ok(prepared::Source {
                    project,
                    snapshot: source
                        .entries()
                        .map(|(path, _)| PathBuf::from(OsStr::from_bytes(path)))
                        .collect(),
                    reads,
                    started,
                })
            };
            // The evaluation has shown these. Later uses of the record have to show them too.
            let warnings = separate::warnings(project, snapshot);
            let needs_warning = !warnings.is_empty();
            if let Some(last) = last(root.path())
                && let Some(hold) = hold_last(record, root.path(), &last)
            {
                debug!(
                    "flake shell {} is the one prepared before",
                    closure.attribute
                );
                let position = prepared::position(last.dir(), &selected);
                let env = last.env(root.path(), position);
                if let Some(left_out) = last.left_out(&shell, &env)
                    && !crate::flake::already_shown(&left_out)
                {
                    let known = record != Record::No && !repeat;
                    let lost = known.then(|| last.lost(&shell, &env));
                    say_left_out(&left_out, lost);
                }
                let told = last.told_with(&env, separate::can_warn());
                if last.is_unchanged(&shell)
                    && last.has_reads(&shell, &reads)
                    && last.separate == warnings
                    && (record == Record::No || last.has_told(&told))
                {
                    prepared::note_use(&path);
                } else if record != Record::No {
                    // Another edit can have got the slot meanwhile. Then its record stays. And
                    // `mise install` can have removed a command's, whose files have to be checked.
                    let is_ours = || {
                        Ok((record != Record::Command || last.is_recorded(&path))
                            && slots::is_filled(root.path(), last.slot(), &last.drv))
                    };
                    let saved = last
                        .read_again(&shell, &source(reads)?, warnings)
                        .with_told(told)
                        .save_with(&path, &shell, is_ours);
                    recorded(record, saved)?;
                }
                let dir = last.dir().to_owned();
                return Ok(FlakeLayer {
                    env: Arc::new(env),
                    hook: None,
                    functions: String::new(),
                    function_names: Vec::new(),
                    attribute: closure.attribute.clone(),
                    dir,
                    needs_warning,
                    hold,
                    _root: root,
                });
            }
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
                    rebuild,
                    ..Default::default()
                },
            };
            let preparing = status::phase("preparing the flake shell");
            // An installed shell asks the cache for nothing.
            let fetched = AtomicBool::new(false);
            let signed = signed_transport(closure, build_local);
            let (plan, lease, in_system_store) = session
                .plan(&client, Settings::get().offline(), |key: &str| {
                    fetched.store(true, Ordering::Relaxed);
                    signed(key)
                })
                .map_err(|error| go::explain_layer(error, project, name))?;
            // Now, since a retry after a later failure fetches nothing any more.
            if fetched.into_inner() {
                certificates::update();
            }
            let inputs = plan.inputs();
            let inputs = inputs.map(|object| (&*object.store_path, &*object.nar_hash));
            let digest = slots::inputs_digest(inputs);
            let shared = shared::find(root.path(), &plan)
                .inspect_err(|err| debug!("not sharing the inputs of the flake shell: {err}"))
                .ok();
            let shared_identity = slots::shared_identity(&closure.drv_path);
            let shared_digest = slots::shared_digest(&digest);
            let mut wanted = slots::Wanted {
                identity: &closure.drv_path,
                inputs: &digest,
                record: (record != Record::No).then_some(&*path),
                shared: shared.is_some(),
            };
            if wanted.shared {
                (wanted.identity, wanted.inputs) = (&shared_identity, &shared_digest);
            }
            let made_before = (record != Record::No)
                .then(|| prepared::Prepared::load_for(&path, &shell))
                .flatten()
                .filter(|last| last.is_of_derivation(&closure.drv_path));
            let mut tries = 0;
            let (hold, env) = loop {
                let acquired = slots::acquire(root.path(), wanted, |inputs, fill| {
                    capture(
                        &plan,
                        root.path(),
                        inputs,
                        fill,
                        shared.as_ref().filter(|_| wanted.shared),
                    )
                });
                let (hold, env) = match acquired {
                    // Such as a shared file that changed.
                    Err(err) if wanted.shared && can_avoid(&err) => {
                        debug!("not sharing the inputs of the flake shell: {err}");
                        (wanted.identity, wanted.inputs) = (&closure.drv_path, &digest);
                        wanted.shared = false;
                        continue;
                    }
                    Err(err) => {
                        return Err(explain_immovable(err, || {
                            runs_unchanged(in_system_store)
                                .then(|| go::shell_command(project, name, ""))
                        }));
                    }
                    Ok(acquired) => acquired,
                };
                if record == Record::No {
                    break (hold, env);
                }
                let prepared = prepared::Prepared::new(
                    &shell,
                    &source(reads.clone())?,
                    (wanted.identity, &closure.attribute, hold.slot()),
                    &env.variables,
                    warnings.clone(),
                )
                .made_with(conditions.clone(), session.local_build()?)
                .with_hook(env.hook.is_some());
                let told = made_before.as_ref().unwrap_or(&prepared).told_with(
                    &prepared.env(root.path(), FlakePosition::Top),
                    separate::can_warn(),
                );
                let prepared = prepared.with_told(told);
                let saved = prepared.save_with(&path, &shell, || slots::claim(&hold, &wanted));
                let saved = recorded(record, saved)?;
                // All files were just checked, so a command needs no preparation of its own.
                if saved && record == Record::Project {
                    let path = shell.command_record(root.path());
                    let is_ours =
                        || Ok(slots::is_filled(root.path(), hold.slot(), wanted.identity));
                    let saved = prepared.save_with(&path, &shell, is_ours);
                    recorded(Record::Command, saved)?;
                }
                // Another project's shell can have got the slot meanwhile. The
                // command can use it, but the record needs one of its own.
                tries += 1;
                if !saved && tries == 3 && repeat && record == Record::Project {
                    bail!("other projects got its inputs meanwhile. Run the command again");
                }
                if saved || tries == 3 {
                    break (hold, env);
                }
            };
            preparing.finish();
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
            let dir = project.root.join(&project.flake_dir);
            let layer = FlakeEnv {
                root: dir.clone(),
                shell: wanted.identity.to_string(),
                variables: env.variables,
                trusted: runs_hook,
                inputs: hold.inputs().to_owned(),
                position: prepared::position(&dir, &selected),
            };
            if !runs_hook
                && let Some(left_out) =
                    prepared::left_out(&shell, &closure.attribute, Some(env.hook.is_some()), &layer)
                && !crate::flake::already_shown(&left_out)
            {
                // A shell that is evaluated for every command gets here each time.
                let last = made_before.as_ref().filter(|_| !repeat);
                say_left_out(&left_out, last.map(|last| last.lost(&shell, &layer)));
            }
            debug!(
                "flake shell {} uses inputs in {}",
                closure.attribute,
                hold.inputs().display()
            );
            Ok(FlakeLayer {
                env: Arc::new(layer),
                hook: env.hook,
                functions: env.functions,
                function_names: env.function_names,
                attribute: closure.attribute.clone(),
                dir,
                needs_warning,
                hold,
                _root: root,
            })
        },
    )
    .await
}

/// Whether a record is saved, or is not worth another try.
fn recorded(record: Record, saved: Result<bool>) -> Result<bool> {
    match saved {
        Err(err) if record == Record::Command => {
            debug!("the next --flake prepares its shell again: {err:#}");
            Ok(true)
        }
        saved => saved.wrap_err("recording the flake development shell"),
    }
}

/// Warn about `all` that is left out of a shell. If the user was told when it was last recorded,
/// only about `lost`, which was not left out then.
fn say_left_out(all: &Notice, lost: Option<Option<Notice>>) {
    match lost {
        None => warn!("{}", all.text),
        Some(Some(lost)) => warn!("{}", lost.text),
        Some(None) => debug!("{}", all.text),
    }
}

/// Whether a shell with its own copy of all inputs could do without this error of one that
/// shares them. That one has fewer mounts, and looks at no shared file. Not if setup ran:
/// it would fail again.
fn can_avoid(err: &jdx_err::Report) -> bool {
    err.downcast_ref::<BuildError>().is_some_and(|err| {
        use BuildError::{Invalid, Io, Sandbox, Unsupported};
        !err.may_have_started_setup()
            && matches!(err, Io(_) | Invalid(_) | Unsupported(_) | Sandbox(_))
    })
}

/// Whether `mise nix dev` runs a command with the inputs as they are here, where no file has to
/// be adapted. On macOS that needs them in the user's own /nix/store, and on Linux a Bubblewrap
/// that can mount the project.
pub(in super::super) fn runs_unchanged(in_system_store: bool) -> bool {
    #[cfg(target_os = "linux")]
    let possible = {
        let _ = in_system_store;
        mounts_project(std::process::Command::new(
            jdix_core::host_program::BUBBLEWRAP.path(),
        ))
    };
    #[cfg(not(target_os = "linux"))]
    let possible = in_system_store;
    possible && matches!(check_sandbox(), Ok(SandboxCheck::Verified))
}

/// Whether this Bubblewrap has the option that `mise nix dev` mounts the project with. Releases
/// before 0.10 don't, such as those of Debian 12 and Ubuntu 24.04, and [check_sandbox] accepts them.
#[cfg(target_os = "linux")]
fn mounts_project(mut bwrap: std::process::Command) -> bool {
    bwrap
        .arg("--help")
        .env_clear()
        .stdin(std::process::Stdio::null())
        .output()
        .is_ok_and(|out| String::from_utf8_lossy(&out.stdout).contains("--ro-bind-fd "))
}

/// `err` from preparing the inputs. If mise can't adapt a file of one, that is the whole message,
/// with the command that works without it, if there is one here.
fn explain_immovable(err: Report, instead: impl FnOnce() -> Option<String>) -> Report {
    let found = err
        .chain()
        .find_map(|cause| Immovable::find(&cause.to_string()));
    let Some(found) = found else {
        return err.wrap_err("preparing the flake development shell");
    };
    // With the whole paths.
    debug!("{err:#}");
    let package = found.package.as_deref().unwrap_or("a package");
    let instead = match instead() {
        Some(command) => format!(
            "To run a command with it, in a sandbox without network access, use `{command}`"
        ),
        None => "Take it out of the shell to use the other packages".into(),
    };
    err!(
        "{}",
        found.message(&format!("use {package} in a flake shell"), &instead)
    )
}

/// Whether later commands can verify the inputs decides how they are kept. Shared ones they
/// always can.
fn check_verifiable(fill: slots::Fill) -> std::io::Result<()> {
    match fill {
        slots::Fill::Reusable => Ok(()),
        slots::Fill::Unverified => Err(std::io::ErrorKind::Unsupported.into()),
    }
}

#[cfg(target_os = "linux")]
fn capture(
    plan: &DevShellPlan,
    root: &Path,
    inputs: &Path,
    fill: slots::Fill,
    shared: Option<&SharedObjects>,
) -> Result<DevShellEnv, BuildError> {
    if let Some(shared) = shared {
        check_verifiable(fill)?;
        let own = shared::provide(root, shared, inputs)?;
        return plan.capture_env_beside(shared, &own, &shared::store(root));
    }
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
    shared: Option<&SharedObjects>,
) -> Result<DevShellEnv, BuildError> {
    use std::os::unix::fs::PermissionsExt;
    let shared = match shared {
        Some(shared) => {
            check_verifiable(fill)?;
            Some((shared, shared::provide(root, shared, inputs)?))
        }
        None => None,
    };
    // A short scratch directory for setup's build directory, as for a
    // development command (see super::darwin).
    let scratch = tempfile::Builder::new()
        .prefix(".d")
        .rand_bytes(4)
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(root)?
        .keep();
    let result = match (&shared, fill) {
        (Some((shared, own)), _) => {
            plan.capture_env_beside(shared, own, &shared::store(root), &scratch)
        }
        (None, slots::Fill::Reusable) => plan.capture_env_reused(inputs, &scratch),
        (None, slots::Fill::Unverified) => plan.capture_env_relocated(inputs, &scratch),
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

#[cfg(test)]
mod tests {
    use super::*;
    use jdix_nix_build::SandboxError;
    use std::io;

    #[test]
    fn a_shell_that_may_be_used_as_it_is_is_not_refused_before_that_is_known() {
        let needs_sandbox = |hook, reuse| {
            Prepare {
                hook,
                selection: crate::flake::Selection {
                    reference: ".".into(),
                    project: None,
                },
                record: Record::Command,
                reuse,
                rebuild: false,
                repeat: false,
            }
            .needs_sandbox()
        };
        // `mise x` and `--flake`.
        assert!(!needs_sandbox(false, true));
        // `mise install`, which checks the packages, and `--hook`.
        assert!(needs_sandbox(false, false));
        assert!(needs_sandbox(true, true));
    }

    #[test]
    fn a_file_that_cannot_be_adapted_is_named_once() {
        let failed =
            |reason: &str| Report::from(BuildError::from(io::Error::other(reason.to_owned())));
        let object = "/m/builds/0a/1b2k2ifsbgykzjl8y8jq0yifvs0q691j-wrap-demo-1.0";
        let reason = format!(
            "{object}: {object}/lib/stub.bin: store reference in an unsupported binary format"
        );
        let said = |command: Option<&str>| {
            let error = explain_immovable(failed(&reason), || command.map(Into::into));
            format!("{error:#}")
        };
        let what = "mise cannot use wrap-demo-1.0 in a flake shell yet: its file stub.bin refers \
                    to /nix/store in a format that mise cannot change. ";
        assert_eq!(
            said(Some("mise nix dev /p -- <COMMAND>")),
            format!(
                "{what}To run a command with it, in a sandbox without network access, use \
                 `mise nix dev /p -- <COMMAND>`"
            )
        );
        assert_eq!(
            said(None),
            format!("{what}Take it out of the shell to use the other packages")
        );
        // Everything else stays as it is.
        let other = explain_immovable(failed("disk full"), || unreachable!());
        assert!(other.is::<BuildError>());
        let text = format!("{other:#}");
        assert!(
            text.starts_with("preparing the flake development shell: "),
            "{text}"
        );
        assert!(text.contains("disk full"), "{text}");
    }

    #[test]
    fn only_the_package_itself_is_named() {
        let hash = "1b2k2ifsbgykzjl8y8jq0yifvs0q691j";
        let end = "store reference in an unsupported binary format";
        let named = |steps: &str| Immovable::find(&format!("{steps}: {end}")).unwrap().package;
        // MISE_NIX_ROOT and a folder in the package can look like a package too.
        let object = format!("/m/{hash}-work/builds/{hash}-demo-1.0");
        let file = format!("{object}/lib/{hash}-other/stub.bin");
        assert_eq!(named(&format!("{object}: {file}")).unwrap(), "demo-1.0");
        assert_eq!(
            named(&format!("copying: {object}: {file}")).unwrap(),
            "demo-1.0"
        );
        let single = format!("/m/{hash}-demo.bin");
        assert_eq!(named(&format!("{single}: {single}")).unwrap(), "demo.bin");
        // Rather none than a wrong one.
        assert_eq!(named(&file), None);
        assert_eq!(named(&format!("/m/{hash}-de: {file}")), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_old_bubblewrap_cannot_mount_the_project() {
        let bwrap = |options: &str| {
            let mut help = std::process::Command::new("/bin/echo");
            help.arg(options);
            mounts_project(help)
        };
        assert!(bwrap("--ro-bind SRC DEST --ro-bind-fd FD DEST"));
        assert!(!bwrap("--ro-bind SRC DEST"));
        assert!(!mounts_project(std::process::Command::new(
            "/missing/bwrap"
        )));
    }

    #[test]
    fn a_private_copy_replaces_shared_inputs_that_do_not_work_here() {
        let avoid = |err: BuildError| can_avoid(&err.into());
        // Such as too many inputs for one mount each, and a file that changed.
        assert!(avoid(io::Error::from(io::ErrorKind::Unsupported).into()));
        assert!(avoid(io::Error::other("changed").into()));
        assert!(avoid(BuildError::Invalid("not in its place".into())));
        let launch = || io::Error::from(io::ErrorKind::ArgumentListTooLong);
        assert!(avoid(SandboxError::Launch(launch()).into()));
        // Here setup ran, or can still run.
        assert!(!avoid(SandboxError::Command(launch()).into()));
        // As jdix reports a setup that fails. test_flake_shared_inputs_slow has a real one.
        let failed = "development shell setup failed (exit status: 81): ";
        assert!(!avoid(BuildError::Invalid(failed.into())));
        assert!(!can_avoid(&jdx_err::Report::msg("another")));
    }
}
