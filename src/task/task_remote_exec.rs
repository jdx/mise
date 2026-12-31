//! `mise run --on <host>`: the commands of a task run on another machine.
//!
//! This machine still schedules the run. It resolves the tasks and their dependencies,
//! checks freshness and the artifact cache, and prints the output. Only the step that
//! would start a task's commands differs: the task's declared inputs are sent to a private
//! workspace on the host, `mise run` runs that one task there, and its declared outputs
//! come back into the working tree. Everything after that step (the freshness record, the
//! cache entry) is what a local run does, so a later run without `--on` finds the task up
//! to date.
//!
//! What is sent is what the task declares: the files its `sources` select (with the file
//! a symbolic link among them points to), the config files that define it, and the
//! outputs of its direct dependencies. Nothing else in the project leaves this machine.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::SystemTime;

use jdx_err::{Context, Result, bail, err};
use jdx_tar::{Builder, EntryType, Header};

use crate::config::Config;
use crate::file::display_path;
use crate::system::remote::RemoteHost;
use crate::system::remote_task::{TaskCommand, TaskHost};
use crate::task::task_cache::{install_output_archive, output_entries, validate_output_patterns};
use crate::task::task_source_checker::{
    lexical_normalize, task_cwd, task_source_match_root, task_source_paths,
};
use crate::task::{RunEntry, Task, TaskDaemons};

/// The host of a run with `--on`, and what has been sent to it so far.
pub struct RemoteExec {
    host: RemoteHost,
    connect_timeout: u16,
    /// The project directory on this machine that the host's workspace mirrors.
    root: PathBuf,
    /// The directory `mise run` was started in, relative to `root`.
    cwd: String,
    /// `mise run --no-deps`, passed on to the host.
    no_deps: bool,
    /// Whether this run is without a flake shell, passed on to the host.
    no_flake: bool,
    /// Where archives are kept on this machine while they travel.
    tmp: PathBuf,
    session: tokio::sync::OnceCell<TaskHost>,
    /// The connection while it is made, in a task of its own: a run that is given up
    /// meanwhile (`--timeout`) still has a directory on the host to remove.
    connecting: tokio::sync::Mutex<Option<tokio::task::JoinHandle<Result<TaskHost>>>>,
    /// Tells the connection that is being made that the run has ended.
    given_up: Arc<tokio::sync::Notify>,
    /// The files the host's workspace holds, by their path in it, as they were on this
    /// machine when they went there or came from there.
    synced: StdMutex<HashMap<String, Fingerprint>>,
    /// Held while a task's inputs are compared with `synced` and sent.
    sending: tokio::sync::Mutex<()>,
    jobs: AtomicU64,
}

/// Files that went to the host, by their path in its workspace.
type Sent = Vec<(String, Fingerprint)>;

/// Enough of a file's state to tell that it has not changed since it was sent. Of a
/// directory, only that it is one and its mode: what it holds has entries of its own.
/// Of a symbolic link, the target it gets on the host, which changes with the links in
/// the directories on its way while the link itself stays as it is.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Fingerprint {
    dir: bool,
    len: u64,
    modified: Option<SystemTime>,
    link: Option<PathBuf>,
    mode: u32,
}

impl Fingerprint {
    /// Of `file` in the project `root`, which is `path` in the host's workspace.
    fn of(root: &Path, path: &str, file: &Path) -> Option<Self> {
        let metadata = fs::symlink_metadata(file).ok()?;
        let dir = metadata.is_dir();
        Some(Self {
            dir,
            len: if dir { 0 } else { metadata.len() },
            modified: metadata.modified().ok().filter(|_| !dir),
            link: metadata
                .file_type()
                .is_symlink()
                .then(|| host_link_target(root, path, file).ok())
                .flatten(),
            mode: mode(&metadata),
        })
    }
}

/// One task's run on the host, between [`RemoteExec::start`] and [`RemoteExec::finish`].
pub(crate) struct RemoteJob {
    /// The local `ssh`
    pub(crate) program: String,
    pub(crate) args: Vec<String>,
    /// Where the host's mise writes the task's outputs, when the task declares any
    outputs: Option<String>,
    id: String,
}

/// The host `--on` names: an entry of the `[bootstrap.remote.hosts]` inventory, or else an
/// SSH destination.
pub fn resolve_host(config: &Arc<Config>, on: &str) -> Result<RemoteHost> {
    let mut inventory = crate::system::remote::hosts_from_config(config.as_ref(), &[])?;
    let host = match inventory.shift_remove(on) {
        Some(host) => host,
        None => {
            let mut host = crate::system::remote::ad_hoc_host(on, std::env::current_dir()?, &[])
                .wrap_err_with(|| {
                    format!("--on {on:?} is neither an inventory host nor an SSH destination")
                })?;
            host.ssh_config = crate::system::remote::ssh_config_from_config(config.as_ref())?;
            host
        }
    };
    TaskHost::validate(&host)
        .wrap_err_with(|| format!("remote host '{}' is invalid", host.name))?;
    Ok(host)
}

/// Why `task` cannot run on a host, when it cannot.
fn unsupported(task: &Task) -> Option<&'static str> {
    if task.global {
        return Some("it is a global task, and only the project's own config is sent to the host");
    }
    if task.sources.is_empty() {
        return Some(
            "it declares no `sources`, so mise cannot tell which files to send; declare the files it reads",
        );
    }
    if task.raw || task.interactive {
        return Some("it sets `raw` or `interactive`, and a task on a host gets no terminal");
    }
    if task.secrets.is_some() {
        return Some("it receives `secrets`, which are not sent to a host");
    }
    if task
        .run()
        .iter()
        .any(|entry| !matches!(entry, RunEntry::Script(_)))
    {
        return Some(
            "one of its `run` entries starts other tasks or parallel scripts; make those tasks dependencies instead",
        );
    }
    if task.args.iter().any(|arg| arg == ":::") {
        return Some("one of its arguments is `:::`");
    }
    if let Some(why) = requires_daemons(task) {
        return Some(why);
    }
    if task.matrix_cell.is_some() || !task.matrix.is_empty() {
        return Some(
            "it has a `matrix`, and the host would run every combination where this machine runs one",
        );
    }
    None
}

/// Why `task` cannot be part of a run on a host, when it requires daemons. This holds
/// for a task that only groups its dependencies too: its daemons are for them.
fn requires_daemons(task: &Task) -> Option<&'static str> {
    task.daemons
        .as_ref()
        .is_some_and(|daemons| match daemons {
            TaskDaemons::All(all) => *all,
            named => !named.entries().is_empty(),
        })
        .then_some(
            "it requires `daemons`, which mise would start on this machine and not on the host",
        )
}

/// `path` relative to `root`, as the host writes it: its parts joined with `/`.
fn workspace_path(root: &Path, path: &Path) -> Option<String> {
    let relative = path.strip_prefix(root).ok()?;
    let mut parts = vec![];
    for component in relative.components() {
        match component {
            Component::Normal(part) => parts.push(part.to_str()?),
            Component::CurDir => {}
            _ => return None,
        }
    }
    // a `\` is a separator here on Windows and part of a name on the host
    if parts.iter().any(|part| part.contains(['\\', '\n', '\r'])) {
        return None;
    }
    Some(parts.join("/"))
}

