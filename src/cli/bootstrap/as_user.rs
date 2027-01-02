//! Running a bootstrap part as the account a root bootstrap acts for. Who
//! that account is and how mise starts as it are in
//! `mise_system::bootstrap_user`; this module starts the part and runs it.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use jdx_err::{Result, WrapErr, bail};

use super::{BootstrapFollowUp, BootstrapPart, bootstrap_part_name};
use crate::config::{Config, Settings};
use crate::hash;
use crate::system::bootstrap_user::{self, BootstrapUser};
use crate::system::hooks::BootstrapHook;
use crate::system::restart_gate;

/// The exit code of a part that finished but left settings a person has to
/// fix, such as a sandboxed app's preferences. It has already printed them;
/// the root bootstrap goes on and fails at the end, as it does for its own.
/// `EX_TEMPFAIL`: run it again once they are fixed.
pub(super) const DEFERRED_EXIT_CODE: i32 = 75;

/// The exit code of a first dotfiles part that left entries to the second one.
/// The account's copy of the configuration can declare some that root's
/// checkout does not, once a dotfile has edited it.
const WAITING_EXIT_CODE: i32 = 76;

/// The parent reserved stdout for a service part's restart report.
const REPORT_ENV: &str = "__MISE_BOOTSTRAP_ACCOUNT_REPORT";

/// Set for the second dotfiles or services part of a root run, which applies
/// what waits for the account's tools (`requires_tools`). The first one leaves
/// it out.
const AFTER_TOOLS_ENV: &str = "__MISE_BOOTSTRAP_AFTER_TOOLS";

/// The account's copy of the configuration, in `bootstrap-user` in mise's state
/// directory.
const COPY_DIR: &str = "config";

/// Whether this mise applies what waited for the tools.
pub(super) fn after_tools() -> bool {
    std::env::var_os(AFTER_TOOLS_ENV).is_some_and(|value| !value.is_empty())
}

/// The file in which the first dotfiles part of a root run names what it
/// applied, for the second one, which is another process.
const APPLIED_FILE_ENV: &str = "__MISE_BOOTSTRAP_APPLIED_DOTFILES";

/// The line that says entries wait for the second part.
const WAITING: &str = "waiting";

/// Records the `[dotfiles]` entries that this part applied, and whether
/// others wait for the tools.
pub(super) fn record_applied(entries: impl Iterator<Item = String>, waiting: bool) -> Result<()> {
    let Some(path) = std::env::var_os(APPLIED_FILE_ENV) else {
        return Ok(());
    };
    // hashes, as an entry can hold a secret
    let names = entries
        .map(|entry| hash::hash_sha256_to_str(&entry) + "\n")
        .chain(waiting.then(|| format!("{WAITING}\n")))
        .collect::<String>();
    crate::file::write(Path::new(&path), names)
}

/// Tells which `[dotfiles]` entries the first part of this root run applied:
/// none when there was no such part.
pub(super) fn applied() -> impl Fn(&str) -> bool {
    let names = std::env::var_os(APPLIED_FILE_ENV)
        .and_then(|path| std::fs::read_to_string(path).ok())
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect::<HashSet<_>>();
    move |entry| names.contains(&hash::hash_sha256_to_str(entry))
}

/// Apply one bootstrap part as this account, from a configuration on stdin
///
/// A root bootstrap acting for an account (see `mise bootstrap pull install
/// --user`) starts this as that account for each part that belongs to it,
/// and streams a copy of its configuration on stdin. The first part of each
/// root run replaces `bootstrap-user/config` in mise's state directory,
/// which only this account can read, with the copy, and `mise bootstrap --only <PART>` runs there, trusted,
/// without hooks: the root bootstrap runs those, and starts this with `--hook`
/// for one that belongs to the account.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
pub(super) struct BootstrapAsUser {
    /// The part to apply, as `--only` names it
    #[usage(long, value_name = "PART", required_unless = "hook")]
    part: Option<String>,

