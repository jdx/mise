//! Setup sources: `--from` and `--adopt` clone or update a Git checkout and
//! run the bootstrap again from it, and `--update` fast-forwards the Git
//! checkout of the global config.

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use jdx_err::{Result, WrapErr, bail, err};
use mise_util::remote_source::RemoteSource;
use serde_json::json;

use super::{Bootstrap, CONFIG_UPDATED_ENV, review};

use crate::dirs;
use crate::path::PathExt;
use crate::system;
use crate::system::history::store::Summary;
use crate::system::history::{OperationScope, journal};

/// The Git checkout that `mise bootstrap --update` fast-forwards for the
/// global config: the config directory itself when it is the top of a
/// checkout (`--adopt`), or the checkout it links into (`--config-dir`).
/// A config directory that merely sits inside a larger repository, such as
/// a home directory kept in Git, is not one. A branch without an upstream,
/// or a detached HEAD, has nothing to fast-forward from.
pub(super) fn global_config_checkout() -> Result<Option<PathBuf>> {
    let dir = system::history::tracked::global_config_dir();
    let Ok(resolved) = dunce::canonicalize(&dir) else {
        return Ok(None);
    };
    let Some(top) = git_stdout(&resolved, ["rev-parse", "--show-toplevel"]) else {
        return Ok(None);
    };
    let top = dunce::canonicalize(top)?;
    if top != resolved && !crate::file::is_symlink_or_junction(&dir) {
        return Ok(None);
    }
    if upstream_ref(&top).is_none() {
        debug!(
            "bootstrap: {} has no upstream to fast-forward from",
            top.display_user()
        );
        return Ok(None);
    }
    Ok(Some(top))
}

/// The full name of the upstream of the branch checked out in `top`, if its ref
/// exists, as `git rev-parse @{upstream}` would resolve it. The braces of that
/// spelling would reach MSYS2's git expanded away, so this reads
/// `%(upstream)` instead.
fn upstream_ref(top: &Path) -> Option<String> {
    // a detached HEAD has no branch
    let branch = git_stdout(top, ["symbolic-ref", "-q", "HEAD"])?;
    // the pattern also matches branches below this one (`main/x`), so the
    // branch's own line is picked out
    let refs = git_stdout(
        top,
        ["for-each-ref", "--format=%(refname) %(upstream)", &branch],
    )?;
    let upstream = refs.lines().find_map(|line| {
        line.split_once(' ')
            .filter(|(name, _)| *name == branch)
            .map(|(_, upstream)| upstream.to_string())
    })?;
    // empty for a branch with no upstream; a configured upstream whose ref
    // was pruned has nothing to fast-forward from either
    let exists = !upstream.is_empty()
        && git_stdout(top, ["rev-parse", "--verify", "--quiet", &upstream]).is_some();
    exists.then_some(upstream)
}

/// A git command's trimmed output, or `None` when it fails.
pub(super) fn git_stdout<const N: usize>(dir: &Path, args: [&str; N]) -> Option<String> {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(dir)
        .args(args)
        .stderr(std::process::Stdio::null());
    crate::git::sanitize_git_command(&mut command);
    let output = command.output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn run_bootstrap_git<const N: usize>(checkout: &Path, args: [&str; N]) -> Result<()> {
    let mut command = Command::new("git");
    command.arg("-C").arg(checkout).args(args);
    crate::git::sanitize_git_command(&mut command);
    let status = command.status()?;
    if !status.success() {
        bail!("git command failed with {status}");
    }
    Ok(())
}

fn validate_bootstrap_checkout(checkout: &Path, url: &str) -> Result<()> {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(checkout)
        .args(["config", "--get", "remote.origin.url"]);
    crate::git::sanitize_git_command(&mut command);
    let output = command.output()?;
    if !output.status.success() {
        bail!(
            "{} exists but is not a git checkout with an origin remote",
            checkout.display_user()
        );
    }
    let origin = String::from_utf8(output.stdout)?.trim().to_string();
    if origin != url {
        bail!(
            "{} has origin {origin:?}, expected {url:?}",
            checkout.display_user()
        );
    }
    Ok(())
}

/// The repository `--from` or `--adopt` names, expanded from `OWNER/REPO`, and
/// the ref that its `?ref=` or the short form's `@REF` selects.
pub(super) fn parse_repository_source(value: &str) -> Result<(String, Option<String>)> {
    let (repository, git_ref) = RemoteSource::parse_git_repo(value)?;
    let Some((short, short_ref)) = split_short_ref(&repository) else {
        return Ok((
            crate::github_relay::expand_repository(&repository)?,
            git_ref,
        ));
    };
    if git_ref.is_some() {
        bail!("{value} names a ref twice; use either @{short_ref} or ?ref=");
    }
    // no ref holds a `?`, so this is a query other than `?ref=`
    if short_ref.contains('?') {
        bail!("{value} has a query that is not ?ref=");
    }
    RemoteSource::validate_git_ref(short_ref, value)?;
    let url = format!(
        "https://github.com/{}.git",
        short.strip_suffix(".git").unwrap_or(short)
    );
    // as for a bare OWNER/REPO: the working directory must not choose between
    // GitHub and a local clone. A local OWNER/REPO is no such choice, since a
    // path takes its ref as `?ref=`.
    if Path::new(&repository).exists() {
        bail!(
            "{repository} is both a GitHub repository with a ref and a local path; use {url}?ref={short_ref} or ./{repository}"
        );
    }
    Ok((url, Some(short_ref.to_string())))
}

/// Splits `OWNER/REPO@REF`. An `@` anywhere else, such as in an SSH URL or a
/// path, is not a ref.
fn split_short_ref(value: &str) -> Option<(&str, &str)> {
    // a path, as for `expand_repository`
    if value.starts_with(['/', '.', '~']) {
        return None;
    }
    let (short, git_ref) = value.split_once('@')?;
    crate::github_relay::repository(short).ok()?;
    Some((short, git_ref))
}

/// `--adopt` keeps following what it adopts, by pulling into the global
/// config checkout or by syncing dotfile history, so its `?ref=` must name a
/// branch on the repository rather than a tag or a commit.
fn require_adopt_branch(url: &str, branch: &str) -> Result<()> {
    let head = format!("refs/heads/{branch}");
    let mut command = Command::new("git");
    // the same credentials the setup repository's history fetch uses
    command.args([
        "-c",
        &crate::git::github_credential_config("github.com"),
        "-c",
        &crate::git::github_credential_config("github.com:443"),
    ]);
    command.args(["ls-remote", "--", url, &head]);
    crate::git::sanitize_git_command(&mut command);
    let output = command.output()?;
    if !output.status.success() {
        bail!(
            "could not look up branch {branch:?} on {url}: git ls-remote failed with {}",
            output.status
        );
    }
    let listed = String::from_utf8_lossy(&output.stdout);
    if !listed
        .lines()
        .any(|l| l.split('\t').nth(1) == Some(head.as_str()))
    {
        bail!("--adopt takes a branch, and {branch:?} is not a branch of {url}");
    }
    Ok(())
}

/// An existing global config checkout must already be on the branch `?ref=`
/// names: mise only ever fast-forwards the branch a checkout is on, and never
/// moves it to another one.
fn require_checkout_on_branch(checkout: &Path, branch: &str) -> Result<()> {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(checkout)
        .args(["symbolic-ref", "--quiet", "HEAD"]);
    crate::git::sanitize_git_command(&mut command);
    let output = command.output()?;
    // the full name: `--short` prints `heads/<name>` when a tag shares it
    let head = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let Some(current) = head
        .strip_prefix("refs/heads/")
        .filter(|_| output.status.success())
    else {
        bail!(
            "{} is not on a branch; switch it to {branch:?} with git, then run this again",
            checkout.display_user()
        );
    };
    if current != branch {
        bail!(
            "{} is on branch {current:?}, not {branch:?}; switch it with git, then run this again",
            checkout.display_user()
        );
    }
    Ok(())
}

/// How `--review` runs the bootstrap in the checkout.
#[derive(Default)]
struct ChildRun<'a> {
    /// The role picked from the menu; one given with `-E` is in the arguments.
    role: Option<&'a str>,
    /// Only show what would change.
    preview: bool,
    folders: Option<&'a Path>,
}