impl RemoteExec {
    /// Check that every task of the run can run on `host`, before anything connects.
    pub async fn new<'a>(
        config: &Arc<Config>,
        host: RemoteHost,
        tasks: impl Iterator<Item = &'a Task>,
        skip_deps: bool,
        (no_deps, no_flake): (bool, bool),
        tmp: PathBuf,
    ) -> Result<Self> {
        let mut root: Option<PathBuf> = None;
        for task in tasks {
            // The host loads a task by its name, as the config defines it. Checked on
            // the declaration, which is there for a dependency in another config of a
            // monorepo too, and for a task that only groups its dependencies.
            // With `--skip-deps` no dependency runs, so none misses its variables.
            let edges = task.depends.iter().chain(&task.depends_post);
            if let Some(edge) = edges
                .filter(|_| !skip_deps)
                .find(|edge| !edge.env.is_empty())
            {
                bail!(
                    "task {} cannot run with --on: task {} sets environment variables for it (`depends = [\"NAME=value {}\"]`), which the host would not see",
                    edge.task,
                    task.name,
                    edge.task
                );
            }
            if task.run().is_empty() && task.file.is_none() {
                // Only groups its dependencies: nothing of it runs anywhere. Its
                // daemons would still start here, for dependencies that run there.
                if let Some(why) = requires_daemons(task) {
                    bail!("task {} cannot run with --on: {why}", task.name);
                }
                continue;
            }
            if let Some(why) = unsupported(task) {
                bail!("task {} cannot run with --on: {why}", task.name);
            }
            let dir = task_cwd(task, config).await?;
            let task_root = task_source_match_root(&dir, config);
            match &root {
                None => root = Some(task_root),
                Some(root) if *root == task_root => {}
                Some(root) => bail!(
                    "task {} cannot run with --on: it belongs to {}, and the other tasks of this run to {}; run the tasks of one project at a time",
                    task.name,
                    display_path(&task_root),
                    display_path(root)
                ),
            }
            let root = root.as_ref().expect("set above");
            if workspace_path(root, &dir).is_none() {
                bail!(
                    "task {} cannot run with --on: its directory {} is outside {}",
                    task.name,
                    display_path(&dir),
                    display_path(root)
                );
            }
            // also where the directory really is: one linked to somewhere else is not
            // a directory of the project
            if fs::canonicalize(&dir)
                .is_ok_and(|real| !fs::canonicalize(root).is_ok_and(|root| real.starts_with(root)))
            {
                bail!(
                    "task {} cannot run with --on: its directory {} is a link that leaves {}",
                    task.name,
                    display_path(&dir),
                    display_path(root)
                );
            }
            if !task.outputs.is_auto() {
                validate_output_patterns(task, &dir)
                    .wrap_err_with(|| format!("task {} cannot run with --on", task.name))?;
            }
            // as the sources are now; a dependency may still add to them
            sources(config, root, task).await?;
        }
        let root = match root {
            Some(root) => root,
            // nothing to run; the directory is never used
            None => std::env::current_dir()?,
        };
        let cwd = workspace_path(&root, &std::env::current_dir()?).unwrap_or_default();
        Ok(Self {
            host,
            connect_timeout: 10,
            root,
            cwd,
            no_deps,
            no_flake,
            tmp,
            session: tokio::sync::OnceCell::new(),
            connecting: tokio::sync::Mutex::new(None),
            given_up: Arc::new(tokio::sync::Notify::new()),
            synced: StdMutex::new(HashMap::new()),
            sending: tokio::sync::Mutex::new(()),
            jobs: AtomicU64::new(0),
        })
    }

    /// The host's name, for messages.
    pub fn name(&self) -> &str {
        &self.host.name
    }

    /// The host's workspace, connecting when this is the run's first task to get there.
    async fn session(&self) -> Result<&TaskHost> {
        if let Some(session) = self.session.get() {
            return Ok(session);
        }
        // Held until the workspace is published, so that `close` finds it either
        // here, still being opened, or in `session`.
        let mut connecting = self.connecting.lock().await;
        if let Some(session) = self.session.get() {
            return Ok(session);
        }
        let connect = connecting.get_or_insert_with(|| {
            tokio::spawn(TaskHost::connect(
                self.host.clone(),
                self.connect_timeout,
                self.given_up.clone(),
            ))
        });
        let session = connect.await;
        *connecting = None;
        let session = session.wrap_err("the connection to the host was given up")??;
        if !session.same_platform() {
            warn!(
                "remote host '{}' is {}, not this machine's {}-{}: what the tasks build there is for that platform",
                session.name(),
                session.platform(),
                std::env::consts::OS,
                std::env::consts::ARCH,
            );
        }
        // only ever under the lock, so nothing is there yet
        self.session
            .set(session)
            .map_err(|_| err!("the host's workspace was opened twice"))?;
        self.session
            .get()
            .ok_or_else(|| err!("the host's workspace was not kept"))
    }

    /// End what the task of `job` still runs on the host, after its command here ended
    /// without the task ending there.
    pub(crate) async fn stop(&self, job: &RemoteJob) {
        if let Some(session) = self.session.get() {
            session.stop(Some(&job.id)).await;
        }
    }

    /// Send what `task` reads and build the command that runs it on the host.
    /// `dependencies` are the tasks it depends on directly, and `env` is the environment
    /// it would get here.
    pub(crate) async fn start(
        &self,
        config: &Arc<Config>,
        task: &Task,
        dependencies: &[Task],
        env: &BTreeMap<String, String>,
    ) -> Result<RemoteJob> {
        // before anything connects: a task whose inputs cannot be sent opens no workspace
        if self.session.get().is_none() {
            self.inputs(config, task, dependencies).await?;
        }
        let session = self.session().await?;
        let id = self.jobs.fetch_add(1, Ordering::Relaxed).to_string();
        // One task at a time: tasks that start together share sources, and two
        // extractions of one file fail on the host.
        let sending = self.sending.lock().await;
        // Listed under the lock: while another task's outputs are being installed, a
        // file this task reads can be away for a moment.
        let files = self.inputs(config, task, dependencies).await?;
        let gone = self.gone();
        if !gone.is_empty() {
            debug!(
                "{}: removing {} file(s) that are no longer here",
                session.name(),
                gone.len()
            );
            session.remove(&gone).await.wrap_err_with(|| {
                format!("failed to remove stale files from {}", session.name())
            })?;
            let mut synced = self.synced.lock().unwrap();
            for path in &gone {
                synced.remove(path);
            }
        }
        let (archive, sent) = self.archive_changed(&id, &files)?;
        if let Some(archive) = archive {
            debug!(
                "{}: sending {} file(s) for task {}",
                session.name(),
                sent.len(),
                task.name
            );
            session
                .upload(&archive)
                .await
                .wrap_err_with(|| format!("failed to send the inputs of task {}", task.name))?;
            let _ = fs::remove_file(&archive);
            self.synced.lock().unwrap().extend(sent);
        }
        drop(sending);

        let outputs = if task.outputs.patterns().is_empty() {
            None
        } else {
            Some(session.scratch_path(&format!("outputs-{id}.tar.zst"))?)
        };
        let mut args = vec![
            "run".to_string(),
            // this machine ran, skipped or restored the dependencies already
            "--skip-deps".to_string(),
            // and decided that the task runs; the host has no dependency keys to judge by
            "--force".to_string(),
            "--task-cache".to_string(),
            "off".to_string(),
            // the task's own output only: this machine prints the rest
            "--output".to_string(),
            "interleave".to_string(),
            "--quiet".to_string(),
            // a failed attempt comes back here, where the task's retries are counted
            "--retry".to_string(),
            "0".to_string(),
            "--remote-worker".to_string(),
        ];
        if self.no_deps {
            args.push("--no-deps".to_string());
        }
        if let Some(outputs) = &outputs {
            args.extend(["--outputs-archive".to_string(), outputs.clone()]);
        }
        args.push(task.name.clone());
        let trailing = task.trailing_args.len().min(task.args.len());
        let (leading, trailing) = task.args.split_at(task.args.len() - trailing);
        args.extend(leading.iter().cloned());
        if !trailing.is_empty() {
            args.push("--".to_string());
            args.extend(trailing.iter().cloned());
        }

        // The variables the task declares as cache-key inputs decide its result, so the
        // host gets this machine's values for them. Nothing else of the environment goes.
        let mut command = TaskCommand {
            dir: self.cwd.clone(),
            args,
            mise_env: crate::env::MISE_ENV.clone(),
            ..Default::default()
        };
        for name in task.cache.iter().flat_map(|cache| &cache.env) {
            match env.get(name) {
                Some(value) => command.env.push((name.clone(), value.clone())),
                None => command.unset.push(name.clone()),
            }
        }
        if self.no_flake {
            // Not `--no-flake`, which an older mise on the host does not have.
            command
                .env
                .push((crate::flake::FLAKE_ENV.into(), "false".into()));
        }
        let (program, args) = session.command(&id, &command).await?;
        Ok(RemoteJob {
            program: program.to_string_lossy().into_owned(),
            args,
            outputs,
            id,
        })
    }

    /// After the task succeeded on the host: put its declared outputs into the working
    /// tree, replacing the ones that are there.
    pub(crate) async fn finish(
        &self,
        config: &Arc<Config>,
        task: &Task,
        job: RemoteJob,
    ) -> Result<()> {
        let Some(remote) = &job.outputs else {
            return Ok(());
        };
        let session = self.session().await?;
        let dir = task_cwd(task, config).await?;
        let archive = self.tmp.join(format!("outputs-{}.tar.zst", job.id));
        session.download(remote, &archive).await.wrap_err_with(|| {
            format!(
                "task {} ran on {}, but its outputs could not be fetched",
                task.name,
                session.name()
            )
        })?;
        // Not while another task compares the working tree with what the host has: an
        // output is away for a moment while it is replaced.
        let _sending = self.sending.lock().await;
        let installed = install_output_archive(task, &dir, &archive).wrap_err_with(|| {
            format!(
                "task {} ran on {}, but its outputs could not be put into {}",
                task.name,
                session.name(),
                display_path(&dir)
            )
        });
        let _ = fs::remove_file(&archive);
        // The host has what came from it already, so a task that depends on this one does
        // not send it back. What the task excludes from its outputs stayed as it was here,
        // and the host may not have it.
        let mut synced = self.synced.lock().unwrap();
        for received in installed? {
            let file = dir.join(received);
            if let Some(path) = workspace_path(&self.root, &file)
                && let Some(fingerprint) = Fingerprint::of(&self.root, &path, &file)
            {
                synced.insert(path, fingerprint);
            }
        }
        Ok(())
    }

    /// Remove the host's workspace and end the connection, if a task opened one.
    pub async fn close(&self) {
        // A connection that is still being made stops waiting for the host. A command
        // the host already runs for it, such as an inventory host's
        // `bootstrap_command`, is not followed there and may run to its end.
        self.given_up.notify_one();
        // waits for a task that is publishing the workspace right now
        let mut connecting = self.connecting.lock().await;
        if let Some(session) = self.session.get() {
            session.close().await;
            return;
        }
        // Given up while it connected: the directory is removed if it was created.
        if let Some(connect) = connecting.take()
            && let Ok(Ok(session)) = connect.await
        {
            session.close().await;
        }
    }

    /// The files `task` reads, by their path in the host's workspace.
    async fn inputs(
        &self,
        config: &Arc<Config>,
        task: &Task,
        dependencies: &[Task],
    ) -> Result<BTreeMap<String, PathBuf>> {
        // The files `sources` select, and the files that define the task: its config
        // file and its script.
        let mut files = sources(config, &self.root, task).await?;
        // The project's config, so the host resolves the same task, tools and
        // environment, and the lockfiles that pin the tools. Config from outside the
        // project (the global config) stays here.
        let monorepo_root = config.monorepo_root();
        let configs = config
            .config_files
            .keys()
            .map(PathBuf::as_path)
            .chain(task.cf.as_ref().map(|cf| cf.get_path()));
        for config_file in configs {
            let (lockfile, _) =
                crate::lockfile::lockfile_path_for_config(config_file, monorepo_root.as_deref());
            for file in [config_file, lockfile.as_path()] {
                if let Some(path) = workspace_path(&self.root, file)
                    && file.is_file()
                {
                    files.insert(path, file.to_path_buf());
                }
            }
            files.extend(lockfile_inputs(&self.root, &lockfile)?);
        }
        // What the task's direct dependencies produced, as it is in the working tree now:
        // built on the host, restored from the cache, or left by an earlier run.
        for dependency in dependencies {
            if dependency.outputs.patterns().is_empty() {
                continue;
            }
            let dependency_dir = task_cwd(dependency, config).await?;
            // without what the dependency excludes from its outputs, and with the
            // directories, which may be empty
            for output in output_entries(dependency, &dependency_dir)? {
                if let Some(path) = workspace_path(&self.root, &output)
                    && !path.is_empty()
                {
                    files.insert(path, output);
                }
            }
        }
        // The directory `mise run` was started in, where the host's mise starts too,
        // also when nothing that is sent lies in it.
        if !self.cwd.is_empty() {
            files
                .entry(self.cwd.clone())
                .or_insert_with(|| self.root.join(&self.cwd));
        }
        // Sources were checked as they were listed; the config files and the outputs
        // are held to the same: nothing is read through a link that leaves the project.
        let real_root = fs::canonicalize(&self.root)?;
        if let Some(file) = files.values().find(|file| !really_inside(&real_root, file)) {
            bail!(
                "task {} cannot run with --on: {} is reached through a link that leaves {}, which is all that is sent to the host",
                task.name,
                display_path(file),
                display_path(&self.root)
            );
        }
        // A link is sent as a link, so the file it leads to goes with it.
        let targets = files
            .values()
            .flat_map(|file| link_targets(&self.root, file))
            .collect::<Vec<_>>();
        for (path, target) in targets {
            files.entry(path).or_insert(target);
        }
        // Last, so that it holds however a file got here. A link into `.git` is still
        // sent, without what it leads to.
        let git = GitMetadata::of(&self.root)?;
        files.retain(|path, file| {
            let keep = !git.holds(path, file);
            if !keep {
                debug!("not sending {}: it is in .git", display_path(file));
            }
            keep
        });
        Ok(files)
    }

    /// The paths in the host's workspace of what went there and is no longer on this
    /// machine, or has become a directory or stopped being one. Where a directory above
    /// such a path has become something else here, that directory is among them.
    fn gone(&self) -> Vec<String> {
        let synced = self.synced.lock().unwrap();
        let mut gone = std::collections::BTreeSet::new();
        for (path, sent) in synced.iter() {
            match fs::symlink_metadata(self.root.join(path)) {
                Ok(metadata) if metadata.is_dir() == sent.dir => {}
                Ok(_) => {
                    gone.insert(path.clone());
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) =>
                {
                    gone.insert(path.clone());
                    // Where what is above it is no longer a directory here, the host
                    // still has that directory. Windows reports this as not found too.
                    let replaced = Path::new(path)
                        .ancestors()
                        .skip(1)
                        .find(|above| fs::symlink_metadata(self.root.join(above)).is_ok())
                        .filter(|above| !self.root.join(above).is_dir());
                    if let Some(replaced) = replaced.and_then(Path::to_str)
                        && !replaced.is_empty()
                    {
                        gone.insert(replaced.to_string());
                    }
                }
                Err(_) => {}
            }
        }
        gone.into_iter().collect()
    }

    /// Archive the `files` the host does not have as they are now. Returns the archive,
    /// when there is anything to send, and what it holds.
    fn archive_changed(
        &self,
        id: &str,
        files: &BTreeMap<String, PathBuf>,
    ) -> Result<(Option<PathBuf>, Sent)> {
        let changed = {
            let synced = self.synced.lock().unwrap();
            files
                .iter()
                .filter_map(|(path, file)| {
                    let fingerprint = Fingerprint::of(&self.root, path, file)?;
                    (synced.get(path) != Some(&fingerprint)).then_some((path, file, fingerprint))
                })
                .collect::<Vec<_>>()
        };
        if changed.is_empty() {
            return Ok((None, vec![]));
        }
        let archive = self.tmp.join(format!("inputs-{id}.tar.gz"));
        let encoder =
            flate2::write::GzEncoder::new(File::create(&archive)?, flate2::Compression::fast());
        let mut builder = Builder::new(encoder);
        let mut sent = vec![];
        for (path, file, fingerprint) in changed {
            append(&mut builder, &self.root, path, file)
                .wrap_err_with(|| format!("failed to archive {}", display_path(file)))?;
            sent.push((path.clone(), fingerprint));
        }
        builder.into_inner()?.finish()?;
        Ok((Some(archive), sent))
    }
}