    /// The hook to run instead of a part, as JSON
    #[usage(long, value_name = "HOOK", conflicts = "part")]
    hook: Option<String>,

    /// Show what would change without changing anything
    #[usage(long)]
    pub(super) dry_run: bool,

    /// Refresh package metadata and update repositories first
    #[usage(long)]
    update: bool,

    /// Upgrade installed packages and tools as well
    #[usage(long)]
    upgrade: bool,

    /// Skip repositories with uncommitted changes
    #[usage(long)]
    skip_dirty: bool,

    /// Remove dotfiles that are no longer declared
    #[usage(long)]
    prune_dotfiles: bool,

    /// Apply what waits for the tools, and nothing else
    #[usage(long)]
    after_tools: bool,

    /// The root run this part belongs to; its first part replaces the copy
    #[usage(long, value_name = "ID")]
    run: String,
}

/// Run one bootstrap hook in the account's copy of the configuration
///
/// `mise bootstrap __as-user --hook` starts this there.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
pub(super) struct BootstrapRunHook {
    /// The hook, as JSON
    #[usage(value_name = "HOOK")]
    hook: String,

    /// Print the command instead of running it
    #[usage(long)]
    pub(super) dry_run: bool,
}

impl BootstrapRunHook {
    pub(super) async fn run(self) -> Result<()> {
        if crate::system::sudo::is_root() {
            bail!("this runs as the account a root bootstrap acts for, not as root");
        }
        let mut hook: BootstrapHook = serde_json::from_str(&self.hook)?;
        // root names the file as it is in the checkout
        let dir = std::env::current_dir()?;
        hook.config_path = dir.join(hook.config_path);
        let config = Config::get().await?;
        if !self.dry_run {
            return hook.run(&*config).await;
        }
        // this is `<base>/<staging>/config`, gone after the dry run; the real
        // run uses `<base>/config`
        let staging = dir.parent().unwrap_or(&dir);
        let base = staging.parent().unwrap_or(staging);
        let command = hook
            .preview(&*config)?
            .replace(&*staging.to_string_lossy(), &base.to_string_lossy());
        // root set this one to the account's name
        let user = std::env::var("USER").unwrap_or_default();
        miseprintln!("{command} # as {user}");
        Ok(())
    }
}

/// The flags of the root bootstrap that a part run as the account keeps.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct PartFlags {
    pub dry_run: bool,
    pub update: bool,
    pub upgrade: bool,
    pub skip_dirty: bool,
    pub prune_dotfiles: bool,
    /// for the dotfiles and services parts: only what waits for the tools
    pub after_tools: bool,
}

/// What is at each path of a tree.
type Digests = BTreeMap<PathBuf, Digest>;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Digest {
    /// a directory's covers everything in it. A path that cannot be read has
    /// none, nor do the directories it is in.
    contents: Option<String>,
    /// on Unix
    mode: Option<u32>,
}

impl Digest {
    /// Whether both are known to be the same.
    fn matches(&self, other: &Self) -> bool {
        self.contents.is_some() && self == other
    }
}

fn mode_of(meta: &std::fs::Metadata) -> Option<u32> {
    #[cfg(unix)]
    return Some(std::os::unix::fs::PermissionsExt::mode(&meta.permissions()));
    #[cfg(not(unix))]
    {
        let _ = meta;
        None
    }
}

/// Adds the digests of `rel` in `root` and of everything beneath it, and
/// returns its own.
fn digest(root: &Path, rel: &Path, digests: &mut Digests) -> Option<Digest> {
    let path = root.join(rel);
    let meta = std::fs::symlink_metadata(&path).ok()?;
    let digest = Digest {
        contents: contents_of(root, rel, &meta, digests)
            .map(|contents| hash::hash_sha256_to_str(&contents)),
        mode: mode_of(&meta),
    };
    digests.insert(rel.to_path_buf(), digest.clone());
    Some(digest)
}

