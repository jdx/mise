//! Explicit, trusted development commands on Linux and macOS. Discovery and resolution
//! only evaluate the selected derivation and never invoke stdenv.
use super::super::{roots::NixRoot, status};
use super::build::go;
use super::project::Project;
use super::runtime::{self, Runtime};
use super::{Config, Settings, SettingsExt, Target, evaluate_with_trees, sandbox};
use jdix_lib::nix::Client;
use jdix_nix_build::{
    BuildDirs, DevShellReceipt, FetchedSources, LocalFlake, PlanOptions, ResolvedInstallable,
};
use jdx_err::{Result, WrapErr, ensure};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read};
use std::path::Path;
use std::process::ExitStatus;
use std::sync::Arc;
use std::time::SystemTime;

#[cfg(target_os = "macos")]
mod darwin;
mod layer;
pub(super) use layer::runs_unchanged;
#[cfg(target_os = "linux")]
mod nested;
mod prepared;
#[cfg(any(target_os = "macos", test))]
mod reuse;
mod shared;
pub(crate) use shared::Packages;
pub(crate) mod slots;

pub use layer::{
    FlakeLayer, Prepare, Record, forget_command_layers, forget_selected_command_layers,
    last_command_layer, last_layer, prepare_layer,
};
pub(crate) use prepared::{activate, watched_by};
pub use slots::Inputs;
pub(super) use slots::remove_unused as remove_unused_shells;

/// What to say, at most once a day, if the record of a shell in `root` can't be read.
pub(super) fn record_warning(root: &Path, now: SystemTime) -> Option<String> {
    prepared::warning(&root.join("runtime"), now)
}

/// The derivations of the shells that records in `root` keep, and when those were last used that
/// only other records name. With `clean`, the receipts have these times, and records that are out
/// of use are removed. An error if one can't be read.
pub(super) fn recorded_shells(
    root: &Path,
    clean: bool,
) -> io::Result<(BTreeSet<String>, BTreeMap<String, SystemTime>)> {
    let records = prepared::records(&root.join("runtime"), clean).complete()?;
    let drv = |identity: &str| slots::drv_path(identity).to_owned();
    let kept = records.kept.keys().map(|(_, identity)| drv(identity));
    let mut last_used = BTreeMap::new();
    for ((_, identity), used) in &records.last_used {
        let latest = last_used.entry(drv(identity)).or_insert(*used);
        *latest = *used.max(latest);
    }
    Ok((kept.collect(), last_used))
}

/// Per-invocation opt-ins. None are persisted in the shell receipt.
#[derive(Clone, Copy, Default)]
pub struct DevelopOptions {
    /// Build inputs the signed cache lacks in the sandbox and download
    /// uncached fixed outputs, checked against their pinned hashes. The CLI
    /// enables this unless --no-build or nix.local_builds = false.
    pub build_local: bool,
    /// Build all inputs that the signed cache lacks again, also those that an earlier
    /// build has.
    pub rebuild: bool,
    pub shell_hook: bool,
    pub snapshot: bool,
    pub with_packages: bool,
}

/// Explicit public Go module approvals for the shell's inputs, as
/// `mise nix build` takes them. Without any, the Go settings decide what a missing
/// input may get from proxy.golang.org. With them, only these modules are downloaded.
/// Like the other options, they are never persisted: repeat them offline.
#[derive(Clone, Debug, Default)]
pub struct GoApprovals {
    /// Exact `module@version` pairs that may be sent to the proxy.
    pub public_go_module: Vec<String>,
    /// The reviewed SHA-256 of the snapshot's root go.sum, approving every
    /// module version it lists.
    pub public_go_sum: Option<String>,
}

impl GoApprovals {
    fn validate(&self, build_local: bool) -> Result<()> {
        ensure!(
            build_local || (self.public_go_module.is_empty() && self.public_go_sum.is_none()),
            "--public-go-module and --public-go-sum require local builds, without --no-build"
        );
        if let Some(digest) = &self.public_go_sum {
            ensure!(
                self.public_go_module.is_empty(),
                "--public-go-sum cannot be combined with --public-go-module"
            );
            ensure!(
                digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()),
                "--public-go-sum requires a reviewed SHA-256 digest (64 hex digits)"
            );
        }
        Ok(())
    }
}