impl<'a> ChildRun<'a> {
    fn with_role(role: &'a review::Role, folders: &'a Path) -> Self {
        Self {
            role: match role {
                review::Role::Picked(name) => Some(name),
                _ => None,
            },
            preview: false,
            folders: Some(folders),
        }
    }
}

/// Clones a repository that nobody has approved yet, so that none of its code
/// can run. With a relative `core.hooksPath`, Git takes hooks from the
/// repository itself, and `.gitattributes` can select a filter whose command,
/// from the user's Git config, runs a file of the repository.
/// [`allow_git_code`] ends that.
fn clone_unapproved(url: &str, git_ref: Option<&str>, copy: &Path) -> Result<()> {
    safe_eprintln!("Cloning {}", review::printable(url));
    let mut command = Command::new("git");
    // the setting stays in the config of the clone, so it holds for the
    // checkout below too
    command
        .args([
            "clone",
            "--quiet",
            "--no-checkout",
            "--config",
            "core.hooksPath=/dev/null",
        ])
        .arg(url)
        .arg(copy);
    run_unapproved_git(command).wrap_err("git clone failed")?;
    checkout_unapproved(url, git_ref, copy)
}

pub(super) fn checkout_unapproved(url: &str, git_ref: Option<&str>, copy: &Path) -> Result<()> {
    // this file wins over every .gitattributes
    let info = copy.join(".git/info");
    std::fs::create_dir_all(&info)?;
    std::fs::write(info.join("attributes"), "* -filter\n")?;
    let mut command = Command::new("git");
    command.arg("-C").arg(copy).args(["checkout", "--quiet"]);
    if let Some(git_ref) = git_ref {
        // a branch wins over a tag of the same name
        let branch = format!("refs/remotes/origin/{git_ref}");
        if bootstrap_git_succeeds(copy, ["show-ref", "--verify", "--quiet", &branch])? {
            command.args(["-B", git_ref, "--track", &branch]);
        } else {
            command.args([git_ref, "--"]);
        }
    }
    run_unapproved_git(command).wrap_err_with(|| {
        format!(
            "could not check out {:?} from {url}",
            git_ref.unwrap_or("HEAD")
        )
    })
}

/// Runs Git without letting it write to the terminal. The server's messages and
/// the title of a commit can hold control characters, which could change what
/// the question after them seems to say. Git asks for a password on the terminal
/// itself, so that still works.
fn run_unapproved_git(mut command: Command) -> Result<()> {
    crate::git::sanitize_git_command(&mut command);
    let output = command.stdin(std::process::Stdio::inherit()).output()?;
    if !output.status.success() {
        let message = String::from_utf8_lossy(&output.stderr);
        let lines: Vec<_> = message.lines().map(review::printable).collect();
        bail!("git failed with {}\n{}", output.status, lines.join("\n"));
    }
    Ok(())
}

/// Makes an approved [`clone_unapproved`] an ordinary clone, and writes its
/// files again with the filters they need, such as Git LFS.
pub(super) fn allow_git_code(checkout: &Path) -> Result<()> {
    let git_dir = checkout.join(".git");
    std::fs::remove_file(git_dir.join("info/attributes"))?;
    run_bootstrap_git(checkout, ["config", "--local", "--unset", "core.hooksPath"])?;
    // without the index, Git writes every file, not only those that changed
    std::fs::remove_file(git_dir.join("index"))?;
    run_bootstrap_git(checkout, ["reset", "--quiet", "--hard"])
}

/// The branch on origin that a pull of the checkout would follow.
fn followed_branch(checkout: &Path) -> Result<String> {
    upstream_ref(checkout)
    .and_then(|name| Some(name.strip_prefix("refs/remotes/origin/")?.to_string()))
    .ok_or_else(|| {
        err!(
            "{} is not on a branch that follows one on origin, so mise cannot tell what to update it to; name a branch, tag or commit in --from",
            checkout.display_user()
        )
    })
}

/// Stops before the checkout moves to anything but the reviewed commit.
/// `target` is where it would move, and `local` the branch that would move there.
pub(super) fn require_reviewed(
    checkout: &Path,
    target: &str,
    local: Option<&str>,
    reviewed: &str,
) -> Result<()> {
    let commit = crate::git::peel_to_commit(target);
    if git_stdout(checkout, ["rev-parse", "--verify", "--quiet", &commit]).as_deref()
        != Some(reviewed)
    {
        bail!(
            "the repository changed after you reviewed it, so mise did not use it; run this again"
        );
    }
    if let Some(local) = local
        && !bootstrap_git_succeeds(checkout, ["merge-base", "--is-ancestor", local, reviewed])?
    {
        bail!(
            "{} has commits of its own, so it cannot move to the commit you reviewed",
            checkout.display_user()
        );
    }
    Ok(())
}

