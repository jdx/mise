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
//! What is sent is what the task declares: the files its `sources` select, the config
//! files that define it, and the outputs of its direct dependencies. Nothing else in the
//! project leaves this machine.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::SystemTime;

use eyre::{Context, Result, bail, eyre};
use jdx_tar::{Builder, EntryType, Header};

use crate::config::Config;
use crate::file::display_path;
use crate::system::remote::RemoteHost;
use crate::system::remote_task::{TaskCommand, TaskHost};
use crate::task::task_cache::{
    install_output_archive, resolve_output_roots, validate_output_patterns,
};
use crate::task::task_source_checker::{
    lexical_normalize, task_cwd, task_source_match_root, task_source_paths,
};
use crate::task::{RunEntry, Task};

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
    /// Where archives are kept on this machine while they travel.
    tmp: PathBuf,
    session: tokio::sync::OnceCell<TaskHost>,
    /// The connection while it is made, in a task of its own: a run that is given up
    /// meanwhile (`--timeout`) still has a directory on the host to remove.
    connecting: tokio::sync::Mutex<Option<tokio::task::JoinHandle<Result<TaskHost>>>>,
    /// The files the host's workspace holds, by their path in it, as they were on this
    /// machine when they went there or came from there.
    synced: StdMutex<HashMap<String, Fingerprint>>,
    /// Held while a task's inputs are compared with `synced` and sent.
    sending: tokio::sync::Mutex<()>,
    jobs: AtomicU64,
}

/// Files that went to the host, by their path in its workspace.
type Sent = Vec<(String, Fingerprint)>;

/// Enough of a file's state to tell that it has not changed since it was sent.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Fingerprint {
    len: u64,
    modified: Option<SystemTime>,
    link: Option<PathBuf>,
}