/// Run argv in the selected pure shell. Only Linux mounts the checkout.
pub async fn develop(
    config: Arc<Config>,
    request: super::Request,
    args: Vec<String>,
    options: DevelopOptions,
    go: GoApprovals,
) -> Result<ExitStatus> {
    go.validate(options.build_local)?;
    ensure!(
        !options.shell_hook || cfg!(target_os = "linux"),
        "--shell-hook requires Linux"
    );
    ensure!(
        args.first()
            .is_some_and(|cmd| !cmd.is_empty() && !cmd.starts_with('-')),
        "expected a development command after --"
    );
    #[cfg(target_os = "macos")]
    ensure!(
        !args[0].contains('/'),
        "use an executable name on the development shell PATH on macOS"
    );
    ensure!(
        !options.with_packages
            || (cfg!(target_os = "linux") && !options.shell_hook && !options.snapshot),
        "--with-packages requires Linux and cannot be combined with --shell-hook or --snapshot"
    );
    let public = options.build_local.then(|| Arc::clone(&config));
    evaluate_with_trees(
        config.clone(),
        request,
        Target::DevShell,
        true,
        Vec::new(),
        // Check the approvals against the snapshot before any fetch or
        // evaluation, as builds do.
        move |root| {
            let approvals = go::Approvals::for_develop(root, &go)?;
            Ok(approvals.or_else(|| public.map(go::Approvals::for_flake)))
        },
        move |selection, _, project, snapshot, (fetched, cache), go| {
            let resolved = selection.into_resolved();
            let cwd = if cfg!(target_os = "linux") || options.snapshot {
                std::env::current_dir()?.canonicalize()?
            } else {
                // A detached macOS command has no dependency on the host cwd.
                project.root.clone()
            };
            runtime::note_uses(&NixRoot::peek()?, &resolved.closure);
            super::output::builds::clean(Some(snapshot.nar_hash()));
            let root = NixRoot::for_project(&project.root)?;
            let client = Client::default();
            #[cfg(target_os = "linux")]
            let libraries = if options.with_packages {
                ensure!(
                    project.flake_dir.as_os_str().is_empty(),
                    "--with-packages requires a top-level flake"
                );
                Some(crate::packages::develop_libraries(
                    &config,
                    &project.root,
                    root.path(),
                    &client,
                )?)
            } else {
                None
            };
            Session {
                #[cfg(target_os = "linux")]
                libraries: libraries.as_ref(),
                resolved: &resolved,
                fetched,
                cache,
                go: go.as_ref(),
                data: &crate::dirs::DATA,
                project,
                snapshot,
                root: root.path(),
                cwd: &cwd,
                options,
            }
            .run(
                &args,
                &client,
                Settings::get().offline(),
                signed_transport(&resolved.closure, options.build_local),
            )
        },
    )
    .await
}

/// The binary cache transport for a shell's inputs. Without local builds, a
/// shell needs every input signed: name the one that is not. A local plan
/// keeps the miss.
fn signed_transport(
    closure: &jdix_nix_build::FlakeClosure,
    build_local: bool,
) -> impl Fn(&str) -> io::Result<Box<dyn Read>> + Sync + '_ {
    let transport = runtime::transport();
    move |key: &str| {
        transport(key).map_err(|err| {
            if build_local {
                return super::output::cache_error(key, err);
            }
            match super::output::is_miss(key, &err)
                .then(|| super::output::describe_miss(closure, key))
                .flatten()
            {
                Some(what) => io::Error::other(format!(
                    "{what} is missing from the signed cache, and {}",
                    super::build::no_local_builds_reason()
                )),
                None => err,
            }
        })
    }
}