/// As `git pull --ff-only`, but only to the reviewed commit.
fn pull_reviewed(checkout: &Path, reviewed: &str) -> Result<()> {
    let remote_branch = format!("refs/remotes/origin/{}", followed_branch(checkout)?);
    run_bootstrap_git(checkout, ["fetch", "origin"])?;
    require_reviewed(checkout, &remote_branch, Some("HEAD"), reviewed)?;
    run_bootstrap_git(checkout, ["merge", "--ff-only", reviewed])
}

fn has_local_edits(checkout: &Path) -> bool {
    git_stdout(checkout, ["status", "--porcelain"]).is_none_or(|out| !out.is_empty())
}

impl Bootstrap {
    pub(super) async fn run_from(&self) -> Result<()> {
        let (expanded, adopt_branch) = match self.adopt.as_deref() {
            Some(adopt) => {
                let (url, branch) = parse_repository_source(adopt)?;
                (Some(url), branch)
            }
            None => (None, None),
        };
        if let Some(dir) = self.config_dir.as_deref() {
            validate_config_dir_arg(dir)?;
        }
        if let Some(url) = expanded.as_deref() {
            system::git_prerequisites::ensure(url, self.yes, self.dry_run).await?;
            if let Some(branch) = adopt_branch.as_deref() {
                require_adopt_branch(url, branch)?;
            }
        }
        // A setup repository must not bypass the released checkout-origin
        // guard and install its files inside another repository's checkout.
        if let Some(url) = expanded.as_deref() {
            let config_dir = system::history::tracked::global_config_dir();
            if config_dir.join(".git").exists() {
                validate_bootstrap_checkout(&config_dir, url)?;
            }
        }
        // a history-managed setup repository is not cloned into the
        // configuration directory: its branch goes into mise's own store and
        // its files are written by the same recoverable pull as any other
        // incoming change; the ordinary bootstrap then runs from them
        if let Some(url) = expanded.as_deref()
            && let Some(outcome) =
                system::history::sync::onboard::from_git(system::history::sync::onboard::Adopt {
                    url,
                    branch: adopt_branch.as_deref(),
                    yes: self.yes,
                    dry_run: self.dry_run,
                    replace_history: self.replace_history,
                    take_remote_all: self.take_remote_all,
                    keep_local: self.keep_local.clone(),
                    json: self.json,
                })
                .await?
        {
            if self.json {
                miseprintln!(
                    "{}",
                    serde_json::to_string_pretty(&json!({ "paths": outcome.plan }))?
                );
                return Ok(());
            }
            if self.dry_run {
                if let Some(preview) = outcome.preview_config.as_ref() {
                    self.run_child_bootstrap(preview.path(), ChildRun::default())?;
                }
                return Ok(());
            }
            // the configuration that arrived is what to bootstrap from; one
            // held for a decision leaves the existing one, whose tasks and
            // installations are not what was asked for
            if outcome.setup_held {
                bail!(
                    "the setup from {url} is paused; nothing was bootstrapped. `mise dot status` lists the paths that need attention. Existing files that differ are kept until you decide: `mise dot pull --take-remote-all` chooses the repository's version for every conflict, or `mise dot pull --take-remote <path>` and `mise dot pull --keep-local <path>` decide one at a time. A path held for another reason, such as a directory where the repository has a file, says so in `mise dot status` and needs that fix instead. Then run `mise bootstrap`"
                );
            }
            let config_dir = system::history::tracked::global_config_dir();
            self.run_child_bootstrap(&config_dir, ChildRun::default())?;
            if !outcome.durable_access {
                warn!("ongoing synchronization still needs credentials on this host (see above)");
            }
            return Ok(());
        }
        // an ordinary repository of global config is cloned, not merged
        // file by file: there is no plan to print and no conflict to keep
        if let Some(url) = expanded.as_deref()
            && (self.json || !self.keep_local.is_empty())
        {
            let flag = if self.json { "--json" } else { "--keep-local" };
            bail!(
                "{flag} needs a setup repository shared with `mise dot origin set`; {url} is an ordinary repository of global config"
            );
        }
        let (url, git_ref, checkout) = if let Some(url) = expanded.as_deref() {
            let checkout = crate::env::MISE_GLOBAL_CONFIG_FILE
                .as_deref()
                .map(|path| {
                    path.parent()
                        .filter(|parent| !parent.as_os_str().is_empty())
                        .unwrap_or_else(|| Path::new("."))
                })
                .unwrap_or(*dirs::CONFIG)
                .to_path_buf();
            (url.to_string(), adopt_branch.clone(), checkout)
        } else {
            let (url, git_ref) =
                parse_repository_source(self.from.as_deref().expect("--from was provided"))?;
            (
                url,
                git_ref,
                self.from_dir
                    .clone()
                    .unwrap_or_else(|| dirs::DATA.join("bootstrap-repo")),
            )
        };

        system::git_prerequisites::ensure(&url, self.yes, self.dry_run).await?;
        let checkout_is_empty = checkout.is_dir() && checkout.read_dir()?.next().is_none();
        let reuse_checkout = checkout.exists() && !checkout_is_empty;
        if reuse_checkout {
            validate_bootstrap_checkout(&checkout, &url)?;
            if let Some(branch) = adopt_branch.as_deref() {
                require_checkout_on_branch(&checkout, branch)?;
            }
        }
        // The review is of a copy. An existing checkout can be in use, as the
        // global config that `--config-dir` links to, and a new one would be
        // reused by a later run without --review. So the checkout changes only
        // after a yes. A dry run needs no more than the copy.
        let mut reviewed = None;
        if self.review {
            // without a ref, an existing checkout follows its own branch, which
            // need not be the default one
            let review_ref = match &git_ref {
                None if reuse_checkout => Some(followed_branch(&checkout)?),
                git_ref => git_ref.clone(),
            };
            let temp_dir = tempfile::Builder::new()
                .prefix("mise-bootstrap-review-")
                .tempdir()?;
            let copy = temp_dir.path().join("repo");
            clone_unapproved(&url, review_ref.as_deref(), &copy)?;
            let run_dir = if self.dry_run { &copy } else { &checkout };
            let role = self
                .approve_source(&url, review_ref.as_deref(), &copy, run_dir)
                .await?;
            // Not before the yes: `git status` can run a filter or a file
            // monitor, and with it a script of the checkout.
            if reuse_checkout && has_local_edits(&checkout) {
                let checkout = checkout.display_user();
                if self.dry_run {
                    warn!("this preview leaves out the local edits in {checkout}");
                } else {
                    warn!("{checkout} has local edits, which this setup uses too");
                }
            }
            if self.dry_run {
                allow_git_code(&copy)?;
                let folders = tempfile::tempdir()?;
                return self.run_child_bootstrap(&copy, ChildRun::with_role(&role, folders.path()));
            }
            let commit = git_stdout(&copy, ["rev-parse", "HEAD"])
                .ok_or_else(|| err!("could not read the reviewed commit"))?;
            reviewed = Some((role, commit));
        }
        // The clone or pull changes the config checkout before the child
        // process records the bootstrap itself, so it is a generation of its
        // own. A checkout reused as-is changes nothing and records nothing.
        // A review shows what the repository holds now, not what an earlier run
        // left in the checkout.
        let update = self.update || self.review;
        let mutates_checkout = !reuse_checkout || update;
        // Opening the scope reads the config the existing checkout holds,
        // which a broken commit stops from loading; the pull is how the fix
        // arrives. So when only that config fails to load, pull without the
        // history record, but still under the operation lock. Any other
        // error opening the scope, such as a lock timeout, stops the run.
        let (generation, fallback_lock) = if !mutates_checkout {
            (None, None)
        } else if reuse_checkout && !self.dry_run && system::host::config().await.is_err() {
            debug!("bootstrap: pulling the source without a history record");
            (
                None,
                Some(system::history::scope::hold_operation_lock().await?),
            )
        } else {
            (
                Some(OperationScope::begin("bootstrap --from", self.dry_run).await?),
                None,
            )
        };
        let checked_out = checkout_bootstrap_repository(
            &url,
            git_ref.as_deref(),
            &checkout,
            reuse_checkout,
            update,
            self.dry_run,
            reviewed.as_ref().map(|(_, commit)| commit.as_str()),
        );
        // the record says why a pull or clone failed, not just that it did
        if let Some(generation) = generation {
            match &checked_out {
                Ok(_) => generation.finish(
                    None,
                    Some(Summary {
                        message: Some(format!("checkout of {url}")),
                    }),
                ),
                Err(err) => generation.finish(Some(format!("{err:#}")), None),
            }
        }
        // the child takes the operation lock for its own record, so the
        // fallback lock must not outlive the checkout
        drop(fallback_lock);
        if !checked_out? {
            return Ok(());
        }

        if let Some((role, commit)) = reviewed {
            require_reviewed(&checkout, "HEAD", None, &commit)?;
            let folders = tempfile::tempdir()?;
            self.run_child_bootstrap(
                &checkout,
                ChildRun {
                    preview: true,
                    ..ChildRun::with_role(&role, folders.path())
                },
            )?;
            if !review::approve_changes()? {
                bail!("not approved, so none of these changes were made");
            }
            // something else can have moved the checkout during the question
            require_reviewed(&checkout, "HEAD", None, &commit)?;
            return self.run_child_bootstrap(&checkout, ChildRun::with_role(&role, folders.path()));
        }
        self.run_child_bootstrap(&checkout, ChildRun::default())
    }