/// The files the `sources` of `task` select, with the files that define it, by their path
/// in the host's workspace. Fails for one outside `root`, which is all the host gets.
async fn sources(
    config: &Arc<Config>,
    root: &Path,
    task: &Task,
) -> Result<BTreeMap<String, PathBuf>> {
    let dir = task_cwd(task, config).await?;
    let real_root = fs::canonicalize(root)?;
    let mut files = BTreeMap::new();
    for source in task_source_paths(task, config).await? {
        let source = lexical_normalize(&dir.join(source));
        let Some(path) = workspace_path(root, &source) else {
            bail!(
                "task {} cannot run with --on: its source {} is outside {}, which is all that is sent to the host",
                task.name,
                display_path(&source),
                display_path(root)
            );
        };
        if !really_inside(&real_root, &source) {
            bail!(
                "task {} cannot run with --on: its source {} is reached through a link that leaves {}, which is all that is sent to the host",
                task.name,
                display_path(&source),
                display_path(root)
            );
        }
        files.insert(path, source);
    }
    Ok(files)
}

/// What no run sends to a host: everything in a `.git` of the project.
struct GitMetadata {
    real_root: PathBuf,
    /// Where the Git directories of the project really are, which may have other names:
    /// `.git` can be a link to one, or a file that names it.
    git_dirs: Vec<PathBuf>,
}

impl GitMetadata {
    fn of(root: &Path) -> Result<Self> {
        let real_root = fs::canonicalize(root)?;
        // the path that `file` holds, which is relative to `base` unless it is absolute
        let named = |file: &Path, prefix: &str, base: &Path| {
            let text = fs::read_to_string(file).ok()?;
            let path = text.strip_prefix(prefix)?.trim_end_matches(['\r', '\n']);
            Some(base.join(path))
        };
        let dot_git = root.join(".git");
        let git_dir = if dot_git.is_file() {
            named(&dot_git, "gitdir: ", root)
        } else {
            Some(dot_git)
        };
        // a worktree's Git directory names the one it shares, with the config in it
        let common_dir = git_dir
            .as_ref()
            .and_then(|dir| named(&dir.join("commondir"), "", dir));
        let git_dirs = [git_dir, common_dir]
            .into_iter()
            .flatten()
            .filter_map(|dir| fs::canonicalize(dir).ok())
            // one that the project is in would take all of the project with it
            .filter(|dir| !real_root.starts_with(dir))
            .collect();
        Ok(Self {
            real_root,
            git_dirs,
        })
    }

    /// Whether `file`, at `path` in the host's workspace, is Git metadata: in `.git` by
    /// that path, or in a Git directory by where it really is, through linked
    /// directories. A link is not followed: it is
    /// sent as a link, which holds nothing of what it leads to.
    fn holds(&self, path: &str, file: &Path) -> bool {
        // in any case: `.GIT` is the same directory on macOS and Windows
        let named = |path: &Path| {
            path.components()
                .any(|part| part.as_os_str().eq_ignore_ascii_case(".git"))
        };
        if named(Path::new(path)) {
            return true;
        }
        let (Some(directory), Some(name)) = (real_directory(file), file.file_name()) else {
            return false;
        };
        let real = directory.join(name);
        self.git_dirs.iter().any(|git| real.starts_with(git))
            || real.strip_prefix(&self.real_root).is_ok_and(named)
    }
}

