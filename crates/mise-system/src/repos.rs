//! Git-backed repo checkouts for `[bootstrap.repos]`.
//!
//! Entries are keyed by target path:
//!
//! ```toml
//! [bootstrap.repos]
//! "~/src/dotfiles" = { url = "git@github.com:jdx/dotfiles.git", ref = "main" }
//! ```
//!
//! Repos are applied only during explicit bootstrap commands. Existing repos
//! are updated only when the worktree is clean and the configured origin
//! matches. Origins are compared transport-agnostically for common network
//! forms, so an ssh origin matches its https equivalent.

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use jdx_err::{Result, WrapErr, bail, err};
use url::Url;

pub use mise_config::repos::RepoTomlConfig;
use mise_util::file;
use mise_util::git::peel_to_commit;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RepoRequest {
    pub path_raw: String,
    pub path: PathBuf,
    pub url: String,
    pub git_ref: Option<String>,
    /// `git clone --filter=<spec>`; only applies to the first clone.
    pub filter: Option<String>,
    /// `git clone --depth <n>`; only applies to the first clone.
    pub depth: Option<u32>,
    /// `git clone --recurse-submodules`; only applies to the first clone.
    pub submodules: bool,
    /// `git clone --bare`: the path is the repository, with no working tree.
    pub bare: bool,
    /// `git clone --config=<key=value>` for each entry; only applies to the
    /// first clone.
    pub config: Vec<String>,
    /// A git failure while cloning or updating warns instead of failing.
    pub optional: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepoState {
    Current,
    Missing,
    Differs,
    Dirty,
    Conflict(String),
}

impl RepoState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::Missing => "missing",
            Self::Differs => "differs",
            Self::Dirty => "dirty",
            Self::Conflict(_) => "conflict",
        }
    }

    pub fn is_current(&self) -> bool {
        matches!(self, Self::Current)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoStatus {
    pub request: RepoRequest,
    pub origin: Option<String>,
    pub current_ref: Option<String>,
    pub current_sha: Option<String>,
    pub state: RepoState,
}

impl RepoRequest {
    pub(crate) fn from_toml(
        path_raw: String,
        config: RepoTomlConfig,
        project_root: Option<&Path>,
    ) -> Result<Self> {
        if path_raw.starts_with('~') && !path_raw.starts_with("~/") {
            bail!(
                "repo path `{path_raw}` cannot start with `~`; use `~/` for a home-relative path"
            );
        }
        let path = file::replace_path(&path_raw);
        let path = if path.is_absolute() {
            path
        } else {
            let Some(root) = project_root else {
                bail!(
                    "relative repo paths are only allowed in a project config; use an absolute path or a `~/` path"
                );
            };
            if path.components().any(|component| {
                matches!(
                    component,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )
            }) {
                bail!(
                    "relative repo path `{path_raw}` must stay within the project root (no `..` or absolute segments)"
                );
            }
            if !path
                .components()
                .any(|component| matches!(component, Component::Normal(_)))
            {
                bail!(
                    "relative repo path `{path_raw}` must name a directory inside the project root"
                );
            }
            // Join only the Normal segments so `./foobar` resolves to
            // `<root>/foobar` rather than `<root>/./foobar` — a `.` component
            // survives `Path::join` and leaks into every displayed path.
            let mut resolved = root.to_path_buf();
            for component in path.components() {
                if let Component::Normal(segment) = component {
                    resolved.push(segment);
                }
            }
            resolved
        };
        let Some(url) = config.url.map(|s| s.trim().to_string()) else {
            bail!("must set `url`");
        };
        if url.is_empty() {
            bail!("must set a non-empty `url`");
        }
        if url.starts_with('-') {
            bail!("`url` must not start with `-`");
        }
        let git_ref = config.git_ref.map(|s| s.trim().to_string());
        let git_ref = match git_ref {
            Some(git_ref) if git_ref.is_empty() => bail!("`ref` must not be empty"),
            Some(git_ref) if git_ref.starts_with('-') => bail!("`ref` must not start with `-`"),
            other => other,
        };
        let filter = config.filter.map(|s| s.trim().to_string());
        let filter = match filter {
            Some(filter) if filter.is_empty() => bail!("`filter` must not be empty"),
            Some(filter) if filter.starts_with('-') => bail!("`filter` must not start with `-`"),
            other => other,
        };
        if config.depth == Some(0) {
            bail!("`depth` must be at least 1");
        }
        if config.depth.is_some()
            && git_ref
                .as_deref()
                .is_some_and(|git_ref| !can_clone_with_ref(git_ref))
        {
            bail!("`depth` cannot be combined with a commit SHA or `refs/` `ref`");
        }
        let bare = config.bare.unwrap_or(false);
        let submodules = config.submodules.unwrap_or(false);
        if bare && git_ref.is_some() {
            bail!(
                "`ref` cannot be combined with `bare`: a bare repository has no checkout to move"
            );
        }
        if bare && submodules {
            bail!("`submodules` cannot be combined with `bare`: a bare repository has no checkout");
        }
        let git_config = config
            .config
            .unwrap_or_default()
            .into_iter()
            .map(|entry| match entry.split_once('=') {
                // the value goes to git as written: its spaces can matter,
                // as at the end of a `pretty.*` format
                Some((key, value)) if !key.trim().is_empty() => {
                    Ok(format!("{}={value}", key.trim()))
                }
                _ => bail!("`config` entry `{entry}` must be `key=value`"),
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            path_raw,
            path,
            url,
            git_ref,
            filter,
            depth: config.depth,
            submodules,
            bare,
            config: git_config,
            optional: config.optional.unwrap_or(false),
        })
    }
}

impl std::fmt::Display for RepoRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", file::display_path(&self.path))
    }
}

pub async fn status(requests: &[RepoRequest]) -> Result<Vec<RepoStatus>> {
    mise_util::parallel::parallel(requests.to_vec(), |request| async move {
        tokio::task::spawn_blocking(move || status_one(&request)).await?
    })
    .await
}

pub fn preflight_statuses(statuses: &[RepoStatus]) -> Result<()> {
    for status in statuses {
        match &status.state {
            RepoState::Dirty => {
                bail!(
                    "repos: {} has local changes; commit, stash, or clean them before bootstrap",
                    status.request
                );
            }
            RepoState::Conflict(reason) => {
                bail!("repos: {}: {reason}", status.request);
            }
            RepoState::Current | RepoState::Missing | RepoState::Differs => {}
        }
    }
    Ok(())
}

/// Apply statuses previously validated with [`preflight_statuses`].
///
/// Returns the paths of optional repos that git could not clone or update.
pub fn apply_statuses(statuses: &[RepoStatus], dry_run: bool) -> Result<Vec<PathBuf>> {
    let mut skipped = vec![];
    for status in statuses {
        let request = &status.request;
        match &status.state {
            RepoState::Current => {
                info!("repos: {request} already current");
            }
            RepoState::Missing => {
                skip_if_optional(request, &mut skipped, clone_repo(request, dry_run))?
            }
            RepoState::Differs => {
                skip_if_optional(request, &mut skipped, update_repo(request, dry_run))?
            }
            RepoState::Dirty | RepoState::Conflict(_) => unreachable!("preflighted above"),
        }
    }
    Ok(skipped)
}

/// Update statuses previously validated with [`preflight_statuses`].
///
/// Returns the paths of optional repos that git could not clone or update.
pub fn update_statuses(statuses: &[RepoStatus], dry_run: bool) -> Result<Vec<PathBuf>> {
    let mut skipped = vec![];
    for status in statuses {
        let request = &status.request;
        let result = match &status.state {
            RepoState::Missing => clone_repo(request, dry_run),
            // a Differs repo without a ref is an unfinished clone: update it
            // like any unpinned repo, then finish its submodules at the new
            // commit and clear its mark
            RepoState::Differs if request.git_ref.is_none() => {
                update_unpinned_repo(request, dry_run).and_then(|()| update_repo(request, dry_run))
            }
            RepoState::Differs => update_repo(request, dry_run),
            RepoState::Current if request.git_ref.is_none() => {
                update_unpinned_repo(request, dry_run)
            }
            RepoState::Current => {
                info!("repos: {request} already current");
                Ok(())
            }
            RepoState::Dirty | RepoState::Conflict(_) => unreachable!("preflighted above"),
        };
        skip_if_optional(request, &mut skipped, result)?;
    }
    Ok(skipped)
}

/// Turns a git failure of an optional repo into a warning, so the run goes on
/// and a later one tries again. Other errors, such as a checkout that gained
/// local changes, still stop the run.
fn skip_if_optional(
    request: &RepoRequest,
    skipped: &mut Vec<PathBuf>,
    result: Result<()>,
) -> Result<()> {
    match result {
        Err(err) if request.optional && err.downcast_ref::<GitFailure>().is_some() => {
            // local changes stop the run even when git failed on something
            // else first, such as a fetch
            if request.path.join(".git").exists() {
                match is_clean(&request.path) {
                    Ok(true) => {}
                    Ok(false) => bail!(
                        "{err:#}; repos: {request} has local changes; commit, stash, or clean them before bootstrap"
                    ),
                    Err(clean) => {
                        bail!("{err:#}; and checking {request} for local changes failed: {clean:#}")
                    }
                }
            }
            warn!("repos: {request}: {err:#}; skipping it because it is optional");
            skipped.push(request.path.clone());
            Ok(())
        }
        result => result,
    }
}

pub async fn exec(
    requests: &[RepoRequest],
    command: &[String],
    dry_run: bool,
    continue_on_error: bool,
) -> Result<()> {
    let Some((program, args)) = command.split_first() else {
        bail!("repos: command is required");
    };
    let statuses = status(requests).await?;
    let mut failures = vec![];
    for status in statuses {
        match &status.state {
            RepoState::Missing => {
                warn!("repos: {}: missing, skipping", status.request);
                continue;
            }
            RepoState::Conflict(reason) => {
                warn!("repos: {}: {reason}, skipping", status.request);
                continue;
            }
            RepoState::Current | RepoState::Differs | RepoState::Dirty => {}
        }

        miseprintln!("repo: {}", status.request);
        if dry_run {
            let mut parts = vec!["cd".to_string(), status.request.path.display().to_string()];
            parts.push("&&".to_string());
            parts.extend(command.iter().cloned());
            miseprintln!("{}", shell_words::join(parts));
            continue;
        }

        debug!(
            "$ (cd {} && {})",
            status.request,
            shell_words::join(command)
        );
        let mut cmd = Command::new(program);
        cmd.args(args).current_dir(&status.request.path);
        // the command runs in this repository, so git must not follow one
        // that an inherited GIT_DIR names, as in a git hook
        for var in GIT_LOCATION_VARS {
            cmd.env_remove(var);
        }
        if status.request.bare {
            // as `bare_git` does, so git finds the declared bare repository
            // under `safe.bareRepository=explicit` and still checks its owner
            let params = std::env::var_os("GIT_CONFIG_PARAMETERS");
            cmd.env(
                "GIT_CONFIG_PARAMETERS",
                allow_bare_repository_params(params),
            );
        }
        let result = cmd.status();
        let failed = match result {
            Ok(exit) => !exit.success(),
            Err(err) => {
                warn!("repos: {}: command failed to start: {err}", status.request);
                true
            }
        };
        if failed {
            failures.push(status.request.to_string());
            if !continue_on_error {
                bail!("repos: command failed in {}", status.request);
            }
        }
    }
    if !failures.is_empty() {
        bail!("repos: command failed in {}", failures.join(", "));
    }
    Ok(())
}