    /// `--review`'s first question, about what `checkout` holds. An error when
    /// the answer is no.
    async fn approve_source(
        &self,
        url: &str,
        git_ref: Option<&str>,
        checkout: &Path,
        run_dir: &Path,
    ) -> Result<review::Role> {
        let config_dir = self.config_dir.as_deref();
        match review::approve_source(url, git_ref, checkout, config_dir, run_dir).await? {
            Some(role) => Ok(role),
            None => bail!("not approved, so nothing from {url} was run"),
        }
    }

    /// Fast-forwards the Git checkout of the global config. Returns whether
    /// it moved to a new commit.
    pub(super) async fn update_global_config_checkout(&self, checkout: &Path) -> Result<bool> {
        if self.dry_run {
            miseprintln!(
                "Would run: git -C {} pull --ff-only",
                checkout.display_user()
            );
            return Ok(false);
        }
        let before = git_stdout(checkout, ["rev-parse", "HEAD"]);
        // Opening the scope reads the config the checkout holds now, which is
        // the very thing a broken commit stops from loading. The pull is how a
        // machine gets the fix, so when only that config fails to load, pull
        // without the history record, but still under the operation lock so
        // it cannot overlap an operation that holds it. A lock timeout, or any
        // other error opening the scope, stops the update.
        let (generation, _lock) = match system::host::config().await {
            Ok(_) => (
                Some(OperationScope::begin("bootstrap --update", false).await?),
                None,
            ),
            Err(err) => {
                debug!("bootstrap: pulling the global config without a history record: {err:#}");
                (
                    None,
                    Some(system::history::scope::hold_operation_lock().await?),
                )
            }
        };
        let pulled = run_bootstrap_git(checkout, ["pull", "--ff-only"]);
        match (&pulled, generation) {
            (Ok(()), Some(generation)) => {
                journal::note(format!(
                    "updated the checkout of the global config in {}",
                    checkout.display_user()
                ));
                generation.finish(
                    None,
                    Some(Summary {
                        message: Some("checkout of the global config".into()),
                    }),
                );
            }
            (Err(err), Some(generation)) => generation.finish(Some(format!("{err:#}")), None),
            (_, None) => {}
        }
        pulled.wrap_err_with(|| {
            format!(
                "could not fast-forward the global config in {}",
                checkout.display_user()
            )
        })?;
        Ok(git_stdout(checkout, ["rev-parse", "HEAD"]) != before)
    }