fn contents_of(
    root: &Path,
    rel: &Path,
    meta: &std::fs::Metadata,
    digests: &mut Digests,
) -> Option<String> {
    let path = root.join(rel);
    if meta.is_symlink() {
        return Some(format!("link {:?}", std::fs::read_link(&path).ok()?));
    }
    if meta.is_file() {
        let hash = hash::file_hash_blake3(&path, None).ok()?;
        return Some(format!("file {hash}"));
    }
    if !meta.is_dir() {
        // opening a pipe would wait for a writer
        return None;
    }
    let mut entries = std::fs::read_dir(&path)
        .ok()?
        .map(|entry| entry.map(|entry| rel.join(entry.file_name())))
        .collect::<std::io::Result<Vec<_>>>()
        .ok()?;
    entries.sort();
    // every entry is visited, also after one that cannot be read
    let entries = entries
        .iter()
        .map(|rel| {
            let Digest { contents, mode } = digest(root, rel, digests)?;
            Some(format!("{rel:?} {mode:?} {}", contents?))
        })
        .collect::<Vec<_>>();
    let entries = entries.into_iter().collect::<Option<Vec<_>>>()?;
    Some(format!("directory {}", entries.join(" ")))
}

fn digests_of(root: &Path) -> Digests {
    let mut digests = Digests::new();
    digest(root, Path::new(""), &mut digests);
    digests
}

/// Brings the account's copy `dest` up to date with `src`, which root just
/// sent, taking everything out of `src` that it needs. `sent` is what root
/// sent the last time and `now` what it sent this time: only what differs
/// between them changes in `dest`.
fn refresh(src: &Path, dest: &Path, sent: &Digests, now: &Digests) -> Result<()> {
    // what root has deleted, unless the account has changed it. A directory
    // comes before what is in it, and goes as a whole when nothing in it changed
    for (rel, digest_sent) in sent {
        // never through a link the account put in place of a directory
        let linked = rel
            .ancestors()
            .skip(1)
            .any(|dir| dir != Path::new("") && dest.join(dir).is_symlink());
        if !linked
            && std::fs::symlink_metadata(src.join(rel)).is_err()
            && digest(dest, rel, &mut Digests::new()).is_some_and(|now| now.matches(digest_sent))
        {
            let path = dest.join(rel);
            if std::fs::symlink_metadata(&path)?.is_dir() {
                std::fs::remove_dir_all(&path)?;
            } else {
                std::fs::remove_file(&path)?;
            }
        }
    }
    overlay(src, dest, Path::new(""), sent, now)
}

/// Moves the entries of `src` that differ between `sent` and `now` into
/// `dest`, replacing what `dest` has at the same path and keeping entries only
/// `dest` has. `rel` is where both are in their trees.
fn overlay(src: &Path, dest: &Path, rel: &Path, sent: &Digests, now: &Digests) -> Result<()> {
    for entry in std::fs::read_dir(src).wrap_err_with(|| format!("reading {}", src.display()))? {
        let entry = entry?;
        let from = entry.path();
        let to = dest.join(entry.file_name());
        let rel = rel.join(entry.file_name());
        let last = sent.get(&rel);
        if let (Some(last), Some(now)) = (last, now.get(&rel))
            && now.matches(last)
        {
            continue;
        }
        let existing = std::fs::symlink_metadata(&to).ok();
        if entry.file_type()?.is_dir() {
            match existing {
                Some(meta) if meta.is_dir() => {
                    let root = entry.metadata()?;
                    overlay(&from, &to, &rel, sent, now)?;
                    // one the account chose stays when only the contents differ
                    if last.is_none_or(|last| last.mode != mode_of(&root)) {
                        std::fs::set_permissions(&to, root.permissions())?;
                    }
                    continue;
                }
                Some(_) => std::fs::remove_file(&to)?,
                None => {}
            }
        } else if let Some(meta) = existing {
            if meta.is_dir() {
                std::fs::remove_dir_all(&to)?;
            } else {
                std::fs::remove_file(&to)?;
            }
        }
        std::fs::rename(&from, &to).wrap_err_with(|| format!("updating {}", to.display()))?;
    }
    Ok(())
}