/// The dependency graphs that a lockfile of the project pins npm and pipx tools with,
/// which live beside it (`.mise/locks/<tool>/<version>/`): without them the host refuses
/// to install those tools. By their path in the host's workspace, also when the project
/// is reached through a link. A lockfile outside the project, or one that is a link to
/// a file outside it, is not sent and not read.
fn lockfile_inputs(root: &Path, lockfile: &Path) -> Result<Vec<(String, PathBuf)>> {
    if workspace_path(root, lockfile).is_none() {
        return Ok(vec![]);
    }
    let real_root = fs::canonicalize(root)?;
    if !fs::canonicalize(lockfile).is_ok_and(|real| real.starts_with(&real_root)) {
        return Ok(vec![]);
    }
    // Left out here already, so that no credentials are looked for in what stays.
    let git = GitMetadata::of(root)?;
    let inputs = lockfile_sidecars(lockfile)?
        .into_iter()
        .filter_map(|file| {
            // A linked lockfile names its sidecars by its target's real path.
            let path = workspace_path(root, &file).or_else(|| workspace_path(&real_root, &file))?;
            (!git.holds(&path, &file)).then_some((path, file))
        })
        .collect::<Vec<_>>();
    for (_, file) in &inputs {
        refuse_credentials(file)?;
    }
    Ok(inputs)
}

/// Stops the run before a sidecar file that holds a URL with credentials in it, as
/// userinfo or in a query parameter whose name says it carries one, goes to the host.
/// mise stores graphs without them, but one written by an older mise may hold a token.
/// Every string is checked on its own, as its reader decodes it (a JSON `https:\/\/`
/// too), so a URL never runs on into the next value, and so is everything a parser
/// discards but the file still holds: every JSON string, also a duplicate key's, and
/// the comments of YAML and TOML. A file that does not parse is checked line by line.
/// The message names the file and where, never the credential.
fn refuse_credentials(file: &Path) -> Result<()> {
    let text = String::from_utf8_lossy(&fs::read(file)?).into_owned();
    let by_line = |text: &str| {
        text.lines()
            .position(holds_credentials)
            .map(|line| format!("line {}", line + 1))
    };
    let structured = |value: Option<serde_json::Value>| {
        value.map(|value| {
            value_with_credentials(&value, "").or_else(|| {
                // a comment, which the parser drops: from any `#` to the end of its line
                text.lines()
                    .position(|line| {
                        line.match_indices('#')
                            .any(|(i, _)| holds_credentials(&line[i..]))
                    })
                    .map(|line| format!("line {}", line + 1))
            })
        })
    };
    let at = match file.extension().and_then(|ext| ext.to_str()) {
        Some("json") if serde_json::from_str::<serde::de::IgnoredAny>(&text).is_ok() => {
            Some(json_string_with_credentials(&text).map(|line| format!("line {line}")))
        }
        Some("yaml" | "yml") => structured(mise_util::yaml::from_str(&text).ok()),
        Some("toml" | "lock") => structured(toml::from_str(&text).ok()),
        _ => None,
    }
    .unwrap_or_else(|| by_line(&text));
    if let Some(at) = at {
        bail!(
            "mise run --on will not send {}: {at} has a URL with credentials in it; \
             remove them, for example with `mise lock`, which stores the dependency graph without them",
            display_path(file),
        );
    }
    Ok(())
}

/// The line of the first string literal of a JSON `text`, key or value, that holds a URL
/// with credentials once decoded. Every literal is read, so also the value of a key that
/// a later duplicate replaces, which a parser drops but the file still holds.
fn json_string_with_credentials(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            let start = i;
            i += 1;
            while i < bytes.len() && bytes[i] != b'"' {
                i += if bytes[i] == b'\\' { 2 } else { 1 };
            }
            let literal = &text[start..(i + 1).min(bytes.len())];
            let decoded = serde_json::from_str::<String>(literal);
            if holds_credentials(decoded.as_deref().unwrap_or(literal)) {
                return Some(text[..start].matches('\n').count() + 1);
            }
        }
        i += 1;
    }
    None
}

/// Where in `value` a key or a string holds a URL with credentials: the keys that lead
/// to it, which were checked before, so none of them holds one.
fn value_with_credentials(value: &serde_json::Value, path: &str) -> Option<String> {
    let at = |key: &str| {
        if path.is_empty() {
            key.to_string()
        } else {
            format!("{path}.{key}")
        }
    };
    match value {
        serde_json::Value::String(text) => holds_credentials(text).then(|| {
            if path.is_empty() {
                "the document".to_string()
            } else {
                format!("the value of {path}")
            }
        }),
        serde_json::Value::Array(items) => items
            .iter()
            .enumerate()
            .find_map(|(i, item)| value_with_credentials(item, &at(&i.to_string()))),
        serde_json::Value::Object(map) => map.iter().find_map(|(key, item)| {
            if holds_credentials(key) {
                Some(if path.is_empty() {
                    "a top-level key".to_string()
                } else {
                    format!("a key of {path}")
                })
            } else {
                value_with_credentials(item, &at(key))
            }
        }),
        _ => None,
    }
}

/// Whether `text` holds a URL with credentials, read as free text, where whitespace
/// ends a URL, so prose that starts with one and names an email later is none. A value
/// that is one URL whose password holds whitespace (`https://user:my pass@host/`) counts
/// too: a `user:` before the first whitespace of what precedes the authority's `@`
/// tells it from prose. Userinfo as the installer reads it, so an ssh user name such as
/// `git@` is none; a query credential also as redaction finds it, which reads past an
/// apostrophe that goes on with the URL (`bob's.tgz?token=...`), with its userinfo
/// redaction left out by redacting that alone on the other side.
fn holds_credentials(text: &str) -> bool {
    use mise_util::redactions::{
        redact_url_credentials, redact_url_userinfo, strip_credential_query_params,
        strip_url_credentials, strip_url_credentials_in_value,
    };
    let password_with_whitespace = || {
        let Some((_, rest)) = text.split_once("://") else {
            return false;
        };
        let authority = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
        let Some(at) = authority.rfind('@') else {
            return false;
        };
        let userinfo = &authority[..at];
        userinfo.contains(char::is_whitespace)
            && userinfo
                .split_whitespace()
                .next()
                .is_some_and(|first| first.contains(':'))
            && strip_url_credentials_in_value(text) != text
    };
    strip_url_credentials(text) != text
        || strip_credential_query_params(text) != text
        || redact_url_credentials(text) != redact_url_userinfo(text)
        || password_with_whitespace()
}

/// The files of the dependency sidecar directories that `lockfile` refers to: for each,
/// the files of its graph kind (`aube-lock.yaml` and `package.json`, or `uv.lock` and
/// `pyproject.toml`) and nothing else. A directory must lie beneath the lockfile's own
/// sidecar root (`.mise/locks`), and no file is sent that is reached through a link
/// below the lockfile's directory, so a lockfile cannot pick other files of the project
/// to send. A lockfile that cannot be parsed sends none, as mise warns about it when it
/// loads it; a sidecar file that exists but cannot be read stops the run here.
fn lockfile_sidecars(lockfile: &Path) -> Result<Vec<PathBuf>> {
    if !lockfile.is_file() {
        return Ok(vec![]);
    }
    let parsed = match crate::lockfile::Lockfile::read(lockfile) {
        Ok(parsed) => parsed,
        Err(err) => {
            debug!(
                "not sending the sidecars of {}: {err}",
                display_path(lockfile)
            );
            return Ok(vec![]);
        }
    };
    // Sidecars belong to the lockfile's target when the lockfile is a link.
    let target = if lockfile.is_symlink() {
        fs::canonicalize(lockfile)?
    } else {
        lockfile.to_path_buf()
    };
    // The directory the lockfile resolves its sidecar paths from, as it does.
    let parent = target.parent().unwrap_or(Path::new("."));
    let base = if parent.is_absolute() {
        parent.to_path_buf()
    } else {
        std::env::current_dir()?.join(parent)
    };
    let locks = crate::lockfile::sidecar_dir_for(&target)?;
    let mut files = vec![];
    for sidecar in parsed.sidecar_refs() {
        let beneath = sidecar
            .dir
            .strip_prefix(&locks)
            .is_ok_and(|rest| rest.components().all(|c| matches!(c, Component::Normal(_))));
        if !beneath {
            debug!(
                "not sending {}: it is not beneath {}",
                display_path(&sidecar.dir),
                display_path(&locks)
            );
            continue;
        }
        for name in sidecar.files {
            let file = sidecar.dir.join(name);
            if let Some(link) = crate::lockfile::symlink_below(&base, &file) {
                debug!(
                    "not sending {}: {} is a link",
                    display_path(&file),
                    display_path(link)
                );
                continue;
            }
            match fs::symlink_metadata(&file) {
                Ok(metadata) if metadata.is_file() => files.push(file),
                Ok(_) => debug!("not sending {}: not a regular file", display_path(&file)),
                // Missing, also where a part of the path is a file: the host names the
                // missing graph when it installs the tool.
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) => {}
                Err(err) => {
                    return Err(err).wrap_err_with(|| format!("reading {}", display_path(&file)));
                }
            }
        }
    }
    Ok(files)
}

/// Whether `file` is in the project and not only spelled so: the directory it is in,
/// with every link on the way followed, is beneath `real_root`. A file is read through
/// those links, so one beneath a directory linked to somewhere else is a file from there.
fn really_inside(real_root: &Path, file: &Path) -> bool {
    real_directory(file).is_none_or(|directory| directory.starts_with(real_root))
}