    /// Runs the bootstrap itself as a child process from `checkout` (the
    /// global configuration directory for `--adopt`), trusted for it.
    fn run_child_bootstrap(&self, checkout: &Path, run: ChildRun) -> Result<()> {
        let dry_run = self.dry_run || run.preview;
        let checkout = dunce::canonicalize(checkout)?;
        let mut command = Command::new(std::env::current_exe()?);
        // the checkout, and with it any config directory inside it, is
        // already where `--update` wanted it
        command.env(CONFIG_UPDATED_ENV, "1");
        command.args(bootstrap_from_child_args(
            &checkout,
            &crate::env::ARGS.read().unwrap(),
        ));
        if let Some(folders) = run.folders {
            command.env(super::conf_d::REVIEW, folders);
        }
        if let Some(role) = run.role {
            command.args(["--env", role]);
        }
        if run.preview {
            command.arg("--dry-run");
        }
        if let Some(dir) = self.config_dir.as_deref() {
            let selected = checkout_config_dir(&checkout, dir)?;
            // a dry run changes nothing, so it previews from the directory itself
            let config_dir = if dry_run {
                selected
            } else {
                link_config_dir(&selected)?
            };
            command.env("MISE_CONFIG_DIR", config_dir);
            // MISE_GLOBAL_CONFIG_FILE, or its MISE_CONFIG_FILE fallback, would
            // make one file the whole global config, skipping the directory's
            // conf.d/ and config.<env>.toml
            command.env_remove("MISE_GLOBAL_CONFIG_FILE");
            command.env_remove("MISE_CONFIG_FILE");
        }
        if self.adopt.is_some() {
            // a dry run previews from `checkout` itself, which may be a staged
            // copy of a setup repository's configuration
            let config_dir = if dry_run {
                checkout.clone()
            } else {
                let config_dir = crate::env::MISE_CONFIG_DIR.as_path();
                if config_dir.is_absolute() {
                    config_dir.to_path_buf()
                } else {
                    std::env::current_dir()?.join(config_dir)
                }
            };
            command.env("MISE_CONFIG_DIR", config_dir);

            // only a global config file the user chose: setting one otherwise
            // would hide the directory's conf.d/ and config.<env>.toml
            if let Some(file_name) = crate::env::MISE_GLOBAL_CONFIG_FILE
                .as_deref()
                .and_then(Path::file_name)
            {
                command.env("MISE_GLOBAL_CONFIG_FILE", checkout.join(file_name));
            }
        }

        let mut trusted = std::env::split_paths(
            &std::env::var_os("MISE_TRUSTED_CONFIG_PATHS").unwrap_or_default(),
        )
        .collect::<Vec<_>>();
        trusted.push(checkout);
        command.env("MISE_TRUSTED_CONFIG_PATHS", std::env::join_paths(trusted)?);
        let status = command.status()?;
        if !status.success() {
            bail!("bootstrap from repository failed with {status}");
        }
        Ok(())
    }
}

/// Re-run the original bootstrap invocation from the checkout, preserving
/// global controls such as `--no-hooks`. Remove only arguments that describe
/// the parent checkout operation and replace any original working directory.
fn bootstrap_from_child_args(checkout: &Path, args: &[String]) -> Vec<OsString> {
    let mut forwarded = vec![OsString::from("--cd"), checkout.as_os_str().to_owned()];
    let mut args = args.iter().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--replace-history" | "--take-remote-all" | "--json" | "--review" => {}
            "--from" | "--adopt" | "--from-dir" | "--config-dir" | "--keep-local" | "--cd"
            | "-C" => {
                args.next();
            }
            _ if arg.starts_with("--from=")
                || arg.starts_with("--adopt=")
                || arg.starts_with("--keep-local=")
                || arg.starts_with("--from-dir=")
                || arg.starts_with("--config-dir=")
                || arg.starts_with("--cd=")
                || arg.starts_with("-C") && arg.len() > 2 => {}
            _ => {
                forwarded.push(arg.into());
                if global_option_takes_value(arg)
                    && let Some(value) = args.next()
                {
                    forwarded.push(value.into());
                }
            }
        }
    }
    forwarded
}

/// `--config-dir` names a directory of the checkout, so it must be relative and
/// never climb out of it. Checked before cloning, so a typo costs no clone.
fn validate_config_dir_arg(dir: &Path) -> Result<()> {
    let inside = dir
        .components()
        .all(|component| matches!(component, Component::Normal(_) | Component::CurDir));
    if !inside {
        bail!(
            "--config-dir {} must be a path inside the checkout, relative to it",
            dir.display()
        );
    }
    Ok(())
}

/// The global config directory `--config-dir` selects in `checkout`. A symlink
/// inside the repository must not point the global config outside it.
fn checkout_config_dir(checkout: &Path, dir: &Path) -> Result<PathBuf> {
    let joined = checkout.join(dir);
    if !joined.is_dir() {
        bail!(
            "--config-dir {} is not a directory in the checkout {}",
            dir.display(),
            checkout.display()
        );
    }
    let resolved = dunce::canonicalize(&joined)?;
    if !resolved.starts_with(checkout) {
        bail!(
            "--config-dir {} resolves to {}, outside the checkout {}",
            dir.display(),
            resolved.display(),
            checkout.display()
        );
    }
    Ok(resolved)
}

/// Links mise's config directory to `selected`, as `--adopt` clones into it,
/// so this bootstrap and every later command read it there, and
/// `{{ mise_config_dir }}` names the same place on every run. Whatever is
/// there already must be missing, an empty directory, or this link; anything
/// else is left alone.
fn link_config_dir(selected: &Path) -> Result<PathBuf> {
    let link = dirs::CONFIG.to_path_buf();
    let link = if link.is_absolute() {
        link
    } else {
        std::env::current_dir()?.join(link)
    };
    if crate::file::is_symlink_or_junction(&link) {
        if dunce::canonicalize(&link).is_ok_and(|resolved| resolved == selected) {
            return Ok(link);
        }
        bail!(
            "{} is already a link; remove it to use --config-dir {}",
            link.display_user(),
            selected.display_user()
        );
    }
    match link.read_dir() {
        Ok(mut entries) => {
            if entries.next().is_some() {
                bail!(
                    "{} already holds a global config; move it aside to use --config-dir {}",
                    link.display_user(),
                    selected.display_user()
                );
            }
            std::fs::remove_dir(&link)?;
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) if link.exists() => bail!(
            "{} is not a directory; move it aside to use --config-dir {}",
            link.display_user(),
            selected.display_user()
        ),
        Err(err) => return Err(err.into()),
    }
    if let Some(parent) = link.parent() {
        crate::file::create_dir_all(parent)?;
    }
    crate::file::make_dir_link(selected, &link)?;
    info!(
        "bootstrap: linked {} to {}",
        link.display_user(),
        selected.display_user()
    );
    Ok(link)
}

/// Whether a global option consumes the argument after it. Both child-argument
/// builders drop `--cd`/`-C` and the selection options before consulting this,
/// so those are listed for correctness rather than for a current caller.
pub(super) fn global_option_takes_value(arg: &str) -> bool {
    matches!(
        arg,
        "--cd"
            | "-C"
            | "--env"
            | "-E"
            | "--jobs"
            | "-j"
            | "--profile"
            | "-P"
            | "--shell"
            | "-s"
            | "--tool"
            | "-t"
            | "--log-level"
            | "--output"
    )
}