fn status_one(request: &RepoRequest) -> Result<RepoStatus> {
    // `.git` is the first thing a clone creates, so its parent walk covers
    // every component of the checkout path, the last one included
    if let Some(reason) = untrusted_checkout_path(request)? {
        return Ok(conflict_status(request, reason));
    }
    if !request.path.exists() {
        return Ok(missing_status(request));
    }
    if !request.path.is_dir() {
        return Ok(conflict_status(
            request,
            "path exists and is not a directory".to_string(),
        ));
    }
    if request.bare {
        return bare_status(request);
    }
    if !is_git_repo(&request.path) {
        if git_refuses_owner(git_at(&request.path)) {
            return Ok(conflict_status(
                request,
                "git refuses a repository that another user owns; see git's safe.directory setting"
                    .to_string(),
            ));
        }
        if is_dir_empty(&request.path)? {
            return Ok(missing_status(request));
        }
        if is_bare_repo(&request.path) {
            return Ok(conflict_status(
                request,
                "path is a bare repository; set `bare = true` to manage it".to_string(),
            ));
        }
        return Ok(conflict_status(
            request,
            "path exists and is not a git repository".to_string(),
        ));
    }

    let origin = git_output(&request.path, &["config", "--get", "remote.origin.url"]).ok();
    if !origin_matches_config(origin.as_deref(), &request.url) {
        return Ok(RepoStatus {
            request: request.clone(),
            origin,
            current_ref: current_ref(&request.path).ok(),
            current_sha: current_sha(&request.path).ok(),
            state: RepoState::Conflict("origin does not match configured url".to_string()),
        });
    }

    let current_ref = current_ref(&request.path).ok();
    let current_sha = current_sha(&request.path).ok();
    if !is_clean(&request.path)? {
        return Ok(RepoStatus {
            request: request.clone(),
            origin,
            current_ref,
            current_sha,
            state: RepoState::Dirty,
        });
    }

    let state = match &request.git_ref {
        _ if unfinished_clone_marker(&request.path).exists() => RepoState::Differs,
        None => RepoState::Current,
        Some(git_ref) => {
            if ref_is_current(
                &request.path,
                git_ref,
                current_ref.as_deref(),
                current_sha.as_deref(),
            ) {
                RepoState::Current
            } else {
                RepoState::Differs
            }
        }
    };
    Ok(RepoStatus {
        request: request.clone(),
        origin,
        current_ref,
        current_sha,
        state,
    })
}

/// The status of a `bare = true` repository, whose path exists and is a
/// directory. With no working tree and no `ref`, one whose origin matches is
/// current.
fn bare_status(request: &RepoRequest) -> Result<RepoStatus> {
    if !is_bare_repo(&request.path) {
        // an empty directory is no repository, whoever owns one above it
        if is_dir_empty(&request.path)? {
            return Ok(missing_status(request));
        }
        if git_refuses_owner(bare_git(&request.path)) {
            return Ok(conflict_status(
                request,
                "git refuses a repository that another user owns; see git's safe.directory setting"
                    .to_string(),
            ));
        }
        let reason = if is_git_repo(&request.path) {
            "path is a checkout with a working tree, not a bare repository"
        } else {
            "path exists and is not a bare git repository"
        };
        return Ok(conflict_status(request, reason.to_string()));
    }
    let path = &request.path;
    let origin = bare_git_output(path, &["config", "--get", "remote.origin.url"]).ok();
    let state = if bare_unfinished_clone_marker(path).exists() {
        RepoState::Conflict(
            "an earlier bare clone into this path did not finish; delete it and apply again"
                .to_string(),
        )
    } else if origin_matches_config(origin.as_deref(), &request.url) {
        RepoState::Current
    } else {
        RepoState::Conflict("origin does not match configured url".to_string())
    };
    Ok(RepoStatus {
        request: request.clone(),
        origin,
        current_ref: bare_git_output(path, &["rev-parse", "--abbrev-ref", "HEAD"]).ok(),
        current_sha: bare_git_output(path, &["rev-parse", "HEAD"]).ok(),
        state,
    })
}

fn missing_status(request: &RepoRequest) -> RepoStatus {
    RepoStatus {
        request: request.clone(),
        origin: None,
        current_ref: None,
        current_sha: None,
        state: RepoState::Missing,
    }
}

fn conflict_status(request: &RepoRequest, reason: String) -> RepoStatus {
    RepoStatus {
        request: request.clone(),
        origin: None,
        current_ref: None,
        current_sha: None,
        state: RepoState::Conflict(reason),
    }
}

fn clone_repo(request: &RepoRequest, dry_run: bool) -> Result<()> {
    if dry_run {
        miseprintln!("{}", shell_words::join(clone_command_parts(request)));
        if let Some(git_ref) = checkout_after_clone_ref(request) {
            print_git_command(&request.path, &["checkout", checkout_ref_for(git_ref)])?;
            if request.submodules {
                let args = submodule_update_args(request);
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                print_git_command(&request.path, &args)?;
            }
        }
        return Ok(());
    }

    refuse_untrusted_checkout_path(request)?;
    if let Some(parent) = request.path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // git refuses a path that is not empty, so a `.git` there after a failed
    // clone is one this clone made
    let had_git_dir = request.path.join(".git").exists();
    let had_bare_repo = request.bare && is_bare_repo(&request.path);
    let mut cmd = git_command();
    for arg in clone_command_parts(request).into_iter().skip(1) {
        cmd.arg(arg);
    }
    let Err(err) = run_command(&mut cmd).and_then(|()| finish_clone(request)) else {
        return Ok(());
    };
    if !had_git_dir && request.path.join(".git").is_dir() {
        // A clone that fails partway, for example on a submodule, leaves a
        // checkout that looks current. Mark it, so the next run finishes it.
        if let Err(mark) = std::fs::write(unfinished_clone_marker(&request.path), "") {
            // not a GitFailure: without the mark, the next run would take the
            // partial checkout for a finished one
            bail!("{err:#}; and marking {request} as unfinished failed: {mark}");
        }
    }
    // git deletes a bare clone that fails, unless it is killed before it
    // can; what is left then would look current
    if request.bare
        && !had_bare_repo
        && is_bare_repo(&request.path)
        && let Err(mark) = std::fs::write(bare_unfinished_clone_marker(&request.path), "")
    {
        bail!("{err:#}; and marking {request} as unfinished failed: {mark}");
    }
    Err(err)
}

/// Marks a bare clone that git left behind after it failed. Status reports
/// it as a conflict: nothing in it can be trusted to be complete.
fn bare_unfinished_clone_marker(path: &Path) -> PathBuf {
    path.join("mise-unfinished-clone")
}

/// Marks a checkout whose clone failed after git created it; status reports
/// it as differing, and applying or updating it finishes the clone.
fn unfinished_clone_marker(path: &Path) -> PathBuf {
    path.join(".git").join("mise-unfinished-clone")
}

/// The steps after `git clone`: check out a ref the clone could not, and
/// bring submodules to it.
fn finish_clone(request: &RepoRequest) -> Result<()> {
    if let Some(git_ref) = checkout_after_clone_ref(request) {
        // Not a GitFailure: the checkout is left on the remote's default
        // branch, and later steps such as dotfiles must not run against it
        // as if it were `ref`, even for an optional repo.
        git_run(&request.path, &["checkout", checkout_ref_for(git_ref)]).map_err(|err| {
            err!("{err:#}; {request} was cloned but is not at {git_ref} yet, so the run stops")
        })?;
        if request.submodules {
            let args = submodule_update_args(request);
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            git_run(&request.path, &args)?;
        }
    }
    Ok(())
}

/// Moves submodules to the commit a post-clone checkout selected, filtering
/// any submodule that checkout introduces like the initial clone.
fn submodule_update_args(request: &RepoRequest) -> Vec<String> {
    let mut args = ["submodule", "update", "--init", "--recursive"]
        .map(String::from)
        .to_vec();
    if let Some(filter) = &request.filter {
        args.push(format!("--filter={filter}"));
    }
    args
}

fn update_repo(request: &RepoRequest, dry_run: bool) -> Result<()> {
    // An unfinished clone goes through the same update as any checkout, with
    // its local-change checks and its rollback, then gets its submodules.
    let unfinished = unfinished_clone_marker(&request.path).exists();
    if let Some(git_ref) = &request.git_ref {
        if let Err(err) = update_to_ref(request, git_ref, dry_run) {
            // Not a GitFailure while the unfinished clone is not at `ref`: it
            // is still on the remote's default branch, and later steps must
            // not use it as `ref`, even for an optional repo.
            if unfinished && !dry_run && !checkout_is_at(&request.path, git_ref) {
                bail!(
                    "{err:#}; {request} was cloned but is not at {git_ref} yet, so the run stops"
                );
            }
            return Err(err);
        }
    } else if unfinished && !dry_run {
        refuse_untrusted_checkout_path(request)?;
        if !is_clean(&request.path)? {
            bail!(
                "repos: {} has local changes; commit, stash, or clean them before bootstrap",
                request
            );
        }
    }
    if !unfinished {
        return Ok(());
    }
    if request.submodules {
        let args = submodule_update_args(request);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        if dry_run {
            return print_git_command(&request.path, &args);
        }
        git_run(&request.path, &args)?;
    }
    if !dry_run {
        std::fs::remove_file(unfinished_clone_marker(&request.path)).wrap_err_with(|| {
            format!("repos: {request}: could not clear the unfinished-clone mark")
        })?;
    }
    Ok(())
}

fn update_to_ref(request: &RepoRequest, git_ref: &str, dry_run: bool) -> Result<()> {
    if dry_run {
        print_git_command(&request.path, &["fetch", "--prune", "--tags", "origin"])?;
        print_git_command(&request.path, &["checkout", checkout_ref_for(git_ref)])?;
        if should_pull_after_checkout(&request.path, git_ref) {
            print_git_command(
                &request.path,
                &["pull", "--ff-only", "origin", pull_ref_for(git_ref)],
            )?;
        }
        return Ok(());
    }
    refuse_untrusted_checkout_path(request)?;
    if !is_clean(&request.path)? {
        bail!(
            "repos: {} has local changes; commit, stash, or clean them before bootstrap",
            request
        );
    }
    git_run(&request.path, &["fetch", "--prune", "--tags", "origin"])?;
    // the fetch can take a while; local changes made meanwhile must stop the
    // run, not show up as a failed checkout that an optional repo skips
    if !is_clean(&request.path)? {
        bail!(
            "repos: {} has local changes; commit, stash, or clean them before bootstrap",
            request
        );
    }
    // read after the fetch, so a commit made while it ran is where a failed
    // update returns to, not lost by returning to an older one
    let original = checkout_position(request)?;
    let result = git_run(&request.path, &["checkout", checkout_ref_for(git_ref)]).and_then(|()| {
        if should_pull_after_checkout(&request.path, git_ref) {
            git_run(
                &request.path,
                &["pull", "--ff-only", "origin", pull_ref_for(git_ref)],
            )
        } else {
            Ok(())
        }
    });
    match result {
        Ok(()) => Ok(()),
        Err(err) => Err(return_to_position(request, original, err)),
    }
}