impl PartFlags {
    fn args(self) -> Vec<&'static str> {
        [
            (self.dry_run, "--dry-run"),
            (self.update, "--update"),
            (self.upgrade, "--upgrade"),
            (self.skip_dirty, "--skip-dirty"),
            (self.prune_dotfiles, "--prune-dotfiles"),
            (self.after_tools, "--after-tools"),
        ]
        .into_iter()
        .filter_map(|(set, flag)| set.then_some(flag))
        .collect()
    }
}

impl BootstrapAsUser {
    pub(super) fn run(self) -> Result<()> {
        if crate::system::sudo::is_root() {
            bail!("this runs as the account a root bootstrap acts for, not as root");
        }
        if !bootstrap_user::running_as_user() {
            bail!("only a root bootstrap acting for an account starts this");
        }
        // A stable directory of the account's own, not a temporary one: a
        // dotfile linked from the copy must keep working after this run.
        // Each part refreshes the copy from the one root sends.
        let base = crate::dirs::STATE.join("bootstrap-user");
        std::fs::create_dir_all(&base).wrap_err_with(|| format!("creating {}", base.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700))?;
        }
        let ceiling = dunce::canonicalize(&base)?;
        let staging = tempfile::Builder::new()
            .prefix(".config-")
            .tempdir_in(&ceiling)
            .wrap_err("creating a directory for the configuration")?;
        // a dry run uses this copy, so it has the name of the real one: a
        // template can ask for that
        let staged = if self.dry_run {
            staging.path().join(COPY_DIR)
        } else {
            staging.path().to_path_buf()
        };
        std::fs::create_dir_all(&staged)?;
        #[cfg(unix)]
        bootstrap_user::unpack_tree(std::io::stdin().lock(), &staged)?;
        let config = ceiling.join(COPY_DIR);
        // The first part of a root run replaces the copy. A later part lays
        // root's copy over it: what a root hook has changed in root's
        // checkout since is refreshed, and what an earlier part did stays,
        // such as a repository `[bootstrap.repos]` cloned into the project, or
        // an edit `[dotfiles]` made to a mise config, without which the prune
        // after the tools would take a file it declares for an orphan.
        let run_file = ceiling.join("run");
        // the digests of what root sent last, to tell what it has changed
        let sent_file = ceiling.join("sent.json");
        // a dry run only reads there whether entries wait
        let dry_run_dir = tempfile::Builder::new()
            .prefix(".dry-run-")
            .tempdir_in(&ceiling)?;
        let applied_file = if self.dry_run {
            dry_run_dir.path().join("applied-dotfiles")
        } else {
            ceiling.join("applied-dotfiles")
        };
        let same_run =
            config.is_dir() && std::fs::read_to_string(&run_file).is_ok_and(|run| run == self.run);
        // A dry run previews from the staging copy: dotfiles linked into the
        // live copy must not change before a real apply.
        let workdir = if self.dry_run { staged } else { config.clone() };
        let mut now = Digests::new();
        if !self.dry_run {
            now = digests_of(staging.path());
            // JSON has no other names; such a file is refreshed every time
            now.retain(|rel, _| rel.to_str().is_some());
        }
        let write_sent = || -> Result<()> {
            std::fs::write(&sent_file, serde_json::to_string(&now)?)?;
            Ok(())
        };
        if !same_run && !self.dry_run {
            // it is of another run
            if applied_file.exists() {
                std::fs::remove_file(&applied_file)?;
            }
            let old = ceiling.join(".config-old");
            if old.exists() {
                std::fs::remove_dir_all(&old)?;
            }
            if config.exists() {
                std::fs::rename(&config, &old)?;
            }
            std::fs::rename(staging.path(), &config)
                .wrap_err_with(|| format!("creating {}", config.display()))?;
            if old.exists() {
                std::fs::remove_dir_all(&old)?;
            }
            write_sent()?;
            std::fs::write(&run_file, &self.run)?;
        } else if !self.dry_run {
            let sent = std::fs::read_to_string(&sent_file)
                .ok()
                .and_then(|sent| serde_json::from_str(&sent).ok())
                .unwrap_or_default();
            refresh(staging.path(), &config, &sent, &now)?;
            write_sent()?;
        }
        // kept until the part finishes; a staging copy that replaced the
        // live one has been renamed away already
        let _staging = staging;
        let flags = PartFlags {
            dry_run: self.dry_run,
            update: self.update,
            upgrade: self.upgrade,
            skip_dirty: self.skip_dirty,
            prune_dotfiles: self.prune_dotfiles,
            // not a flag of `mise bootstrap`, which reads the variable below
            after_tools: false,
        };
        let mut command = Command::new(std::env::current_exe()?);
        command.arg("bootstrap");
        if let Some(hook) = &self.hook {
            // a mise that the hook starts is the account's own, not a part
            command
                .args(["__run-hook", hook])
                .env_remove(bootstrap_user::AS_USER_ENV);
            if self.dry_run {
                command.arg("--dry-run");
            }
        } else {
            command
                .args(["--yes", "--only", self.part.as_deref().unwrap_or_default()])
                .args(flags.args())
                .env(APPLIED_FILE_ENV, &applied_file);
            if self.after_tools {
                command.env(AFTER_TOOLS_ENV, "1");
            }
        }
        // Keep the result directory on the account's side of the privilege
        // boundary. Only the serialized report goes back to the parent.
        let report = if self.part.is_some() && std::env::var_os(REPORT_ENV).is_some() {
            let dir = tempfile::tempdir()?;
            command
                .env_remove(REPORT_ENV)
                .env(super::restart_report::DIR, dir.path())
                .stdout(std::io::stderr());
            Some(dir)
        } else {
            None
        };
        // Nothing started here may record history, for the reason that
        // `history::config::can_record` gives. That function alone covers the
        // services part, which restarts a stale history watcher only while
        // history is on, and runs no commands of the configuration itself.
        if self.part.as_deref() != Some("services") {
            command.env("MISE_HISTORY_ENABLED", "false");
        }
        let status = command
            .current_dir(&workdir)
            .stdin(Stdio::null())
            // the copy is what the root bootstrap trusted
            .env("MISE_TRUSTED_CONFIG_PATHS", &workdir)
            .env("MISE_CEILING_PATHS", &ceiling)
            // the account's own global config is not part of what the root
            // bootstrap applies
            .env(
                "MISE_GLOBAL_CONFIG_FILE",
                ceiling.join("no-global-config.toml"),
            )
            .status()
            .wrap_err("running mise bootstrap")?;
        let Some(part) = &self.part else {
            // the hook's mise has printed the error, and its code means nothing here
            return if status.success() {
                Ok(())
            } else {
                Err(crate::request_exit(1))
            };
        };
        if status.code() == Some(DEFERRED_EXIT_CODE) {
            return Err(crate::request_exit(DEFERRED_EXIT_CODE));
        }
        if !status.success() {
            bail!("mise bootstrap --only {part} failed with {status}");
        }
        if let Some(dir) = report {
            let result = super::restart_report::Report::read(dir.path())?
                .ok_or_else(|| jdx_err::err!("missing restart report for {part}"))?;
            serde_json::to_writer(std::io::stdout(), &result)?;
        }
        if *part == bootstrap_part_name(&BootstrapPart::Dotfiles)
            && !self.after_tools
            && std::fs::read_to_string(&applied_file)
                .is_ok_and(|applied| applied.lines().any(|line| line == WAITING))
        {
            return Err(crate::request_exit(WAITING_EXIT_CODE));
        }
        Ok(())
    }
}