/// Updates or clones the bootstrap repository. `Ok(false)` is a dry run
/// that stops here because there is no checkout to continue from.
fn bootstrap_git_succeeds<const N: usize>(checkout: &Path, args: [&str; N]) -> Result<bool> {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(checkout)
        .args(args)
        .stdout(std::process::Stdio::null());
    crate::git::sanitize_git_command(&mut command);
    Ok(command.status()?.success())
}

/// Switches to the local branch `git_ref`, creating it from `origin/<ref>` when
/// it does not exist, even next to a same-named tag.
fn switch_to_bootstrap_branch(checkout: &Path, git_ref: &str) -> Result<()> {
    let branch = format!("refs/heads/{git_ref}");
    if bootstrap_git_succeeds(checkout, ["show-ref", "--verify", "--quiet", &branch])? {
        run_bootstrap_git(checkout, ["switch", git_ref])
    } else {
        // fully qualified so a local ref named `origin/<ref>` cannot shadow it
        let remote_branch = format!("refs/remotes/origin/{git_ref}");
        run_bootstrap_git(
            checkout,
            ["switch", "--create", git_ref, "--track", &remote_branch],
        )
    }
}

/// Checks out `git_ref` in a fresh clone, using the refs the clone fetched. A
/// branch wins over a tag of the same name.
fn checkout_bootstrap_ref(checkout: &Path, git_ref: &str) -> Result<()> {
    let remote_branch = format!("refs/remotes/origin/{git_ref}");
    if bootstrap_git_succeeds(
        checkout,
        ["show-ref", "--verify", "--quiet", &remote_branch],
    )? {
        switch_to_bootstrap_branch(checkout, git_ref)
    } else {
        run_bootstrap_git(checkout, ["checkout", git_ref, "--"])
    }
}

/// Moves an existing checkout to `git_ref` as origin now has it.
///
/// The ref is looked up on origin so that a name is never resolved from a
/// stale local copy: a branch on origin, which wins over a tag of the same
/// name, is switched to and fast-forwarded from `origin/<ref>`, and a tag on
/// origin is checked out as that tag. A branch or tag that only survives
/// locally, since fetching does not prune tags, is rejected. Anything else,
/// such as a commit, is checked out as given. Other local tags are left
/// alone, and a failing `ls-remote` is an error, not a deletion.
///
/// With `reviewed`, it moves only if that is the commit `git_ref` now names.
fn update_bootstrap_ref(checkout: &Path, git_ref: &str, reviewed: Option<&str>) -> Result<()> {
    // force tags so a moved one is not resolved from the stale local copy;
    // pruning removes only the remote-tracking branches deleted on origin
    run_bootstrap_git(
        checkout,
        ["fetch", "--force", "--tags", "--prune", "origin"],
    )?;
    let tag = format!("refs/tags/{git_ref}");
    let branch = format!("refs/heads/{git_ref}");
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(checkout)
        .args(["ls-remote", "origin", &tag, &branch]);
    crate::git::sanitize_git_command(&mut command);
    let output = command.output()?;
    if !output.status.success() {
        bail!(
            "could not look up {git_ref:?} on origin: git ls-remote failed with {}",
            output.status
        );
    }
    let listed = String::from_utf8_lossy(&output.stdout);
    let on_origin = |name: &str| listed.lines().any(|l| l.split('\t').nth(1) == Some(name));
    if on_origin(&branch) {
        if let Some(reviewed) = reviewed {
            let has_local =
                bootstrap_git_succeeds(checkout, ["show-ref", "--verify", "--quiet", &branch])?;
            let remote_branch = format!("refs/remotes/origin/{git_ref}");
            let local = has_local.then_some(branch.as_str());
            require_reviewed(checkout, &remote_branch, local, reviewed)?;
            // Each of these names the reviewed commit, as a fetch can move
            // origin's branch in the meantime. And each fails if something else
            // commits to the local branch, so no commit gets lost.
            let head = git_stdout(checkout, ["symbolic-ref", "--quiet", "HEAD"]);
            if head.as_deref() == Some(branch.as_str()) {
                return run_bootstrap_git(checkout, ["merge", "--ff-only", reviewed]);
            }
            if has_local {
                // moves the branch before the switch, so that the files of its
                // older commit are never checked out
                let forward = format!("{reviewed}:{branch}");
                run_bootstrap_git(
                    checkout,
                    [
                        "fetch",
                        "--quiet",
                        "--no-tags",
                        "--no-recurse-submodules",
                        ".",
                        &forward,
                    ],
                )?;
                return run_bootstrap_git(checkout, ["switch", git_ref]);
            }
            run_bootstrap_git(
                checkout,
                ["switch", "--no-track", "--create", git_ref, reviewed],
            )?;
            let upstream = format!("--set-upstream-to={remote_branch}");
            return run_bootstrap_git(checkout, ["branch", "--quiet", &upstream, git_ref]);
        }
        switch_to_bootstrap_branch(checkout, git_ref)?;
        // from origin itself, whatever upstream the local branch tracks
        // fully qualified so a local ref named `origin/<ref>` cannot shadow it
        let remote_branch = format!("refs/remotes/origin/{git_ref}");
        run_bootstrap_git(checkout, ["merge", "--ff-only", &remote_branch])
    } else if on_origin(&tag) {
        if let Some(reviewed) = reviewed {
            require_reviewed(checkout, &tag, None, reviewed)?;
            return run_bootstrap_git(checkout, ["checkout", reviewed, "--"]);
        }
        run_bootstrap_git(checkout, ["checkout", &tag, "--"])
    } else if bootstrap_git_succeeds(checkout, ["show-ref", "--verify", "--quiet", &branch])?
        || bootstrap_git_succeeds(checkout, ["show-ref", "--verify", "--quiet", &tag])?
    {
        // a branch or tag that only survives locally would run stale
        // configuration, so it must not be picked up as a commit
        bail!("{git_ref:?} no longer exists on origin")
    } else {
        if let Some(reviewed) = reviewed {
            require_reviewed(checkout, git_ref, None, reviewed)?;
            return run_bootstrap_git(checkout, ["checkout", reviewed, "--"]);
        }
        run_bootstrap_git(checkout, ["checkout", git_ref, "--"])
    }
}