/// Returns a checkout whose update failed to where it was, so it is left as
/// it was, and gives back the update's error. When that is not possible the
/// error is not a GitFailure: an optional repo left on the new ref must not
/// be skipped as if nothing changed.
fn return_to_position(
    request: &RepoRequest,
    original: Option<Vec<String>>,
    err: jdx_err::Report,
) -> jdx_err::Report {
    let Some(original) = original else {
        return err!("{err:#}; {request} had no commits, so it cannot be returned to where it was");
    };
    // returning would carry local changes made meanwhile onto the old ref
    match is_clean(&request.path) {
        Ok(true) => {}
        Ok(false) => {
            return err!(
                "{err:#}; repos: {request} has local changes; commit, stash, or clean them before bootstrap"
            );
        }
        Err(clean) => {
            return err!("{err:#}; and checking {request} for local changes failed: {clean:#}");
        }
    }
    let original: Vec<&str> = original.iter().map(String::as_str).collect();
    if let Err(restore) = git_run(&request.path, &original) {
        return err!("{err:#}; and returning {request} to where it was failed: {restore:#}");
    }
    err
}

/// Whether the checkout's `HEAD` is the commit `git_ref` names locally.
fn checkout_is_at(path: &Path, git_ref: &str) -> bool {
    let target = peel_to_commit(checkout_ref_for(git_ref));
    match (
        git_output(path, &["rev-parse", "-q", "--verify", "HEAD^0"]),
        git_output(path, &["rev-parse", "-q", "--verify", &target]),
    ) {
        (Ok(head), Ok(target)) => head == target,
        _ => false,
    }
}

/// The `git` arguments that return a checkout to its current branch and
/// commit, or `None` for a checkout with no commits yet. Its errors are not
/// GitFailures: an update that cannot tell where to return to must stop the
/// run, even for an optional repo.
fn checkout_position(request: &RepoRequest) -> Result<Option<Vec<String>>> {
    read_checkout_position(request)
        .map_err(|err| err!("repos: {request}: could not read where the checkout is: {err:#}"))
}

fn read_checkout_position(request: &RepoRequest) -> Result<Option<Vec<String>>> {
    let path = &request.path;
    let sha = match git_output(path, &["rev-parse", "-q", "--verify", "HEAD^0"]) {
        Ok(sha) => sha,
        // a checkout whose local branches have no commits, such as a clone
        // of an empty remote; any other HEAD that cannot be read stops the
        // update
        Err(_)
            if git_success(path, &["symbolic-ref", "-q", "HEAD"])?
                && git_output(path, &["rev-list", "-n", "1", "--branches"])?.is_empty() =>
        {
            return Ok(None);
        }
        Err(err) => return Err(err),
    };
    // `-B` also moves the branch back, in case a failed pull had advanced it
    Ok(Some(match current_ref(path)? {
        branch if branch != "HEAD" => {
            vec!["checkout".into(), "-q".into(), "-B".into(), branch, sha]
        }
        _ => vec!["checkout".into(), "-q".into(), "--detach".into(), sha],
    }))
}

fn update_unpinned_repo(request: &RepoRequest, dry_run: bool) -> Result<()> {
    if !dry_run {
        refuse_untrusted_checkout_path(request)?;
    }
    if request.bare {
        return update_bare_repo(request, dry_run);
    }
    if !is_clean(&request.path)? {
        bail!(
            "repos: {} has local changes; commit, stash, or clean them before bootstrap",
            request
        );
    }
    let branch = current_ref(&request.path)?;
    if dry_run {
        print_git_command(&request.path, &["fetch", "--prune", "--tags", "origin"])?;
    } else {
        git_run(&request.path, &["fetch", "--prune", "--tags", "origin"])?;
    }
    if branch == "HEAD" {
        warn!("repos: {} has detached HEAD, skipping", request);
        return Ok(());
    }
    if dry_run {
        print_git_command(&request.path, &["pull", "--ff-only", "origin", &branch])?;
        return Ok(());
    }
    if !is_clean(&request.path)? {
        bail!(
            "repos: {} has local changes; commit, stash, or clean them before bootstrap",
            request
        );
    }
    let original = checkout_position(request)?;
    git_run(&request.path, &["pull", "--ff-only", "origin", &branch])
        .map_err(|err| return_to_position(request, original, err))
}

/// A bare repository has no branch to fast-forward: fetching updates the
/// refs its fetch refspecs name, such as `refs/remotes/origin/*` after
/// `config = "remote.origin.fetch=+refs/heads/*:refs/remotes/origin/*"`. A
/// bare clone has no refspec of its own, so without one the fetch moves no
/// ref and local branches, which worktrees may have checked out, stay put.
fn update_bare_repo(request: &RepoRequest, dry_run: bool) -> Result<()> {
    let mut cmd = bare_git(&request.path);
    cmd.args(["fetch", "--prune", "--tags", "origin"]);
    if dry_run {
        miseprintln!("{}", describe_command(&cmd));
        return Ok(());
    }
    run_command(&mut cmd)
}

fn ref_is_current(
    path: &Path,
    git_ref: &str,
    current_ref: Option<&str>,
    current_sha: Option<&str>,
) -> bool {
    if current_ref == Some(git_ref) {
        return remote_ref_matches_head(path, git_ref, current_sha).unwrap_or(false);
    }
    if current_sha.is_some_and(|sha| sha == git_ref) {
        return true;
    }
    if let (Some(sha), Ok(local_sha)) = (current_sha, local_ref_sha(path, git_ref))
        && sha == local_sha
    {
        return remote_ref_matches_head(path, git_ref, current_sha).unwrap_or(false);
    }
    false
}

fn remote_ref_matches_head(path: &Path, git_ref: &str, current_sha: Option<&str>) -> Result<bool> {
    let Some(current_sha) = current_sha else {
        return Ok(false);
    };
    match remote_ref_sha(path, git_ref)? {
        Some(remote_sha) => Ok(remote_sha == current_sha),
        None => Ok(false),
    }
}

fn origin_matches_config(origin: Option<&str>, config_url: &str) -> bool {
    let Some(origin) = origin else {
        return false;
    };
    if origin == config_url || normalize_remote_url(origin) == normalize_remote_url(config_url) {
        return true;
    }
    match (repo_identity(origin), repo_identity(config_url)) {
        (Some(origin), Some(config)) => origin == config,
        _ => false,
    }
}

/// What names the repository at `origin` whichever transport and credentials
/// reach it. `None` for a relative path, which names another one elsewhere.
pub(crate) fn origin_identity(origin: &str) -> Option<String> {
    let url = mise_util::redactions::strip_url_credentials(origin.trim());
    let absolute = url.contains("://")
        || url.starts_with(['/', '~'])
        || url.starts_with(r"\\")
        || is_scp_like_url(&url)
        || is_windows_absolute_path(&url);
    absolute.then(|| {
        repo_identity(&url)
            .or_else(|| repo_identity(origin))
            .unwrap_or_else(|| normalize_remote_url(&url))
    })
}

/// Reduces a network remote URL to a host/path identity so the same repo is
/// recognized across transports — exactly the forms agreed in #10997:
/// `git@host:path`, `ssh://git@host/path`, and `https://host/path` compare
/// equal. Everything else keeps exact matching: `http://` and `git://` stay
/// distinct so an insecure transport is never silently preserved as
/// equivalent to a configured https url; ssh forms without a user are not
/// normalized (git resolves an omitted ssh user to the current login user,
/// not `git`); URLs carrying a query or fragment, local paths, `file://`
/// URLs, and unrecognized syntax return `None`. Explicit ports and non-`git`
/// users stay part of the identity since they can address different
/// repositories.
fn repo_identity(url: &str) -> Option<String> {
    let url = normalize_remote_url(url);
    if let Some((scheme, _)) = url.split_once("://") {
        let scheme = scheme.to_ascii_lowercase();
        if !matches!(scheme.as_str(), "ssh" | "https") {
            return None;
        }
        let url = Url::parse(&url).ok()?;
        if url.query().is_some() || url.fragment().is_some() {
            return None;
        }
        // https userinfo is credential material, not repository identity — it
        // must not occupy the same identity slot as an ssh user. ssh needs an
        // explicit user (an omitted one means the login user, not `git`).
        match scheme.as_str() {
            "https" if !url.username().is_empty() || url.password().is_some() => return None,
            "ssh" if url.username().is_empty() => return None,
            _ => {}
        }
        let host = url.host_str()?.to_string();
        repo_identity_parts(url.username(), &host, url.port(), url.path())
    } else if is_scp_like_url(&url) {
        let (authority, path) = url.split_once(':')?;
        if authority.contains(['[', ']']) {
            return None;
        }
        // scp-like syntax is always ssh: no user means the login user, so
        // only explicit-user forms participate in identity comparison.
        let (user, host) = authority.rsplit_once('@')?;
        if user.is_empty() {
            return None;
        }
        repo_identity_parts(user, host, None, path)
    } else {
        None
    }
}

fn repo_identity_parts(user: &str, host: &str, port: Option<u16>, path: &str) -> Option<String> {
    let path = path.trim_matches('/');
    if host.is_empty() || path.is_empty() {
        return None;
    }
    // the conventional `git` ssh user is transport metadata on forges
    let user = match user {
        "" | "git" => String::new(),
        user => format!("{user}@"),
    };
    let host = host.to_ascii_lowercase();
    let port = port.map(|port| format!(":{port}")).unwrap_or_default();
    Some(format!("{user}{host}{port}/{path}"))
}

fn normalize_remote_url(url: &str) -> String {
    let mut url = url.trim().trim_end_matches('/').to_string();
    if should_strip_git_suffix(&url) && url.ends_with(".git") {
        url.truncate(url.len() - 4);
    }
    url
}

fn should_strip_git_suffix(url: &str) -> bool {
    if url.starts_with("file://")
        || url.starts_with('/')
        || url.starts_with("./")
        || url.starts_with("../")
        || is_windows_absolute_path(url)
    {
        return false;
    }
    url.contains("://") || is_scp_like_url(url)
}

fn is_scp_like_url(url: &str) -> bool {
    if url.contains("://") || is_windows_absolute_path(url) {
        return false;
    }
    let Some(colon) = url.find(':') else {
        return false;
    };
    url.find('/').is_none_or(|slash| colon < slash)
}

fn is_windows_absolute_path(url: &str) -> bool {
    let bytes = url.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
}

fn clone_command_parts(request: &RepoRequest) -> Vec<String> {
    let mut parts = vec!["git".to_string(), "clone".to_string()];
    if request.bare {
        parts.push("--bare".to_string());
    }
    // one argument each, so an entry is never read as an option
    for entry in &request.config {
        parts.push(format!("--config={entry}"));
    }
    if let Some(git_ref) = clone_with_ref(request) {
        parts.push("--branch".to_string());
        parts.push(git_ref.to_string());
    }
    if let Some(filter) = &request.filter {
        parts.push(format!("--filter={filter}"));
    }
    if let Some(depth) = request.depth {
        parts.push("--depth".to_string());
        parts.push(depth.to_string());
        // `--depth` implies `--single-branch`, which would make a later `ref`
        // change fail because the new branch was never fetched.
        parts.push("--no-single-branch".to_string());
    }
    // A ref checked out after the clone gets its submodules from the update
    // that follows the checkout, so the default branch's never block it.
    if request.submodules && checkout_after_clone_ref(request).is_none() {
        parts.push("--recurse-submodules".to_string());
        if request.filter.is_some() {
            parts.push("--also-filter-submodules".to_string());
        }
    }
    parts.push(request.url.clone());
    parts.push(request.path.display().to_string());
    parts
}