/// Where the symbolic link `link` leads, when that is a place in the project: its path
/// in the host's workspace, and the path here. The directories on the way are followed
/// as the file system follows them, so this is what the link reads here, however the
/// link spells it: `linked-dir/../file` is not `file`. The last part is not followed,
/// as it may be a link itself.
fn real_target(root: &Path, link: &Path) -> Option<(String, PathBuf)> {
    let written = link.parent()?.join(fs::read_link(link).ok()?);
    let real = match written.file_name() {
        Some(name) => fs::canonicalize(written.parent()?).ok()?.join(name),
        // ends in `..`: a directory
        None => fs::canonicalize(&written).ok()?,
    };
    let path = workspace_path(&fs::canonicalize(root).ok()?, &real)?;
    let here = root.join(&path);
    Some((path, here))
}

/// The files in the project that the symbolic link `file` leads to, through other links
/// if need be, by their path in the host's workspace. Empty when `file` is no link. A
/// link to a directory is followed no further: what is beneath it was not declared. Nor
/// is one that leads out of the project, also when it only gets there through a linked
/// directory on the way.
fn link_targets(root: &Path, file: &Path) -> Vec<(String, PathBuf)> {
    let mut targets = vec![];
    let mut link = file.to_path_buf();
    // as many links as the kernel follows
    for _ in 0..40 {
        let Some((path, target)) = real_target(root, &link) else {
            break;
        };
        match fs::symlink_metadata(&target) {
            Ok(metadata) if !path.is_empty() && !metadata.is_dir() => {
                targets.push((path, target.clone()));
            }
            _ => break,
        }
        link = target;
    }
    targets
}

/// The directory `path` is in, with every link on the way followed.
fn real_directory(path: &Path) -> Option<PathBuf> {
    fs::canonicalize(path.parent()?).ok()
}

/// The target the symbolic link `file` gets in the host's workspace, where it is
/// `path`. A link that leads out of the project, or nowhere, is sent as it is written.
/// So is a relative one whose spelling says where it leads, by way of directories the
/// host has. Any other gets the path from the link to where it leads here: an absolute
/// path into the project would lead nowhere on the host, where the project is somewhere
/// else; one through a linked directory and `..` reads like another file than it leads
/// to; and one through any directory and `..` needs that directory, which may not be
/// sent.
fn host_link_target(root: &Path, path: &str, file: &Path) -> Result<PathBuf> {
    let target = fs::read_link(file)?;
    let Some((inside, _)) = real_target(root, file) else {
        return Ok(target);
    };
    // `..` only at the start: up from the link, then down to the target, all of which
    // is on the host
    let direct = !target.is_absolute()
        && !target
            .components()
            .skip_while(|part| matches!(part, Component::ParentDir | Component::CurDir))
            .any(|part| matches!(part, Component::ParentDir));
    if direct {
        let spelled = file
            .parent()
            .and_then(|dir| workspace_path(root, &lexical_normalize(&dir.join(&target))));
        if spelled.as_deref() == Some(inside.as_str()) {
            return Ok(target);
        }
    }
    let above = path.matches('/').count();
    let mut relative = vec![".."; above];
    if !inside.is_empty() {
        relative.push(&inside);
    } else if above == 0 {
        relative.push(".");
    }
    Ok(PathBuf::from(relative.join("/")))
}