fn checkout_bootstrap_repository(
    url: &str,
    git_ref: Option<&str>,
    checkout: &Path,
    reuse: bool,
    update: bool,
    dry_run: bool,
    reviewed: Option<&str>,
) -> Result<bool> {
    if reuse {
        if update {
            if dry_run {
                if let Some(git_ref) = git_ref {
                    miseprintln!(
                        "Would run: git -C {} fetch --force --tags --prune origin",
                        checkout.display_user()
                    );
                    miseprintln!(
                        "Would run: git -C {} checkout {git_ref} -- (or switch {git_ref} if it is a branch on origin)",
                        checkout.display_user()
                    );
                    miseprintln!(
                        "Would run: git -C {} merge --ff-only origin/{git_ref} (if it is a branch)",
                        checkout.display_user()
                    );
                } else {
                    miseprintln!(
                        "Would run: git -C {} pull --ff-only",
                        checkout.display_user()
                    );
                }
            } else {
                if let Some(git_ref) = git_ref {
                    update_bootstrap_ref(checkout, git_ref, reviewed)?;
                } else if let Some(reviewed) = reviewed {
                    pull_reviewed(checkout, reviewed)?;
                } else {
                    run_bootstrap_git(checkout, ["pull", "--ff-only"])?;
                }
                journal::note(format!(
                    "updated the checkout of {url} in {}",
                    checkout.display_user()
                ));
            }
        }
        return Ok(true);
    }
    if dry_run {
        miseprintln!("Would run: git clone {} {}", url, checkout.display_user());
        if let Some(git_ref) = git_ref {
            miseprintln!(
                "Would run: git -C {} checkout {git_ref} --",
                checkout.display_user()
            );
        }
        return Ok(false);
    }
    if let Some(parent) = checkout
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)?;
    }
    if let Some(reviewed) = reviewed {
        // the repository can have changed since the review
        let cloned = clone_unapproved(url, git_ref, checkout)
            .and_then(|()| require_reviewed(checkout, "HEAD", None, reviewed))
            .and_then(|()| allow_git_code(checkout));
        if let Err(err) = cloned {
            // the next run would reuse it as if it had been approved
            let _ = std::fs::remove_dir_all(checkout);
            return Err(err);
        }
    } else {
        let mut command = Command::new("git");
        command.arg("clone").arg(url).arg(checkout);
        crate::git::sanitize_git_command(&mut command);
        let status = command.status()?;
        if !status.success() {
            bail!("git clone failed with {status}");
        }
        if let Some(git_ref) = git_ref
            && let Err(err) = checkout_bootstrap_ref(checkout, git_ref)
        {
            // a clone left on the default branch would be reused as if it were
            // the requested ref by the next run
            let _ = std::fs::remove_dir_all(checkout);
            return Err(err.wrap_err(format!("could not check out {git_ref:?} from {url}")));
        }
    }
    journal::note(match git_ref {
        Some(git_ref) => format!("cloned {url} at {git_ref} into {}", checkout.display_user()),
        None => format!("cloned {url} into {}", checkout.display_user()),
    });
    Ok(true)
}

#[cfg(test)]
mod tests {
    use std::ffi::{OsStr, OsString};
    use std::path::Path;

    use super::*;
    use crate::cli::Cli;

    #[test]
    fn adopt_source_separates_the_branch() {
        assert_eq!(
            parse_repository_source("you/mise-config?ref=laptop").unwrap(),
            (
                "https://github.com/you/mise-config.git".to_string(),
                Some("laptop".to_string())
            )
        );
        assert_eq!(
            parse_repository_source("git@github.com:you/setup.git?ref=history").unwrap(),
            (
                "git@github.com:you/setup.git".to_string(),
                Some("history".to_string())
            )
        );
        assert_eq!(
            parse_repository_source("you/mise-config").unwrap(),
            ("https://github.com/you/mise-config.git".to_string(), None)
        );
        assert!(parse_repository_source("you/mise-config?ref=HEAD").is_err());
    }

    #[test]
    fn short_source_takes_a_ref_after_an_at_sign() {
        for (source, git_ref) in [
            ("you/setup@v1", "v1"),
            ("you/setup.git@feature/x", "feature/x"),
            ("you/setup@release@2", "release@2"),
        ] {
            assert_eq!(
                parse_repository_source(source).unwrap(),
                (
                    "https://github.com/you/setup.git".to_string(),
                    Some(git_ref.to_string())
                ),
                "{source}"
            );
        }
        for source in [
            "you/setup@",
            "you/setup@-f",
            "you/setup@HEAD",
            "you/setup@v1?ref=v2",
            "you/setup@v1?depth=1",
        ] {
            assert!(parse_repository_source(source).is_err(), "{source}");
        }
        for source in [
            "git@github.com:you/setup.git",
            "/srv/a@b",
            "./you/setup@v1",
            ".config/setup@v1",
        ] {
            assert_eq!(
                parse_repository_source(source).unwrap(),
                (source.to_string(), None)
            );
        }
    }

    #[test]
    fn bootstrap_reexec_removes_the_adoption_flag() {
        let flag = "--adopt";
        for equals in [false, true] {
            let mut args = vec!["mise".to_string(), "bootstrap".to_string()];
            if equals {
                args.push(format!("{flag}=jdx/dotfiles"));
            } else {
                args.extend([flag, "jdx/dotfiles"].map(String::from));
            }
            args.push("--replace-history".to_string());
            args.push("--take-remote-all".to_string());
            args.extend(["--keep-local", "~/.zshrc", "--keep-local=~/.bashrc"].map(String::from));
            args.push("--yes".to_string());
            assert_eq!(
                bootstrap_from_child_args(Path::new("/checkout"), &args),
                ["--cd", "/checkout", "bootstrap", "--yes"].map(OsString::from)
            );
        }
    }

    #[test]
    fn bootstrap_from_reexec_preserves_global_flags() {
        let args = [
            "mise",
            "--no-hooks",
            "-E",
            "work",
            "-C",
            "/old",
            "bootstrap",
            "--adopt=git@example.com:dotfiles.git",
            "--from-dir",
            "/old-checkout",
            "--config-dir",
            "mise",
            "--config-dir=other",
            "--review",
            "--yes",
            "--only",
            "dotfiles",
        ]
        .map(String::from);

        assert_eq!(
            bootstrap_from_child_args(Path::new("/new-checkout"), &args),
            [
                "--cd",
                "/new-checkout",
                "--no-hooks",
                "-E",
                "work",
                "bootstrap",
                "--yes",
                "--only",
                "dotfiles",
            ]
            .map(OsString::from)
        );
    }