fn clone_with_ref(request: &RepoRequest) -> Option<&str> {
    request
        .git_ref
        .as_deref()
        .filter(|git_ref| can_clone_with_ref(git_ref))
}

fn checkout_after_clone_ref(request: &RepoRequest) -> Option<&str> {
    let clone_ref = clone_with_ref(request);
    request
        .git_ref
        .as_deref()
        .filter(|git_ref| Some(*git_ref) != clone_ref)
}

fn can_clone_with_ref(git_ref: &str) -> bool {
    !is_full_sha(git_ref) && !git_ref.starts_with("refs/")
}

fn is_full_sha(git_ref: &str) -> bool {
    matches!(git_ref.len(), 40 | 64) && git_ref.chars().all(|c| c.is_ascii_hexdigit())
}

/// Whether `path` is itself a bare repository, not a directory inside one.
fn is_bare_repo(path: &Path) -> bool {
    match bare_git_output(
        path,
        &["rev-parse", "--is-bare-repository", "--absolute-git-dir"],
    ) {
        Ok(out) => {
            let mut lines = out.lines();
            lines.next() == Some("true")
                && lines
                    .next()
                    .is_some_and(|git_dir| paths_equal(path, Path::new(git_dir)))
        }
        Err(_) => false,
    }
}

/// `git -c safe.bareRepository=all -C <path>`, for a declared bare
/// repository. Under `safe.bareRepository=explicit` git finds a bare
/// repository only when it is named with `--git-dir`, which also skips its
/// ownership check; `-C` keeps that check, and the setting on the command
/// line lets git find the repository the config declares.
///
/// Inherited variables such as `GIT_DIR`, as in a git hook, would point git
/// at another repository whatever `-C` says, so [`GIT_LOCATION_VARS`] are
/// cleared.
fn bare_git(path: &Path) -> Command {
    let mut cmd = git_command();
    for var in GIT_LOCATION_VARS {
        cmd.env_remove(var);
    }
    cmd.args(["-c", "safe.bareRepository=all", "-C"]).arg(path);
    cmd
}

/// The variables that tie git to one repository, such as the one a git hook
/// runs in, whatever its working directory or `-C` says: the list
/// `git rev-parse --local-env-vars` prints, which git itself clears before it
/// works in a submodule. `GIT_CONFIG_PARAMETERS` and `GIT_CONFIG_COUNT` are
/// left out: they carry config the user set, such as `safe.directory`, not a
/// repository.
const GIT_LOCATION_VARS: [&str; 13] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_OBJECT_DIRECTORY",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_GRAFT_FILE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
    "GIT_COMMON_DIR",
];

/// `GIT_CONFIG_PARAMETERS`, where git keeps `-c` settings, with
/// `safe.bareRepository=all` added after the inherited ones. Git reads that
/// variable after `GIT_CONFIG_COUNT`, and a later entry wins, so the
/// allowance beats an inherited `explicit` while the other settings stay.
fn allow_bare_repository_params(inherited: Option<OsString>) -> OsString {
    let mut params = inherited.unwrap_or_default();
    if !params.is_empty() {
        params.push(" ");
    }
    params.push("'safe.bareRepository'='all'");
    params
}

fn bare_git_output(path: &Path, args: &[&str]) -> Result<String> {
    let mut cmd = bare_git(path);
    cmd.args(args);
    command_output(cmd)
}

fn is_git_repo(path: &Path) -> bool {
    let Ok(top_level) = git_output(path, &["rev-parse", "--show-toplevel"]) else {
        return false;
    };
    paths_equal(path, Path::new(&top_level))
}

/// Why root must not clone into or update the checkout, if its path crosses
/// a symlink another user could have planted. Status, apply and update all
/// ask this first; the prompt runs between that and the change, so the
/// change asks again.
fn untrusted_checkout_path(request: &RepoRequest) -> Result<Option<String>> {
    crate::managed_files::untrusted_parent_as_root(&request.path.join(".git"))
}

fn refuse_untrusted_checkout_path(request: &RepoRequest) -> Result<()> {
    if let Some(reason) = untrusted_checkout_path(request)? {
        bail!("repos: refusing to change {request}: {reason}");
    }
    Ok(())
}

/// git's ownership check refuses a repository another user owns, so mise does
/// not run git there: that repository's `.git/config` can name commands git runs.
fn git_refuses_owner(mut git: Command) -> bool {
    git.args(["rev-parse", "--git-dir"])
        .output()
        .is_ok_and(|output| {
            !output.status.success()
                && String::from_utf8_lossy(&output.stderr).contains("safe.directory")
        })
}

fn paths_equal(left: &Path, right: &Path) -> bool {
    let left = std::fs::canonicalize(left).unwrap_or_else(|_| left.to_path_buf());
    let right = std::fs::canonicalize(right).unwrap_or_else(|_| right.to_path_buf());
    left == right
}

fn is_dir_empty(path: &Path) -> Result<bool> {
    Ok(std::fs::read_dir(path)?.next().is_none())
}

fn is_clean(path: &Path) -> Result<bool> {
    if !unfinished_clone_marker(path).exists() {
        return Ok(git_output(path, &["status", "--porcelain=v1"])?.is_empty());
    }
    // An unfinished clone's submodules are what finishing it brings up to
    // date, so a submodule at another commit than recorded, as after a pull
    // moved it, does not count. Edits and untracked files inside one do.
    // `--ignore-submodules=none` overrides an `ignore` setting in
    // `.gitmodules` or the config, which would hide those edits
    Ok(git_output(
        path,
        &["status", "--porcelain=v2", "--ignore-submodules=none"],
    )?
    .lines()
    .all(is_moved_submodule))
}

/// A `git status --porcelain=v2` line for a submodule whose only change is
/// its commit: `1 .M SC.. ...`.
fn is_moved_submodule(line: &str) -> bool {
    let mut fields = line.split(' ');
    matches!(
        (fields.next(), fields.next(), fields.next()),
        (Some("1"), Some(".M"), Some("SC.."))
    )
}

fn current_ref(path: &Path) -> Result<String> {
    git_output(path, &["rev-parse", "--abbrev-ref", "HEAD"])
}

fn current_sha(path: &Path) -> Result<String> {
    git_output(path, &["rev-parse", "HEAD"])
}

fn local_ref_sha(path: &Path, git_ref: &str) -> Result<String> {
    git_output(path, &["rev-parse", "--verify", &peel_to_commit(git_ref)])
}

fn remote_ref_sha(path: &Path, git_ref: &str) -> Result<Option<String>> {
    // The refs are matched here rather than by `ls-remote` patterns: a
    // pattern misses the peeled line of an annotated tag unless it is asked
    // for as `<tag>^{}`, a brace MSYS2's git would expand away (see
    // `peel_to_commit`). Git sends the remote's refs whatever the patterns.
    if git_ref.starts_with("refs/") {
        let out = git_output(path, &["ls-remote", "origin"])?;
        return Ok(parse_remote_exact_ref_sha(&out, git_ref));
    }
    let out = git_output(path, &["ls-remote", "--heads", "--tags", "origin"])?;
    Ok(
        parse_remote_exact_ref_sha(&out, &format!("refs/heads/{git_ref}"))
            .or_else(|| parse_remote_exact_ref_sha(&out, &format!("refs/tags/{git_ref}"))),
    )
}

fn parse_remote_exact_ref_sha(out: &str, git_ref: &str) -> Option<String> {
    let mut direct = None;
    for line in out.lines() {
        let Some((sha, name)) = line.split_once(char::is_whitespace) else {
            continue;
        };
        match name.strip_prefix(git_ref) {
            // the commit an annotated tag points at
            Some("^{}") => return Some(sha.to_string()),
            Some("") => direct = Some(sha.to_string()),
            _ => {}
        }
    }
    direct
}

fn should_pull_after_checkout(path: &Path, git_ref: &str) -> bool {
    local_branch_exists(path, git_ref).unwrap_or(false)
        || remote_branch_exists(path, git_ref).unwrap_or(false)
}

fn local_branch_exists(path: &Path, git_ref: &str) -> Result<bool> {
    let git_ref = git_ref.strip_prefix("refs/heads/").unwrap_or(git_ref);
    let branch_ref = format!("refs/heads/{git_ref}");
    git_success(path, &["show-ref", "--verify", "--quiet", &branch_ref])
}

fn remote_branch_exists(path: &Path, git_ref: &str) -> Result<bool> {
    let git_ref = git_ref.strip_prefix("refs/heads/").unwrap_or(git_ref);
    let branch_ref = format!("refs/heads/{git_ref}");
    Ok(!git_output(path, &["ls-remote", "--heads", "origin", &branch_ref])?.is_empty())
}

fn checkout_ref_for(git_ref: &str) -> &str {
    git_ref.strip_prefix("refs/heads/").unwrap_or(git_ref)
}

fn pull_ref_for(git_ref: &str) -> &str {
    git_ref.strip_prefix("refs/heads/").unwrap_or(git_ref)
}

/// A git command that could not start or exited with an error. Only these
/// failures let an optional repo be skipped.
#[derive(Debug)]
struct GitFailure(String);

impl std::fmt::Display for GitFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for GitFailure {}

fn git_failure(message: String) -> jdx_err::Report {
    jdx_err::Report::new(GitFailure(message))
}

fn git_command() -> Command {
    let mut cmd = Command::new("git");
    mise_util::git::without_nix_libraries(&mut cmd);
    cmd
}

/// `git -C <path>`, for a checkout with a working tree.
fn git_at(path: &Path) -> Command {
    let mut cmd = git_command();
    cmd.arg("-C").arg(path);
    cmd
}

fn git_output(path: &Path, args: &[&str]) -> Result<String> {
    let mut cmd = git_at(path);
    cmd.args(args);
    command_output(cmd)
}