/// Whether mise may have recorded for this account what `prune = true` merges
/// wrote. The part runs with only `HOME` set, so its state directory is the
/// default one. Root cannot always list that, for example in a home on NFS, so
/// then the part runs: it looks as the account, and fails if that cannot either.
pub(super) fn has_merge_records(user: &BootstrapUser) -> bool {
    match std::fs::read_dir(user.home.join(".local/state/mise/dotfiles/merges")) {
        Ok(mut records) => records.next().is_some(),
        Err(err) => err.kind() != std::io::ErrorKind::NotFound,
    }
}

/// Runs `part` as `user` with a copy of the configuration in the working
/// directory, and waits for it. Its output goes where this bootstrap's does.
pub(super) fn run_part(user: &BootstrapUser, part: BootstrapPart, flags: PartFlags) -> Result<()> {
    match run_part_deferring(user, part, flags)? {
        Some(deferred) => Err(deferred),
        None => Ok(()),
    }
}

/// Runs `part`, which holds `count` services or units that `user`'s own service
/// manager runs. Without a running manager they are left for the follow-up
/// summary instead of failing the root run: an account that nobody logs in to
/// has none until something enables lingering for it.
pub(super) fn run_service_part(
    user: &BootstrapUser,
    part: BootstrapPart,
    flags: PartFlags,
    count: usize,
    follow_up: &mut BootstrapFollowUp,
) -> Result<()> {
    if count == 0 {
        return Ok(());
    }
    let Some(reason) = crate::system::user_services::unavailable_reason_for(user) else {
        return run_part(user, part, flags);
    };
    super::restart_report::unavailable(&format!(
        "user {}: {}",
        user.name,
        bootstrap_part_name(&part)
    ));
    let what = match part {
        BootstrapPart::Systemd => format!("systemd: {count} unit(s)"),
        _ => format!("user services: {count} service(s)"),
    };
    follow_up.add_skipped(format!("{what} skipped ({reason})"));
    Ok(())
}