struct Session<'a> {
    #[cfg(target_os = "linux")]
    libraries: Option<&'a jdix_nix_build::DevShellLibraries>,
    resolved: &'a ResolvedInstallable,
    /// Trees the evaluated code fetched. Their store paths are planned
    /// from these NARs, not from the binary cache.
    fetched: &'a super::fetches::Fetches<'a>,
    /// Where the locked inputs are, for a local build that uses one.
    cache: &'a super::cache::Cache,
    /// The host's public Go module approvals for local builds.
    go: Option<&'a go::Approvals>,
    /// Where local shell pins live, normally the mise data directory.
    data: &'a Path,
    project: &'a Project,
    snapshot: &'a LocalFlake,
    root: &'a Path,
    cwd: &'a Path,
    options: DevelopOptions,
}

fn check_snapshot_size(source: &jdix_store::source::LargeSource<'_>) -> Result<()> {
    let limit = jdix_nix_build::DevShellPlan::MAX_SNAPSHOT_ENTRIES;
    // The archive starts with the root directory. Only its contents are copied.
    let mut copied = source.entries().skip(1);
    ensure!(
        copied.nth(limit).is_none(),
        "--snapshot supports at most {limit} files, directories and links combined"
    );
    Ok(())
}

impl Session<'_> {
    fn run<R: Read>(
        &self,
        args: &[String],
        client: &Client,
        offline: bool,
        fetch: impl Fn(&str) -> io::Result<R> + Sync,
    ) -> Result<ExitStatus> {
        let relative = self
            .cwd
            .strip_prefix(&self.project.root)
            .unwrap_or(&self.project.flake_dir);
        let workspace = if self.options.snapshot {
            // Reuse exactly the evaluated files. Reject predictable errors before
            // staging inputs or publishing a persistent running marker.
            let source = self.snapshot.source()?;
            check_snapshot_size(&source)?;
            ensure!(
                source.entries().any(|(path, entry)| {
                    path == relative.as_os_str().as_encoded_bytes()
                        && matches!(entry, jdix_store::source::Entry::Directory)
                }),
                "working directory is missing from the flake snapshot. Run from a directory included in the flake source"
            );
            Some(source)
        } else {
            None
        };
        let preparing = status::phase("preparing the flake shell");
        #[cfg_attr(not(target_os = "macos"), allow(unused_variables))]
        let (plan, lease, in_system_store) = self.plan(client, offline, fetch)?;
        preparing.finish();
        // Linux children mount the verbatim store and can outlive mise.
        // Darwin runs from its own relocated scratch tree, keeping only the
        // shared lease, except in the user's own /nix/store, where it runs in
        // place: a killed launcher would release the lease while its command
        // still runs there, so it leaves the marker too (published only after
        // scratch setup succeeds).
        #[cfg(target_os = "linux")]
        let status = {
            // Until the marker is gone, so that an interrupted mise also removes it.
            let _program = runtime::interrupt::program(true)?;
            let running = lease.before_launch()?;
            let result = match (&workspace, self.options.shell_hook) {
                (Some(source), true) => {
                    plan.status_trusted_in_snapshot_with_hook(args, source, relative)
                }
                (Some(source), false) => plan.status_trusted_in_snapshot(args, source, relative),
                (None, true) => {
                    plan.status_trusted_in_with_hook(args, &self.project.root, relative)
                }
                (None, false) => match self.libraries {
                    Some(group) => plan.status_trusted_in_with_libraries(
                        args,
                        &self.project.root,
                        relative,
                        group,
                    ),
                    None => plan.status_trusted_in(args, &self.project.root, relative),
                },
            };
            let result = result.or_else(|err| {
                if let Some(cleanup) = err.snapshot_cleanup()
                    && let Ok(status) = cleanup.outcome
                {
                    warn!(
                        "Could not remove development snapshot {} after command exit: {}",
                        cleanup.directory.display(),
                        cleanup.source
                    );
                    Ok(status)
                } else {
                    Err(err)
                }
            });
            // A command that never started cannot be using the store, so its
            // marker would only block teardown until removed by hand. One that
            // may have started keeps it: it may still run.
            let status = match result {
                Ok(status) => status,
                Err(err) => {
                    running.finish_if_never_launched(&err);
                    return Err(err).wrap_err("running the trusted development command");
                }
            };
            if !runtime::program_left(status) {
                running.finish()?;
            }
            // Bubblewrap's own status if it can't start.
            if status.code() == Some(1)
                && let inputs = plan.inputs().map(|object| object.path.as_path())
                && let Some(reason) = nested::explain(&args[0], inputs)
            {
                warn!("{reason}");
            }
            status
        };
        #[cfg(target_os = "macos")]
        let status = darwin::run(
            &plan,
            self.root,
            args,
            workspace.as_ref().map(|source| (source, relative)),
            in_system_store.then_some(lease.as_ref()),
        )
        .wrap_err("running the trusted development command")?;
        #[cfg(target_os = "macos")]
        drop(lease);
        Ok(status)
    }
}