    #[test]
    fn config_dir_must_stay_inside_the_checkout() {
        for dir in [".", "mise", "dotfiles/Mise/.config/mise", "./mise"] {
            assert!(validate_config_dir_arg(Path::new(dir)).is_ok(), "{dir}");
        }
        for dir in ["..", "../mise", "mise/../..", "/etc/mise"] {
            assert!(validate_config_dir_arg(Path::new(dir)).is_err(), "{dir}");
        }
    }

    #[test]
    fn bootstrap_from_reexec_preserves_flag_like_global_values() {
        let args = [
            "mise",
            "-E",
            "--cd",
            "bootstrap",
            "--from=git@example.com:dotfiles.git",
            "--yes",
        ]
        .map(String::from);

        assert_eq!(
            bootstrap_from_child_args(Path::new("/new-checkout"), &args),
            ["--cd", "/new-checkout", "-E", "--cd", "bootstrap", "--yes",].map(OsString::from)
        );
    }

    #[test]
    fn bootstrap_adopt_conflicts_with_project_checkout_options() {
        let flag = "--adopt";
        for args in [
            [
                "mise",
                "bootstrap",
                "--from",
                "project.git",
                flag,
                "global.git",
            ]
            .as_slice(),
            [
                "mise",
                "bootstrap",
                flag,
                "global.git",
                "--from-dir",
                "checkout",
            ]
            .as_slice(),
        ] {
            let argv = args.iter().map(OsStr::new).collect::<Vec<_>>();
            assert!(Cli::parse_from_argv(&argv).is_err(), "{args:?}");
        }
    }

    #[test]
    fn a_checkout_moves_only_to_the_reviewed_commit() {
        let dir = tempfile::tempdir().unwrap();
        let (origin, checkout) = (dir.path().join("origin"), dir.path().join("checkout"));
        let git = |repo: &Path, args: &[&str]| {
            let mut command = Command::new("git");
            command
                .arg("-C")
                .arg(repo)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args([
                    "-c",
                    "core.hooksPath=/dev/null",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args);
            crate::git::sanitize_git_command(&mut command);
            assert!(command.output().unwrap().status.success(), "{args:?}");
        };
        let head = |repo: &Path| git_stdout(repo, ["rev-parse", "HEAD"]).unwrap();
        let commit = |repo: &Path, message: &str| {
            git(repo, &["commit", "-q", "--allow-empty", "-m", message]);
            head(repo)
        };
        std::fs::create_dir(&origin).unwrap();
        git(&origin, &["init", "-q", "-b", "main"]);
        let first = commit(&origin, "first");
        git(&origin, &["branch", "dev"]);
        git(dir.path(), &["clone", "-q", "origin", "checkout"]);
        git(&checkout, &["switch", "-q", "dev"]);
        assert_eq!(followed_branch(&checkout).unwrap(), "dev");

        // origin moved on after the review
        git(&origin, &["switch", "-q", "dev"]);
        let reviewed = commit(&origin, "reviewed");
        let later = commit(&origin, "later");
        assert!(pull_reviewed(&checkout, &reviewed).is_err());
        assert!(update_bootstrap_ref(&checkout, "dev", Some(&reviewed)).is_err());
        assert_eq!(head(&checkout), first);

        pull_reviewed(&checkout, &later).unwrap();
        assert_eq!(head(&checkout), later);

        // a branch with commits of its own stays too
        let own = commit(&checkout, "own");
        let newest = commit(&origin, "newest");
        assert!(pull_reviewed(&checkout, &newest).is_err());
        assert!(update_bootstrap_ref(&checkout, "dev", Some(&newest)).is_err());
        assert_eq!(head(&checkout), own);

        // from another branch, to one that is behind, new, or a tag
        git(&checkout, &["reset", "-q", "--hard", &later]);
        git(&checkout, &["switch", "-q", "main"]);
        update_bootstrap_ref(&checkout, "dev", Some(&newest)).unwrap();
        assert_eq!(head(&checkout), newest);
        assert_eq!(followed_branch(&checkout).unwrap(), "dev");
        git(&origin, &["switch", "-q", "-c", "new"]);
        let new = commit(&origin, "new");
        update_bootstrap_ref(&checkout, "new", Some(&new)).unwrap();
        assert_eq!(head(&checkout), new);
        assert_eq!(followed_branch(&checkout).unwrap(), "new");
        git(&origin, &["tag", "v1", &first]);
        assert!(update_bootstrap_ref(&checkout, "v1", Some(&new)).is_err());
        update_bootstrap_ref(&checkout, "v1", Some(&first)).unwrap();
        assert_eq!(head(&checkout), first);
    }

    #[test]
    fn an_unapproved_clone_applies_no_filter_until_it_is_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let (origin, copy) = (dir.path().join("origin"), dir.path().join("copy"));
        std::fs::create_dir(&origin).unwrap();
        let git = |repo: &Path, args: &[&str]| {
            let mut command = Command::new("git");
            command
                .arg("-C")
                .arg(repo)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(["-c", "commit.gpgsign=false"])
                .args(args);
            crate::git::sanitize_git_command(&mut command);
            assert!(command.output().unwrap().status.success(), "{args:?}");
        };
        git(&origin, &["init", "-q", "-b", "main"]);
        std::fs::write(origin.join(".gitattributes"), "file filter=demo\n").unwrap();
        std::fs::write(origin.join("file"), "stored\n").unwrap();
        git(&origin, &["add", "."]);
        git(&origin, &["commit", "-q", "-m", "first"]);

        clone_unapproved(origin.to_str().unwrap(), None, &copy).unwrap();
        // in the user's config, the filter would have been there before
        git(&copy, &["config", "filter.demo.smudge", "echo filtered"]);
        let file = || std::fs::read_to_string(copy.join("file")).unwrap();
        std::fs::remove_file(copy.join("file")).unwrap();
        git(&copy, &["checkout", "-q", "HEAD", "--", "file"]);
        assert_eq!(file().trim(), "stored");

        allow_git_code(&copy).unwrap();
        assert_eq!(file().trim(), "filtered");
        assert_eq!(
            git_stdout(&copy, ["config", "--local", "core.hooksPath"]),
            None
        );
    }
}