/// Runs the first dotfiles part as `user`, and returns whether the account has
/// entries that wait for the second one.
pub(super) fn run_early_dotfiles(user: &BootstrapUser, flags: PartFlags) -> Result<bool> {
    match run_part_status(user, BootstrapPart::Dotfiles, flags)? {
        0 => Ok(false),
        WAITING_EXIT_CODE => Ok(true),
        code => bail!(
            "bootstrap dotfiles as {} failed with code {code}",
            user.name
        ),
    }
}

/// Like `run_part`, but a part that finished with settings left for a person
/// to fix returns them for the caller to report at the end.
pub(super) fn run_part_deferring(
    user: &BootstrapUser,
    part: BootstrapPart,
    flags: PartFlags,
) -> Result<Option<jdx_err::Report>> {
    let name = bootstrap_part_name(&part);
    match run_part_status(user, part, flags)? {
        0 => Ok(None),
        DEFERRED_EXIT_CODE => Ok(Some(jdx_err::err!(
            "bootstrap {name} as {} left settings unapplied; see the errors above",
            user.name
        ))),
        code => bail!("bootstrap {name} as {} failed with code {code}", user.name),
    }
}

/// Runs `hook` as `user` in the account's copy of the checkout, and waits for
/// it. A dry run prints the command as the account would run it.
pub(super) fn run_hook(user: &BootstrapUser, hook: &BootstrapHook, dry_run: bool) -> Result<()> {
    let mut hook = hook.clone();
    // the account finds the file in its copy
    if let Ok(path) = hook.config_path.strip_prefix(std::env::current_dir()?) {
        hook.config_path = path.to_path_buf();
    }
    let name = format!("{} hook", hook.phase);
    let mut args = vec!["--hook".to_string(), serde_json::to_string(&hook)?];
    if dry_run {
        args.push("--dry-run".to_string());
    }
    run_status(user, &name, &args, |_| {}).map(drop)
}