impl Fingerprint {
    fn of(path: &Path) -> Option<Self> {
        let metadata = fs::symlink_metadata(path).ok()?;
        Some(Self {
            len: metadata.len(),
            modified: metadata.modified().ok(),
            link: metadata
                .file_type()
                .is_symlink()
                .then(|| fs::read_link(path).ok())
                .flatten(),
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
        None => crate::system::remote::ad_hoc_host(on, std::env::current_dir()?, &[])
            .wrap_err_with(|| {
                format!("--on {on:?} is neither an inventory host nor an SSH destination")
            })?,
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
    None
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
        no_deps: bool,
        tmp: PathBuf,
    ) -> Result<Self> {
        let mut root: Option<PathBuf> = None;
        for task in tasks {
            if task.run().is_empty() && task.file.is_none() {
                // only groups its dependencies: nothing of it runs anywhere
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
            if !task.outputs.is_auto() {
                validate_output_patterns(task, &dir)
                    .wrap_err_with(|| format!("task {} cannot run with --on", task.name))?;
            }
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
            tmp,
            session: tokio::sync::OnceCell::new(),
            connecting: tokio::sync::Mutex::new(None),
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
        self.session
            .get_or_try_init(|| async {
                let mut connecting = self.connecting.lock().await;
                let connect = connecting.get_or_insert_with(|| {
                    tokio::spawn(TaskHost::connect(
                        self.host.clone(),
                        self.connect_timeout,
                    ))
                });
                let session = connect.await;
                *connecting = None;
                let session = session.wrap_err("the connection to the host was given up")??;
                if !session.same_platform() {
                    warn!(
                        "remote host '{}' is {}, not this machine's {}-{}: what the tasks build there is for that platform, and their results are not stored in this machine's task cache",
                        session.name(),
                        session.platform(),
                        std::env::consts::OS,
                        std::env::consts::ARCH,
                    );
                }
                Ok(session)
            })
            .await
    }

    /// Whether a task that ran on the host produced what it would have produced here, so
    /// that its result may be stored under this machine's cache key. False until a task
    /// has connected.
    pub(crate) fn same_platform(&self) -> bool {
        self.session.get().is_some_and(TaskHost::same_platform)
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
        let session = self.session().await?;
        let id = self.jobs.fetch_add(1, Ordering::Relaxed).to_string();
        let files = self.inputs(config, task, dependencies).await?;
        // One task at a time: tasks that start together share sources, and two
        // extractions of one file fail on the host.
        let sending = self.sending.lock().await;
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
        let installed = install_output_archive(task, &dir, &archive).wrap_err_with(|| {
            format!(
                "task {} ran on {}, but its outputs could not be put into {}",
                task.name,
                session.name(),
                display_path(&dir)
            )
        });
        let _ = fs::remove_file(&archive);
        // The host has these files already, so a task that depends on this one does not
        // send them back.
        let mut synced = self.synced.lock().unwrap();
        for root in installed? {
            for file in walk(&dir.join(root)) {
                if let (Some(path), Some(fingerprint)) =
                    (workspace_path(&self.root, &file), Fingerprint::of(&file))
                {
                    synced.insert(path, fingerprint);
                }
            }
        }
        Ok(())
    }

    /// Remove the host's workspace and end the connection, if a task opened one.
    pub async fn close(&self) {
        if let Some(session) = self.session.get() {
            session.close().await;
            return;
        }
        // Given up while it connected. The connection goes on to its end, since only
        // then is there a host to remove the directory from.
        let connect = self.connecting.lock().await.take();
        if let Some(connect) = connect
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
        let mut files = BTreeMap::new();
        let dir = task_cwd(task, config).await?;
        // The files `sources` select, and the files that define the task: its config
        // file and its script.
        for source in task_source_paths(task, config).await? {
            let source = lexical_normalize(&dir.join(source));
            let Some(path) = workspace_path(&self.root, &source) else {
                bail!(
                    "task {} cannot run with --on: its source {} is outside {}, which is all that is sent to the host",
                    task.name,
                    display_path(&source),
                    display_path(&self.root)
                );
            };
            files.insert(path, source);
        }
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
        }
        // What the task's direct dependencies produced, as it is in the working tree now:
        // built on the host, restored from the cache, or left by an earlier run.
        for dependency in dependencies {
            if dependency.outputs.patterns().is_empty() {
                continue;
            }
            let dependency_dir = task_cwd(dependency, config).await?;
            for root in resolve_output_roots(dependency, &dependency_dir, false)? {
                for file in walk(&dependency_dir.join(root)) {
                    if let Some(path) = workspace_path(&self.root, &file) {
                        files.insert(path, file);
                    }
                }
            }
        }
        Ok(files)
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
                    let fingerprint = Fingerprint::of(file)?;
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
            append(&mut builder, path, file)
                .wrap_err_with(|| format!("failed to archive {}", display_path(file)))?;
            sent.push((path.clone(), fingerprint));
        }
        builder.into_inner()?.finish()?;
        Ok((Some(archive), sent))
    }
}

/// Add `file` to the archive as `path`. A symbolic link is sent as a link.
fn append(
    builder: &mut Builder<flate2::write::GzEncoder<File>>,
    path: &str,
    file: &Path,
) -> Result<()> {
    let metadata = fs::symlink_metadata(file)?;
    let entry_type = if metadata.file_type().is_symlink() {
        EntryType::Symlink
    } else if metadata.is_file() {
        EntryType::File
    } else {
        return Err(eyre!("it is neither a file nor a symbolic link"));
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
        builder.append_link(&mut header, path, fs::read_link(file)?)?;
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

/// The files and symbolic links at or beneath `path`.
fn walk(path: &Path) -> Vec<PathBuf> {
    walkdir::WalkDir::new(path)
        .follow_links(false)
        .into_iter()
        .filter_map(|entry| entry.ok())
        .filter(|entry| !entry.file_type().is_dir())
        .map(|entry| entry.into_path())
        .collect()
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

    #[test]
    fn only_files_that_changed_since_they_were_sent_are_archived() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        fs::write(&file, "one").unwrap();
        let remote = RemoteExec {
            host: crate::system::remote::ad_hoc_host("example.test", dir.path().into(), &[])
                .unwrap(),
            connect_timeout: 10,
            root: dir.path().to_path_buf(),
            cwd: String::new(),
            no_deps: false,
            tmp: dir.path().to_path_buf(),
            session: tokio::sync::OnceCell::new(),
            connecting: tokio::sync::Mutex::new(None),
            synced: StdMutex::new(HashMap::new()),
            sending: tokio::sync::Mutex::new(()),
            jobs: AtomicU64::new(0),
        };
        let files = BTreeMap::from([("a.txt".to_string(), file.clone())]);

        let (archive, sent) = remote.archive_changed("0", &files).unwrap();
        assert!(archive.is_some());
        assert_eq!(sent.len(), 1);
        remote.synced.lock().unwrap().extend(sent);

        let (archive, sent) = remote.archive_changed("1", &files).unwrap();
        assert_eq!((archive, sent.len()), (None, 0));

        fs::write(&file, "three").unwrap();
        let (archive, sent) = remote.archive_changed("2", &files).unwrap();
        assert!(archive.is_some());
        assert_eq!(sent.len(), 1);
    }
}