/// Add `file`, which is in the project `root`, to the archive as `path`. A symbolic link
/// is sent as a link.
fn append(
    builder: &mut Builder<flate2::write::GzEncoder<File>>,
    root: &Path,
    path: &str,
    file: &Path,
) -> Result<()> {
    let metadata = fs::symlink_metadata(file)?;
    let entry_type = if metadata.file_type().is_symlink() {
        EntryType::Symlink
    } else if metadata.is_file() {
        EntryType::File
    } else if metadata.is_dir() {
        EntryType::Directory
    } else {
        return Err(err!(
            "it is neither a file, a directory nor a symbolic link"
        ));
    };
    let mut header = Header::new_gnu(entry_type);
    header.set_mtime(
        metadata
            .modified()
            .ok()
            .and_then(|modified| modified.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map(|since| since.as_secs() as i64)
            .unwrap_or(0),
    );
    if metadata.file_type().is_symlink() {
        header.set_mode(0o777);
        header.set_size(0);
        let target = host_link_target(root, path, file)?;
        builder.append_link(&mut header, path, target)?;
    } else if metadata.is_dir() {
        header.set_mode(mode(&metadata));
        header.set_size(0);
        builder.append_data(&mut header, path, std::io::empty())?;
    } else {
        header.set_mode(mode(&metadata));
        header.set_size(metadata.len());
        builder.append_data(&mut header, path, File::open(file)?)?;
    }
    Ok(())
}

#[cfg(unix)]
fn mode(metadata: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o7777
}

#[cfg(not(unix))]
fn mode(_metadata: &fs::Metadata) -> u32 {
    0o644
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn task(name: &str) -> Task {
        Task {
            name: name.to_string(),
            sources: vec!["src/**".to_string()],
            run: vec![RunEntry::Script("true".to_string())],
            ..Default::default()
        }
    }

    #[test]
    fn a_task_with_sources_and_scripts_can_run_on_a_host() {
        assert_eq!(unsupported(&task("build")), None);
    }

    #[test]
    fn tasks_that_cannot_be_sent_are_refused_with_a_reason() {
        let mut no_sources = task("a");
        no_sources.sources.clear();
        assert!(unsupported(&no_sources).unwrap().contains("no `sources`"));

        let mut interactive = task("b");
        interactive.interactive = true;
        assert!(unsupported(&interactive).unwrap().contains("terminal"));

        let mut raw = task("c");
        raw.raw = true;
        assert!(unsupported(&raw).unwrap().contains("terminal"));

        let mut global = task("d");
        global.global = true;
        assert!(unsupported(&global).unwrap().contains("global task"));

        let mut starts_tasks = task("e");
        starts_tasks.run.push(RunEntry::SingleTask {
            task: "other".to_string(),
            args: vec![],
            env: Default::default(),
        });
        assert!(
            unsupported(&starts_tasks)
                .unwrap()
                .contains("starts other tasks")
        );

        let mut separator = task("f");
        separator.args = vec![":::".to_string()];
        assert!(unsupported(&separator).unwrap().contains(":::"));

        let mut daemons = task("h");
        daemons.daemons = Some(TaskDaemons::One("db".into()));
        assert!(unsupported(&daemons).unwrap().contains("`daemons`"));
        daemons.daemons = Some(TaskDaemons::All(false));
        assert_eq!(unsupported(&daemons), None);

        let mut matrix = task("g");
        matrix
            .matrix
            .insert("node".to_string(), vec!["20".to_string()]);
        assert!(unsupported(&matrix).unwrap().contains("`matrix`"));
    }

    #[test]
    fn workspace_paths_use_forward_slashes_and_stay_inside_the_root() {
        let root = Path::new("/work/project");
        assert_eq!(
            workspace_path(root, Path::new("/work/project/src/a.rs")).as_deref(),
            Some("src/a.rs")
        );
        assert_eq!(
            workspace_path(root, Path::new("/work/project")).as_deref(),
            Some("")
        );
        assert_eq!(workspace_path(root, Path::new("/work/other/a.rs")), None);
        assert_eq!(
            workspace_path(root, Path::new("/work/project/../other/a.rs")),
            None
        );
        assert_eq!(workspace_path(root, Path::new("/work/project/a\nb")), None);
    }

    fn remote(dir: &Path) -> RemoteExec {
        RemoteExec {
            host: crate::system::remote::ad_hoc_host("example.test", dir.into(), &[]).unwrap(),
            connect_timeout: 10,
            root: dir.to_path_buf(),
            cwd: String::new(),
            no_deps: false,
            no_flake: false,
            tmp: dir.to_path_buf(),
            session: tokio::sync::OnceCell::new(),
            connecting: tokio::sync::Mutex::new(None),
            given_up: Arc::new(tokio::sync::Notify::new()),
            synced: StdMutex::new(HashMap::new()),
            sending: tokio::sync::Mutex::new(()),
            jobs: AtomicU64::new(0),
        }
    }

    #[test]
    fn only_files_that_changed_since_they_were_sent_are_archived() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        fs::write(&file, "one").unwrap();
        let empty = dir.path().join("empty");
        fs::create_dir(&empty).unwrap();
        let remote = remote(dir.path());
        let files = BTreeMap::from([
            ("a.txt".to_string(), file.clone()),
            ("empty".to_string(), empty),
        ]);

        let (archive, sent) = remote.archive_changed("0", &files).unwrap();
        assert!(archive.is_some());
        assert_eq!(sent.len(), 2);
        remote.synced.lock().unwrap().extend(sent);

        let (archive, sent) = remote.archive_changed("1", &files).unwrap();
        assert_eq!((archive, sent.len()), (None, 0));

        fs::write(&file, "three").unwrap();
        let (archive, sent) = remote.archive_changed("2", &files).unwrap();
        assert!(archive.is_some());
        assert_eq!(sent.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_change_of_mode_alone_sends_the_file_again() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("run.sh");
        fs::write(&file, "true").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        let before = Fingerprint::of(dir.path(), "run.sh", &file).unwrap();
        let modified = fs::metadata(&file).unwrap().modified().unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(fs::metadata(&file).unwrap().modified().unwrap(), modified);
        assert_ne!(
            Fingerprint::of(dir.path(), "run.sh", &file).unwrap(),
            before
        );
    }

    #[test]
    fn what_was_sent_and_is_gone_here_is_removed_from_the_host() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["kept.txt", "deleted.txt", "now-a-dir"] {
            fs::write(dir.path().join(name), name).unwrap();
        }
        let remote = remote(dir.path());
        for name in ["kept.txt", "deleted.txt", "now-a-dir"] {
            let fingerprint = Fingerprint::of(dir.path(), name, &dir.path().join(name)).unwrap();
            remote
                .synced
                .lock()
                .unwrap()
                .insert(name.to_string(), fingerprint);
        }
        assert_eq!(remote.gone(), Vec::<String>::new());

        fs::remove_file(dir.path().join("deleted.txt")).unwrap();
        fs::remove_file(dir.path().join("now-a-dir")).unwrap();
        fs::create_dir(dir.path().join("now-a-dir")).unwrap();
        let mut gone = remote.gone();
        gone.sort();
        assert_eq!(gone, ["deleted.txt", "now-a-dir"]);
    }

    #[test]
    fn a_directory_that_became_a_file_here_is_removed_from_the_host() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("pkg/lib")).unwrap();
        fs::write(dir.path().join("pkg/lib/a.txt"), "a").unwrap();
        let remote = remote(dir.path());
        let fingerprint = Fingerprint::of(
            dir.path(),
            "pkg/lib/a.txt",
            &dir.path().join("pkg/lib/a.txt"),
        )
        .unwrap();
        remote
            .synced
            .lock()
            .unwrap()
            .insert("pkg/lib/a.txt".to_string(), fingerprint);

        fs::remove_dir_all(dir.path().join("pkg/lib")).unwrap();
        fs::write(dir.path().join("pkg/lib"), "now a file").unwrap();
        assert_eq!(remote.gone(), ["pkg/lib", "pkg/lib/a.txt"]);
    }

    #[cfg(unix)]
    #[test]
    fn an_absolute_link_into_the_project_is_sent_as_a_relative_one() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("data")).unwrap();
        fs::create_dir_all(root.join("a/b")).unwrap();
        fs::write(root.join("data/v1.txt"), "1").unwrap();
        let target = |path: &str, target: &Path| {
            symlink(target, root.join(path)).unwrap();
            host_link_target(root, path, &root.join(path))
                .unwrap()
                .to_string_lossy()
                .into_owned()
        };
        let file = root.join("data/v1.txt");
        assert_eq!(target("current", &file), "data/v1.txt");
        assert_eq!(target("a/b/current", &file), "../../data/v1.txt");
        assert_eq!(target("a/self", root), "..");
        assert_eq!(target("self", root), ".");
        // already relative, and a path outside the project
        assert_eq!(
            target("a/current", Path::new("../data/v1.txt")),
            "../data/v1.txt"
        );
        assert_eq!(target("data/latest", Path::new("v1.txt")), "v1.txt");
        assert_eq!(target("tool", Path::new("/usr/bin/env")), "/usr/bin/env");
        // leads nowhere: as written
        let missing = root.join("missing/v1.txt");
        assert_eq!(target("lost", &missing), missing.to_string_lossy());
    }

    #[cfg(unix)]
    #[test]
    fn a_file_beneath_a_directory_linked_out_of_the_project_is_not_in_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(dir.path().join("private")).unwrap();
        fs::write(dir.path().join("private/key.txt"), "secret").unwrap();
        fs::write(root.join("src/a.txt"), "a").unwrap();
        std::os::unix::fs::symlink("../private", root.join("data")).unwrap();
        std::os::unix::fs::symlink("src", root.join("alias")).unwrap();
        let real_root = fs::canonicalize(&root).unwrap();

        assert!(really_inside(&real_root, &root.join("src/a.txt")));
        // a linked directory that stays in the project
        assert!(really_inside(&real_root, &root.join("alias/a.txt")));
        // the link itself is in the project, what is beneath it is not
        assert!(really_inside(&real_root, &root.join("data")));
        assert!(!really_inside(&real_root, &root.join("data/key.txt")));
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_sent_leading_where_it_leads_here_however_it_is_spelled() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let root = &dir.path().join("project");
        fs::create_dir_all(root.join("deep/sub")).unwrap();
        fs::create_dir_all(root.join("links")).unwrap();
        fs::write(root.join("deep/file"), "right").unwrap();
        fs::write(root.join("file"), "wrong").unwrap();
        symlink("deep/sub", root.join("sym")).unwrap();
        // both read `deep/file`, and are spelled like `file`
        symlink("sym/../file", root.join("relative")).unwrap();
        symlink(root.join("sym/../file"), root.join("absolute")).unwrap();
        // spelled like a file outside the project, and reads `deep/file` too
        symlink(root.join("sym/../../deep/file"), root.join("links/climbs")).unwrap();
        // a link to one of those
        symlink("absolute", root.join("chain")).unwrap();
        assert_eq!(fs::read_to_string(root.join("relative")).unwrap(), "right");
        assert_eq!(
            fs::read_to_string(root.join("links/climbs")).unwrap(),
            "right"
        );

        let paths = |name: &str| {
            link_targets(root, &root.join(name))
                .into_iter()
                .map(|(path, _)| path)
                .collect::<Vec<_>>()
        };
        let sent_as = |name: &str| {
            host_link_target(root, name, &root.join(name))
                .unwrap()
                .to_string_lossy()
                .into_owned()
        };
        assert_eq!(paths("relative"), ["deep/file"]);
        assert_eq!(sent_as("relative"), "deep/file");
        assert_eq!(paths("absolute"), ["deep/file"]);
        assert_eq!(sent_as("absolute"), "deep/file");
        assert_eq!(paths("links/climbs"), ["deep/file"]);
        assert_eq!(sent_as("links/climbs"), "../deep/file");
        // the link in between is sent the same way, whatever brought it along
        assert_eq!(paths("chain"), ["absolute", "deep/file"]);
        assert_eq!(sent_as("chain"), "absolute");
        // Through a directory that is no link, and may not be on the host: the file
        // is the one the link spells, and the link is sent without the detour.
        symlink("links/../file", root.join("detour")).unwrap();
        symlink("../links/../deep/file", root.join("deep/detour")).unwrap();
        assert_eq!(paths("detour"), ["file"]);
        assert_eq!(sent_as("detour"), "file");
        assert_eq!(paths("deep/detour"), ["deep/file"]);
        assert_eq!(sent_as("deep/detour"), "../deep/file");
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_sent_again_when_a_link_on_its_way_leads_elsewhere() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for version in ["v1", "v2"] {
            fs::create_dir_all(root.join(version).join("sub")).unwrap();
            fs::write(root.join(version).join("file"), version).unwrap();
        }
        symlink("v1/sub", root.join("sym")).unwrap();
        // reads `v1/file`, then `v2/file`, and is the same link all along
        symlink("sym/../file", root.join("current")).unwrap();
        let remote = remote(root);
        let files = BTreeMap::from([("current".to_string(), root.join("current"))]);
        let sent_as = || host_link_target(root, "current", &root.join("current")).unwrap();

        let (archive, sent) = remote.archive_changed("0", &files).unwrap();
        assert!(archive.is_some());
        assert_eq!(sent_as(), Path::new("v1/file"));
        remote.synced.lock().unwrap().extend(sent);
        let (archive, _) = remote.archive_changed("1", &files).unwrap();
        assert_eq!(archive, None);

        fs::remove_file(root.join("sym")).unwrap();
        symlink("v2/sub", root.join("sym")).unwrap();
        assert_eq!(fs::read_to_string(root.join("current")).unwrap(), "v2");
        let (archive, sent) = remote.archive_changed("2", &files).unwrap();
        assert!(archive.is_some());
        assert_eq!(sent.len(), 1);
        assert_eq!(sent_as(), Path::new("v2/file"));
        // and the file it leads to now goes with it
        let targets = link_targets(root, &root.join("current"));
        assert_eq!(targets[0].0, "v2/file");
    }

    #[cfg(unix)]
    #[test]
    fn a_link_brings_the_file_it_leads_to_and_nothing_outside_the_project() {
        use std::os::unix::fs::symlink;

        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret.txt"), "no").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("data/versions")).unwrap();
        fs::write(root.join("data/versions/v2.json"), "{}").unwrap();
        fs::write(root.join("data/versions/other.json"), "{}").unwrap();
        symlink("versions/v2.json", root.join("data/latest.json")).unwrap();
        symlink("data/latest.json", root.join("current.json")).unwrap();
        symlink("data/versions", root.join("all")).unwrap();
        symlink(outside.path().join("secret.txt"), root.join("away")).unwrap();
        symlink("missing.txt", root.join("dangling")).unwrap();
        // inside the project as it is written, outside it through a linked directory
        symlink(outside.path(), root.join("alias")).unwrap();
        symlink("alias/secret.txt", root.join("through")).unwrap();

        let paths = |name: &str| {
            link_targets(root, &root.join(name))
                .into_iter()
                .map(|(path, _)| path)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            paths("current.json"),
            ["data/latest.json", "data/versions/v2.json"]
        );
        // not a link
        assert_eq!(paths("data/versions/v2.json"), Vec::<String>::new());
        // a directory, a file outside the project, and nothing
        assert_eq!(paths("all"), Vec::<String>::new());
        assert_eq!(paths("away"), Vec::<String>::new());
        assert_eq!(paths("dangling"), Vec::<String>::new());
        assert_eq!(paths("through"), Vec::<String>::new());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn nothing_under_git_is_among_the_inputs() {
        use std::os::unix::fs::symlink;

        let config = Config::get().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        // `.git` as a directory, and as a link to another directory of the project
        for git in [".git", "git-data"] {
            let root = dir.path().join(format!("project-{git}"));
            fs::create_dir_all(root.join(git)).unwrap();
            fs::write(root.join(git).join("config"), "secret").unwrap();
            if git == ".git" {
                // an ordinary directory here
                fs::create_dir_all(root.join("git-data")).unwrap();
                fs::write(root.join("git-data/config"), "").unwrap();
            } else {
                symlink(git, root.join(".git")).unwrap();
            }
            fs::create_dir_all(root.join("vendor/.git")).unwrap();
            fs::write(root.join("vendor/.git/config"), "secret").unwrap();
            fs::write(root.join("real.txt"), "").unwrap();
            // a file link into `.git`, one spelled around `.git`, a chain through it,
            // and links to directories in and of it
            symlink(".git/config", root.join("direct")).unwrap();
            symlink(format!("{git}/config"), root.join("real-path")).unwrap();
            symlink("../real.txt", root.join(git).join("back")).unwrap();
            symlink(".git/back", root.join("chain")).unwrap();
            symlink(".git", root.join("data")).unwrap();
            symlink("vendor/.git", root.join("nested")).unwrap();
            let task = Task {
                dir: Some(root.to_string_lossy().into_owned()),
                sources: [
                    "direct",
                    "real-path",
                    "chain",
                    "data/config",
                    "nested/config",
                    ".git/config",
                    "git-data/config",
                    "vendor/.git/config",
                ]
                .map(String::from)
                .to_vec(),
                ..task("test")
            };

            let files = remote(&root).inputs(&config, &task, &[]).await.unwrap();

            let mut expected = vec!["chain", "direct", "real-path", "real.txt"];
            // only an ordinary directory when `.git` is not a link to it
            if git == ".git" {
                expected.push("git-data/config");
                expected.sort();
            }
            let paths = files.keys().map(String::as_str).collect::<Vec<_>>();
            // `data/config` and `nested/config` are files of `.git` directories
            assert_eq!(paths, expected, "{git}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_git_directory_that_dot_git_names_is_not_among_the_inputs() {
        use std::os::unix::fs::symlink;

        let config = Config::get().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        // as `--separate-git-dir` makes it, and as a worktree of such a repository does,
        // whose config is in the directory that `commondir` names
        for (gitdir, commondir) in [
            ("git-data", None),
            ("git-data/worktrees/main", Some("../..")),
        ] {
            let root = dir.path().join(gitdir.replace('/', "-"));
            fs::create_dir_all(root.join(gitdir)).unwrap();
            fs::write(root.join(".git"), format!("gitdir: {gitdir}\n")).unwrap();
            if let Some(commondir) = commondir {
                fs::write(root.join(gitdir).join("commondir"), commondir).unwrap();
            }
            fs::write(root.join("git-data/config"), "secret").unwrap();
            fs::write(root.join("real.txt"), "").unwrap();
            symlink("git-data/config", root.join("link")).unwrap();
            let task = Task {
                dir: Some(root.to_string_lossy().into_owned()),
                sources: ["link", "git-data/config", ".git", "real.txt"]
                    .map(String::from)
                    .to_vec(),
                ..task("test")
            };

            let files = remote(&root).inputs(&config, &task, &[]).await.unwrap();

            let paths = files.keys().map(String::as_str).collect::<Vec<_>>();
            assert_eq!(paths, ["link", "real.txt"], "{gitdir}");
        }
    }

    #[test]
    fn a_worktree_inside_its_git_directory_keeps_its_files() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo.git");
        let root = repo.join("main");
        fs::create_dir_all(repo.join("worktrees/main")).unwrap();
        fs::create_dir_all(&root).unwrap();
        fs::write(repo.join("worktrees/main/commondir"), "../..\n").unwrap();
        fs::write(root.join(".git"), "gitdir: ../worktrees/main\n").unwrap();
        fs::write(root.join("real.txt"), "").unwrap();

        let git = GitMetadata::of(&root).unwrap();

        assert!(!git.holds("real.txt", &root.join("real.txt")));
        assert!(git.holds(".git", &root.join(".git")));
    }

    fn write_lockfile(path: &Path, sidecars: &[(&str, &str)]) {
        let digest = "sha256:7d22722d8ec96308dd1e63a35aab503a54ef7bd80d114b024f9ec53419fb13a3";
        let mut text = String::new();
        for (tool, dir) in sidecars {
            text.push_str(&format!(
                "[[tools.\"npm:{tool}\"]]\nversion = \"1.0.0\"\naube = {{ path = \"{dir}\", digest = \"{digest}\" }}\nbackend = \"npm:{tool}\"\n\n"
            ));
        }
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn sent_sidecars(root: &Path, lockfile: &Path) -> Vec<String> {
        lockfile_sidecars(lockfile)
            .unwrap()
            .iter()
            .filter_map(|file| workspace_path(root, file))
            .collect()
    }

    #[test]
    fn the_dependency_graphs_a_lockfile_pins_are_sent_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let sidecar = root.join(".mise/locks/npm-cowsay/1.6.0");
        fs::create_dir_all(&sidecar).unwrap();
        fs::write(sidecar.join("package.json"), "{}").unwrap();
        fs::write(sidecar.join("aube-lock.yaml"), "lockfileVersion: '9.0'\n").unwrap();
        // only the files of the graph: nothing else in its directory
        fs::write(sidecar.join("notes.txt"), "").unwrap();
        // nor a graph the lockfile no longer names
        fs::create_dir_all(root.join(".mise/locks/npm-cowsay/1.5.0")).unwrap();
        fs::write(root.join(".mise/locks/npm-cowsay/1.5.0/package.json"), "{}").unwrap();
        // nor a directory outside the sidecar root that a lockfile names
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join(".git/package.json"), "").unwrap();
        let lockfile = root.join("mise.lock");
        write_lockfile(
            &lockfile,
            &[
                ("cowsay", ".mise/locks/npm-cowsay/1.6.0"),
                ("other", ".git"),
            ],
        );

        assert_eq!(
            sent_sidecars(root, &lockfile),
            [
                ".mise/locks/npm-cowsay/1.6.0/aube-lock.yaml",
                ".mise/locks/npm-cowsay/1.6.0/package.json",
            ]
        );
        assert!(
            lockfile_sidecars(&root.join("missing.lock"))
                .unwrap()
                .is_empty()
        );
        // a sidecar path through a file is a missing graph, which the host reports
        let through_a_file = root.join("through-a-file/mise.lock");
        write_lockfile(&through_a_file, &[("cowsay", ".mise/locks/npm-file/1.0.0")]);
        fs::create_dir_all(root.join("through-a-file/.mise/locks")).unwrap();
        fs::write(root.join("through-a-file/.mise/locks/npm-file"), "").unwrap();
        assert!(lockfile_sidecars(&through_a_file).unwrap().is_empty());
        // a lockfile mise cannot parse sends no sidecars and does not stop the run
        let broken = root.join("broken/mise.lock");
        fs::create_dir_all(broken.parent().unwrap()).unwrap();
        fs::write(&broken, "not = [toml").unwrap();
        assert!(lockfile_sidecars(&broken).unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_lockfile_in_a_linked_project_sends_its_sidecars() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        let sidecar = project.join("config/.mise/locks/npm-cowsay/1.6.0");
        fs::create_dir_all(&sidecar).unwrap();
        fs::write(sidecar.join("package.json"), "{}").unwrap();
        fs::write(sidecar.join("aube-lock.yaml"), "").unwrap();
        write_lockfile(
            &project.join("config/mise.lock"),
            &[("cowsay", ".mise/locks/npm-cowsay/1.6.0")],
        );
        symlink("config/mise.lock", project.join("mise.lock")).unwrap();
        // the project is reached through a link, as its config root spells it
        let alias = dir.path().join("alias");
        symlink("project", &alias).unwrap();

        let paths = lockfile_inputs(&alias, &alias.join("mise.lock"))
            .unwrap()
            .into_iter()
            .map(|(path, _)| path)
            .collect::<Vec<_>>();
        assert_eq!(
            paths,
            [
                "config/.mise/locks/npm-cowsay/1.6.0/aube-lock.yaml",
                "config/.mise/locks/npm-cowsay/1.6.0/package.json",
            ]
        );

        // nor are the sidecars of a lockfile that is a link into `.git`
        let git_sidecar = project.join(".git/.mise/locks/npm-cowsay/1.6.0");
        fs::create_dir_all(&git_sidecar).unwrap();
        fs::write(git_sidecar.join("package.json"), "{}").unwrap();
        write_lockfile(
            &project.join(".git/mise.lock"),
            &[("cowsay", ".mise/locks/npm-cowsay/1.6.0")],
        );
        fs::create_dir_all(project.join("sub")).unwrap();
        symlink("../.git/mise.lock", project.join("sub/mise.lock")).unwrap();
        assert!(
            lockfile_inputs(&alias, &alias.join("sub/mise.lock"))
                .unwrap()
                .is_empty()
        );

        // nor when `.git` is a link to another directory of the project
        let linked = dir.path().join("linked-git");
        let git_data = linked.join("git-data/.mise/locks/npm-cowsay/1.6.0");
        fs::create_dir_all(&git_data).unwrap();
        fs::write(git_data.join("package.json"), "{}").unwrap();
        write_lockfile(
            &linked.join("git-data/mise.lock"),
            &[("cowsay", ".mise/locks/npm-cowsay/1.6.0")],
        );
        symlink("git-data", linked.join(".git")).unwrap();
        fs::create_dir_all(linked.join("sub")).unwrap();
        symlink("../.git/mise.lock", linked.join("sub/mise.lock")).unwrap();
        assert!(
            lockfile_inputs(&linked, &linked.join("sub/mise.lock"))
                .unwrap()
                .is_empty()
        );

        // a lockfile that is a link out of the project is not read
        let outside = dir.path().join("outside");
        fs::create_dir_all(outside.join(".mise/locks/npm-cowsay/1.6.0")).unwrap();
        fs::write(
            outside.join(".mise/locks/npm-cowsay/1.6.0/package.json"),
            "{}",
        )
        .unwrap();
        write_lockfile(
            &outside.join("mise.lock"),
            &[("cowsay", ".mise/locks/npm-cowsay/1.6.0")],
        );
        let other = dir.path().join("other");
        fs::create_dir_all(&other).unwrap();
        symlink(outside.join("mise.lock"), other.join("mise.lock")).unwrap();
        assert!(
            lockfile_inputs(&other, &other.join("mise.lock"))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_sidecar_with_url_credentials_stops_the_run() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let sidecar = root.join(".mise/locks/npm-cowsay/1.6.0");
        fs::create_dir_all(&sidecar).unwrap();
        fs::write(sidecar.join("aube-lock.yaml"), "lockfileVersion: '9.0'\n").unwrap();
        // an ssh user name is no credential
        fs::write(
            sidecar.join("package.json"),
            r#"{"dependencies":{"cowsay":"git+ssh://git@github.com/piuccio/cowsay.git"}}"#,
        )
        .unwrap();
        let lockfile = root.join("mise.lock");
        write_lockfile(&lockfile, &[("cowsay", ".mise/locks/npm-cowsay/1.6.0")]);
        assert_eq!(lockfile_inputs(root, &lockfile).unwrap().len(), 2);

        let secret = "ghp_s3cr3t";
        fs::write(
            sidecar.join("aube-lock.yaml"),
            format!(
                "lockfileVersion: '9.0'\npackages:\n  cowsay:\n    resolution: {{ tarball: git+https://user:{secret}@github.com/piuccio/cowsay.git }}\n"
            ),
        )
        .unwrap();
        let err = format!("{:#}", lockfile_inputs(root, &lockfile).unwrap_err());
        assert!(
            err.contains(
                "aube-lock.yaml: the value of packages.cowsay.resolution.tarball has a URL with credentials"
            ),
            "{err}"
        );
        assert!(!err.contains(secret), "{err}");

        // a query credential past an apostrophe in the URL
        fs::write(
            sidecar.join("aube-lock.yaml"),
            format!(
                "lockfileVersion: '9.0'\npackages:\n  cowsay:\n    resolution: {{ tarball: https://host/bob's.tgz?token={secret} }}\n"
            ),
        )
        .unwrap();
        let err = format!("{:#}", lockfile_inputs(root, &lockfile).unwrap_err());
        assert!(err.contains("packages.cowsay.resolution.tarball"), "{err}");
        fs::write(sidecar.join("aube-lock.yaml"), "lockfileVersion: '9.0'\n").unwrap();

        // a URL in a key, which is not named
        fs::write(
            sidecar.join("package.json"),
            format!(r#"{{"dependencies":{{"https://user:{secret}@host/c.tgz":"1"}}}}"#),
        )
        .unwrap();
        let err = format!("{:#}", lockfile_inputs(root, &lockfile).unwrap_err());
        assert!(err.contains("package.json: line 1 has a URL"), "{err}");
        assert!(!err.contains(secret), "{err}");

        // JSON may escape the slashes of a URL
        fs::write(
            sidecar.join("package.json"),
            format!(r#"{{"dependencies":{{"cowsay":"https:\/\/user:{secret}@host\/c.tgz"}}}}"#),
        )
        .unwrap();
        let err = format!("{:#}", lockfile_inputs(root, &lockfile).unwrap_err());
        assert!(err.contains("package.json: line 1 has a URL"), "{err}");

        // the value of a key that a later duplicate replaces
        fs::write(
            sidecar.join("package.json"),
            format!(
                "{{\"dependencies\":{{\n\"cowsay\":\"https://user:{secret}@host/c.tgz\",\n\"cowsay\":\"1.6.0\"}}}}"
            ),
        )
        .unwrap();
        let err = format!("{:#}", lockfile_inputs(root, &lockfile).unwrap_err());
        assert!(err.contains("package.json: line 2 has a URL"), "{err}");
        assert!(!err.contains(secret), "{err}");

        // a URL does not run on into the next value
        fs::write(
            sidecar.join("package.json"),
            r#"{"homepage":"https://example.com","author":"a@b.c"}"#,
        )
        .unwrap();
        assert_eq!(lockfile_inputs(root, &lockfile).unwrap().len(), 2);
        // nor into the rest of the prose it starts
        fs::write(
            sidecar.join("package.json"),
            r#"{"description":"https://example.com docs, or mail a@b.c"}"#,
        )
        .unwrap();
        assert_eq!(lockfile_inputs(root, &lockfile).unwrap().len(), 2);
        fs::write(
            sidecar.join("aube-lock.yaml"),
            "description: https://example.com or a@b.c\n",
        )
        .unwrap();
        assert_eq!(lockfile_inputs(root, &lockfile).unwrap().len(), 2);
        // but a URL whose password holds whitespace is one
        fs::write(
            sidecar.join("aube-lock.yaml"),
            format!("tarball: \"https://user:my\\t{secret} x@host/c.tgz\"\n"),
        )
        .unwrap();
        let err = format!("{:#}", lockfile_inputs(root, &lockfile).unwrap_err());
        assert!(err.contains("the value of tarball has a URL"), "{err}");
        assert!(!err.contains(secret), "{err}");
        fs::write(sidecar.join("aube-lock.yaml"), "lockfileVersion: '9.0'\n").unwrap();

        // a file that does not parse is read line by line
        fs::write(
            sidecar.join("package.json"),
            format!("{{\n\"cowsay\": \"https://user:{secret}@host/c.tgz\",\n"),
        )
        .unwrap();
        let err = format!("{:#}", lockfile_inputs(root, &lockfile).unwrap_err());
        assert!(err.contains("package.json: line 2 has a URL"), "{err}");
        assert!(!err.contains(secret), "{err}");
        fs::write(sidecar.join("package.json"), "{}").unwrap();

        // a comment, which a YAML or TOML parser drops
        fs::write(
            sidecar.join("aube-lock.yaml"),
            format!("lockfileVersion: '9.0'\n# was https://user:{secret}@host/c.tgz\n"),
        )
        .unwrap();
        let err = format!("{:#}", lockfile_inputs(root, &lockfile).unwrap_err());
        assert!(err.contains("aube-lock.yaml: line 2 has a URL"), "{err}");
        let uv_lock = sidecar.join("uv.lock");
        fs::write(
            &uv_lock,
            format!("version = 1 # https://host/s?token={secret}\n[[package]]\nname = \"a#b\"\n"),
        )
        .unwrap();
        let err = format!("{:#}", refuse_credentials(&uv_lock).unwrap_err());
        assert!(err.contains("uv.lock: line 1 has a URL"), "{err}");
        assert!(!err.contains(secret), "{err}");
        fs::write(&uv_lock, "version = 1 # see https://docs.astral.sh/uv/\n").unwrap();
        refuse_credentials(&uv_lock).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_sidecar_root_sends_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // `.mise/locks` leads into `.git`, so `.mise/locks/hooks` is `.git/hooks`
        fs::create_dir_all(root.join(".git/hooks")).unwrap();
        fs::write(root.join(".git/hooks/package.json"), "").unwrap();
        fs::write(root.join(".git/hooks/aube-lock.yaml"), "").unwrap();
        fs::create_dir_all(root.join(".mise")).unwrap();
        std::os::unix::fs::symlink("../.git", root.join(".mise/locks")).unwrap();
        let lockfile = root.join("mise.lock");
        write_lockfile(&lockfile, &[("cowsay", ".mise/locks/hooks")]);

        assert_eq!(sent_sidecars(root, &lockfile), Vec::<String>::new());
    }
}