/// Runs `part` as `user` and returns its exit code: 0, or one of those above.
fn run_part_status(user: &BootstrapUser, part: BootstrapPart, flags: PartFlags) -> Result<i32> {
    let name = bootstrap_part_name(&part);
    let args = ["--part", &name]
        .into_iter()
        .chain(flags.args())
        .map(str::to_string)
        .collect::<Vec<_>>();
    let report = if matches!(
        part,
        BootstrapPart::Systemd | BootstrapPart::Launchd | BootstrapPart::Services
    ) && std::env::var_os(super::restart_report::DIR).is_some()
    {
        Some(tempfile::tempfile()?)
    } else {
        None
    };
    let output = report.as_ref().map(std::fs::File::try_clone).transpose()?;
    let code = run_status(user, &name, &args, |command| {
        if let Some(output) = output {
            command.env(REPORT_ENV, "1").stdout(output);
        }
        if restart_gate::forced() {
            command.env(restart_gate::FORCE_ENV, "1");
        }
    })?;
    if code == 0
        && let Some(report) = report
    {
        super::restart_report::receive(&format!("user {}: {name}", user.name), report)?;
    }
    Ok(code)
}

/// Starts `mise bootstrap __as-user` with `args` as `user`, sends it the
/// checkout, and returns its exit code: 0, or one of those above. `name` is
/// what messages call it.
fn run_status(
    user: &BootstrapUser,
    name: &str,
    args: &[String],
    prepare: impl FnOnce(&mut Command),
) -> Result<i32> {
    info!("bootstrap: {name} as {}", user.name);
    let root = std::env::current_dir()?;
    let mut command = user.command(&std::env::current_exe()?)?;
    command
        .args(["bootstrap", "__as-user", "--run", run_id()])
        .args(args)
        .envs(crate::env::mise_env_for_child())
        .stdin(Stdio::piped());
    // set by a flag or a config file, so it is not in the environment
    if Settings::get().verbose {
        command.env("MISE_VERBOSE", "1");
    }
    #[cfg(unix)]
    mise_ui::activity::inherit_progress(&mut command);
    prepare(&mut command);
    // This child inherits stdout and stderr directly, outside CmdLineRunner.
    // Keep receiving its events, but never move the cursor over its output.
    #[cfg(unix)]
    let _direct = mise_ui::terminal_host::enabled().then(mise_ui::terminal_host::direct_output);
    let mut child = command.spawn().map_err(|err| {
        if err.kind() == std::io::ErrorKind::PermissionDenied {
            jdx_err::err!(
                "{} cannot run {}; install mise where every account can run it, such as /usr/local/bin/mise",
                user.name,
                std::env::current_exe()
                    .map(|exe| exe.display().to_string())
                    .unwrap_or_else(|_| "mise".to_string())
            )
        } else {
            jdx_err::err!("running mise as {}: {err}", user.name)
        }
    })?;
    let stdin = child.stdin.take().expect("stdin is piped");
    let writer = std::thread::spawn(move || -> Result<()> {
        #[cfg(unix)]
        bootstrap_user::write_tree(&root, stdin)?;
        #[cfg(not(unix))]
        drop((root, stdin));
        Ok(())
    });
    let status = child.wait().wrap_err("running mise bootstrap")?;
    let written = writer
        .join()
        .unwrap_or_else(|_| Err(jdx_err::err!("copying the configuration panicked")));
    let code = status
        .code()
        .filter(|code| [0, DEFERRED_EXIT_CODE, WAITING_EXIT_CODE].contains(code));
    let Some(code) = code else {
        bail!("bootstrap {name} as {} failed with {status}", user.name);
    };
    written.wrap_err_with(|| format!("copying the configuration for {}", user.name))?;
    Ok(code)
}