impl Session<'_> {
    /// Replay the shell's recorded inputs, or substitute them, falling back
    /// to local builds where allowed. Returns the plan, the store lease that
    /// keeps its inputs, and whether the plan is over the user's /nix/store.
    /// Only plans over the runtime store can run in place in the user's
    /// /nix/store. Local builds keep their own generation stores.
    ///
    /// Whoever has a plan starts the sandbox, so this fails if that doesn't work here. Offline, a
    /// shell that lacks something is that error instead, as no sandbox would help.
    fn plan<R: Read>(
        &self,
        client: &Client,
        offline: bool,
        fetch: impl Fn(&str) -> io::Result<R> + Sync,
    ) -> Result<(jdix_nix_build::DevShellPlan, Arc<runtime::Lease>, bool)> {
        if !offline {
            sandbox::check()?;
        }
        let plan = self.find_plan(client, offline, fetch)?;
        sandbox::check()?;
        Ok(plan)
    }

    fn find_plan<R: Read>(
        &self,
        client: &Client,
        offline: bool,
        fetch: impl Fn(&str) -> io::Result<R> + Sync,
    ) -> Result<(jdix_nix_build::DevShellPlan, Arc<runtime::Lease>, bool)> {
        let closure = &self.resolved.closure;
        let key = format!("shell:{}", closure.drv_path);
        let cache = Runtime::open(self.root, &key)?;
        let system = cache.in_system_store();
        // Local plans keep the shared lease but release the runtime
        // writer lock: their per-selection pin lock serializes them, and
        // other flake commands need not wait for downloads and builds.
        Ok(
            if let Some(receipt) = cache
                .read::<DevShellReceipt>()
                .map_err(|err| runtime::replay_error(err, &key))?
            {
                let plan = receipt
                    .replay(self.snapshot, closure, client, &cache.store)
                    .map_err(|err| runtime::replay_error(err, &key))?;
                (plan, cache.lease, system)
            } else if self.options.build_local && offline {
                // Offline, only an earlier local build can supply the shell.
                let lease = cache.into_lease();
                (
                    self.local_plan(client, offline, &lease, fetch)?,
                    lease,
                    false,
                )
            } else {
                ensure!(
                    !offline,
                    "missing signed development shell receipt in offline mode"
                );
                // Online, an earlier local build is restored without asking
                // the signed cache again: that cache lacked an input before.
                // A damaged pin or generation only loses that shortcut.
                let cache =
                    if self.options.build_local && !self.options.rebuild && self.local_pinned() {
                        let lease = cache.into_lease();
                        match self.restore_local(client) {
                            Ok(Some(plan)) => return Ok((plan, lease, false)),
                            Ok(None) => {}
                            // If that lacks an input too, there is a warning later.
                            Err(err) => debug!(
                                "could not restore the local build of this development shell, \
                         trying the signed cache: {err:#}"
                            ),
                        }
                        drop(lease);
                        let cache = Runtime::open(self.root, &key)?;
                        // Another run may have published the signed shell while
                        // the writer lock was released.
                        if let Some(receipt) = cache
                            .read::<DevShellReceipt>()
                            .map_err(|err| runtime::replay_error(err, &key))?
                        {
                            let plan = receipt
                                .replay(self.snapshot, closure, client, &cache.store)
                                .map_err(|err| runtime::replay_error(err, &key))?;
                            return Ok((plan, cache.lease, system));
                        }
                        cache
                    } else {
                        cache
                    };
                // Substitute first, as Nix does: a fully signed shell needs
                // no local pin. Fall back to local builds only after the
                // signed cache definitely lacks an input.
                let signed = self.snapshot.dev_shell_recorded_concurrent(
                    closure,
                    client,
                    &cache.store,
                    &fetch,
                );
                match signed {
                    Ok((plan, receipt)) => {
                        cache.publish(&receipt)?;
                        (plan, cache.lease, system)
                    }
                    Err(err) if is_signed_cache_miss(&err) && self.options.build_local => {
                        let lease = cache.into_lease();
                        (
                            self.local_plan(client, offline, &lease, fetch)?,
                            lease,
                            false,
                        )
                    }
                    Err(err) => return Err(err.into()),
                }
            },
        )
    }
}