fn command_output(mut cmd: Command) -> Result<String> {
    let output = cmd
        .output()
        .map_err(|err| git_failure(format!("git failed: {err:#}")))?;
    if !output.status.success() {
        return Err(git_failure(format!(
            "{} failed: {}",
            describe_command(&cmd),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// The command line `cmd` runs, quoted for a shell.
fn describe_command(cmd: &Command) -> String {
    let parts = std::iter::once(cmd.get_program())
        .chain(cmd.get_args())
        .map(|part| part.to_string_lossy().into_owned());
    shell_words::join(parts)
}

fn git_success(path: &Path, args: &[&str]) -> Result<bool> {
    let status = git_at(path)
        .args(args)
        .status()
        .map_err(|err| git_failure(format!("git failed: {err:#}")))?;
    Ok(status.success())
}

fn git_run(path: &Path, args: &[&str]) -> Result<()> {
    run_command(git_at(path).args(args))
}

fn run_command(cmd: &mut Command) -> Result<()> {
    debug!("$ {:?}", cmd);
    let status = cmd
        .status()
        .map_err(|err| git_failure(format!("git failed: {err:#}")))?;
    if !status.success() {
        return Err(git_failure(format!("git failed with status {status}")));
    }
    Ok(())
}

fn print_git_command(path: &Path, args: &[&str]) -> Result<()> {
    let mut parts = vec![
        "git".to_string(),
        "-C".to_string(),
        path.display().to_string(),
    ];
    parts.extend(args.iter().map(|arg| arg.to_string()));
    miseprintln!("{}", shell_words::join(parts));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn test_git(path: &Path, args: &[&str]) {
        let output = Command::new("git")
            .arg("-C")
            .arg(path)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {} failed: {}",
            shell_words::join(args),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn init_repo(path: &Path) {
        Command::new("git")
            .args(["init", "-q", "-b", "main"])
            .arg(path)
            .status()
            .unwrap();
        fs::write(path.join("version.txt"), "v1").unwrap();
        test_git(path, &["add", "."]);
        test_git(
            path,
            &[
                "-c",
                "user.email=test@example.com",
                "-c",
                "user.name=Test User",
                "commit",
                "-q",
                "-m",
                "v1",
            ],
        );
    }

    fn commit_version(path: &Path, version: &str) {
        fs::write(path.join("version.txt"), version).unwrap();
        test_git(path, &["add", "."]);
        test_git(
            path,
            &[
                "-c",
                "user.email=test@example.com",
                "-c",
                "user.name=Test User",
                "commit",
                "-q",
                "-m",
                version,
            ],
        );
    }

    #[test]
    fn validates_repo_request() {
        let request = RepoRequest::from_toml(
            "~/src/dotfiles".to_string(),
            RepoTomlConfig {
                url: Some(" https://example.com/dotfiles.git ".to_string()),
                git_ref: Some(" main ".to_string()),
                ..Default::default()
            },
            None,
        )
        .unwrap();
        assert!(request.path.is_absolute());
        assert_eq!(request.url, "https://example.com/dotfiles.git");
        assert_eq!(request.git_ref.as_deref(), Some("main"));
        assert!(
            RepoRequest::from_toml(
                "~/src/empty".to_string(),
                RepoTomlConfig {
                    url: Some("".to_string()),
                    git_ref: None,
                    ..Default::default()
                },
                None
            )
            .is_err()
        );
        assert!(
            RepoRequest::from_toml(
                "~/src/bad-url".to_string(),
                RepoTomlConfig {
                    url: Some("--upload-pack=sh".to_string()),
                    git_ref: None,
                    ..Default::default()
                },
                None
            )
            .is_err()
        );
        assert!(
            RepoRequest::from_toml(
                "~/src/bad-ref".to_string(),
                RepoTomlConfig {
                    url: Some("https://example.com/repo.git".to_string()),
                    git_ref: Some("--detach".to_string()),
                    ..Default::default()
                },
                None
            )
            .is_err()
        );
    }

    #[test]
    fn resolves_relative_repo_paths() {
        let root = Path::new("/home/u/proj");
        let config = || RepoTomlConfig {
            url: Some("https://example.com/tool.git".to_string()),
            git_ref: None,
            ..Default::default()
        };

        let request = RepoRequest::from_toml("vendor/tool".to_string(), config(), Some(root))
            .expect("relative path with a project root should resolve");
        assert_eq!(request.path, Path::new("/home/u/proj/vendor/tool"));
        assert_eq!(request.path_raw, "vendor/tool");

        let request = RepoRequest::from_toml("./foobar".to_string(), config(), Some(root))
            .expect("`./`-prefixed relative path should resolve");
        assert_eq!(
            request.path,
            Path::new("/home/u/proj/foobar"),
            "a leading `./` should not leak into the resolved path"
        );
        assert_eq!(request.path_raw, "./foobar");

        assert!(
            RepoRequest::from_toml("vendor/tool".to_string(), config(), None).is_err(),
            "relative path without a project root should error"
        );
        assert!(
            RepoRequest::from_toml("../evil".to_string(), config(), Some(root)).is_err(),
            "relative path escaping the project root should error"
        );
        assert!(
            RepoRequest::from_toml("".to_string(), config(), Some(root)).is_err(),
            "empty path resolving to the project root itself should error"
        );
        assert!(
            RepoRequest::from_toml(".".to_string(), config(), Some(root)).is_err(),
            "`.` path resolving to the project root itself should error"
        );
        assert!(
            RepoRequest::from_toml("~".to_string(), config(), Some(root)).is_err(),
            "bare `~` should error instead of becoming a literal `~` directory"
        );
        assert!(
            RepoRequest::from_toml("~user/x".to_string(), config(), Some(root)).is_err(),
            "`~user/...` should error instead of becoming a literal `~user` directory"
        );

        #[cfg(unix)]
        {
            let request =
                RepoRequest::from_toml("/abs/elsewhere".to_string(), config(), Some(root))
                    .expect("absolute path should be accepted");
            assert_eq!(
                request.path,
                Path::new("/abs/elsewhere"),
                "absolute path should be used verbatim, not joined under the project root"
            );
        }

        let request = RepoRequest::from_toml("~/src/dotfiles".to_string(), config(), Some(root))
            .expect("~/ path should be accepted");
        assert!(request.path.is_absolute());
        assert!(
            !request.path.starts_with(root),
            "~/ path should expand to home, not be joined under the project root"
        );
    }

    #[test]
    fn state_names_are_stable() {
        assert_eq!(RepoState::Current.as_str(), "current");
        assert_eq!(RepoState::Missing.as_str(), "missing");
        assert_eq!(RepoState::Differs.as_str(), "differs");
        assert_eq!(RepoState::Dirty.as_str(), "dirty");
        assert_eq!(
            RepoState::Conflict("reason".to_string()).as_str(),
            "conflict"
        );
    }

    #[test]
    fn origin_urls_allow_common_git_suffix_equivalence() {
        assert!(origin_matches_config(
            Some("https://github.com/jdx/mise.git"),
            "https://github.com/jdx/mise"
        ));
        assert!(origin_matches_config(
            Some("git@github.com:jdx/mise.git"),
            "git@github.com:jdx/mise/"
        ));
        assert!(!origin_matches_config(
            Some("file:///tmp/source-repo.git"),
            "file:///tmp/source-repo"
        ));
        assert_eq!(
            normalize_remote_url(r"C:\repos\foo.git"),
            r"C:\repos\foo.git"
        );
        assert_eq!(normalize_remote_url("C:/repos/foo.git"), "C:/repos/foo.git");
        assert!(!is_scp_like_url(r"C:\repos\foo.git"));
        assert!(is_scp_like_url("git@github.com:jdx/mise.git"));
        assert!(!origin_matches_config(None, "https://github.com/jdx/mise"));
    }

    #[test]
    fn origin_urls_match_the_same_repo_across_transports() {
        let https = "https://github.com/jdx/mise.git";
        for origin in [
            "git@github.com:jdx/mise.git",
            "git@github.com:jdx/mise",
            "ssh://git@github.com/jdx/mise.git",
            "ssh://git@github.com/jdx/mise",
            "https://GitHub.com/jdx/mise.git",
        ] {
            assert!(
                origin_matches_config(Some(origin), https),
                "{origin} should match {https}"
            );
            assert!(
                origin_matches_config(Some(https), origin),
                "{https} should match {origin}"
            );
        }
        // the same non-git user on both sides is the same identity
        assert!(origin_matches_config(
            Some("alice@example.com:team/repo.git"),
            "ssh://alice@example.com/team/repo"
        ));
        // scp paths compare without their optional leading slash
        assert!(origin_matches_config(
            Some("git@example.com:/srv/git/repo.git"),
            "ssh://git@example.com/srv/git/repo"
        ));
        // explicit ports match when they agree
        assert!(origin_matches_config(
            Some("ssh://git@example.com:2222/team/repo.git"),
            "ssh://git@example.com:2222/team/repo"
        ));
    }

    #[test]
    fn origin_urls_conflict_across_hosts_users_ports_and_paths() {
        let https = "https://github.com/jdx/mise.git";
        for origin in [
            "git@gitlab.com:jdx/mise.git",            // different host
            "git@github-work:jdx/mise.git",           // ssh alias
            "ssh://git@github.com:2222/jdx/mise.git", // explicit port
            "git@github.com:jdx/other.git",           // different repo
            "git@github.com:other/mise.git",          // different owner
            "alice@github.com:jdx/mise.git",          // non-git ssh user
            "ssh://alice@github.com/jdx/mise.git",    // non-git ssh user (url form)
            "ssh://github.com/jdx/mise.git",          // userless ssh = login user, not git
            "github.com:jdx/mise.git",                // userless scp = login user, not git
            "https://github.com/jdx/mise?tenant=a",   // query strings are not identity
            "http://github.com/jdx/mise.git",         // insecure transport is not equivalent
            "git://github.com/jdx/mise.git",          // insecure transport is not equivalent
            "https://alice@github.com/jdx/mise.git",  // https userinfo is credentials, not identity
            "ftp://github.com/jdx/mise.git",          // unrecognized scheme
        ] {
            assert!(
                !origin_matches_config(Some(origin), https),
                "{origin} should not match {https}"
            );
        }
        assert!(!origin_matches_config(
            Some("ssh://git@github.com:2222/jdx/mise.git"),
            "ssh://git@github.com/jdx/mise.git"
        ));
        assert!(!origin_matches_config(
            Some("alice@github.com:jdx/mise.git"),
            "git@github.com:jdx/mise.git"
        ));
        // userless ssh and query-carrying URLs only match themselves exactly
        assert!(origin_matches_config(
            Some("ssh://github.com/jdx/mise.git"),
            "ssh://github.com/jdx/mise.git"
        ));
        assert!(!origin_matches_config(
            Some("ssh://github.com/jdx/mise.git"),
            "git@github.com:jdx/mise.git"
        ));
        assert!(!origin_matches_config(
            Some("https://github.com/jdx/mise?tenant=a"),
            "https://github.com/jdx/mise?tenant=b"
        ));
        // https userinfo never occupies the ssh-user identity slot
        assert!(!origin_matches_config(
            Some("ssh://alice@example.com/team/repo.git"),
            "https://alice@example.com/team/repo.git"
        ));
        // local and file:// forms keep exact matching
        assert!(!origin_matches_config(
            Some("/srv/git/mise.git"),
            "file:///srv/git/mise.git"
        ));
        assert!(!origin_matches_config(
            Some(r"C:\repos\mise"),
            "https://github.com/jdx/mise"
        ));
    }

    #[test]
    fn status_recognizes_origin_across_transports() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        test_git(
            &repo,
            &["remote", "add", "origin", "git@github.com:jdx/mise.git"],
        );

        let request = RepoRequest {
            path_raw: repo.display().to_string(),
            path: repo.clone(),
            url: "https://github.com/jdx/mise.git".to_string(),
            git_ref: None,
            ..Default::default()
        };
        assert_eq!(status_one(&request).unwrap().state, RepoState::Current);

        test_git(
            &repo,
            &[
                "remote",
                "set-url",
                "origin",
                "git@github.com:other/mise.git",
            ],
        );
        assert_eq!(
            status_one(&request).unwrap().state,
            RepoState::Conflict("origin does not match configured url".to_string())
        );
    }

    #[test]
    fn preflight_statuses_blocks_dirty_repos_before_mutation() {
        let tmp = tempfile::tempdir().unwrap();
        let missing_path = tmp.path().join("missing");
        let missing_request = RepoRequest {
            path_raw: missing_path.display().to_string(),
            path: missing_path.clone(),
            url: "file:///does/not/matter.git".to_string(),
            git_ref: None,
            ..Default::default()
        };
        let dirty_request = RepoRequest {
            path_raw: tmp.path().join("dirty").display().to_string(),
            path: tmp.path().join("dirty"),
            url: "file:///does/not/matter.git".to_string(),
            git_ref: None,
            ..Default::default()
        };
        let dirty_status = RepoStatus {
            request: dirty_request,
            origin: None,
            current_ref: None,
            current_sha: None,
            state: RepoState::Dirty,
        };

        let err =
            preflight_statuses(&[missing_status(&missing_request), dirty_status]).unwrap_err();

        assert!(format!("{err:#}").contains("local changes"));
        assert!(!missing_path.exists());
    }

    #[tokio::test]
    async fn ref_less_update_pulls_current_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        let target = tmp.path().join("target");
        init_repo(&source);
        let url = format!("file://{}", source.display());
        test_git(tmp.path(), &["clone", "-q", &url, target.to_str().unwrap()]);
        commit_version(&source, "v2");
        let request = RepoRequest {
            path_raw: target.display().to_string(),
            path: target.clone(),
            url,
            git_ref: None,
            ..Default::default()
        };

        let statuses = status(&[request]).await.unwrap();
        assert_eq!(statuses[0].state, RepoState::Current);
        update_statuses(&statuses, false).unwrap();

        assert_eq!(
            fs::read_to_string(target.join("version.txt")).unwrap(),
            "v2"
        );
    }

    #[test]
    fn validates_bare_and_config() {
        let config = |bare, git_ref: Option<&str>, submodules, entries: &[&str]| RepoTomlConfig {
            url: Some("https://example.com/repo.git".to_string()),
            git_ref: git_ref.map(str::to_string),
            bare: Some(bare),
            submodules: Some(submodules),
            config: Some(entries.iter().map(|entry| entry.to_string()).collect()),
            ..Default::default()
        };
        let request = |config| RepoRequest::from_toml("~/src/repo.git".to_string(), config, None);

        let ok = request(config(
            true,
            None,
            false,
            &[" core.autocrlf =false", "a.b=", "pretty.x=%s "],
        ))
        .unwrap();
        assert!(ok.bare);
        // the key is trimmed, the value kept as written
        assert_eq!(
            ok.config,
            vec!["core.autocrlf=false", "a.b=", "pretty.x=%s "]
        );
        assert_eq!(
            clone_command_parts(&ok)[..5],
            [
                "git",
                "clone",
                "--bare",
                "--config=core.autocrlf=false",
                "--config=a.b="
            ]
        );
        let err = request(config(true, Some("main"), false, &[])).unwrap_err();
        assert!(
            err.to_string()
                .contains("`ref` cannot be combined with `bare`")
        );
        let err = request(config(true, None, true, &[])).unwrap_err();
        assert!(err.to_string().contains("`submodules` cannot be combined"));
        for bad in ["core.autocrlf", "=value", " =value", "=x=y"] {
            let err = request(config(false, None, false, &[bad])).unwrap_err();
            assert!(
                err.to_string().contains("must be `key=value`"),
                "{bad}: {err}"
            );
        }
    }

    #[test]
    fn bare_repository_allowance_comes_after_inherited_settings() {
        assert_eq!(
            allow_bare_repository_params(None),
            "'safe.bareRepository'='all'"
        );
        assert_eq!(
            allow_bare_repository_params(Some("'safe.bareRepository'='explicit' 'a.b'='c'".into())),
            "'safe.bareRepository'='explicit' 'a.b'='c' 'safe.bareRepository'='all'"
        );
    }

    #[test]
    fn config_accepts_a_string_or_a_list() {
        let one: RepoTomlConfig = toml::from_str(
            r#"url = "u"
config = "a.b=c""#,
        )
        .unwrap();
        assert_eq!(one.config, Some(vec!["a.b=c".to_string()]));
        let many: RepoTomlConfig = toml::from_str(
            r#"url = "u"
config = ["a.b=c", "d.e=f"]"#,
        )
        .unwrap();
        assert_eq!(
            many.config,
            Some(vec!["a.b=c".to_string(), "d.e=f".to_string()])
        );
    }

    fn bare_request(path: &Path, url: String) -> RepoRequest {
        RepoRequest {
            path_raw: path.display().to_string(),
            path: path.to_path_buf(),
            url,
            bare: true,
            config: vec!["remote.origin.fetch=+refs/heads/*:refs/remotes/origin/*".to_string()],
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn bare_repo_is_cloned_with_config() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        let target = tmp.path().join("target.git");
        init_repo(&source);
        let request = bare_request(&target, format!("file://{}", source.display()));

        let statuses = status(std::slice::from_ref(&request)).await.unwrap();
        assert_eq!(statuses[0].state, RepoState::Missing);
        apply_statuses(&statuses, false).unwrap();
        assert!(is_bare_repo(&target));
        assert!(!target.join("version.txt").exists());
        assert_eq!(
            git_output(&target, &["config", "--get", "remote.origin.fetch"]).unwrap(),
            "+refs/heads/*:refs/remotes/origin/*"
        );
        let statuses = status(&[request]).await.unwrap();
        assert_eq!(statuses[0].state, RepoState::Current);
    }

    #[test]
    fn bare_repo_update_fetches_without_moving_branches() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        let target = tmp.path().join("target.git");
        init_repo(&source);
        let request = bare_request(&target, format!("file://{}", source.display()));
        let mut clone = clone_command_parts(&request);
        clone.drain(..1);
        let clone: Vec<&str> = clone.iter().map(String::as_str).collect();
        test_git(tmp.path(), &clone);
        let local_main = git_output(&target, &["rev-parse", "refs/heads/main"]).unwrap();
        commit_version(&source, "v2");

        update_statuses(
            &[RepoStatus {
                request,
                origin: None,
                current_ref: None,
                current_sha: None,
                state: RepoState::Current,
            }],
            false,
        )
        .unwrap();
        assert_eq!(
            git_output(&target, &["rev-parse", "refs/remotes/origin/main"]).unwrap(),
            git_output(&source, &["rev-parse", "HEAD"]).unwrap()
        );
        // the local branch, which a worktree may have checked out, stays put
        assert_eq!(
            git_output(&target, &["rev-parse", "refs/heads/main"]).unwrap(),
            local_main
        );
    }

    #[tokio::test]
    async fn bare_and_checkout_mismatches_are_conflicts() {
        let tmp = tempfile::tempdir().unwrap();
        let bare = tmp.path().join("bare.git");
        let checkout = tmp.path().join("checkout");
        test_git(
            tmp.path(),
            &["init", "-q", "--bare", bare.to_str().unwrap()],
        );
        test_git(tmp.path(), &["init", "-q", checkout.to_str().unwrap()]);
        let url = "https://example.com/repo.git".to_string();
        // a bare clone git left behind when it failed
        let unfinished = tmp.path().join("unfinished.git");
        test_git(
            tmp.path(),
            &["init", "-q", "--bare", unfinished.to_str().unwrap()],
        );
        test_git(&unfinished, &["config", "remote.origin.url", &url]);
        fs::write(bare_unfinished_clone_marker(&unfinished), "").unwrap();

        let statuses = status(&[
            RepoRequest {
                bare: false,
                ..bare_request(&bare, url.clone())
            },
            bare_request(&checkout, url.clone()),
            bare_request(&unfinished, url),
        ])
        .await
        .unwrap();
        assert!(
            matches!(&statuses[0].state, RepoState::Conflict(reason) if reason.contains("bare = true")),
            "{:?}",
            statuses[0].state
        );
        assert!(
            matches!(&statuses[1].state, RepoState::Conflict(reason) if reason.contains("working tree")),
            "{:?}",
            statuses[1].state
        );
        assert!(
            matches!(&statuses[2].state, RepoState::Conflict(reason) if reason.contains("did not finish")),
            "{:?}",
            statuses[2].state
        );
    }

    #[tokio::test]
    async fn optional_repo_that_fails_to_clone_is_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        init_repo(&source);
        let request = |name: &str, url: String, optional| RepoRequest {
            path_raw: name.to_string(),
            path: tmp.path().join(name),
            url,
            optional,
            ..Default::default()
        };
        let unreachable = format!("file://{}", tmp.path().join("absent").display());
        let reachable = format!("file://{}", source.display());

        let statuses = status(&[
            request("unreachable", unreachable.clone(), true),
            request("reachable", reachable, false),
        ])
        .await
        .unwrap();
        let skipped = apply_statuses(&statuses, false).unwrap();
        assert_eq!(skipped, vec![tmp.path().join("unreachable")]);
        assert!(tmp.path().join("reachable/version.txt").exists());

        let statuses = status(&[request("required", unreachable, false)])
            .await
            .unwrap();
        assert!(apply_statuses(&statuses, false).is_err());
    }

    #[tokio::test]
    async fn failed_submodule_clone_is_marked_unfinished() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        let sub = tmp.path().join("sub");
        init_repo(&sub);
        init_repo(&source);
        let sub_url = format!("file://{}", sub.display());
        test_git(
            &source,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                &sub_url,
                "sub",
            ],
        );
        commit_version(&source, "v2");
        fs::remove_dir_all(&sub).unwrap();
        let target = tmp.path().join("target");
        let request = RepoRequest {
            path_raw: target.display().to_string(),
            path: target.clone(),
            url: format!("file://{}", source.display()),
            submodules: true,
            optional: true,
            ..Default::default()
        };

        let statuses = status(std::slice::from_ref(&request)).await.unwrap();
        let skipped = apply_statuses(&statuses, false).unwrap();
        assert_eq!(skipped, vec![target.clone()]);
        assert!(unfinished_clone_marker(&target).exists());
        assert!(!target.join("sub/version.txt").exists());
        let statuses = status(std::slice::from_ref(&request)).await.unwrap();
        assert_eq!(statuses[0].state, RepoState::Differs);
    }

    #[tokio::test]
    async fn unfinished_clone_is_finished_by_the_next_run() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        init_repo(&source);
        // a commit the first clone cannot fetch: on a branch deleted before it
        test_git(&source, &["checkout", "-q", "-b", "later"]);
        commit_version(&source, "v2");
        let sha = git_output(&source, &["rev-parse", "HEAD"]).unwrap();
        test_git(&source, &["checkout", "-q", "main"]);
        test_git(&source, &["branch", "-q", "-D", "later"]);
        let target = tmp.path().join("target");
        let request = RepoRequest {
            path_raw: target.display().to_string(),
            path: target.clone(),
            url: format!("file://{}", source.display()),
            git_ref: Some(sha.clone()),
            optional: true,
            ..Default::default()
        };

        // the clone is on the default branch, not `ref`: the run stops, even
        // though the repo is optional
        let statuses = status(std::slice::from_ref(&request)).await.unwrap();
        let err = apply_statuses(&statuses, false).unwrap_err();
        assert!(err.to_string().contains("not at"), "{err:#}");
        assert!(unfinished_clone_marker(&target).exists());
        let statuses = status(std::slice::from_ref(&request)).await.unwrap();
        assert_eq!(statuses[0].state, RepoState::Differs);

        // a second run that still cannot reach `ref` stops too
        let err = apply_statuses(&statuses, false).unwrap_err();
        assert!(err.to_string().contains("not at"), "{err:#}");
        assert!(unfinished_clone_marker(&target).exists());

        test_git(&source, &["branch", "-q", "later", &sha]);
        assert!(apply_statuses(&statuses, false).unwrap().is_empty());
        assert!(!unfinished_clone_marker(&target).exists());
        assert_eq!(current_sha(&target).unwrap(), sha);
        assert_eq!(
            status(&[request]).await.unwrap()[0].state,
            RepoState::Current
        );
    }

    #[tokio::test]
    async fn unfinished_clone_resumes_through_the_update_checks() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        init_repo(&source);
        test_git(&source, &["checkout", "-q", "-b", "other"]);
        commit_version(&source, "v3");
        test_git(&source, &["checkout", "-q", "main"]);
        let target = tmp.path().join("target");
        let url = format!("file://{}", source.display());
        let request = |git_ref: &str| RepoRequest {
            path_raw: target.display().to_string(),
            path: target.clone(),
            url: url.clone(),
            git_ref: Some(git_ref.to_string()),
            optional: true,
            ..Default::default()
        };
        // a commit `ref` that does not exist leaves an unfinished clone
        let missing = "0123456789abcdef0123456789abcdef01234567";
        let statuses = status(&[request(missing)]).await.unwrap();
        assert!(apply_statuses(&statuses, false).is_err());
        assert!(unfinished_clone_marker(&target).exists());

        // local edits stop the run, even for an optional repo
        let statuses = status(&[request("other")]).await.unwrap();
        fs::write(target.join("version.txt"), "edited").unwrap();
        let err = apply_statuses(&statuses, false).unwrap_err();
        assert!(err.to_string().contains("local changes"), "{err:#}");
        test_git(&target, &["checkout", "-q", "--", "version.txt"]);

        // the configured branch is checked out, not left to the clone
        let statuses = status(&[request("other")]).await.unwrap();
        assert_eq!(statuses[0].state, RepoState::Differs);
        assert!(apply_statuses(&statuses, false).unwrap().is_empty());
        assert!(!unfinished_clone_marker(&target).exists());
        assert_eq!(current_ref(&target).unwrap(), "other");
        assert_eq!(
            fs::read_to_string(target.join("version.txt")).unwrap(),
            "v3"
        );
    }

    #[tokio::test]
    async fn update_pulls_an_unfinished_unpinned_clone_before_finishing_it() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        let target = tmp.path().join("target");
        init_repo(&source);
        let url = format!("file://{}", source.display());
        test_git(tmp.path(), &["clone", "-q", &url, target.to_str().unwrap()]);
        // as a clone whose submodules failed would leave it
        fs::write(unfinished_clone_marker(&target), "").unwrap();
        // origin advances after the failed clone
        commit_version(&source, "v2");
        let request = RepoRequest {
            path_raw: target.display().to_string(),
            path: target.clone(),
            url,
            optional: true,
            ..Default::default()
        };
        let statuses = status(&[request]).await.unwrap();
        assert_eq!(statuses[0].state, RepoState::Differs);

        // apply finishes it without fetching
        assert!(apply_statuses(&statuses, false).unwrap().is_empty());
        assert!(!unfinished_clone_marker(&target).exists());
        assert_eq!(
            fs::read_to_string(target.join("version.txt")).unwrap(),
            "v1"
        );

        // update pulls first, then clears the mark
        fs::write(unfinished_clone_marker(&target), "").unwrap();
        assert!(update_statuses(&statuses, false).unwrap().is_empty());
        assert!(!unfinished_clone_marker(&target).exists());
        assert_eq!(
            fs::read_to_string(target.join("version.txt")).unwrap(),
            "v2"
        );
    }

    #[test]
    fn unfinished_clone_allows_moved_submodules_but_not_edits() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        // a submodule checked out at a commit other than the recorded one, as
        // after a pull moved it
        let sub = repo.join("sub");
        init_repo(&sub);
        let recorded = git_output(&sub, &["rev-parse", "HEAD"]).unwrap();
        let cacheinfo = format!("160000,{recorded},sub");
        test_git(&repo, &["update-index", "--add", "--cacheinfo", &cacheinfo]);
        // a submodule the repository tells git to ignore
        fs::write(
            repo.join(".gitmodules"),
            "[submodule \"sub\"]\n\tpath = sub\n\turl = ./sub\n\tignore = all\n",
        )
        .unwrap();
        commit_version(&repo, "v2");
        commit_version(&sub, "moved");

        fs::write(unfinished_clone_marker(&repo), "").unwrap();
        assert!(is_clean(&repo).unwrap());
        // edits inside the submodule still count
        fs::write(sub.join("version.txt"), "edited").unwrap();
        assert!(!is_clean(&repo).unwrap());
        test_git(&sub, &["checkout", "-q", "--", "version.txt"]);
        fs::write(sub.join("new.txt"), "untracked").unwrap();
        assert!(!is_clean(&repo).unwrap());
        fs::remove_file(sub.join("new.txt")).unwrap();
        assert!(is_clean(&repo).unwrap());
        // and so do edits to the repository's own files
        fs::write(repo.join("version.txt"), "edited").unwrap();
        assert!(!is_clean(&repo).unwrap());
    }

    #[test]
    fn optional_git_failure_with_local_changes_stops_the_run() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        let request = RepoRequest {
            path_raw: repo.display().to_string(),
            path: repo.clone(),
            optional: true,
            ..Default::default()
        };
        let fetch_failed = || Err(git_failure("git failed with status 128".to_string()));

        let mut skipped = vec![];
        skip_if_optional(&request, &mut skipped, fetch_failed()).unwrap();
        assert_eq!(skipped, vec![repo.clone()]);

        fs::write(repo.join("version.txt"), "edited").unwrap();
        let err = skip_if_optional(&request, &mut vec![], fetch_failed()).unwrap_err();
        assert!(err.to_string().contains("local changes"), "{err:#}");
    }

    #[tokio::test]
    async fn clone_keeps_files_that_appear_at_the_path_after_status() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        init_repo(&source);
        let target = tmp.path().join("target");
        let request = RepoRequest {
            path_raw: target.display().to_string(),
            path: target.clone(),
            url: format!("file://{}", source.display()),
            optional: true,
            ..Default::default()
        };
        let statuses = status(&[request]).await.unwrap();
        assert_eq!(statuses[0].state, RepoState::Missing);
        // filled in while the confirmation prompt is open
        fs::create_dir(&target).unwrap();
        fs::write(target.join("work.txt"), "mine").unwrap();

        // git refuses the path, which skips the optional repo
        assert_eq!(
            apply_statuses(&statuses, false).unwrap(),
            vec![target.clone()]
        );
        assert_eq!(fs::read_to_string(target.join("work.txt")).unwrap(), "mine");
        assert!(!target.join(".git").exists());
    }

    #[tokio::test]
    async fn failed_pull_returns_the_checkout_to_where_it_was() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        let target = tmp.path().join("target");
        init_repo(&source);
        test_git(&source, &["branch", "work"]);
        let url = format!("file://{}", source.display());
        test_git(tmp.path(), &["clone", "-q", &url, target.to_str().unwrap()]);
        // a local `work` that diverged from origin's, so `pull --ff-only` fails
        test_git(&target, &["checkout", "-q", "-b", "work"]);
        commit_version(&target, "local");
        test_git(&target, &["checkout", "-q", "main"]);
        test_git(&source, &["checkout", "-q", "work"]);
        commit_version(&source, "v2");
        let request = RepoRequest {
            path_raw: target.display().to_string(),
            path: target.clone(),
            url,
            git_ref: Some("work".to_string()),
            optional: true,
            ..Default::default()
        };
        let statuses = status(&[request]).await.unwrap();
        assert_eq!(statuses[0].state, RepoState::Differs);

        let skipped = apply_statuses(&statuses, false).unwrap();
        assert_eq!(skipped, vec![target.clone()]);
        assert_eq!(current_ref(&target).unwrap(), "main");
        assert_eq!(
            fs::read_to_string(target.join("version.txt")).unwrap(),
            "v1"
        );
    }

    #[tokio::test]
    async fn checkout_with_no_commits_updates_to_its_ref() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        let target = tmp.path().join("target");
        test_git(
            tmp.path(),
            &["init", "-q", "-b", "main", source.to_str().unwrap()],
        );
        let url = format!("file://{}", source.display());
        test_git(tmp.path(), &["clone", "-q", &url, target.to_str().unwrap()]);
        commit_version(&source, "v1");
        let request = RepoRequest {
            path_raw: target.display().to_string(),
            path: target.clone(),
            url,
            git_ref: Some("main".to_string()),
            ..Default::default()
        };
        let statuses = status(&[request]).await.unwrap();
        assert_eq!(statuses[0].state, RepoState::Differs);

        assert!(apply_statuses(&statuses, false).unwrap().is_empty());
        assert_eq!(
            fs::read_to_string(target.join("version.txt")).unwrap(),
            "v1"
        );
    }

    #[tokio::test]
    async fn optional_repo_still_fails_on_local_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        let target = tmp.path().join("target");
        init_repo(&source);
        let url = format!("file://{}", source.display());
        test_git(tmp.path(), &["clone", "-q", &url, target.to_str().unwrap()]);
        commit_version(&source, "v2");
        let request = RepoRequest {
            path_raw: target.display().to_string(),
            path: target.clone(),
            url,
            git_ref: Some("main".to_string()),
            optional: true,
            ..Default::default()
        };
        let statuses = status(&[request]).await.unwrap();
        assert_eq!(statuses[0].state, RepoState::Differs);
        // local changes made after the status check, as while a prompt is open
        fs::write(target.join("local.txt"), "local").unwrap();

        let err = apply_statuses(&statuses, false).unwrap_err();
        assert!(err.to_string().contains("local changes"), "{err:#}");
    }

    #[tokio::test]
    async fn ref_less_update_skips_detached_head() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        let target = tmp.path().join("target");
        init_repo(&source);
        let url = format!("file://{}", source.display());
        test_git(tmp.path(), &["clone", "-q", &url, target.to_str().unwrap()]);
        test_git(&target, &["checkout", "-q", "--detach"]);
        commit_version(&source, "v2");
        let request = RepoRequest {
            path_raw: target.display().to_string(),
            path: target.clone(),
            url,
            git_ref: None,
            ..Default::default()
        };

        update_statuses(&status(&[request]).await.unwrap(), false).unwrap();

        assert_eq!(
            fs::read_to_string(target.join("version.txt")).unwrap(),
            "v1"
        );
        assert_eq!(
            local_ref_sha(&target, "origin/main").unwrap(),
            current_sha(&source).unwrap()
        );
    }

    #[test]
    fn update_repo_rechecks_clean_worktree_before_mutating() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        Command::new("git")
            .args(["init", "-q", "-b", "main"])
            .arg(&repo)
            .status()
            .unwrap();
        fs::write(repo.join("tracked.txt"), "v1").unwrap();
        test_git(&repo, &["add", "."]);
        test_git(
            &repo,
            &[
                "-c",
                "user.email=test@example.com",
                "-c",
                "user.name=Test User",
                "commit",
                "-q",
                "-m",
                "v1",
            ],
        );
        fs::write(repo.join("local.txt"), "local").unwrap();

        let request = RepoRequest {
            path_raw: repo.display().to_string(),
            path: repo,
            url: "file:///does/not/matter.git".to_string(),
            git_ref: Some("main".to_string()),
            ..Default::default()
        };

        let err = update_repo(&request, false).unwrap_err();

        assert!(format!("{err:#}").contains("local changes"));
    }

    #[tokio::test]
    async fn update_unpinned_repo_rechecks_clean_worktree_before_mutating() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        let target = tmp.path().join("target");
        init_repo(&source);
        let url = format!("file://{}", source.display());
        test_git(tmp.path(), &["clone", "-q", &url, target.to_str().unwrap()]);
        let request = RepoRequest {
            path_raw: target.display().to_string(),
            path: target.clone(),
            url,
            git_ref: None,
            ..Default::default()
        };
        let statuses = status(&[request]).await.unwrap();
        let original_origin_sha = local_ref_sha(&target, "origin/main").unwrap();
        commit_version(&source, "v2");
        fs::write(target.join("local.txt"), "local").unwrap();

        let err = update_unpinned_repo(&statuses[0].request, false).unwrap_err();

        assert!(format!("{err:#}").contains("local changes"));
        assert_eq!(
            local_ref_sha(&target, "origin/main").unwrap(),
            original_origin_sha
        );
    }

    #[tokio::test]
    async fn crlf_checkout_is_not_dirty_with_autocrlf_true() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        let target = tmp.path().join("target");
        init_repo(&source);
        fs::write(source.join("lines.txt"), "a\nb\n").unwrap();
        test_git(&source, &["add", "."]);
        test_git(
            &source,
            &[
                "-c",
                "user.email=test@example.com",
                "-c",
                "user.name=Test User",
                "commit",
                "-q",
                "-m",
                "lines",
            ],
        );
        let url = format!("file://{}", source.display());
        // like Git for Windows' default: CRLF in the working tree, LF in the blobs
        test_git(
            tmp.path(),
            &[
                "-c",
                "core.autocrlf=true",
                "clone",
                "-q",
                &url,
                target.to_str().unwrap(),
            ],
        );
        test_git(&target, &["config", "core.autocrlf", "true"]);
        let request = RepoRequest {
            path_raw: target.display().to_string(),
            path: target,
            url,
            git_ref: None,
            ..Default::default()
        };
        let statuses = status(&[request]).await.unwrap();
        assert_eq!(statuses[0].state, RepoState::Current);
    }

    #[tokio::test]
    async fn exec_rejects_an_empty_command() {
        let err = exec(&[], &[], false, false).await.unwrap_err();
        assert!(format!("{err:#}").contains("command is required"));
    }

    #[test]
    fn clone_options_extend_the_clone_command() {
        let request = RepoRequest::from_toml(
            "~/src/repo".to_string(),
            RepoTomlConfig {
                url: Some("https://github.com/jdx/mise.git".to_string()),
                filter: Some("blob:none".to_string()),
                depth: Some(1),
                submodules: Some(true),
                ..Default::default()
            },
            None,
        )
        .unwrap();
        assert_eq!(
            clone_command_parts(&request),
            vec![
                "git",
                "clone",
                "--filter=blob:none",
                "--depth",
                "1",
                "--no-single-branch",
                "--recurse-submodules",
                "--also-filter-submodules",
                "https://github.com/jdx/mise.git",
                request.path.to_str().unwrap()
            ]
        );
    }

    #[test]
    fn post_clone_checkout_defers_recursive_submodules() {
        let request = RepoRequest {
            url: "https://github.com/jdx/mise.git".to_string(),
            path: PathBuf::from("/tmp/repo"),
            git_ref: Some("0123456789abcdef0123456789abcdef01234567".to_string()),
            submodules: true,
            ..Default::default()
        };
        assert!(
            !clone_command_parts(&request)
                .iter()
                .any(|i| i == "--recurse-submodules")
        );
    }

    #[test]
    fn submodule_update_carries_the_clone_filter() {
        let mut request = RepoRequest::default();
        assert_eq!(
            submodule_update_args(&request),
            ["submodule", "update", "--init", "--recursive"]
        );
        request.filter = Some("blob:none".to_string());
        assert_eq!(
            submodule_update_args(&request),
            [
                "submodule",
                "update",
                "--init",
                "--recursive",
                "--filter=blob:none"
            ]
        );
    }

    #[test]
    fn clone_options_are_validated() {
        let config = |depth, git_ref: Option<&str>| RepoTomlConfig {
            url: Some("https://github.com/jdx/mise.git".to_string()),
            git_ref: git_ref.map(str::to_string),
            depth,
            ..Default::default()
        };
        let from = |config| RepoRequest::from_toml("~/src/repo".to_string(), config, None);
        assert!(from(config(Some(0), None)).is_err());
        assert!(
            from(config(
                Some(1),
                Some("0123456789abcdef0123456789abcdef01234567")
            ))
            .is_err()
        );
        assert!(from(config(Some(1), Some("main"))).is_ok());
        let mut filter = config(None, None);
        filter.filter = Some("--evil".to_string());
        assert!(from(filter).is_err());
    }

    #[test]
    fn clone_command_uses_branch_flag_except_for_sha_refs() {
        let mut request = RepoRequest {
            path_raw: "/tmp/repo".to_string(),
            path: PathBuf::from("/tmp/repo"),
            url: "https://github.com/jdx/mise.git".to_string(),
            git_ref: Some("main".to_string()),
            filter: None,
            depth: None,
            submodules: false,
            bare: false,
            config: vec![],
            optional: false,
        };
        assert_eq!(
            clone_command_parts(&request),
            vec![
                "git",
                "clone",
                "--branch",
                "main",
                "https://github.com/jdx/mise.git",
                "/tmp/repo"
            ]
        );
        assert_eq!(checkout_after_clone_ref(&request), None);

        let sha = "0123456789abcdef0123456789abcdef01234567";
        request.git_ref = Some(sha.to_string());
        assert_eq!(
            clone_command_parts(&request),
            vec![
                "git",
                "clone",
                "https://github.com/jdx/mise.git",
                "/tmp/repo"
            ]
        );
        assert_eq!(checkout_after_clone_ref(&request), Some(sha));
    }

    #[test]
    fn branch_refs_use_branch_name_for_checkout_and_pull() {
        assert_eq!(checkout_ref_for("refs/heads/main"), "main");
        assert_eq!(pull_ref_for("refs/heads/main"), "main");
        assert_eq!(checkout_ref_for("refs/tags/v1"), "refs/tags/v1");
        assert_eq!(pull_ref_for("refs/tags/v1"), "refs/tags/v1");
        assert_eq!(checkout_ref_for("main"), "main");
        assert_eq!(pull_ref_for("main"), "main");
    }

    #[test]
    fn remote_ref_parser_uses_exact_refs() {
        let out = "\
aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\trefs/heads/release
bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\trefs/tags/release
cccccccccccccccccccccccccccccccccccccccc\trefs/tags/release^{}
";

        assert_eq!(
            parse_remote_exact_ref_sha(out, "refs/heads/release").as_deref(),
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
        assert_eq!(
            parse_remote_exact_ref_sha(out, "refs/tags/release").as_deref(),
            Some("cccccccccccccccccccccccccccccccccccccccc")
        );
        assert_eq!(parse_remote_exact_ref_sha(out, "refs/heads/missing"), None);
    }

    #[tokio::test]
    async fn empty_directory_is_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("target");
        fs::create_dir(&path).unwrap();
        let request = RepoRequest {
            path_raw: path.display().to_string(),
            path,
            url: "https://github.com/jdx/mise.git".to_string(),
            git_ref: None,
            ..Default::default()
        };
        let status = status(&[request]).await.unwrap();
        assert_eq!(status[0].state, RepoState::Missing);
    }

    #[tokio::test]
    async fn nested_directory_inside_parent_repo_is_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let parent = tmp.path().join("parent");
        let nested = parent.join("nested");
        Command::new("git")
            .args(["init", "-q", "-b", "main"])
            .arg(&parent)
            .status()
            .unwrap();
        fs::create_dir(&nested).unwrap();

        assert!(!is_git_repo(&nested));
        let request = RepoRequest {
            path_raw: nested.display().to_string(),
            path: nested,
            url: "https://github.com/jdx/mise.git".to_string(),
            git_ref: None,
            ..Default::default()
        };
        let status = status(&[request]).await.unwrap();
        assert_eq!(status[0].state, RepoState::Missing);
    }

    #[test]
    fn branch_ref_is_not_current_when_remote_check_fails() {
        assert!(!ref_is_current(
            Path::new("/path/that/does/not/exist"),
            "main",
            Some("main"),
            Some("abc123")
        ));
    }

    #[test]
    fn annotated_tag_is_current_at_the_tagged_commit() {
        let tmp = tempfile::tempdir().unwrap();
        let origin = tmp.path().join("origin.git");
        let work = tmp.path().join("work");

        Command::new("git")
            .args(["init", "-q", "--bare"])
            .arg(&origin)
            .status()
            .unwrap();
        Command::new("git")
            .args(["init", "-q", "-b", "main"])
            .arg(&work)
            .status()
            .unwrap();
        fs::write(work.join("version.txt"), "v1").unwrap();
        test_git(&work, &["add", "."]);
        let identity = [
            "-c",
            "user.email=test@example.com",
            "-c",
            "user.name=Test",
            "-c",
            "tag.gpgSign=false",
        ];
        let git_with_identity = |args: &[&str]| {
            let args: Vec<&str> = identity.iter().chain(args).copied().collect();
            test_git(&work, &args);
        };
        git_with_identity(&["commit", "-q", "-m", "v1"]);
        git_with_identity(&["tag", "-a", "-m", "annotated", "v1"]);
        test_git(
            &work,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        test_git(&work, &["push", "-q", "origin", "main", "v1"]);

        let sha = current_sha(&work).unwrap();
        assert!(ref_is_current(&work, "v1", Some("main"), Some(&sha)));
    }

    #[test]
    fn missing_remote_ref_is_not_current() {
        let tmp = tempfile::tempdir().unwrap();
        let origin = tmp.path().join("origin.git");
        let work = tmp.path().join("work");

        Command::new("git")
            .args(["init", "-q", "--bare"])
            .arg(&origin)
            .status()
            .unwrap();
        Command::new("git")
            .args(["init", "-q", "-b", "main"])
            .arg(&work)
            .status()
            .unwrap();
        fs::write(work.join("version.txt"), "v1").unwrap();
        test_git(&work, &["add", "."]);
        test_git(
            &work,
            &[
                "-c",
                "user.email=test@example.com",
                "-c",
                "user.name=Test User",
                "commit",
                "-q",
                "-m",
                "v1",
            ],
        );
        test_git(
            &work,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        test_git(&work, &["push", "-q", "origin", "main"]);
        test_git(&work, &["checkout", "-q", "-b", "local-only"]);

        let sha = current_sha(&work).unwrap();
        assert!(!ref_is_current(
            &work,
            "local-only",
            Some("local-only"),
            Some(&sha)
        ));
    }
}