/// Names this root run, so the account's copy is replaced once per run.
fn run_id() -> &'static str {
    static ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ID.get_or_init(|| {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        format!("{}-{nanos}", std::process::id())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_later_part_refreshes_only_what_root_changed() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let tree = |name: &str, files: &[(&str, &str)]| -> Result<PathBuf> {
            let root = dir.path().join(name);
            for (path, text) in files {
                crate::file::create_dir_all(root.join(path).parent().unwrap())?;
                crate::file::write(root.join(path), text)?;
            }
            Ok(root)
        };
        let first = [
            ("mise.toml", "a"),
            ("sub/hook", "a"),
            ("sub/gone", "a"),
            ("deleted", "a"),
            ("deleted-edited", "a"),
            ("old/one", "a"),
            ("old/sub/two", "a"),
            ("mixed/one", "a"),
            ("linked/one", "a"),
            ("linked/two", "a"),
            ("private/hook", "a"),
            ("unreadable/file", "a"),
            ("pipe", "a"),
        ];
        let first_tree = tree("first", &first)?;
        #[cfg(unix)]
        let no_access = |root: &Path| {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::Permissions::from_mode(0o000);
            std::fs::set_permissions(root.join("unreadable/file"), mode)
        };
        #[cfg(unix)]
        no_access(&first_tree)?;
        let sent = digests_of(&first_tree);
        // the account's copy, after an earlier part changed it
        let copy = tree("copy", &first)?;
        tree(
            "copy",
            &[
                ("mise.toml", "edited"),
                ("sub/hook", "edited"),
                ("sub/added", "added"),
                ("deleted-edited", "edited"),
                ("mixed/added", "added"),
            ],
        )?;
        std::fs::remove_file(copy.join("sub/gone"))?;
        let second = [
            ("mise.toml", "a"),
            ("sub/hook", "b"),
            ("sub/gone", "a"),
            ("sub/new", "b"),
            ("private/hook", "b"),
            ("unreadable/file", "a"),
            ("both/one", "b"),
        ];
        let second = tree("second", &second)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(second.join("sub"), std::fs::Permissions::from_mode(0o700))?;
            let private = std::fs::Permissions::from_mode(0o700);
            std::fs::set_permissions(copy.join("private"), private.clone())?;
            std::fs::set_permissions(second.join("unreadable"), private.clone())?;
            no_access(&second)?;
            // a directory that the account made and root adds
            tree("copy", &[("both/two", "added")])?;
            std::fs::set_permissions(second.join("both"), private)?;
            // opening it would wait for a writer
            std::fs::remove_file(copy.join("pipe"))?;
            nix::unistd::mkfifo(&copy.join("pipe"), nix::sys::stat::Mode::S_IRWXU)?;
            std::fs::remove_dir_all(copy.join("linked"))?;
            let outside = tree("outside", &[("one", "a")])?;
            std::os::unix::fs::symlink(outside, copy.join("linked"))?;
        }
        refresh(&second, &copy, &sent, &digests_of(&second))?;
        let read = |path: &str| std::fs::read_to_string(copy.join(path)).ok();
        assert_eq!(read("mise.toml").as_deref(), Some("edited"));
        assert_eq!(read("sub/hook").as_deref(), Some("b"));
        assert_eq!(read("sub/new").as_deref(), Some("b"));
        assert_eq!(read("sub/added").as_deref(), Some("added"));
        assert_eq!(read("sub/gone"), None);
        // what root deleted goes, unless the account changed or added it
        assert_eq!(read("deleted"), None);
        assert_eq!(read("deleted-edited").as_deref(), Some("edited"));
        assert!(!copy.join("old").exists());
        assert_eq!(read("mixed/one"), None);
        assert_eq!(read("mixed/added").as_deref(), Some("added"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &str| -> Result<u32> {
                let meta = std::fs::metadata(copy.join(path))?;
                Ok(meta.permissions().mode() & 0o777)
            };
            assert_eq!(mode("sub")?, 0o700);
            // root changed what is in it, and not its mode
            assert_eq!(read("private/hook").as_deref(), Some("b"));
            assert_eq!(mode("private")?, 0o700);
            assert_eq!(mode("unreadable")?, 0o700);
            assert_eq!(mode("both")?, 0o700);
            assert_eq!(read("both/two").as_deref(), Some("added"));
            assert!(copy.join("pipe").exists());
            // a file elsewhere is not the account's copy
            assert_eq!(read("linked/one").as_deref(), Some("a"));
        }
        Ok(())
    }

    #[test]
    fn part_flags_become_arguments() {
        assert!(PartFlags::default().args().is_empty());
        let flags = PartFlags {
            dry_run: true,
            upgrade: true,
            ..Default::default()
        };
        assert_eq!(flags.args(), ["--dry-run", "--upgrade"]);
    }
}