fn is_signed_cache_miss(err: &jdix_nix_build::BuildError) -> bool {
    match err {
        jdix_nix_build::BuildError::Cache(jdix_store::Error::Fetch { key, source }) => {
            key.ends_with(".narinfo") && source.kind() == io::ErrorKind::NotFound
        }
        jdix_nix_build::BuildError::Unsupported(msg) => {
            msg.ends_with(" is not in the binary cache")
        }
        _ => false,
    }
}

fn digest(value: &impl serde::Serialize) -> serde_json::Result<[u8; 32]> {
    use sha2::{Digest, Sha256};
    Ok(Sha256::digest(serde_json::to_vec(value)?).into())
}

const OFFLINE_LOCAL_MISS: &str =
    "missing local development shell receipt and no independent local build pin in offline mode";

// Guards the builds that mise 2026.12.23 and older named after the sources too: `old` in
// [Session::local_keys], [LocalKey::has_source] and the mark `REBUILT` in generation.rs.
// Remove them, and every other remove_by! with this id.
remove_by!("2027.12.0", "legacy-dev-shell-builds");

/// The name of a shell's local build.
struct LocalKey {
    digest: [u8; 32],
    /// Whether it is only for the project's sources as they are now.
    has_source: bool,
}

impl Session<'_> {
    /// Names this shell's local build pin. The derivation covers all sources that the build
    /// depends on, so an edit of any others keeps it.
    fn local_key(&self) -> Result<LocalKey> {
        let [key, old] = self.local_keys()?;
        let pinned = |key| super::generation::Entry::pinned(self.data, key);
        // One that is built again can be for all sources.
        let is_old = !self.options.rebuild
            && matches!((pinned(key), pinned(old)), (Ok(false), Ok(true)))
            && !self.origin()?.is_rebuilt(self.root)?;
        Ok(LocalKey {
            digest: if is_old { old } else { key },
            has_source: is_old,
        })
    }

    /// The name of this shell's build, and the one that mise 2026.12.23 and older gave it.
    /// They made one for each version of the sources.
    fn local_keys(&self) -> Result<[[u8; 32]; 2]> {
        let closure = &self.resolved.closure;
        let root = self.root.as_os_str().as_encoded_bytes();
        let project = self.project.root.as_os_str().as_encoded_bytes();
        let (attribute, drv) = (&closure.attribute, &closure.drv_path);
        // Bind replay to the independent host approvals, as packages do.
        let go = go::Approvals::key(self.go);
        let key = digest(&("local-dev-shell-v3", root, project, attribute, drv, &go))?;
        let source = self.snapshot.nar_hash();
        let old = "local-dev-shell-v2";
        let old = digest(&(old, root, project, source, attribute, drv, &go))?;
        Ok([key, old])
    }

    /// The name of the folder with this shell's local build, if it has one.
    fn local_build(&self) -> Result<Option<String>> {
        Ok(match self.local_pinned() {
            true => Some(hex::encode(self.local_key()?.digest)),
            false => None,
        })
    }

    /// The shell that its local builds are of, whatever the sources.
    fn origin(&self) -> Result<super::generation::Origin> {
        super::generation::Origin::new(
            (&self.project.root, self.project.flake_bytes()),
            self.snapshot.nar_hash(),
            &self.resolved.closure.attribute,
            "shell",
        )
    }

    /// Whether an earlier local build of this shell is pinned. An unreadable
    /// pin counts as none here: the signed cache can still supply the shell.
    fn local_pinned(&self) -> bool {
        match self
            .local_key()
            .and_then(|key| super::generation::Entry::pinned(self.data, key.digest))
        {
            Ok(pinned) => pinned,
            Err(err) => {
                warn!("ignoring the local build pin of this development shell: {err:#}");
                false
            }
        }
    }

    /// Restore the pinned local build of this shell, if there is one, without
    /// building anything. Only a locked input that is no longer cached is
    /// fetched again.
    fn restore_local(&self, client: &Client) -> Result<Option<jdix_nix_build::DevShellPlan>> {
        let key = self.local_key()?;
        let entry = super::generation::Entry::lock(
            self.data,
            &self.project.root,
            self.root,
            key.digest,
            None,
        )?
        .with_origin(self.origin()?);
        self.restore_entry((&entry, &key), client, false)
    }

    /// The finished build in `entry` with every object checked again, or `None` if there is
    /// none for the project as it is now.
    fn restore_entry(
        &self,
        (entry, key): (&super::generation::Entry, &LocalKey),
        client: &Client,
        offline: bool,
    ) -> Result<Option<jdix_nix_build::DevShellPlan>> {
        let source = self.snapshot.nar_hash();
        if !key.has_source && !entry.is_for(source)? {
            return Ok(None);
        }
        let Some((receipt, store, builds)) = entry.existing_or_not()? else {
            return Ok(None);
        };
        let plan = self.restore_receipt(&receipt, client, (&store, &builds), offline)?;
        if let Err(err) = entry.note_source(source) {
            debug!("not recording which sources a finished build was used for: {err:#}");
        }
        Ok(Some(plan))
    }

    /// The planning options of this shell's local build: the evaluation's
    /// locked fetches, `inputs` and, when approved, the public Go module proxy.
    fn plan_options<'a>(&'a self, inputs: Option<&'a FetchedSources>) -> PlanOptions<'a> {
        let options = runtime::plan_options(self.fetched, inputs);
        match self.go {
            Some(go) => options.with_public_go_proxy(&go.policy),
            None => options,
        }
    }

    /// Recheck a pinned local build offline under the current approvals and
    /// evaluation fetches, as it was planned.
    fn restore_receipt(
        &self,
        receipt: &jdix_nix_build::LocalBuildReceipt,
        client: &Client,
        (store, builds): (&Path, &Path),
        offline: bool,
    ) -> Result<jdix_nix_build::DevShellPlan> {
        let closure = &self.resolved.closure;
        let load = |offline| super::inputs::for_plan(self.snapshot, self.cache, closure, offline);
        super::inputs::restore(offline, load, |inputs| {
            receipt
                .restore_dev_shell(
                    self.snapshot,
                    closure,
                    client,
                    BuildDirs::new(store, builds),
                    // The project can have changed where no derivation depends on it.
                    self.plan_options(inputs).with_other_sources(),
                )
                .wrap_err("verifying the locally built development shell inputs")
        })
    }

    /// Substitute what the signed cache has, then fetch and build the rest of
    /// the shell's inputs in the sandbox (Bubblewrap on Linux, Seatbelt on
    /// macOS), once. Later runs restore the pinned
    /// receipt and recheck every object offline without running a builder.
    ///
    /// An edit that changes the shell takes over what its earlier builds have, and those of the
    /// project's packages and other shells: outputs of the same derivations, if this version of
    /// mise built them since the last forced build and every byte is as the pinned receipt
    /// says, and downloads with the pinned hash. The same goes for what is left of a damaged
    /// build. What is missing or changed is built or downloaded again, and with
    /// [DevelopOptions::rebuild] everything is.
    fn local_plan<R: Read>(
        &self,
        client: &Client,
        offline: bool,
        lease: &runtime::Lease,
        fetch: impl Fn(&str) -> io::Result<R> + Sync,
    ) -> Result<jdix_nix_build::DevShellPlan> {
        use super::generation::{Entry, Reusable};
        use jdix_nix_build::SandboxCheck;

        let closure = &self.resolved.closure;
        let rebuild = self.options.rebuild;
        let key = self.local_key()?;
        let mut entry = Entry::lock(
            self.data,
            &self.project.root,
            self.root,
            key.digest,
            offline.then_some(OFFLINE_LOCAL_MISS),
        )?
        .with_origin(self.origin()?);
        if !rebuild {
            match self.restore_entry((&entry, &key), client, offline) {
                Ok(Some(plan)) => return Ok(plan),
                Ok(None) => {}
                Err(err) => {
                    // An input that is missing or wrong is not a fault of the build.
                    let hint = match err.is::<super::inputs::Unverified>() {
                        true => String::new(),
                        false => entry.rebuild_hint(&err),
                    };
                    if offline || hint.is_empty() {
                        return Err(err.wrap_err(format!(
                            "cannot use the finished local build of this shell{hint}"
                        )));
                    }
                    warn!(
                        "building what is damaged in the finished local build of this shell \
                         again: {err:#}"
                    );
                }
            }
        }
        ensure!(
            !(offline && rebuild),
            "the packages of this development shell can't be built again in offline mode"
        );
        ensure!(!offline, OFFLINE_LOCAL_MISS);
        ensure!(
            sandbox::check()? == SandboxCheck::Verified,
            "could not verify the build sandbox"
        );
        let inputs = super::inputs::for_plan(self.snapshot, self.cache, closure, offline)?;
        let reusable = match rebuild {
            true => Reusable::default(),
            false => entry.reusable(),
        };
        // Until the last statement, so that an interrupted mise also cleans up.
        let _build = runtime::interrupt::build()?;
        let (mut work, store, builds) = entry.stage()?;
        let mut recorded = self
            .snapshot
            .plan_dev_shell_recorded_concurrent(
                closure,
                client,
                BuildDirs::new(&store, &builds),
                self.plan_options(inputs.as_ref())
                    .with_earlier_builds(&reusable.downloads),
                fetch,
            )
            .wrap_err("planning local builds for the development shell inputs")?;
        let planned = recorded.plan().builds().len();
        recorded
            .take_finished(&reusable.finished)
            .wrap_err("reusing earlier builds of the development shell inputs")?;
        let plan = recorded.plan();
        debug!(
            "reusing {} of {planned} builds and {} downloads of the development shell inputs",
            planned - plan.builds().len(),
            plan.reused().len()
        );
        runtime::announce(plan, &self.resolved.ignored_nix_config);
        let flake = self.project.root.join(&self.project.flake_dir);
        go::check_builders(self.go, plan, closure, &flake)?;
        let running = lease.before_launch()?;
        // Keep the inputs and blocker on an ambiguous execution failure.
        work.disable_cleanup(true);
        // Only allowed public modules reach the Go proxy. Every other fixed
        // output is downloaded by its pinned hash.
        let modules = go::transport(self.go);
        let realize = || match self.go.filter(|go| go.is_public()) {
            Some(go) => go.realize_public(
                (&flake, closure),
                &builds,
                modules,
                runtime::download,
                |send, choose| recorded.realize_dev_shell_trusted_choosing(closure, send, choose),
            ),
            None => recorded.realize_dev_shell_trusted_with_requests(
                closure,
                go::upstream(self.go, &builds, modules, runtime::download),
            ),
        };
        let realized = super::build_output::reported(realize);
        if running.finish_if_stopped(&realized)? {
            work.disable_cleanup(false);
        }
        let (shell, receipt) = realized
            .map_err(|err| super::git_source::explain(err, closure))
            .wrap_err("building development shell inputs locally")?;
        let work = work.keep();
        if rebuild {
            // Before, so that a kill in between leaves nothing old to use beside the new one.
            entry.retire_others()?;
        }
        // Only one that can't be used is there, or one that was to be built again.
        entry.publish(&work, &receipt, true)?;
        Ok(shell)
    }
}

#[cfg(all(test, target_os = "linux", target_env = "gnu"))]
mod tests;
