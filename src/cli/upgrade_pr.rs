//! `mise upgrade --pr`: run the upgrade, then commit what it changed in the
//! project's config and lockfiles to a branch and open (or update) a GitHub pull
//! request for it.
//!
//! Every upgrade goes into one pull request on one branch. The config and the
//! lockfile are shared files, so one pull request per tool would leave every
//! other one conflicting as soon as the first merged. A later run force-pushes
//! the same branch and rewrites the open pull request's description instead of
//! opening another.
//!
//! The versions in the description come from the toolset before and after the
//! upgrade, compared only for equality: which version is newer is the backend's
//! business, decided during the upgrade itself.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use eyre::{Result, WrapErr, bail, eyre};
use indexmap::{IndexMap, IndexSet};
use itertools::Itertools;
use reqwest::Method;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::json;

use crate::backend::ABackend;
use crate::config::{Config, Settings};
use crate::file::display_path;
use crate::toolset::{ConfigScope, ToolVersion, ToolsetBuilder};

use super::deps::upgrade as deps_upgrade;

mod closed;
pub(super) mod dashboard;
pub(super) mod links;
pub(super) mod lock_changes;
mod notes;

impl PrOptions {
    /// Use the same repository-relative paths as git status, even when
    /// current_dir and git spell the checkout root differently.
    fn project_files(&self, git: &GitRepo) -> Result<ProjectFiles> {
        let mut files = ProjectFiles::default();
        if self.upgrades.is_empty() {
            return Ok(files);
        }
        let root = canonical(&git.root);
        let relative = |path: &Path| -> Result<PathBuf> {
            if path.is_symlink() || !path.is_file() {
                bail!("expected a regular file: {}", display_path(path));
            }
            Ok(canonical(path)
                .strip_prefix(&root)
                .wrap_err_with(|| format!("{} is outside the repository", display_path(path)))?
                .to_owned())
        };
        for provider in &self.upgrades.custom {
            for file in &provider.files {
                files.locks.insert(relative(file)?);
            }
        }
        for lock in &self.upgrades.locks {
            for file in lock.outputs() {
                files.locks.insert(relative(file)?);
            }
            for manifest in lock.manifests(&root)? {
                files.manifests.insert(relative(&manifest)?);
            }
        }
        // A planned update may rewrite the files it names, such as the
        // manifests a bump raises or the workflows an action update pins.
        for planned in &self.upgrades.planned {
            let edited = planned
                .edited()
                .into_iter()
                .map(|path| relative(path))
                .collect::<Result<BTreeSet<_>>>()?;
            if let Some(lock) = planned.lock() {
                for file in lock.outputs() {
                    files.locks.insert(relative(file)?);
                }
                for manifest in lock.manifests(&root)? {
                    let manifest = relative(&manifest)?;
                    if !edited.contains(&manifest) {
                        files.manifests.insert(manifest);
                    }
                }
            }
            // Unchanged inputs, such as the other workflows an actions.lock
            // covers, decide the result too: they must be committed.
            for path in planned.inputs() {
                let path = relative(path)?;
                if !edited.contains(&path) {
                    files.manifests.insert(path);
                }
            }
            files.locks.extend(edited);
        }
        // A manifest a refresh reads and a bump in the same update raises is
        // the bump's to change.
        let locks = &files.locks;
        files.manifests.retain(|path| !locks.contains(path));
        Ok(files)
    }

    /// The commits the update records for submodules, by path from the root of
    /// the repository.
    fn gitlinks(&self) -> deps_upgrade::submodules::Gitlinks {
        let planned = self.upgrades.planned.iter();
        let links = planned.filter_map(|planned| planned.gitlinks());
        links
            .flatten()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    /// Whether the description gets a rebase box: `mise upgrade --pr` runs,
    /// which the generated workflow repeats with `--pr-rebase`.
    fn rebasable(&self) -> bool {
        self.tools || self.group.is_some()
    }

    /// The command the messages name.
    fn command(&self) -> &'static str {
        if self.tools {
            "`mise upgrade --pr`"
        } else {
            "`mise deps upgrade --pr`"
        }
    }

    fn scope(&self) -> ConfigScope {
        self.scope.unwrap_or(ConfigScope::LocalOnly)
    }
}

/// The branch every upgrade goes to unless `--pr-branch` names another.
pub(super) const DEFAULT_BRANCH: &str = "mise/upgrade";
/// The git remote that is pushed to and whose URL names the GitHub repository.
const REMOTE: &str = "origin";
/// Marks a pull request description as written by `mise upgrade --pr`.
const BODY_MARKER: &str = "<!-- mise upgrade --pr -->";
/// Marks the rebase box in a pull request description. The workflow
/// `mise generate github-action --upgrade-pr` writes runs `--pr-rebase` when
/// someone ticks it.
pub(super) const REBASE_MARKER: &str = "<!-- mise rebase -->";
/// What mise says when it closes a pull request nothing is left in.
/// Posted on a pull request mise closes; `{commit}` is the commit it checked.
const CLOSE_COMMENT: &str = "Every file this pull request changes is already the same on {base} at {commit}, so mise closed it. A later run opens a new pull request when there is something to update.";
/// Posted on a pull request that a run of its group no longer plans.
const RETIRE_COMMENT: &str = "mise no longer plans this update on a branch of its own: it is no longer a breaking update, another pull request of the group or another group now takes it, or there is nothing left to update. A later run opens a new pull request when there is something to update.";
/// Posted on a pull request for advisories once the base has none of them.
const RESOLVED_COMMENT: &str = "None of the packages this group may update has a known vulnerability with a fix any more on {base}, so mise closed this. A later run opens a new pull request when there is one.";
/// The commit trailer that marks a commit as mise's, naming its branch. A
/// branch whose tip lacks it has someone else's work on it.
const TRAILER: &str = "Mise-Upgrade-Branch";
/// Names the tree of the commit, so an amended commit is not taken for mise's.
const TREE_TRAILER: &str = "Mise-Upgrade-Tree";
/// Names the `[upgrade_prs]` group a commit is for.
const GROUP_TRAILER: &str = "Mise-Upgrade-Group";
/// Names a package update a group's commit makes, as `package -> version`.
const UPDATE_TRAILER: &str = "Mise-Upgrade-Update";
/// Marks a commit on top of mise's as a fixup for the branch it names: mise
/// keeps it while it has nothing new and replaces it with its next update.
const FIXUP_TRAILER: &str = "Mise-Upgrade-Fixup";
/// The most fixup commits mise looks through for its own commit.
const MAX_FIXUPS: usize = 20;
/// Ends an update trailer whose update is breaking.
const BREAKING_MARK: &str = " (breaking)";

/// What `--pr` and the flags that go with it ask for.
#[derive(Debug, Default)]
pub(super) struct PrOptions {
    pub branch: Option<String>,
    pub base: Option<String>,
    pub verify: Option<String>,
    /// `verify` names a task of this project, not one of the global config and
    /// never the path of a script: a shared `[upgrade_prs]` file wrote it.
    pub verify_task_only: bool,
    pub title: Option<String>,
    /// The `[upgrade_prs]` template the title goes through, as the summary.
    pub subject: Option<super::upgrade_groups::Subject>,
    pub scope: Option<ConfigScope>,
    /// Leave a lazy tool with nothing installed unresolved, as a bare upgrade does.
    pub defer_lazy: bool,
    /// Whether tools are upgraded. Without them, only the files the
    /// dependency updates own go into the pull request.
    pub tools: bool,
    pub upgrades: deps_upgrade::Upgrades,
    /// The run no longer plans this branch's update: a branch without an
    /// open pull request is left as it is.
    pub unplanned: bool,
    /// With `unplanned`, the update went elsewhere, so the pull request closes
    /// when it has nothing to update even if the update has not landed, as
    /// long as mise's commit for `group` is still all it has.
    pub retire: bool,
    /// Close the branch's pull request, as what it is for has gone from the base:
    /// nothing in the group has an advisory any more.
    pub resolved: bool,
    /// The label a new pull request gets.
    pub label: Option<&'static str>,
    /// With `retire`, the updates (see `update_id`) the group's other pull
    /// requests published in this run: one closes before it lands only if
    /// they hold every breaking update its commit names (or every update, if
    /// it names none breaking).
    pub carries: Vec<String>,
    /// The package updates (see `update_id`), and whether each is breaking,
    /// that a group's commit names, for a later run to compare with `carries`.
    pub updates: Vec<(String, bool)>,
    /// The `[upgrade_prs]` group the pull request is for, which its commit
    /// names, so a run of the group retires only its own.
    pub group: Option<String>,
    /// The pull request whose [`RebaseRequest`] for this branch was checked:
    /// the run replaces commits mise did not make, as long as that pull
    /// request is still the branch's open one.
    pub rebase: Option<u64>,
    /// With `--pr-conflicts`, the pull request to redo: the run opens no other
    /// in its place.
    pub only: Option<u64>,
    /// `[upgrade_prs] fixup_authors`: the author emails whose commits on top
    /// of mise's are fixups, which a run with a new update replaces.
    pub fixup_authors: Vec<String>,
    /// Set once the pull request is published, even if the run fails
    /// afterwards, as when the checkout cannot be put back.
    pub published: std::rc::Rc<std::cell::Cell<bool>>,
    /// Turn on GitHub auto-merge for the pull request once it is published.
    pub automerge: bool,
    /// Whether to comment the release notes on the pull request. None goes by
    /// the project's `[upgrade_prs]`.
    pub release_notes: Option<bool>,
}

/// One tool whose resolved versions the upgrade changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ToolChange {
    pub name: String,
    pub from: Vec<String>,
    pub to: Vec<String>,
    /// Where to read about each version in `to`, when the backend knows.
    pub release_urls: Vec<Option<String>>,
}

/// An advisory that affects a version upgraded from and not the one upgraded to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FixedAdvisory {
    pub id: String,
    pub tool: String,
    pub version: String,
    /// The lockfile that no longer has the version. `None` for a tool or an action.
    pub lockfile: Option<PathBuf>,
    pub summary: String,
    pub url: String,
}

/// The tool versions a toolset resolves, in the order it lists them.
struct Snapshot {
    /// The config the versions were resolved from.
    config: Arc<Config>,
    items: Vec<(ABackend, ToolVersion)>,
}

impl Snapshot {
    /// The versions of the tools whose request comes from a file in `root`:
    /// only those files go into the pull request.
    async fn take(config: &Arc<Config>, opts: &PrOptions, root: &Path) -> Result<Self> {
        if !opts.tools {
            return Ok(Self {
                config: config.clone(),
                items: vec![],
            });
        }
        let builder = ToolsetBuilder::new().with_scope(opts.scope());
        let builder = if opts.defer_lazy {
            builder.with_deferred_lazy_resolution_online()
        } else {
            builder
        };
        let ts = builder.build(config).await?;
        let root = canonical(root);
        Ok(Self {
            config: config.clone(),
            items: ts
                .list_current_versions()
                .into_iter()
                .filter(|(_, tv)| {
                    tv.request
                        .source()
                        .path()
                        .is_some_and(|path| canonical(path).starts_with(&root))
                })
                .collect(),
        })
    }

    /// Each tool's versions, keyed by the name shown for it.
    fn versions(&self) -> IndexMap<String, IndexSet<String>> {
        let mut versions: IndexMap<String, IndexSet<String>> = IndexMap::new();
        for (_, tv) in &self.items {
            versions
                .entry(tool_name(tv))
                .or_default()
                .insert(tv.version.clone());
        }
        versions
    }

    /// The config files, version files and lockfiles the tools come from.
    fn source_paths(&self, config: &Config) -> BTreeSet<PathBuf> {
        let mut paths = BTreeSet::new();
        for (_, tv) in &self.items {
            let source = tv.request.source();
            if let Some(path) = source.path() {
                paths.insert(path.to_path_buf());
            }
            if let Some((lockfile, _)) =
                crate::lockfile::lockfile_path_for_tool_source(config, source)
            {
                paths.insert(lockfile);
            }
        }
        paths
    }
}

/// `path` with symlinks resolved, so a config path and git's root compare equal.
fn canonical(path: &Path) -> PathBuf {
    if let Ok(path) = dunce::canonicalize(path) {
        return path;
    }
    // A file that is gone, such as a deleted sidecar: resolve its directory.
    match (path.parent(), path.file_name()) {
        (Some(dir), Some(name)) => canonical(dir).join(name),
        _ => path.to_path_buf(),
    }
}

/// The files the upgrade may commit: the config, version files and lockfiles
/// the tools come from, and the lockfiles' dependency graph sidecars.
struct Candidates {
    files: HashSet<PathBuf>,
    dirs: Vec<PathBuf>,
}

/// The dependency graph sidecar directories of the lockfiles among `paths`.
/// One reached through a symlink, which can lead out of the checkout, is left
/// out: mise writes no graphs there, so there is nothing to commit or restore.
pub(super) fn sidecar_dirs(paths: &BTreeSet<PathBuf>) -> Vec<PathBuf> {
    paths
        .iter()
        .filter(|p| {
            p.file_name()
                .is_some_and(|name| is_lockfile_name(&name.to_string_lossy()))
        })
        .filter_map(|p| crate::lockfile::contained_sidecar_dir_for(p).ok().flatten())
        .map(|dir| canonical(&dir))
        .unique()
        .collect()
}

/// Whether `name` is one mise gives a lockfile: `mise.lock`, `mise.local.lock`
/// or `mise.<env>[.local].lock`, with or without a leading dot.
fn is_lockfile_name(name: &str) -> bool {
    let name = name.strip_prefix('.').unwrap_or(name);
    name == "mise.lock" || (name.starts_with("mise.") && name.ends_with(".lock"))
}

impl Candidates {
    /// `paths` and the sidecar directories of their lockfiles, plus `dirs`:
    /// those the lockfiles used before the upgrade. A lockfile that keeps its
    /// graphs outside its default directory goes back to the default once the
    /// upgrade removes its last graph, and the removal must still be committed.
    fn new(paths: &BTreeSet<PathBuf>, dirs: &[PathBuf]) -> Self {
        Self {
            files: paths.iter().map(|p| canonical(p)).collect(),
            dirs: sidecar_dirs(paths)
                .into_iter()
                .chain(dirs.iter().cloned())
                .unique()
                .collect(),
        }
    }

    /// Whether `path` is one of them. Any mise lockfile counts too, such as an
    /// old one a monorepo migration removes.
    fn contains(&self, path: &Path) -> bool {
        let path = canonical(path);
        if self.files.contains(&path) || self.dirs.iter().any(|dir| path.starts_with(dir)) {
            return true;
        }
        path.file_name()
            .is_some_and(|name| is_lockfile_name(&name.to_string_lossy()))
    }
}

/// The config files of `config`, the files they include, and the lockfiles
/// that go with them. Also every config file mise would read in the
/// directories from the current one up to `root`, present or not, so one a
/// verification task creates, such as an ignored mise.local.toml, is noticed
/// and removed again.
fn config_paths(config: &Config, root: &Path) -> BTreeSet<PathBuf> {
    let monorepo_root = config.monorepo_lockfile_root();
    let mut configs = BTreeSet::new();
    for (path, cf) in &config.config_files {
        configs.insert(path.clone());
        // Local includes; a remote one's cached copy is mise's, not the
        // project's.
        configs.extend(
            cf.included_paths()
                .into_iter()
                .filter(|path| !path.starts_with(*crate::dirs::CACHE)),
        );
    }
    if let Ok(cwd) = std::env::current_dir() {
        let root = canonical(root);
        for dir in cwd.ancestors() {
            if !canonical(dir).starts_with(&root) {
                break;
            }
            configs.extend(
                crate::config::DEFAULT_CONFIG_FILENAMES
                    .iter()
                    .filter(|name| !name.contains(['*', '?', '[', '{']))
                    .map(|name| dir.join(name)),
            );
        }
    }
    let lockfiles = configs
        .iter()
        .map(|path| crate::lockfile::lockfile_path_for_config(path, monorepo_root.as_deref()).0)
        .collect_vec();
    configs.extend(lockfiles);
    configs
}

/// The config files mise loads in the directories from the current one up to
/// `root`, conf.d fragments included, by the loader's own patterns.
fn config_fragments(root: &Path) -> BTreeSet<PathBuf> {
    let Ok(cwd) = std::env::current_dir() else {
        return BTreeSet::new();
    };
    let root = canonical(root);
    cwd.ancestors()
        .take_while(|dir| canonical(dir).starts_with(&root))
        .flat_map(|dir| {
            crate::config::config_paths_in_dir_with_filenames(
                dir,
                &crate::config::DEFAULT_CONFIG_FILENAMES,
            )
        })
        .collect()
}

fn remove_new_fragments(root: &Path, fragments: &BTreeSet<PathBuf>) -> Vec<PathBuf> {
    crate::config::clear_config_glob_cache();
    let created = config_fragments(root)
        .difference(fragments)
        .cloned()
        .collect_vec();
    for path in &created {
        if let Err(err) = std::fs::remove_file(path) {
            warn!("could not remove {}: {err}", display_path(path));
        }
    }
    created
}

fn tool_name(tv: &ToolVersion) -> String {
    crate::toolset::install_state::state_short(&tv.ba().short).into_owned()
}

/// Runs the upgrade `run` performs, then turns what it changed into a pull request.
/// What a run did with its branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Outcome {
    /// The branch has what the run planned, and its pull request is open,
    /// with the update ids (see `update_id`) its commit names.
    Published(Vec<String>),
    /// There was nothing to publish.
    Done,
    /// Someone closed this pull request with the same updates, so no other was
    /// opened.
    TurnedDown(u64),
    /// The branch has commits mise did not make, so the run left it alone.
    LeftAlone,
}

pub(super) async fn run<F>(opts: PrOptions, run: F) -> Result<Outcome>
where
    F: std::future::Future<Output = Result<()>>,
{
    let command = opts.command();
    // `mise deps upgrade` checks its own experimental flag before planning.
    if opts.tools {
        Settings::get().ensure_experimental("mise upgrade --pr")?;
    }
    #[cfg(target_os = "linux")]
    if !opts.upgrades.is_empty() {
        mise_util::sandbox::hide_environment_from_children()?;
    }
    let root = crate::git::Git::get_root()
        .wrap_err_with(|| format!("{command} runs in a git repository"))?;
    let git = GitRepo::new(root, !opts.upgrades.is_empty())?;
    let base = match opts.base.clone() {
        Some(base) => base,
        None => git.current_branch()?.ok_or_else(|| {
            eyre!("HEAD is not on a branch; pass --pr-base to name the branch the pull request targets")
        })?,
    };
    let branch = opts
        .branch
        .clone()
        .unwrap_or_else(|| DEFAULT_BRANCH.to_string());
    if branch == base {
        bail!("the pull request branch and its base are both {branch}; pass another --pr-branch");
    }
    let repo = GithubRepo::from_remote_url(&git.remote_url(REMOTE)?)?;
    git.check_push_urls(&repo)?;
    if crate::github::resolve_token_for_api_url(&repo.api_url).is_none() {
        bail!(
            "{command} needs a GitHub token for {}; set GITHUB_TOKEN or see https://mise.jdx.dev/dev-tools/github-tokens.html",
            repo.host
        );
    }
    let head = git.head()?;
    let status_before = git.changed_paths()?;
    let dirty = status_before
        .iter()
        .filter(|(_, untracked)| !**untracked)
        .map(|(path, _)| path)
        .collect_vec();
    if !dirty.is_empty() {
        bail!(
            "commit or stash these changes before {command}, which commits what the upgrade changes:\n{}",
            dirty
                .iter()
                .map(|p| format!("  {}", p.display()))
                .join("\n")
        );
    }
    // git status does not show a change to a file the index marks
    // assume-unchanged or skip-worktree, so neither the checks nor the
    // cleanup would see it.
    git.check_unflagged(command)?;

    let config = Config::get().await?;
    let before = Snapshot::take(&config, &opts, &git.root).await?;
    let mut known = before.source_paths(&config);
    known.extend(config_paths(&config, &git.root));
    let project = opts.project_files(&git)?;
    let mut submodules = BTreeMap::new();
    if !opts.upgrades.is_empty() {
        // Include ignored members in the check without passing the entire
        // workspace on the command line (which can exceed OS limits).
        let index = git.git(&["ls-files", "-z"])?;
        let tracked: HashSet<_> = index.split_terminator('\0').map(Path::new).collect();
        // Git records a submodule as one gitlink. Its committed manifests
        // are valid inputs, but a lockfile must be writable in this repo.
        let nested = if project
            .manifests
            .iter()
            .any(|p| p.ancestors().skip(1).any(|dir| tracked.contains(dir)))
        {
            git.git(&["ls-files", "--recurse-submodules", "-z"])?
        } else {
            String::new()
        };
        let nested: HashSet<_> = nested.split_terminator('\0').map(Path::new).collect();
        let mut missing = Vec::new();
        for path in project.manifests.iter().chain(&project.locks) {
            let in_submodule = project.manifests.contains(path) && nested.contains(path.as_path());
            if in_submodule && !tracked.contains(path.as_path()) {
                for dir in path
                    .ancestors()
                    .skip(1)
                    .filter(|p| !p.as_os_str().is_empty())
                {
                    let root = git.root.join(dir);
                    if root.join(".git").exists() && !submodules.contains_key(&root) {
                        let module = GitRepo::new(root.clone(), true)?;
                        let head = module.head()?;
                        module.check_unflagged(command)?;
                        submodules.insert(root, head);
                    }
                }
            }
            if !tracked.contains(path.as_path()) && !in_submodule {
                missing.push(path.display());
            }
            known.insert(git.root.join(path));
        }
        if !missing.is_empty() {
            bail!(
                "commit these files before running {command}:\n  {}",
                missing.iter().join("\n  ")
            );
        }
    }
    let candidates = Candidates::new(&known, &[]);
    // An untracked config or lockfile would be committed whole, with whatever
    // else it holds, so it has to be committed or ignored first.
    let untracked = status_before
        .iter()
        .filter(|(path, untracked)| **untracked && candidates.contains(&git.root.join(path)))
        .map(|(path, _)| path)
        .collect_vec();
    if !untracked.is_empty() {
        bail!(
            "commit, ignore or remove these files before {command}, which would otherwise commit them:\n{}",
            untracked
                .iter()
                .map(|p| format!("  {}", p.display()))
                .join("\n")
        );
    }
    let git_configs = if opts.upgrades.is_empty() {
        BTreeSet::new()
    } else {
        git.config_files()?
    };
    let gitlinks = opts.gitlinks();
    let start = Start {
        checkouts: deps_upgrade::submodules::Checkouts::read(&git.root, &gitlinks)?,
        gitlinks,
        git_configs: SavedFiles::read(git_configs, [])?,
        head,
        // Config, lockfiles and sidecars outside the commit, such as a parent
        // directory's or an ignored mise.local.toml, are put back from here.
        saved: SavedFiles::read(known.iter().cloned(), sidecar_dirs(&known))?,
        sidecar_dirs: sidecar_dirs(&known),
        // And the untracked files that were there, which git cannot restore.
        untracked: UntrackedFiles::read(
            status_before
                .iter()
                .filter(|(_, untracked)| **untracked)
                .map(|(path, _)| git.root.join(path)),
        )?,
        before,
        known,
        project,
    };

    let target = Target { branch, base };
    let left_alone = std::cell::Cell::new(false);
    let turned_down = std::cell::Cell::new(None);
    let named = std::cell::RefCell::new(vec![]);
    let notes = std::cell::RefCell::new(None);
    let result = publish(
        &opts,
        &git,
        &repo,
        &target,
        &start,
        (&left_alone, &turned_down, &named, &notes),
        run,
    )
    .await;
    if let Ok(Some(_)) = &result {
        opts.published.set(true);
    }
    // A failed resolver must not leave a new push URL for the next git command.
    let config_result = start.git_configs.restore();
    // A failed config restore says nothing about which checkout is active.
    // Always verify HEAD before writing back any files. If the read fails,
    // report it alongside the original error and leave the checkout alone.
    let head_result = git.check_head(&start.head);
    let restore_git = config_result.is_ok() && head_result.is_ok();
    // The initial status check used --ignore-submodules=none, so every
    // initialized submodule started clean, including untracked files.
    // Restore nested worktrees first; checking out a gitlink alone leaves
    // files written by the resolver or the verification task behind.
    let failures = submodules
        .into_iter()
        .rev()
        .filter(|_| restore_git)
        // `start.checkouts` puts back the ones the update moved.
        .filter(|(root, _)| {
            let path = root.strip_prefix(&git.root);
            !path.is_ok_and(|path| start.gitlinks.contains_key(path))
        })
        .map(|(root, head)| {
            if !root.join(".git").exists() || canonical(&root) != root {
                bail!("submodule checkout changed: {}", root.display());
            }
            let module = GitRepo::new(root, true)?;
            module.check_head(&head)?;
            if !module.changed_paths()?.is_empty() || !module.flagged()?.is_empty() {
                module.restore(&BTreeMap::new())?;
            }
            Ok(())
        })
        .collect_vec();
    let failures = failures
        .into_iter()
        .chain(restore_git.then(|| git.restore(&status_before)))
        // Its index has the submodules' commits from before again.
        .chain(restore_git.then(|| start.checkouts.restore()))
        .chain(head_result.is_ok().then(|| start.saved.restore()))
        .chain(head_result.is_ok().then(|| start.untracked.restore()))
        .chain([config_result, head_result])
        .filter_map(Result::err)
        .map(|err| format!("{err:#}"))
        .chain(start.checkouts.left_moved().filter(|_| !restore_git))
        .collect_vec();
    if let Ok(Some(pr)) = &result {
        miseprintln!("{}", pr.html_url);
        // Only now, so that a run stopped while it waits for others leaves the
        // checkout as it was.
        if let Some(pending) = notes.take() {
            Box::pin(notes::publish(&repo, pr, &git.root, pending)).await;
        }
    }
    if !failures.is_empty() {
        let restoring = format!(
            "could not put the checkout back as it was:\n{}",
            failures.iter().map(|f| format!("  {f}")).join("\n")
        );
        return Err(match result {
            Err(err) => eyre!("{err:#}\n\n{restoring}"),
            Ok(_) => eyre!(restoring),
        });
    }
    result.map(|pr| match (left_alone.get(), pr, turned_down.get()) {
        (true, _, _) => Outcome::LeftAlone,
        (false, Some(_), _) => Outcome::Published(named.take()),
        (false, None, Some(number)) => Outcome::TurnedDown(number),
        (false, None, None) => Outcome::Done,
    })
}

/// A rebase someone asked for by ticking the box of pull request `number`.
pub(super) struct RebaseRequest {
    pub number: u64,
    /// The pull request's branch, which the rebase replaces.
    pub branch: String,
    /// The branch it targets, which the rebase starts from.
    pub base: String,
    repo: GithubRepo,
    /// The description, as this run found it.
    body: String,
    /// The comment whose box is ticked. None when the box is in the
    /// description, where older versions of mise put it.
    comments: Vec<Comment>,
}

impl RebaseRequest {
    /// Checks, before anything is planned or pushed, that pull request
    /// `number` is open, comes from this repository, was opened by mise and
    /// has its rebase box ticked, and that the checkout is at the latest
    /// commit of its base: the redone pull request is built on the checkout.
    pub(super) async fn check(number: u64) -> Result<Self> {
        #[derive(Deserialize)]
        struct Ref {
            #[serde(rename = "ref")]
            name: String,
            repo: Option<RefRepo>,
        }
        #[derive(Deserialize)]
        struct RefRepo {
            full_name: String,
        }
        #[derive(Deserialize)]
        struct Pull {
            state: String,
            body: Option<String>,
            user: Option<User>,
            head: Ref,
            base: Ref,
        }
        let root = crate::git::Git::get_root()
            .wrap_err("`mise upgrade --pr-rebase` runs in a git repository")?;
        // The fetch runs with the token, so no hook in the checkout runs.
        let git = GitRepo::new(root, true)?;
        let repo = GithubRepo::from_remote_url(&git.remote_url(REMOTE)?)?;
        git.check_push_urls(&repo)?;
        if crate::github::resolve_token_for_api_url(&repo.api_url).is_none() {
            bail!(
                "--pr-rebase needs a GitHub token for {}; set GITHUB_TOKEN or see https://mise.jdx.dev/dev-tools/github-tokens.html",
                repo.host
            );
        }
        let pull: Pull = repo
            .request(Method::GET, repo.url(&format!("pulls/{number}"))?, None)
            .await?;
        let ours = format!("{}/{}", repo.owner, repo.name);
        let refuse = |why: &str| eyre!("pull request #{number} {why}, so it was not rebased");
        if pull.state != "open" {
            return Err(refuse("is not open"));
        }
        if !pull
            .head
            .repo
            .as_ref()
            .is_some_and(|r| r.full_name.eq_ignore_ascii_case(&ours))
        {
            return Err(refuse(&format!("does not come from a branch of {ours}")));
        }
        let body = pull.body.unwrap_or_default();
        if !body.contains(BODY_MARKER) {
            return Err(refuse("was not opened by mise"));
        }
        let mut comments = repo.rebase_comment(number, pull.user.as_ref()).await?.own;
        comments.retain(|comment| comment.body.as_deref().is_some_and(rebase_ticked));
        // An older mise put the box in the description, where a workflow from
        // then still looks.
        remove_by!("2027.6.0", "upgrade-pr-rebase-box-in-description");
        if comments.is_empty() && !rebase_ticked(&body) {
            return Err(refuse("does not have its rebase box ticked"));
        }
        let (branch, base) = (pull.head.name, pull.base.name);
        let tip = git
            .remote_tip(&repo, &base)?
            .ok_or_else(|| refuse(&format!("targets {base}, which is not on the remote")))?;
        let tip = git.fetch_tip(&repo, &base, &tip)?;
        if git.head()?.commit != tip {
            bail!(
                "this checkout is not at the latest {base} ({tip}), which the rebase of #{number} starts from; check out {base} and pull first"
            );
        }
        Ok(Self {
            number,
            branch,
            base,
            repo,
            body,
            comments,
        })
    }

    /// Whether the pull request changes a file under `.github/workflows`.
    pub(super) async fn changes_workflows(&self) -> Result<bool> {
        #[derive(Deserialize)]
        struct File {
            filename: String,
        }
        for page in 1.. {
            let mut url = self.repo.url(&format!("pulls/{}/files", self.number))?;
            url.query_pairs_mut()
                .append_pair("per_page", "100")
                .append_pair("page", &page.to_string());
            let files: Vec<File> = self.repo.request(Method::GET, url, None).await?;
            if files
                .iter()
                .any(|file| file.filename.starts_with(".github/workflows/"))
            {
                return Ok(true);
            }
            if files.len() < 100 {
                break;
            }
        }
        Ok(false)
    }

    /// Unticks the box once the run is over, so ticking it again retries. A
    /// run that published unticked it already; looking again could untick a
    /// request made since. So could a run whose box changed meanwhile, so it
    /// is unticked only as this run found it.
    pub(super) async fn finish(&self, published: bool) {
        if published {
            return;
        }
        let untick = async {
            // Every box found ticked, so that none is left to ask again.
            let mut unticked = Ok(());
            for comment in &self.comments {
                unticked = unticked.and(self.repo.untick_comment(comment).await);
            }
            let description = self.repo.untick_rebase(self.number, &self.body).await;
            unticked.and(description)
        };
        if let Err(err) = untick.await {
            warn!(
                "could not untick the rebase box of pull request #{}; untick it before ticking it again: {err:#}",
                self.number
            );
        }
    }
}

/// The checkout, the GitHub repository its remote names, and the branch pull
/// requests target: `base`, or else the current one. `what` needs a token for it.
fn remote_repo(base: Option<&str>, what: &str) -> Result<(GitRepo, GithubRepo, String)> {
    let root =
        crate::git::Git::get_root().wrap_err_with(|| format!("{what} needs a git repository"))?;
    let git = GitRepo::new(root, true)?;
    let base = match base {
        Some(base) => base.to_string(),
        None => git.current_branch()?.ok_or_else(|| {
            eyre!("HEAD is not on a branch; pass --pr-base to name the branch the pull requests target")
        })?,
    };
    let repo = GithubRepo::from_remote_url(&git.remote_url(REMOTE)?)?;
    if crate::github::resolve_token_for_api_url(&repo.api_url).is_none() {
        bail!(
            "{what} needs a GitHub token for {}; set GITHUB_TOKEN or see https://mise.jdx.dev/dev-tools/github-tokens.html",
            repo.host
        );
    }
    Ok((git, repo, base))
}

/// The branches that `wanted` accepts whose open pull requests to `base`, or
/// without one to the current branch, mise opened and have merge conflicts,
/// with the pull requests' numbers.
pub(super) async fn conflicting(
    base: Option<&str>,
    wanted: impl Fn(&str) -> bool,
) -> Result<BTreeMap<String, u64>> {
    let (git, repo, base) = remote_repo(base, "--pr-conflicts")?;
    git.check_push_urls(&repo)?;
    let mut branches = BTreeMap::new();
    for (number, branch) in repo.open_mise_pulls(&base).await? {
        if wanted(&branch) && repo.has_conflicts(number).await? {
            branches.insert(branch, number);
        }
    }
    Ok(branches)
}

/// Open pull requests of mise, to read files as they have them.
pub(super) struct OpenPulls {
    git: GitRepo,
    /// The number, branch and commit of each.
    pulls: Vec<(u64, String, String)>,
}

/// One of [`OpenPulls`].
pub(super) struct OpenPull<'a> {
    git: &'a GitRepo,
    pull: &'a (u64, String, String),
}

impl OpenPulls {
    /// The ones on the branches that `wanted` accepts, to `base`, or without one to
    /// the current branch.
    pub(super) async fn read(base: Option<&str>, wanted: impl Fn(&str) -> bool) -> Result<Self> {
        let (git, repo, base) = remote_repo(base, "--pr-security")?;
        git.check_push_urls(&repo)?;
        let mut pulls = vec![];
        for (number, branch) in repo.open_mise_pulls(&base).await? {
            if !wanted(&branch) {
                continue;
            }
            if let Some(tip) = git.remote_tip(&repo, &branch)? {
                let tip = git.fetch_tip(&repo, &branch, &tip)?;
                pulls.push((number, branch, tip));
            }
        }
        Ok(Self { git, pulls })
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = OpenPull<'_>> {
        let git = &self.git;
        self.pulls.iter().map(move |pull| OpenPull { git, pull })
    }
}

impl OpenPull<'_> {
    pub(super) fn number(&self) -> u64 {
        self.pull.0
    }

    pub(super) fn branch(&self) -> &str {
        &self.pull.1
    }

    /// The file at `path` in the checkout, as the pull request has it.
    pub(super) fn file(&self, path: &Path) -> Option<String> {
        let path = canonical(path);
        let path = path.strip_prefix(canonical(&self.git.root)).ok()?;
        let path = path.to_str()?.replace('\\', "/");
        let object = format!("{}:{path}", self.pull.2);
        self.git.git(&["cat-file", "blob", &object]).ok()
    }
}

/// The branches on the remote whose names start with `prefix`.
pub(super) fn remote_branches(prefix: &str) -> Result<Vec<String>> {
    let root = crate::git::Git::get_root()?;
    let git = GitRepo::new(root, false)?;
    let repo = GithubRepo::from_remote_url(&git.remote_url(REMOTE)?)?;
    let mut cmd = git.remote_cmd(&repo)?;
    let pattern = format!("refs/heads/{prefix}*");
    cmd.args(["ls-remote", "--quiet", "--heads", REMOTE, &pattern]);
    let out = git.read(cmd, None)?;
    Ok(out
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .filter_map(|(_, name)| name.strip_prefix("refs/heads/"))
        .filter(|name| name.starts_with(prefix))
        .map(str::to_string)
        .collect())
}

#[derive(Default, PartialEq, Eq)]
struct ProjectFiles {
    manifests: BTreeSet<PathBuf>,
    locks: BTreeSet<PathBuf>,
}

/// What `run` records before the upgrade.
struct Start {
    git_configs: SavedFiles,
    head: Head,
    project: ProjectFiles,
    before: Snapshot,
    known: BTreeSet<PathBuf>,
    saved: SavedFiles,
    /// The lockfiles' sidecar directories before the upgrade.
    sidecar_dirs: Vec<PathBuf>,
    untracked: UntrackedFiles,
    /// The submodules the update moves.
    gitlinks: deps_upgrade::submodules::Gitlinks,
    /// Their checkouts, which a verification task gets as the pull request
    /// has them.
    checkouts: deps_upgrade::submodules::Checkouts,
}

impl Start {
    fn check_git_config(&self) -> Result<()> {
        if !self.git_configs.changed().is_empty() {
            bail!("Git configuration changed during the upgrade, so no pull request was opened");
        }
        Ok(())
    }
}

/// An untracked file as it was: its bytes and permissions, or where it
/// linked to.
enum Untracked {
    File(Vec<u8>, std::fs::Permissions),
    Link(PathBuf),
}

/// The untracked files that were there before the run, which git cannot put
/// back. A directory git lists, such as a nested repository, is left alone.
/// A link on Windows, where a junction or a directory link cannot be told
/// apart reliably enough to recreate it, is refused.
struct UntrackedFiles(Vec<(PathBuf, Untracked)>);

impl UntrackedFiles {
    fn read(paths: impl IntoIterator<Item = PathBuf>) -> Result<Self> {
        let mut files = vec![];
        for path in paths {
            let shown = || format!("reading {}", display_path(&path));
            let meta = std::fs::symlink_metadata(&path).wrap_err_with(shown)?;
            let kept = if meta.file_type().is_symlink() {
                if cfg!(windows) {
                    bail!(
                        "commit, ignore or remove {} before opening an upgrade pull request: an untracked link cannot be put back on Windows",
                        display_path(&path)
                    );
                }
                Untracked::Link(std::fs::read_link(&path).wrap_err_with(shown)?)
            } else if meta.is_file() {
                Untracked::File(
                    std::fs::read(&path).wrap_err_with(shown)?,
                    meta.permissions(),
                )
            } else {
                continue;
            };
            files.push((path, kept));
        }
        Ok(Self(files))
    }

    fn restore(&self) -> Result<()> {
        let mut failures = vec![];
        for (path, kept) in &self.0 {
            let meta = std::fs::symlink_metadata(path).ok();
            let is_link = meta.as_ref().is_some_and(|m| m.file_type().is_symlink());
            let is_file = meta.as_ref().is_some_and(|m| m.is_file());
            let unchanged = match kept {
                Untracked::File(bytes, permissions) => {
                    is_file
                        && std::fs::read(path).ok().as_ref() == Some(bytes)
                        && meta.as_ref().map(|m| m.permissions()).as_ref() == Some(permissions)
                }
                Untracked::Link(target) => {
                    is_link && std::fs::read_link(path).ok().as_ref() == Some(target)
                }
            };
            if unchanged {
                continue;
            }
            let result = (|| -> Result<()> {
                // A regular file that was one is written in place, which
                // keeps its permissions; anything else in the way (a link,
                // or a file where a link was) is removed first. On Windows a
                // directory link is removed as a directory.
                let in_place = is_file && matches!(kept, Untracked::File(..));
                if meta.is_some() && !in_place {
                    std::fs::remove_file(path).or_else(|_| std::fs::remove_dir(path))?;
                }
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                match kept {
                    // Only the permissions changed: nothing to write.
                    Untracked::File(bytes, permissions)
                        if in_place && std::fs::read(path).ok().as_ref() == Some(bytes) =>
                    {
                        std::fs::set_permissions(path, permissions.clone())?;
                    }
                    Untracked::File(bytes, permissions) => {
                        // A file the run made read-only gets its old permissions
                        // back first, with the owner allowed to write on Unix.
                        if in_place && meta.as_ref().is_some_and(|m| m.permissions().readonly()) {
                            #[cfg(unix)]
                            let writable = {
                                use std::os::unix::fs::PermissionsExt;
                                std::fs::Permissions::from_mode(permissions.mode() | 0o200)
                            };
                            #[cfg(not(unix))]
                            let writable = permissions.clone();
                            std::fs::set_permissions(path, writable)?;
                        }
                        std::fs::write(path, bytes)?;
                        std::fs::set_permissions(path, permissions.clone())?;
                    }
                    Untracked::Link(target) => file_symlink(target, path)?,
                }
                Ok(())
            })();
            if let Err(err) = result {
                failures.push(format!("{}: {err}", display_path(path)));
            }
        }
        if !failures.is_empty() {
            bail!("{}", failures.join("; "));
        }
        Ok(())
    }
}

/// Creates the symlink `link` to the file `target` as it was.
fn file_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link)
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_file(target, link)
    }
}

/// What [`publish`] finds besides the pull request: whether it left the branch
/// alone, the closed pull request that turned the update down, the updates it
/// published, and the release notes left to look up.
type Found<'a> = (
    &'a std::cell::Cell<bool>,
    &'a std::cell::Cell<Option<u64>>,
    &'a std::cell::RefCell<Vec<String>>,
    &'a std::cell::RefCell<Option<notes::Pending>>,
);

/// Runs the upgrade, commits what it changed, and opens or updates the pull
/// request. Returns no pull request when the upgrade changed nothing.
async fn publish<F>(
    opts: &PrOptions,
    git: &GitRepo,
    repo: &GithubRepo,
    target: &Target,
    start: &Start,
    (left_alone, turned_down, named, notes): Found<'_>,
    run: F,
) -> Result<Option<PullRequest>>
where
    F: std::future::Future<Output = Result<()>>,
{
    // A branch the run no longer plans matters only while its pull request
    // is open: a closed one's branch stays, and need not be fetched again.
    if opts.unplanned
        && repo
            .open_target_pull(target, opts.only)
            .await?
            .filter(PullRequest::is_mise)
            .is_none()
    {
        debug!("{} has no open pull request to close", target.branch);
        return Ok(None);
    }
    // The rebase boxes as they are before the update is made, which are the
    // ones its push answers: a box ticked from here on stays ticked.
    let boxes = match opts.rebasable() {
        true => match repo.rebase_boxes(&target.branch, &target.base).await {
            Ok(boxes) => boxes,
            // A requested rebase that published without them would leave its
            // box ticked, so it stops here and unticks it for a retry.
            Err(err) if opts.rebase.is_some() => return Err(err),
            Err(err) => {
                warn!(
                    "could not read the rebase box of {}: {err:#}",
                    target.branch
                );
                Vec::new()
            }
        },
        false => Vec::new(),
    };
    // Someone else's commits on the branch are theirs: leave them, and the
    // pull request, alone rather than force-push over them.
    let tip = match git.remote_tip(repo, &target.branch)? {
        Some(sha) => Some(git.fetch_tip(repo, &target.branch, &sha)?),
        None => None,
    };
    // Fixup commits on top of mise's commit, which a trailer or their author
    // marks, are replaceable. Anything else is someone else's work, unless a
    // ticked rebase box asks for it to be replaced.
    let own = match &tip {
        Some(tip) => git.own_commit(repo, &target.branch, tip, &opts.fixup_authors)?,
        None => None,
    };
    let foreign = tip.is_some() && own.is_none();
    let fixups = own.as_ref().map_or(0, |own| own.fixups.len());
    if foreign && opts.rebase.is_none() {
        let undo = match opts.rebasable() {
            true => "delete the branch or tick the rebase box in its pull request",
            false => "delete the branch",
        };
        warn!(
            "{} has commits mise did not make, so it was left alone; keep what you need from it, then {undo} to let mise update it again",
            target.branch
        );
        if opts.rebasable() {
            match repo.open_target_pull(target, opts.only).await {
                Ok(Some(pull)) => repo.offer_rebase(&pull, &target.base, &[]).await,
                Ok(None) => {}
                Err(err) => warn!(
                    "could not look for the pull request of {}: {err:#}",
                    target.branch
                ),
            }
        }
        left_alone.set(true);
        return Ok(None);
    }
    // A branch of the same name that a run for another group made is that
    // run's: leave it, and its pull request, alone. So is a group's branch to
    // a plain `--pr` run. A group takes over mise's commit from a plain run,
    // as when it replaces a script of `--pr-branch` runs.
    let owner = match (&own, &tip) {
        (Some(own), _) => git.group_of(&own.commit)?,
        (None, Some(tip)) => git.group_of(tip)?,
        (None, None) => None,
    };
    if let Some(owner) = &owner
        && Some(owner) != opts.group.as_ref()
    {
        let ours = match &opts.group {
            Some(group) => format!("upgrade group {group}"),
            None => "a mise upgrade --pr run without groups".to_string(),
        };
        warn!(
            "{} holds the commit of upgrade group {owner}, not of {ours}, so it was left alone",
            target.branch
        );
        left_alone.set(true);
        return Ok(None);
    }
    // Only the group's own commit is retired before it lands, and only when
    // another pull request of the group published the update it makes.
    let retire = match &own {
        Some(own) if opts.retire && owner.is_some() => {
            carries_its_update(&git.message(&own.commit)?, &opts.carries)
        }
        _ => false,
    };
    // What mise's commit changed, and with its fixups, every file a commit
    // on the branch changed, even one a later fixup put back. Read now:
    // fetching the base into a shallow checkout can cut off the commit's
    // parent.
    let (own_files, tip_files) = match &own {
        Some(own) => {
            let own_files = git.changed_between(&format!("{}^", own.commit), &own.commit)?;
            let mut tip_files = own_files.clone();
            for fixup in &own.fixups {
                tip_files.extend(git.changed_between(&format!("{fixup}^"), fixup)?);
            }
            (own_files, tip_files.into_iter().unique().collect_vec())
        }
        None => (vec![], vec![]),
    };
    // Whether the base still has every file a commit on the branch changed as
    // mise's commit started from, read before the upgrade too.
    let inputs_unchanged = match &own {
        Some(own) if !own.fixups.is_empty() => {
            git.same_files(&tip_files, &format!("{}^", own.commit), &start.head.commit)?
        }
        _ => false,
    };
    run.await?;
    // A project manifest can itself be a mise config (for example, a
    // custom pyproject.toml). Keep the tool bump but reject subsequent
    // edits by the resolver. Cleanup still uses the pre-upgrade snapshot.
    let shared = SavedFiles::read(
        start
            .project
            .manifests
            .iter()
            .map(|p| git.root.join(p))
            .filter(|path| start.before.config.config_files.contains_key(path)),
        [],
    )?;
    let mut verified_cargo = None;
    if !opts.upgrades.is_empty() {
        let fragments = config_fragments(&git.root);
        let update =
            deps_upgrade::run_all(&opts.upgrades, Some((&git.root, &start.project.manifests)))
                .await;
        git.check_head(&start.head)?;
        let created = remove_new_fragments(&git.root, &fragments);
        verified_cargo = update?;
        if opts.verify.is_some() {
            start.checkouts.update_to_verify()?;
        }
        if !created.is_empty() {
            bail!(
                "dependency resolution created {}, so no pull request was opened",
                created.iter().map(display_path).join(", ")
            );
        }
    }

    start.check_git_config()?;
    // A config file outside the repository, such as a parent directory's or
    // one it includes, cannot go into the pull request, which would then not
    // match what was upgraded. A lockfile outside it, such as the global one,
    // can be relocked by an install without any request changing.
    let root = canonical(&git.root);
    let changes = start.saved.changed();
    if let Some(file) = shared.changed().into_iter().next().or_else(|| {
        changes
            .iter()
            .find(|file| {
                file.strip_prefix(&git.root)
                    .is_ok_and(|path| start.project.manifests.contains(path))
                    && !shared.has_file(file)
            })
            .cloned()
    }) {
        bail!(
            "{} changed during a lockfile update, so no pull request was opened",
            file.display()
        );
    }
    let outside = changes
        .into_iter()
        .filter(|path| !canonical(path).starts_with(&root) && start.saved.has_file(path))
        .filter(|path| {
            !path
                .file_name()
                .is_some_and(|name| is_lockfile_name(&name.to_string_lossy()))
        })
        .collect_vec();
    if !outside.is_empty() {
        bail!(
            "the upgrade changed {}, outside the repository, so no pull request was opened; name the tools to upgrade",
            outside.iter().map(display_path).join(", ")
        );
    }

    let before = &start.before;
    let mut known = start.known.clone();
    let config = Config::reset().await?;
    let after = Snapshot::take(&config, opts, &git.root).await?;
    known.extend(after.source_paths(&config));
    known.extend(config_paths(&config, &git.root));
    let candidates = Candidates::new(&known, &start.sidecar_dirs);
    let changed_files = || -> Result<Vec<PathBuf>> {
        Ok(git
            .changed_paths()?
            .into_keys()
            .filter(|path| {
                start.gitlinks.contains_key(path) || candidates.contains(&git.root.join(path))
            })
            // Without a tool upgrade, a new config or lockfile the update
            // created is not one of its files and stays out.
            .filter(|path| {
                opts.tools
                    || start.project.locks.contains(path)
                    || start.gitlinks.contains_key(path)
            })
            .collect())
    };
    // Without a tool upgrade, nothing but the update's own files belongs in
    // it. Look at every tracked file, not only the ones a commit would take.
    // A flag set during the run would hide a change from git status.
    let check_owned = |when: &str| -> Result<()> {
        git.check_unflagged(opts.command())?;
        if opts.tools {
            return Ok(());
        }
        let changed = git
            .changed_paths()?
            .into_iter()
            .filter(|(_, untracked)| !untracked)
            .map(|(path, _)| path);
        for file in changed {
            if !start.project.locks.contains(&file) && !start.gitlinks.contains_key(&file) {
                bail!(
                    "{} changed {when}, so no pull request was opened",
                    file.display()
                );
            }
        }
        Ok(())
    };
    let files = changed_files()?;
    if opts.project_files(git)? != start.project {
        bail!("workspace membership changed during the upgrade, so no pull request was opened");
    }
    check_owned("during the dependency update")?;
    if files.is_empty() && foreign {
        // A rebase with nothing to commit has nothing to replace them with.
        warn!(
            "nothing is left to update from {}, so the commits on {} were left as they are; close its pull request if it is no longer needed",
            target.base, target.branch
        );
        return Ok(None);
    }
    if files.is_empty() {
        // The pull request is stale only when everything mise's commit
        // changed is already on the base it targets: a narrower run, or one
        // with a later release-age cutoff, changes nothing either, and the
        // checkout may be ahead of the base.
        if let Some(tip) = &tip {
            let base = match git.remote_tip(repo, &target.base)? {
                Some(sha) => git.fetch_tip(repo, &target.base, &sha)?,
                None => String::new(),
            };
            // With fixups, their files have to be on the base too.
            let landed = !base.is_empty() && git.same_files(&tip_files, tip, &base)?;
            // Fixups another pull request does not carry stay until they land.
            let close = landed || ((retire || opts.resolved) && fixups == 0);
            if retire && !landed && fixups > 0 {
                info!(
                    "{} has fixup commits that are not on {}, so its pull request stays open",
                    target.branch, target.base
                );
            } else if !close {
                info!(
                    "{} still has updates that are not on {}, so its pull request stays open",
                    target.branch, target.base
                );
                // Auto-merge isn't turned on here: this run made no commit,
                // and the tip's trailers don't show who pushed it. The next
                // run that pushes mise's commit turns it on.
            }
            let open = match close || fixups > 0 {
                true => repo
                    .open_target_pull(target, opts.only)
                    .await?
                    .filter(PullRequest::is_mise),
                false => None,
            };
            // A rebase closes only the pull request whose box was ticked.
            let pull = open
                .as_ref()
                .filter(|_| close)
                .filter(|pull| opts.rebase.is_none_or(|number| pull.number == number));
            // A commit besides mise's and its fixups means the pull request
            // also carries commits from the checkout it was made in that the
            // base lacks. GitHub lists the ones the base lacks, which a
            // shallow checkout cannot tell.
            let ours: HashSet<&str> = match &own {
                Some(own) => std::iter::once(&own.commit)
                    .chain(&own.fixups)
                    .map(String::as_str)
                    .collect(),
                None => HashSet::from([tip.as_str()]),
            };
            let pull = match pull {
                Some(pull)
                    if !repo
                        .pull_commits(pull.number)
                        .await?
                        .is_some_and(|commits| {
                            commits.iter().all(|c| ours.contains(c.sha.as_str()))
                        }) =>
                {
                    info!(
                        "pull request #{} has commits besides mise's and its fixups that are not on {}, so it stays open",
                        pull.number, target.base
                    );
                    None
                }
                pull => pull,
            };
            let unchanged = |git: &GitRepo| -> Result<bool> {
                Ok(git.remote_tip(repo, &target.branch)?.as_ref() == Some(tip)
                    && git.remote_tip(repo, &target.base)?.as_deref() == Some(base.as_str()))
            };
            let mut closed = false;
            if let Some(pull) = pull
                && unchanged(git)?
            {
                info!(
                    "closing pull request #{}, which has nothing left to update",
                    pull.number
                );
                let Some(bodies) = repo.close(pull.number).await? else {
                    info!("pull request #{} was closed already", pull.number);
                    return Ok(None);
                };
                // GitHub cannot make the close depend on the branch tips, so
                // look again: a commit pushed meanwhile reopens it. So does a
                // failed look, since a later run only finds open ones.
                match unchanged(git) {
                    Ok(true) => {
                        closed = true;
                        let body = match landed {
                            true => CLOSE_COMMENT
                                .replace("{base}", &target.base)
                                .replace("{commit}", &base),
                            false if opts.resolved => {
                                RESOLVED_COMMENT.replace("{base}", &target.base)
                            }
                            false => RETIRE_COMMENT.to_string(),
                        };
                        repo.comment(pull.number, &body).await?;
                    }
                    Ok(false) => {
                        warn!(
                            "{} changed while its pull request was being closed, so #{} was reopened",
                            target.branch, pull.number
                        );
                        repo.reopen(pull.number, &bodies).await?;
                    }
                    Err(err) => {
                        repo.reopen(pull.number, &bodies).await?;
                        return Err(err.wrap_err(format!(
                            "could not check {} after closing #{}, so it was reopened",
                            target.branch, pull.number
                        )));
                    }
                }
            }
            if !closed
                && fixups > 0
                && let Some(pull) = open.filter(PullRequest::merges_automatically)
            {
                info!(
                    "pull request #{} has fixup commits, so it is left for review rather than merged automatically",
                    pull.number
                );
                repo.disable_auto_merge(&pull).await?;
            }
        }
        if !opts.tools {
            info!("the update changed nothing, so there is no pull request to open");
            return Ok(None);
        }
        info!(
            "the upgrade changed no config or lockfile, so there is no pull request to open; without a lockfile, pass --bump to write new versions to the config"
        );
        return Ok(None);
    }
    let release_notes = opts
        .release_notes
        .unwrap_or_else(|| super::upgrade_groups::release_notes(&config));
    let mut tools = tool_changes(before, &after);
    for change in &mut tools {
        change.release_urls = release_urls(&config, &after, change).await;
    }
    let mut advisories = fixed_advisories(before, &after, &tools).await;
    let locks = &start.project.locks;
    advisories.extend(fixed_package_advisories(git, &start.head.commit, &files, locks).await);

    let title = opts.title.clone().unwrap_or_else(|| {
        let locks = files
            .iter()
            .filter(|file| start.project.locks.contains(*file))
            .count();
        if locks == 0 {
            default_title(&tools)
        } else if locks == files.len() {
            "Update project dependencies".to_string()
        } else {
            "Upgrade tools and project dependencies".to_string()
        }
    });
    let title = match &opts.subject {
        Some(subject) => subject.render(&title)?,
        None => title,
    };
    let changes = opts
        .upgrades
        .planned
        .iter()
        .flat_map(|planned| planned.changes.iter().cloned())
        .collect_vec();
    advisories.extend(fixed_action_advisories(&changes).await);
    let lock_changes = lockfile_changes(git, &start.head.commit, &files, &start.project.locks);
    // A planned change names its file relative to the project.
    let project = canonical(&std::env::current_dir()?);
    let project = project.strip_prefix(&root).unwrap_or(Path::new(""));
    let located = changes
        .iter()
        .cloned()
        .map(|mut change| {
            change.path = project.join(change.path);
            change
        })
        .collect_vec();
    let updates = closed::Updates::new(
        &git.root,
        &files,
        &start.project.locks,
        &tools,
        &located,
        &lock_changes,
    );
    // Someone who closes a pull request does not want its updates, so they
    // wait for one that adds something. An open pull request is asked for.
    let open = repo.open_target_pull(target, opts.only).await?;
    if let Some(number) = opts.only
        && open.is_none()
    {
        info!(
            "pull request #{number} was closed during the run, so nothing was pushed to {}",
            target.branch
        );
        return Ok(None);
    }
    if opts.rebase.is_none()
        && open.is_none()
        && let Some(pull) = updates
            .turned_down(repo, target, &opts.fixup_authors)
            .await?
    {
        info!(
            "pull request #{} with these updates was closed, so no other was opened; reopen it to have them after all, or wait for a newer version: {}",
            pull.number, pull.html_url
        );
        turned_down.set(Some(pull.number));
        return Ok(None);
    }
    let body = pr_body(
        &tools,
        &located,
        (&lock_changes, &start.project.locks),
        &advisories,
        &files,
        opts.command(),
        &updates,
    );
    let mut message = commit_message(&title, &tools, &changes);
    if let Some(group) = &opts.group {
        let updates = group_updates(opts);
        *named.borrow_mut() = updates.iter().map(|(id, _)| id.clone()).collect();
        let updates = updates
            .iter()
            .map(|(update, breaking)| {
                let breaking = if *breaking { BREAKING_MARK } else { "" };
                format!("{UPDATE_TRAILER}: {update}{breaking}\n")
            })
            .collect::<String>();
        message = format!(
            "{}\n\n{updates}{GROUP_TRAILER}: {group}\n",
            message.trim_end()
        );
    }
    // Committed before verification, so nothing the task writes can get in.
    git.check_head(&start.head)?;
    let commit = git.commit_paths(
        &start.head.commit,
        (&files, &start.gitlinks),
        &message,
        &target.branch,
        !opts.upgrades.is_empty() && opts.verify.is_some(),
    )?;

    if let Some((path, contents)) = verified_cargo {
        // Check the immutable blob, including any changes a later resolver
        // or Git clean filter might have introduced before staging.
        let path = canonical(&path);
        let relative = path.strip_prefix(&root)?;
        let mut object = std::ffi::OsString::from(format!("{commit}:"));
        for (index, component) in relative.iter().enumerate() {
            if index > 0 {
                object.push("/");
            }
            object.push(component);
        }
        let blob = git.cmd().args(["cat-file", "blob"]).arg(object).output()?;
        if !blob.status.success() || !matches_verified_lockfile(&blob.stdout, &contents) {
            bail!("committed Cargo.lock differs from the release age check");
        }
    }

    if let Some(task) = &opts.verify {
        info!("verifying the upgrade with `mise run {task}`");
        let committed = files
            .iter()
            .map(|f| std::fs::read(git.root.join(f)).ok())
            .collect_vec();
        // Config git does not see, such as an ignored mise.local.toml, can
        // change the tools the task runs with too. Lockfiles outside the
        // repository are left out: the task's own installs can relock the
        // global lockfile, and the restore puts them back anyway.
        let inside: BTreeSet<PathBuf> = known
            .iter()
            .filter(|path| canonical(path).starts_with(&root))
            .cloned()
            .collect();
        // Config files outside it, such as a parent directory's, are
        // compared too; only lockfiles are left out there.
        let outside_configs = known.iter().filter(|path| {
            !canonical(path).starts_with(&root)
                && !path
                    .file_name()
                    .is_some_and(|name| is_lockfile_name(&name.to_string_lossy()))
        });
        let loaded = SavedFiles::read(
            inside.iter().chain(outside_configs).cloned(),
            sidecar_dirs(&inside),
        )?;
        let fragments = config_fragments(&git.root);
        // Forced, and without the artifact cache: outputs from before the
        // upgrade must not count as a pass.
        let mut verify = Command::new(&*crate::env::MISE_BIN);
        verify
            .args(["run", "--force", "--task-cache", "off"])
            .envs(crate::env::mise_env_for_child());
        if opts.verify_task_only {
            verify.arg("--no-global");
            verify.env(crate::env::MISE_TASK_NAMES_ONLY_ENV, "1");
        }
        verify.arg(task);
        // A dependency update's task, and one an [upgrade_prs] group names,
        // which the project picked rather than the operator, get no token.
        if !opts.upgrades.is_empty() || opts.group.is_some() {
            // The child reloads config and task env after it starts. Mark the
            // names as inherited secrets so task preparation strips them again.
            let tokens = deps_upgrade::github_token_vars();
            let keys = crate::env::INHERITED_SECRET_KEYS
                .iter()
                .map(String::as_str)
                .chain(tokens.iter().map(String::as_str))
                .join(",");
            verify.env(crate::env::SECRET_KEYS_MARKER, keys);
            for key in tokens {
                verify.env_remove(key);
            }
        }
        let status = verify
            .status()
            .wrap_err_with(|| format!("running `mise run {task}`"))?;
        // A config fragment the task created, such as an ignored
        // `.mise/conf.d/local.toml`, is mise config too. It is removed again.
        git.check_head(&start.head)?;
        let created = remove_new_fragments(&git.root, &fragments);
        start.check_git_config()?;
        if !status.success() {
            bail!("`mise run {task}` failed, so no pull request was opened");
        }
        if !created.is_empty() {
            bail!(
                "`mise run {task}` created {}, so no pull request was opened",
                created.iter().map(display_path).join(", ")
            );
        }
        // The pull request has to be what passed verification.
        if opts.project_files(git)? != start.project {
            bail!(
                "workspace membership changed during verification, so no pull request was opened"
            );
        }
        check_owned("during verification")?;
        start
            .checkouts
            .check_verified()
            .wrap_err("no pull request was opened")?;
        let now = changed_files()?;
        let rewritten = now
            .iter()
            .filter(|f| match files.iter().position(|c| c == *f) {
                Some(i) => std::fs::read(git.root.join(f)).ok() != committed[i],
                // A file git did not list before, such as a mise.local.toml
                // the task stopped ignoring, is new only if mise did not
                // know it; `loaded` compares the ones it did.
                None => !loaded.has(&git.root.join(f)),
            })
            .chain(files.iter().filter(|f| !now.contains(f)))
            .map(|f| f.display().to_string())
            .chain(loaded.changed().iter().map(display_path))
            .unique()
            .collect_vec();
        if !rewritten.is_empty() {
            bail!(
                "`mise run {task}` changed {}, so no pull request was opened",
                rewritten.join(", ")
            );
        }
        Config::reset().await?;
    }

    // Fixups stay while the update is the one mise's commit already makes,
    // and passed verification as one would be published: the same files,
    // with the same contents, from a base that has not changed any file a
    // commit on the branch changed (both the checkout and the remote base).
    // A new update, or a base that changed one of those files, rebuilds the
    // branch without them, and so does a ticked rebase box. So does a branch
    // with no open pull request, which gets a new one; any open one keeps
    // them, whoever wrote its description, as long as the branch is still
    // where this run read it.
    let remote_base_unchanged = || -> Result<bool> {
        let Some(base) = git.remote_tip(repo, &target.base)? else {
            return Ok(false);
        };
        if base == start.head.commit {
            return Ok(true);
        }
        let base = git.fetch_tip(repo, &target.base, &base)?;
        git.same_files(&tip_files, &start.head.commit, &base)
    };
    if let Some(own) = own.as_ref().filter(|own| !own.fixups.is_empty())
        && opts.rebase.is_none()
        && inputs_unchanged
        && files.iter().map(PathBuf::as_path).collect::<BTreeSet<_>>()
            == own_files.iter().map(Path::new).collect::<BTreeSet<_>>()
        && git.same_files(&own_files, &commit, &own.commit)?
        && let Some(pull) = repo.open_target_pull(target, opts.only).await?
        && git.remote_tip(repo, &target.branch)? == tip
        && remote_base_unchanged()?
    {
        info!(
            "{} already has this update, with {} fixup commit{} on top, so it was left as it is",
            target.branch,
            own.fixups.len(),
            if own.fixups.len() == 1 { "" } else { "s" }
        );
        // Fixups are commits besides mise's, which `auto_merge` leaves for
        // review: auto-merge an earlier run turned on goes off.
        if pull.is_mise() && pull.merges_automatically() {
            info!(
                "pull request #{} has fixup commits, so it is left for review rather than merged automatically",
                pull.number
            );
            repo.disable_auto_merge(&pull).await?;
        }
        // It publishes the update only while the fixups left mise's files as
        // they were: a group could otherwise retire another pull request for
        // an update this one no longer makes.
        if let Some(tip) = &tip
            && !git.same_files(&own_files, tip, &own.commit)?
        {
            info!(
                "the fixup commits on {} changed the files of mise's update, so it does not count as publishing it",
                target.branch
            );
            return Ok(None);
        }
        if opts.rebasable() {
            repo.offer_rebase(&pull, &target.base, &[]).await;
        }
        return Ok(Some(pull));
    }
    if fixups > 0 {
        info!(
            "replacing the fixup commits on {} with the new update",
            target.branch
        );
    }

    repo.check_base(&target.branch, &target.base).await?;
    git.check_head(&start.head)?;
    // Verification can take a while, and someone can close the pull request in
    // the meantime: that turns its updates down too.
    if opts.rebase.is_none()
        && let Some(open) = &open
        && repo
            .open_target_pull(target, opts.only)
            .await?
            .is_none_or(|now| now.number != open.number)
    {
        info!(
            "pull request #{} was closed during the run, so nothing was pushed to {}",
            open.number, target.branch
        );
        return Ok(None);
    }
    if let Some(number) = opts.rebase {
        // The box was checked on this pull request: redo it only while it is
        // still the branch's open one, rather than open another, and replace
        // the commits on its branch only then.
        let open = repo.open_target_pull(target, opts.only).await?;
        if open.as_ref().map(|pr| pr.number) != Some(number) {
            bail!(
                "pull request #{number} is no longer the open pull request of {}, so it was not rebased",
                target.branch
            );
        }
        if foreign {
            info!(
                "replacing the commits mise did not make on {}, as its rebase box asks",
                target.branch
            );
        }
    }
    // Auto-merge turned on earlier merges whatever is pushed. Unless the
    // checkout is the base's tip or behind it, the push carries its other
    // commits, so it goes off first; `auto_merge` turns it on again for
    // mise's commit alone. A failure here stops the push rather than leave
    // it on. GitHub answers whether the checkout is behind, since a shallow
    // clone's history may not reach it; a base or commit it can't compare
    // counts as one the checkout is ahead of.
    let last = repo.open_target_pull(target, opts.only).await?;
    if let Some(number) = opts.only
        && last.is_none()
    {
        // Another one on the branch may merge automatically, so don't push.
        info!(
            "pull request #{number} was closed during the run, so nothing was pushed to {}",
            target.branch
        );
        return Ok(None);
    }
    if let Some(open) = last.filter(|pull| pull.is_mise() && pull.merges_automatically()) {
        let behind = match git.remote_tip(repo, &target.base)? {
            Some(base) if base == start.head.commit => true,
            Some(base) => repo
                .contains(&base, &start.head.commit)
                .await
                .unwrap_or(false),
            None => false,
        };
        if !behind {
            repo.disable_auto_merge(&open).await?;
        }
    }
    git.push(repo, &commit, &target.branch, tip.as_deref())?;
    let known = opts.rebase.or(open.map(|pull| pull.number));
    let Some(pull) = repo
        .open_or_update(target, &title, &body, known, opts.rebase.is_some())
        .await?
    else {
        return Ok(None);
    };
    if let Some(label) = opts.label.filter(|_| known.is_none() && pull.is_mise()) {
        repo.add_label(pull.number, label).await;
    }
    if opts.rebasable() {
        repo.offer_rebase(&pull, &target.base, &boxes).await;
    }
    if opts.automerge {
        auto_merge(repo, &pull, &commit).await;
    }
    if release_notes && pull.is_mise() {
        let direct = opts
            .upgrades
            .locks
            .iter()
            .chain(opts.upgrades.planned.iter().filter_map(|p| p.lock()))
            .filter_map(|lock| lock.dependency_names().ok())
            .flatten()
            .collect();
        let updates = notes::Updates {
            tools,
            changes,
            lock_changes,
            direct,
        };
        notes.replace(Some(Box::pin(notes::prepare(repo, commit, updates)).await));
    }
    Ok(Some(pull))
}

/// Turns on auto-merge for `pull`, at `head`, the commit mise pushed or
/// checked, when it is mise's and carries only mise's commit. Someone else's
/// pull request on the branch is theirs to merge, and more commits mean the
/// checkout it was made in was ahead of the base: those commits are for
/// review, so auto-merge an earlier run turned on is turned off.
async fn auto_merge(repo: &GithubRepo, pull: &PullRequest, head: &str) {
    if !pull.is_mise() {
        return;
    }
    match repo.commit_count(pull.number).await {
        Ok(1) => repo.enable_auto_merge(pull, head).await,
        Ok(_) => {
            info!(
                "pull request #{} has commits besides mise's, so it is left for review rather than merged automatically",
                pull.number
            );
            if let Err(err) = repo.disable_auto_merge(pull).await {
                warn!("{err:#}");
            }
        }
        Err(err) => {
            warn!(
                "could not turn on auto-merge for pull request #{}: {err:#}",
                pull.number
            );
            // Without the count, auto-merge left on could merge others' commits.
            if let Err(err) = repo.disable_auto_merge(pull).await {
                warn!("{err:#}");
            }
        }
    }
}

/// The branch the upgrade is pushed to and the one the pull request targets.
struct Target {
    branch: String,
    base: String,
}

/// The files under a directory and their bytes.
type DirFiles = BTreeMap<PathBuf, Vec<u8>>;

/// A file as it was: its bytes, if it was there, and the target of its path if
/// that was a symlink, which is written through rather than replaced.
struct SavedFile {
    path: PathBuf,
    bytes: Option<Vec<u8>>,
    link: Option<PathBuf>,
}

/// The files under `dir`, without reading them.
fn list_dir_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut files = vec![];
    for entry in walkdir::WalkDir::new(dir) {
        let entry = entry?;
        if !entry.file_type().is_dir() {
            files.push(entry.into_path());
        }
    }
    Ok(files)
}

/// A directory as it was: the bytes of its regular files, and every entry
/// that was in it, links included, so cleanup removes only new ones.
struct SavedDir {
    files: DirFiles,
    /// The links in it and what each pointed to.
    links: BTreeMap<PathBuf, PathBuf>,
    entries: BTreeSet<PathBuf>,
}

/// The links among `entries` and their targets.
fn read_dir_links(entries: &BTreeSet<PathBuf>) -> Result<BTreeMap<PathBuf, PathBuf>> {
    entries
        .iter()
        .filter(|path| path.is_symlink())
        .map(|path| {
            let target = std::fs::read_link(path)
                .wrap_err_with(|| format!("reading {}", display_path(path)))?;
            Ok((path.clone(), target))
        })
        .collect()
}

/// Files and directories as they were, to compare with and put back afterwards.
pub(super) struct SavedFiles {
    files: Vec<SavedFile>,
    /// Each directory's files, or none when the directory was not there.
    dirs: Vec<(PathBuf, Option<SavedDir>)>,
    /// Directories that were not there above those, deepest first.
    absent: Vec<PathBuf>,
}

/// The bytes of `path`, or none if there is no such file. A file that cannot
/// be read is an error, not a missing file, so it is never removed.
fn read_file(path: &Path) -> Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        // Also missing: a possible config under a directory name that is a
        // file, such as `mise/config.toml` next to a file called `mise`.
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(err) => Err(err).wrap_err_with(|| format!("reading {}", display_path(path))),
    }
}

/// The files under `dir` and their bytes, or none if it is not a directory.
fn read_dir_files(dir: &Path) -> Result<Option<DirFiles>> {
    if !dir.is_dir() {
        return Ok(None);
    }
    let mut files = BTreeMap::new();
    for entry in walkdir::WalkDir::new(dir) {
        let entry = entry?;
        if entry.file_type().is_file() {
            let path = entry.into_path();
            let bytes = std::fs::read(&path)
                .wrap_err_with(|| format!("reading {}", display_path(&path)))?;
            files.insert(path, bytes);
        }
    }
    Ok(Some(files))
}

impl SavedFiles {
    pub(super) fn read(
        files: impl IntoIterator<Item = PathBuf>,
        dirs: impl IntoIterator<Item = PathBuf>,
    ) -> Result<Self> {
        let mut saved = vec![];
        for path in files {
            // A directory where a config file could be, such as a `.mise.toml`
            // directory, is not one; config discovery skips it too.
            if path.is_dir() {
                continue;
            }
            let link = path
                .is_symlink()
                .then(|| std::fs::read_link(&path))
                .transpose()
                .wrap_err_with(|| format!("reading {}", display_path(&path)))?;
            saved.push(SavedFile {
                bytes: read_file(&path)?,
                path,
                link,
            });
        }
        let files = saved;
        let mut saved_dirs = vec![];
        let mut absent = BTreeSet::new();
        for dir in dirs {
            let contents = match read_dir_files(&dir)? {
                Some(files) => {
                    let entries = list_dir_files(&dir)?.into_iter().collect();
                    Some(SavedDir {
                        files,
                        links: read_dir_links(&entries)?,
                        entries,
                    })
                }
                None => None,
            };
            if contents.is_none() {
                absent.extend(
                    dir.ancestors()
                        .skip(1)
                        .take_while(|d| !d.exists())
                        .map(Path::to_path_buf),
                );
            }
            saved_dirs.push((dir, contents));
        }
        let absent = absent
            .into_iter()
            .sorted_by_key(|d| std::cmp::Reverse(d.components().count()))
            .collect();
        Ok(Self {
            files,
            dirs: saved_dirs,
            absent,
        })
    }

    /// Whether `path` is one of the files saved.
    fn has(&self, path: &Path) -> bool {
        self.has_file(path) || {
            let path = canonical(path);
            self.dirs.iter().any(|(dir, _)| path.starts_with(dir))
        }
    }

    /// Whether `path` is one of the files saved by name, not one found in a
    /// saved sidecar directory.
    fn has_file(&self, path: &Path) -> bool {
        let path = canonical(path);
        self.files
            .iter()
            .any(|saved| canonical(&saved.path) == path)
    }

    /// The files that are no longer as they were, added and removed ones too.
    fn changed(&self) -> Vec<PathBuf> {
        let mut changed = vec![];
        for saved in &self.files {
            if read_file(&saved.path).ok().as_ref() != Some(&saved.bytes)
                || std::fs::read_link(&saved.path).ok() != saved.link
            {
                changed.push(saved.path.clone());
            }
        }
        for (dir, saved) in &self.dirs {
            let Ok(now) = read_dir_files(dir) else {
                changed.push(dir.clone());
                continue;
            };
            if let Some(saved) = saved {
                changed.extend(
                    saved
                        .links
                        .iter()
                        .filter(|(path, target)| {
                            std::fs::read_link(path).ok().as_ref() != Some(*target)
                        })
                        .map(|(path, _)| path.clone()),
                );
            }
            let saved = saved
                .as_ref()
                .map(|saved| saved.files.clone())
                .unwrap_or_default();
            let now = now.unwrap_or_default();
            changed.extend(
                now.keys()
                    .chain(saved.keys())
                    .unique()
                    .filter(|path| now.get(*path) != saved.get(*path))
                    .cloned(),
            );
        }
        changed
    }

    /// Puts every file back, and returns what could not be.
    pub(super) fn restore(&self) -> Result<()> {
        let mut failures = vec![];
        // `link` is what the path pointed to if it was a symlink. One that no
        // longer is, or points elsewhere, is linked again before its target is
        // written; one that has become a symlink is removed rather than
        // written through, so its target is left alone.
        let put_back = |path: &Path,
                        saved: Option<&Vec<u8>>,
                        link: Option<&Path>,
                        failures: &mut Vec<String>| {
            let result = (|| {
                if std::fs::read_link(path).ok().as_deref() != link {
                    if std::fs::symlink_metadata(path).is_ok() {
                        std::fs::remove_file(path)?;
                    }
                    if let Some(target) = link {
                        path.parent().map_or(Ok(()), std::fs::create_dir_all)?;
                        file_symlink(target, path)?;
                    }
                }
                match (read_file(path), saved) {
                    (Ok(now), saved) if now.as_ref() == saved => Ok(()),
                    (_, Some(bytes)) => {
                        path.parent().map_or(Ok(()), std::fs::create_dir_all)?;
                        std::fs::write(path, bytes)
                    }
                    // A link to nothing keeps pointing there.
                    (_, None) if link.is_some() => {
                        std::fs::remove_file(std::fs::canonicalize(path)?)
                    }
                    (_, None) => std::fs::remove_file(path),
                }
            })();
            if let Err(err) = result {
                failures.push(format!("{}: {err}", display_path(path)));
            }
        };
        for saved in &self.files {
            put_back(
                &saved.path,
                saved.bytes.as_ref(),
                saved.link.as_deref(),
                &mut failures,
            );
        }
        for (dir, saved) in &self.dirs {
            match saved {
                Some(saved) => {
                    // Listed without reading them, so a file that cannot be
                    // read is still removed. Entries that were there, such as
                    // a link, are left alone.
                    match list_dir_files(dir) {
                        Ok(now) => {
                            for path in now.iter().filter(|p| !saved.entries.contains(*p)) {
                                put_back(path, None, None, &mut failures);
                            }
                        }
                        Err(err) => failures.push(format!("{}: {err}", display_path(dir))),
                    }
                    for (path, bytes) in &saved.files {
                        put_back(path, Some(bytes), None, &mut failures);
                    }
                    // A link that was removed, retargeted or replaced is made
                    // again as it was.
                    for (path, target) in &saved.links {
                        if std::fs::read_link(path).ok().as_ref() == Some(target) {
                            continue;
                        }
                        let result = match std::fs::symlink_metadata(path) {
                            Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path),
                            Ok(_) => std::fs::remove_file(path),
                            Err(_) => Ok(()),
                        }
                        .and_then(|()| path.parent().map_or(Ok(()), std::fs::create_dir_all))
                        .and_then(|()| file_symlink(target, path));
                        if let Err(err) = result {
                            failures.push(format!("{}: {err}", display_path(path)));
                        }
                    }
                }
                // Nothing in it was there before the run.
                None if dir.exists() => {
                    if let Err(err) = std::fs::remove_dir_all(dir) {
                        failures.push(format!("{}: {err}", display_path(dir)));
                    }
                }
                None => {}
            }
        }
        for dir in &self.absent {
            // Only if empty: anything else in it is not ours to remove.
            let _ = std::fs::remove_dir(dir);
        }
        if !failures.is_empty() {
            bail!("{}", failures.join("; "));
        }
        Ok(())
    }
}

/// The tools whose versions differ between the two snapshots. A version in
/// both is unchanged; nothing here decides which version is newer.
fn tool_changes(before: &Snapshot, after: &Snapshot) -> Vec<ToolChange> {
    let before = before.versions();
    let after = after.versions();
    let names = before
        .keys()
        .chain(after.keys())
        .unique()
        .cloned()
        .collect_vec();
    names
        .into_iter()
        .filter_map(|name| {
            let empty = IndexSet::new();
            let old = before.get(&name).unwrap_or(&empty);
            let new = after.get(&name).unwrap_or(&empty);
            let from = old.difference(new).cloned().collect_vec();
            let to = new.difference(old).cloned().collect_vec();
            (!from.is_empty() || !to.is_empty()).then(|| ToolChange {
                name,
                release_urls: vec![None; to.len()],
                from,
                to,
            })
        })
        .collect()
}

async fn release_urls(
    config: &Arc<Config>,
    after: &Snapshot,
    change: &ToolChange,
) -> Vec<Option<String>> {
    let mut urls = vec![];
    for version in &change.to {
        let found = after
            .items
            .iter()
            .find(|(_, tv)| tool_name(tv) == change.name && &tv.version == version);
        let url = match found {
            Some((backend, tv)) => {
                backend
                    .resolved_release_url(config, version, version, &tv.request.options())
                    .await
            }
            None => None,
        };
        urls.push(url);
    }
    urls
}

/// The advisories `mise audit` reports for a version upgraded from that it does
/// not report for the versions upgraded to. A failed lookup leaves the section
/// out rather than the pull request.
async fn fixed_advisories(
    before: &Snapshot,
    after: &Snapshot,
    tools: &[ToolChange],
) -> Vec<FixedAdvisory> {
    let pick = |snapshot: &Snapshot, keep: &dyn Fn(&ToolChange, &str) -> bool| {
        snapshot
            .items
            .iter()
            .filter(|(_, tv)| {
                tools
                    .iter()
                    .any(|c| c.name == tool_name(tv) && keep(c, &tv.version))
            })
            .map(|(backend, tv)| (backend.clone(), tv.clone(), snapshot.config.clone()))
            .collect_vec()
    };
    let old = pick(before, &|c, v| c.from.iter().any(|f| f == v));
    if old.is_empty() {
        return vec![];
    }
    // Every version the tool still has, not only the new ones: an advisory
    // that affects a version left in place is not fixed.
    let new = pick(after, &|_, _| true);
    let scan = async {
        let old = crate::audit::scan(old).await?;
        let new = crate::audit::scan(new).await?;
        Ok::<_, eyre::Report>((old, new))
    };
    let (old, new) = match scan.await {
        Ok(reports) => reports,
        Err(err) => {
            warn!("could not look up advisories for the pull request: {err:#}");
            return vec![];
        }
    };
    let still = new
        .findings
        .iter()
        .map(|f| (f.tool.clone(), f.id.clone()))
        .collect::<HashSet<_>>();
    old.findings
        .into_iter()
        .filter(|f| !still.contains(&(f.tool.clone(), f.id.clone())))
        .map(|f| FixedAdvisory {
            id: f.id,
            tool: f.tool,
            version: f.version,
            lockfile: None,
            summary: f.summary,
            url: f.url,
        })
        .unique_by(|a| (a.tool.clone(), a.version.clone(), a.id.clone()))
        .collect()
}

pub(super) fn default_title(tools: &[ToolChange]) -> String {
    match tools {
        [tool] if tool.to.len() == 1 => format!("Upgrade {} to {}", tool.name, tool.to[0]),
        [tool] => format!("Upgrade {}", tool.name),
        [] => "Upgrade tools".to_string(),
        tools => format!(
            "Upgrade {} tools ({})",
            tools.len(),
            tools.iter().map(|t| t.name.as_str()).join(", ")
        ),
    }
}

fn versions_text(versions: &[String]) -> String {
    if versions.is_empty() {
        "-".to_string()
    } else {
        versions.join(", ")
    }
}

pub(super) fn commit_message(
    title: &str,
    tools: &[ToolChange],
    changes: &[deps_upgrade::PlannedChange],
) -> String {
    let mut message = format!("{title}\n");
    if !tools.is_empty() || !changes.is_empty() {
        message.push('\n');
        let mut written = HashSet::new();
        for tool in tools {
            let _ = writeln!(
                message,
                "- {}: {} -> {}",
                tool.name,
                versions_text(&tool.from),
                versions_text(&tool.to)
            );
        }
        for change in changes {
            // One line for a change the same in several files.
            if written.insert((&change.name, change.shown())) {
                let (from, to) = change.shown();
                let _ = writeln!(message, "- {}: {from} -> {to}", change.name);
            }
        }
    }
    message
}

/// Escapes what would end a Markdown table cell or start a link.
fn cell(text: &str) -> String {
    text.replace('|', "\\|").replace('\n', " ")
}

fn pr_body(
    tools: &[ToolChange],
    changes: &[deps_upgrade::PlannedChange],
    (lock_changes, lockfiles): (&[lock_changes::LockChange], &BTreeSet<PathBuf>),
    advisories: &[FixedAdvisory],
    files: &[PathBuf],
    command: &str,
    updates: &closed::Updates,
) -> String {
    let end = format!(
        "\nOpened by {command}. A later run replaces this branch and description.\n\n{updates}{BODY_MARKER}\n"
    );
    // What the lists share: the end and the headings always fit.
    let room = BODY_LIMIT.saturating_sub(end.len() + HEADINGS_LEN);
    // The two tables share half of it, so neither takes the other's place.
    let table = room
        / if tools.is_empty() || changes.is_empty() {
            2
        } else {
            4
        };
    let mut body = String::new();
    if !tools.is_empty() {
        body.push_str("| Tool | From | To | Release notes |\n| --- | --- | --- | --- |\n");
        let rows = tools.iter().map(|tool| {
            let notes = tool
                .to
                .iter()
                .zip(&tool.release_urls)
                .filter_map(|(version, url)| {
                    url.as_ref()
                        .map(|url| format!("[{}]({url})", cell(version)))
                })
                .join(", ");
            format!(
                "| {} | {} | {} | {} |\n",
                cell(&tool.name),
                cell(&versions_text(&tool.from)),
                cell(&versions_text(&tool.to)),
                notes
            )
        });
        push_rows(&mut body, &rows.collect_vec(), table);
    }
    if !changes.is_empty() {
        if !tools.is_empty() {
            body.push('\n');
        }
        body.push_str(
            "| Dependency | From | To | Release | Files |\n| --- | --- | --- | --- | --- |\n",
        );
        let rows = dependency_rows(changes, lock_changes, lockfiles);
        let limit = body.len() + table;
        push_rows(&mut body, &rows, limit);
    }
    // The lockfile section goes here, sized to what the rest leaves over.
    let lock_at = body.len();
    if !advisories.is_empty() {
        body.push_str("\n### Fixed advisories\n\n");
        let rows = advisories.iter().map(|a| {
            let summary = if a.summary.is_empty() {
                String::new()
            } else {
                format!(": {}", a.summary.replace('\n', " "))
            };
            // Another lockfile can keep the version, so say which one lost it.
            let lockfile = match &a.lockfile {
                Some(file) => format!(" (`{}`)", file.display()),
                None => String::new(),
            };
            format!(
                "- [{}]({}) in {}@{}{lockfile}{summary}\n",
                a.id, a.url, a.tool, a.version
            )
        });
        let rows = rows.unique().collect_vec();
        let limit = body.len() + room / 4;
        push_rows(&mut body, &rows, limit);
    }
    body.push_str("\n### Files\n\n");
    let files = files.iter().map(|file| format!("- `{}`\n", file.display()));
    push_rows(&mut body, &files.collect_vec(), room);
    body.push_str(&end);
    let locked = lock_changes::section(lock_changes, BODY_LIMIT.saturating_sub(body.len() + 1));
    if !locked.is_empty() {
        let gap = if lock_at == 0 { "" } else { "\n" };
        body.insert_str(lock_at, &format!("{gap}{locked}"));
    }
    body
}

/// More than the headings of a description and its "And N more." lines take.
const HEADINGS_LEN: usize = 1024;

/// Adds the `rows` that end before `limit` to `body`, and how many do not.
fn push_rows(body: &mut String, rows: &[String], limit: usize) {
    let mut written = 0;
    for row in rows {
        if body.len() + row.len() > limit {
            break;
        }
        body.push_str(row);
        written += 1;
    }
    if rows.len() > written {
        let _ = write!(body, "\nAnd {} more.\n", rows.len() - written);
    }
}

/// How many files a row of the dependency table names.
const ROW_FILES: usize = 3;

/// A row for each dependency and the versions it moves between, whichever files
/// name it. A requirement is no version, so its release is the one a lockfile
/// moved to.
fn dependency_rows(
    changes: &[deps_upgrade::PlannedChange],
    lock_changes: &[lock_changes::LockChange],
    lockfiles: &BTreeSet<PathBuf>,
) -> Vec<String> {
    let mut rows: IndexMap<_, IndexSet<&Path>> = IndexMap::new();
    for change in changes {
        let (from, to) = change.shown();
        rows.entry((change.name.as_str(), from, to, change.release.as_ref()))
            .or_default()
            .insert(&change.path);
    }
    rows.into_iter()
        .map(|((name, from, to, release), files)| {
            let releases = files
                .iter()
                .filter_map(|file| Some((*file, lock_changes::lock_dir(lockfiles, file)?)))
                .flat_map(|(file, dir)| {
                    lock_changes
                        .iter()
                        .filter(move |change| {
                            change.name() == name
                                && change.path().parent() == Some(dir)
                                && lock_changes::locks(change.path(), file)
                        })
                        .flat_map(|change| change.to().iter().map(move |v| (v, change.page(v))))
                        // Another release line of the package can move next to it.
                        .filter(move |(version, _)| lock_changes::allows(file, to, version))
                })
                .filter_map(|(version, page)| Some(format!("[{}]({})", cell(version), page?)))
                .chain(release.map(|url| format!("[{}]({url})", cell(to))))
                .unique()
                .join(", ");
            let named = files.iter().take(ROW_FILES);
            let named = named.map(|file| format!("`{}`", cell(&file.display().to_string())));
            let more = match files.len().saturating_sub(ROW_FILES) {
                0 => String::new(),
                more => format!(" and {more} more"),
            };
            format!(
                "| {} | {} | {} | {releases} | {}{more} |\n",
                cell(name),
                cell(from),
                cell(to),
                { named }.join(", "),
            )
        })
        .collect()
}

/// The comment that holds a pull request's rebase box. It is a comment rather
/// than part of the description so that ticking it starts a workflow while the
/// pull request has merge conflicts, when GitHub runs no `pull_request` one.
fn rebase_box(base: &str) -> String {
    format!(
        "- [ ] {REBASE_MARKER} Tick to have mise redo this pull request from the latest `{base}`, replacing any commits pushed to its branch (needs the workflow `mise generate github-action --upgrade-pr` writes)\n"
    )
}

/// Whether `body` holds a rebase box, ticked or not. A quoted one is not.
fn has_rebase_box(body: &str) -> bool {
    body.lines().any(|line| {
        ["- [ ] ", "- [x] ", "- [X] "].iter().any(|mark| {
            line.strip_prefix(mark)
                .is_some_and(|rest| rest.starts_with(REBASE_MARKER))
        })
    })
}

/// GitHub refuses a longer pull request description.
const BODY_LIMIT: usize = 65_536;

/// The packages each changed project lockfile moved since `base`. It only
/// describes the pull request, so a lockfile that cannot be read is left out.
fn lockfile_changes(
    git: &GitRepo,
    base: &str,
    files: &[PathBuf],
    locks: &BTreeSet<PathBuf>,
) -> Vec<lock_changes::LockChange> {
    changed_lockfiles(git, base, files, locks)
        .into_iter()
        .flat_map(|(file, before, after)| {
            lock_changes::changes(&file, &before, &after).unwrap_or_else(|err| {
                warn!(
                    "could not list the versions changed in {}: {err:#}",
                    file.display()
                );
                vec![]
            })
        })
        .collect()
}

/// Each lockfile mise can read that changed since `base`, as it was and as it
/// is. One the update created has nothing to compare with.
fn changed_lockfiles(
    git: &GitRepo,
    base: &str,
    files: &[PathBuf],
    locks: &BTreeSet<PathBuf>,
) -> Vec<(PathBuf, String, String)> {
    files
        .iter()
        .filter(|file| locks.contains(*file) && lock_changes::is_supported(file))
        .filter_map(|file| {
            let read = || -> Result<Option<(String, String)>> {
                // A path in a tree is written with `/` on every platform.
                let path = file.iter().map(|c| c.to_string_lossy()).join("/");
                let blob = git
                    .cmd()
                    .args(["cat-file", "blob", &format!("{base}:{path}")])
                    .output()?;
                if !blob.status.success() {
                    return Ok(None);
                }
                let after = std::fs::read_to_string(git.root.join(file))?;
                Ok(Some((String::from_utf8(blob.stdout)?, after)))
            };
            let (before, after) = read().unwrap_or_else(|err| {
                warn!("could not read {}: {err:#}", file.display());
                None
            })?;
            Some((file.clone(), before, after))
        })
        .collect()
}

/// The advisories for packages in the changed lockfiles that the update fixes.
/// A failed lookup leaves them out rather than the pull request.
async fn fixed_package_advisories(
    git: &GitRepo,
    base: &str,
    files: &[PathBuf],
    locks: &BTreeSet<PathBuf>,
) -> Vec<FixedAdvisory> {
    let mut fixed = vec![];
    for (file, before, after) in changed_lockfiles(git, base, files, locks) {
        match deps_upgrade::advisories::fixed(&git.root.join(&file), &before, &after).await {
            Ok(found) => fixed.extend(found.into_iter().map(|found| FixedAdvisory {
                id: found.advisory.id,
                tool: found.package,
                version: found.version,
                lockfile: Some(file.clone()),
                summary: found.advisory.summary,
                url: found.advisory.url,
            })),
            Err(err) => warn!(
                "could not look up advisories for {}: {err:#}",
                file.display()
            ),
        }
    }
    fixed
}

/// The advisories for GitHub Actions that the update fixes.
async fn fixed_action_advisories(changes: &[deps_upgrade::PlannedChange]) -> Vec<FixedAdvisory> {
    let actions = changes
        .iter()
        .filter(|change| change.planner == Some("github-actions"))
        .map(|change| {
            let (from, to) = change.shown();
            (change.name.as_str(), from, to)
        })
        .unique();
    match deps_upgrade::advisories::fixed_actions(actions).await {
        Ok(found) => found
            .into_iter()
            .map(|found| FixedAdvisory {
                id: found.advisory.id,
                tool: found.package,
                version: found.version,
                lockfile: None,
                summary: found.advisory.summary,
                url: found.advisory.url,
            })
            .collect(),
        Err(err) => {
            warn!("could not look up advisories for GitHub Actions: {err:#}");
            vec![]
        }
    }
}

/// Whether `body` has its rebase box ticked.
pub(super) fn rebase_ticked(body: &str) -> bool {
    body.lines().any(|line| {
        let line = line.trim_start();
        (line.starts_with("- [x] ") || line.starts_with("- [X] ")) && line.contains(REBASE_MARKER)
    })
}

/// `body` with its rebase box unticked.
fn untick_rebase(body: &str) -> String {
    body.split_inclusive('\n')
        .map(|line| {
            let trimmed = line.trim_start();
            if rebase_ticked(trimmed) {
                let indent = &line[..line.len() - trimmed.len()];
                format!("{indent}- [ ] {}", &trimmed["- [x] ".len()..])
            } else {
                line.to_string()
            }
        })
        .collect()
}

/// A GitHub repository, as named by a git remote URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct GithubRepo {
    pub host: String,
    pub owner: String,
    pub name: String,
    pub api_url: String,
    /// Whether the remote is an http(s) one, whose port is the web server's.
    web: bool,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
struct User {
    login: String,
    #[serde(rename = "type", default)]
    kind: String,
}

#[derive(Debug, Deserialize)]
struct Comment {
    id: u64,
    body: Option<String>,
    user: Option<User>,
    #[serde(default)]
    author_association: String,
    updated_at: Option<String>,
}

impl Comment {
    /// Whether someone the repository let in wrote it.
    fn is_trusted(&self) -> bool {
        matches!(
            self.author_association.as_str(),
            "OWNER" | "MEMBER" | "COLLABORATOR"
        ) || self.user.as_ref().is_some_and(|user| user.kind == "Bot")
    }
}

/// The comments on a pull request that hold something mise writes, such as a
/// rebase box.
#[derive(Default)]
struct MiseComments {
    /// The ones by the pull request's author. Runs that overlapped may each
    /// have commented one.
    own: Vec<Comment>,
    /// Whether someone else the repository let in commented one.
    other: bool,
}

#[derive(Debug, Deserialize)]
struct PullRequest {
    number: u64,
    user: Option<User>,
    html_url: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    state: String,
    #[serde(default)]
    merged_at: Option<String>,
    /// The id GitHub's GraphQL API names the pull request by.
    #[serde(default)]
    node_id: Option<String>,
    /// Set while auto-merge is on.
    #[serde(default)]
    auto_merge: Option<serde_json::Value>,
}

impl PullRequest {
    /// Whether auto-merge is on.
    fn merges_automatically(&self) -> bool {
        self.auto_merge.as_ref().is_some_and(|a| !a.is_null())
    }

    /// Whether mise wrote this pull request's description.
    fn is_mise(&self) -> bool {
        self.body
            .as_deref()
            .is_some_and(|b| b.contains(BODY_MARKER))
    }
}

/// The releases among GraphQL's `nodes` that are published.
fn published(nodes: impl IntoIterator<Item = serde_json::Value>) -> Vec<notes::Release> {
    nodes
        .into_iter()
        .filter_map(|release| serde_json::from_value::<notes::Release>(release).ok())
        .filter(|release| !release.is_draft && release.published_at.is_some())
        .unique_by(|release| release.tag_name.clone())
        .collect()
}

/// A commit as GitHub lists it for a pull request.
#[derive(Debug, Deserialize)]
struct PullCommit {
    sha: String,
    #[serde(default)]
    commit: PullCommitDetails,
    #[serde(default)]
    parents: Vec<serde::de::IgnoredAny>,
}

#[derive(Debug, Default, Deserialize)]
struct PullCommitDetails {
    #[serde(default)]
    message: String,
    #[serde(default)]
    author: Option<PullCommitAuthor>,
    #[serde(default)]
    tree: Option<PullCommitTree>,
}

#[derive(Debug, Deserialize)]
struct PullCommitAuthor {
    #[serde(default)]
    email: String,
}

#[derive(Debug, Deserialize)]
struct PullCommitTree {
    sha: String,
}

/// mise's own commit on a branch, and the fixup commits on top of it, the
/// branch tip first.
struct OwnCommit {
    commit: String,
    fixups: Vec<String>,
}

/// Whether the token mise would push with is the one GitHub Actions gives a
/// workflow, not one of a user or an App. False when that cannot be told.
pub(super) async fn uses_workflow_token() -> bool {
    if std::env::var("GITHUB_ACTIONS").as_deref() != Ok("true") {
        return false;
    }
    let ask = async || -> Result<bool> {
        let git = GitRepo::new(crate::git::Git::get_root()?, false)?;
        let repo = GithubRepo::from_remote_url(&git.remote_url(REMOTE)?)?;
        let bot = User {
            login: "github-actions[bot]".into(),
            kind: "Bot".into(),
        };
        repo.comments_as(Some(&bot)).await
    };
    ask().await.unwrap_or_else(|err| {
        warn!("could not tell whether this is the workflow's own token: {err:#}");
        false
    })
}

/// Whether a commit with `message` by `author` (an email) is a fixup for
/// `branch`: its trailers name the branch, or `authors` lists its author.
fn is_fixup(message: &str, author: &str, branch: &str, authors: &[String]) -> bool {
    trailer_block(message).into_iter().any(|line| {
        line.split_once(':').is_some_and(|(key, value)| {
            key.eq_ignore_ascii_case(FIXUP_TRAILER) && value.trim() == branch
        })
    }) || authors
        .iter()
        .map(|listed| listed.trim())
        .any(|listed| !listed.is_empty() && listed.eq_ignore_ascii_case(author.trim()))
}

/// Whether `message` carries the trailers mise writes for `branch` and `tree`.
fn has_trailers(message: &str, branch: &str, tree: &str) -> bool {
    let branch = format!("{TRAILER}: {branch}");
    let tree = format!("{TREE_TRAILER}: {tree}");
    let lines = message.lines().map(str::trim_end).collect_vec();
    lines.contains(&branch.as_str()) && lines.contains(&tree.as_str())
}

/// How a group's commit names a package update in its update trailers: a
/// JSON array of the provider, the file, the package and the versions it
/// moves from and to, as `["mix","mix.exs","plug","1.0","2.0"]`, which no
/// other update writes the same way. JSON escapes what a trailer line cannot
/// hold.
pub(super) fn update_id(
    provider: &str,
    path: Option<&str>,
    name: &str,
    from: Option<&str>,
    to: &str,
) -> String {
    serde_json::json!([provider, path, name, from, to]).to_string()
}

/// The updates a group's commit names: the ones it planned, but for a
/// structured provider that applied, the changes it applied, which may differ
/// from the plan once the group's tool upgrade changed what it plans with.
fn group_updates(opts: &PrOptions) -> Vec<(String, bool)> {
    let applied = opts
        .upgrades
        .custom
        .iter()
        .filter_map(|provider| Some((provider.name(), provider.applied()?)))
        .collect_vec();
    let provider_of = |id: &str| {
        serde_json::from_str::<Vec<serde_json::Value>>(id)
            .ok()
            .and_then(|parts| parts.first()?.as_str().map(str::to_string))
    };
    opts.updates
        .iter()
        .filter(|(id, _)| {
            provider_of(id).is_none_or(|p| !applied.iter().any(|(name, _)| *name == p))
        })
        .cloned()
        .chain(applied.iter().flat_map(|(provider, changes)| {
            changes.iter().map(|c| {
                (
                    update_id(provider, Some(&c.path), &c.name, Some(&c.from), &c.to),
                    c.breaking,
                )
            })
        }))
        .collect()
}

/// Whether `line` is a git trailer (`Token: value` or `Token:`), with a token
/// of ASCII letters, digits and hyphens.
fn is_trailer_line(line: &str) -> bool {
    let Some((key, _)) = line.split_once(':') else {
        return false;
    };
    !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// The unfolded trailers of `message`'s terminal trailer block, where git reads
/// trailers: a paragraph after a blank line where every line is a `Token: ...`
/// trailer or a folded continuation line starting with whitespace. A line in
/// the body or a paragraph ending in prose is not a trailer block.
fn trailer_block(message: &str) -> Vec<String> {
    let lines = message.lines().map(str::trim_end).collect_vec();
    let end = lines
        .iter()
        .rposition(|line| !line.is_empty())
        .map_or(0, |i| i + 1);
    let lines = &lines[..end];
    let Some(blank) = lines.iter().rposition(|line| line.is_empty()) else {
        return vec![];
    };
    let mut unfolded: Vec<String> = Vec::new();
    for line in &lines[blank + 1..] {
        if is_trailer_line(line) {
            unfolded.push((*line).to_string());
        } else if line.starts_with([' ', '\t'])
            && let Some(prev) = unfolded.last_mut()
        {
            let cont = line.trim_start();
            if !cont.is_empty() {
                if !prev.ends_with(' ') {
                    prev.push(' ');
                }
                prev.push_str(cont);
            }
        } else {
            return vec![];
        }
    }
    unfolded
}

/// Whether `carried` holds what mise's commit `message` is for: every
/// breaking update its update trailers name, or, with none breaking, every
/// update they name, each as many times as it names it. A companion update of
/// the same package is not enough.
fn carries_its_update(message: &str, carried: &[String]) -> bool {
    let trailers = trailer_block(message);
    let named = trailers
        .iter()
        .filter_map(|line| line.strip_prefix(UPDATE_TRAILER)?.strip_prefix(": "))
        .map(|update| match update.strip_suffix(BREAKING_MARK) {
            Some(update) => (update, true),
            None => (update, false),
        })
        .collect_vec();
    let breaking = named.iter().any(|(_, breaking)| *breaking);
    let needed = named
        .iter()
        .filter(|(_, b)| *b || !breaking)
        .map(|(update, _)| *update)
        .collect_vec();
    let mut carried = carried.iter().map(String::as_str).counts();
    !needed.is_empty()
        && needed.iter().all(|update| match carried.get_mut(update) {
            Some(count) if *count > 0 => {
                *count -= 1;
                true
            }
            _ => false,
        })
}

/// The group `message` names in mise's group trailer.
fn group_trailer(message: &str) -> Option<String> {
    let prefix = format!("{GROUP_TRAILER}: ");
    trailer_block(message)
        .into_iter()
        .find_map(|line| line.strip_prefix(&prefix).map(str::to_string))
}

/// The message of the commit mise makes: the title and changes, then the
/// trailers that let a later run tell its own commit from someone else's.
/// A group trailer already at the end of `message` joins them.
fn with_trailers(message: &str, branch: &str, tree: &str) -> String {
    let message = message.trim_end();
    let separator = match message.lines().last() {
        Some(last) if last.starts_with(&format!("{GROUP_TRAILER}: ")) => "\n",
        _ => "\n\n",
    };
    format!("{message}{separator}{TRAILER}: {branch}\n{TREE_TRAILER}: {tree}\n")
}

impl GithubRepo {
    /// Reads `https://host/owner/repo.git`, `ssh://git@host/owner/repo.git` and
    /// `git@host:owner/repo.git`. github.com uses api.github.com, a `*.ghe.com`
    /// host its `api.` subdomain, and any other host is taken for a GitHub
    /// Enterprise Server, whose API is under `/api/v3`.
    pub(super) fn from_remote_url(remote: &str) -> Result<Self> {
        // The URL can carry a token, which must not reach a log.
        let shown = mise_util::redactions::redact_url_userinfo_in_arg(remote);
        let invalid =
            || eyre!("cannot read a GitHub repository from the {REMOTE} remote URL {shown}");
        let (scheme, authority, path) = if let Some((scheme, rest)) = remote.split_once("://") {
            let (authority, path) = rest.split_once('/').ok_or_else(invalid)?;
            (
                scheme.to_ascii_lowercase(),
                authority.to_string(),
                path.to_string(),
            )
        } else if let Some((authority, path)) = remote.split_once(':') {
            ("ssh".to_string(), authority.to_string(), path.to_string())
        } else {
            return Err(invalid());
        };
        // Leave out any user name or credentials in front of the host.
        let authority = authority.rsplit('@').next().unwrap_or_default();
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port)) if port.chars().all(|c| c.is_ascii_digit()) => (host, Some(port)),
            _ => (authority, None),
        };
        // A scheme's own port is the same server as no port at all.
        let port = port
            .filter(|port| !matches!((scheme.as_str(), *port), ("https", "443") | ("http", "80")));
        let mut host = host.to_ascii_lowercase();
        // GitHub's SSH endpoint over port 443.
        if host == "ssh.github.com" {
            host = "github.com".to_string();
        }
        let path = path.trim_end_matches('/');
        let path = path.strip_suffix(".git").unwrap_or(path);
        let (owner, name) = path.split_once('/').ok_or_else(invalid)?;
        if host.is_empty() || owner.is_empty() || name.is_empty() || name.contains('/') {
            return Err(invalid());
        }
        let api_url = if host == "github.com" {
            crate::github::API_URL.to_string()
        } else if host.ends_with(".ghe.com") {
            format!("https://api.{host}")
        } else {
            // An ssh remote's port is the ssh server's; the API is on https.
            let (scheme, port) = match scheme.as_str() {
                "http" | "https" => (scheme.as_str(), port),
                _ => ("https", None),
            };
            let port = port.map(|p| format!(":{p}")).unwrap_or_default();
            format!("{scheme}://{host}{port}{}", crate::github::API_PATH)
        };
        Ok(Self {
            web: matches!(scheme.as_str(), "http" | "https"),
            host,
            owner: owner.to_string(),
            name: name.to_string(),
            api_url,
        })
    }

    /// Whether both name one repository. Two http(s) remotes also have to be
    /// on the same server, whose port their API URLs keep; an ssh remote's
    /// port says nothing about the web server's.
    fn same_repository(&self, other: &Self) -> bool {
        self.host == other.host
            && self.owner.eq_ignore_ascii_case(&other.owner)
            && self.name.eq_ignore_ascii_case(&other.name)
            && (!(self.web && other.web) || self.api_url == other.api_url)
    }

    fn url(&self, path: &str) -> Result<url::Url> {
        let base = self.api_url.trim_end_matches('/');
        Ok(url::Url::parse(&format!(
            "{base}/repos/{}/{}/{path}",
            self.owner, self.name
        ))?)
    }

    async fn request<T: DeserializeOwned>(
        &self,
        method: Method,
        url: url::Url,
        body: Option<serde_json::Value>,
    ) -> Result<T> {
        let auth = url.clone();
        self.request_as(method, url, &auth, body).await
    }

    /// [`Self::request`], with the token chosen for `auth`, a REST URL of
    /// the same server. An Enterprise Server gets a token only for its
    /// `/api/v3` URLs, and its GraphQL endpoint is `/api/graphql`.
    async fn request_as<T: DeserializeOwned>(
        &self,
        method: Method,
        url: url::Url,
        auth: &url::Url,
        body: Option<serde_json::Value>,
    ) -> Result<T> {
        let client = crate::http::HTTP.reqwest()?;
        let headers = crate::github::get_headers(auth.clone(), &self.api_url)?;
        let mut request = client
            .request(method.clone(), url.clone())
            .headers(headers)
            .header(reqwest::header::ACCEPT, "application/vnd.github+json");
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request
            .send()
            .await
            .wrap_err_with(|| format!("{method} {url}"))?;
        let status = response.status();
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            bail!("GitHub answered {status} to {method} {url}: {text}");
        }
        Ok(response.json::<T>().await?)
    }

    /// The GraphQL endpoint: `https://api.github.com/graphql`, and
    /// `/api/graphql` next to a GitHub Enterprise Server's `/api/v3`.
    fn graphql_url(&self) -> Result<url::Url> {
        let base = self.api_url.trim_end_matches('/');
        let url = match base.strip_suffix("/v3") {
            Some(api) => format!("{api}/graphql"),
            None => format!("{base}/graphql"),
        };
        Ok(url::Url::parse(&url)?)
    }

    /// Runs a GraphQL `query` and returns its `data`. GitHub reports a
    /// failed query in `errors` with a successful status.
    async fn graphql(
        &self,
        query: &str,
        variables: serde_json::Value,
    ) -> Result<serde_json::Value> {
        let url = self.graphql_url()?;
        // The REST base URL, which is on the same server as the GraphQL one.
        let auth = url::Url::parse(&format!("{}/", self.api_url.trim_end_matches('/')))?;
        if auth.origin() != url.origin() {
            bail!("GitHub's GraphQL URL {url} is not on the server of {auth}");
        }
        let mut response: serde_json::Value = self
            .request_as(
                Method::POST,
                url,
                &auth,
                Some(json!({ "query": query, "variables": variables })),
            )
            .await?;
        if let Some(errors) = response["errors"].as_array().filter(|e| !e.is_empty()) {
            let messages = errors
                .iter()
                .map(|e| e["message"].as_str().unwrap_or("unknown error"))
                .collect::<Vec<_>>()
                .join("; ");
            bail!("GitHub answered: {messages}");
        }
        Ok(response["data"].take())
    }

    /// Turns on auto-merge for `pull`, merging it with the first method of
    /// squash, merge and rebase that the repository allows. Only warns when
    /// it cannot: the pull request is published either way.
    ///
    /// GitHub refuses auto-merge for a pull request that can already merge,
    /// such as one in a repository whose branch protection requires no
    /// checks. mise merges that one itself, as auto-merge would have.
    async fn enable_auto_merge(&self, pull: &PullRequest, head: &str) {
        if pull.merges_automatically() {
            debug!("pull request #{} already merges automatically", pull.number);
            return;
        }
        let Some(id) = pull.node_id.as_deref() else {
            warn!(
                "could not turn on auto-merge for pull request #{}: GitHub named no node id for it",
                pull.number
            );
            return;
        };
        let method = match self.merge_method().await {
            Ok(method) => method,
            Err(err) => {
                warn!(
                    "could not turn on auto-merge for pull request #{}: {err:#}",
                    pull.number
                );
                return;
            }
        };
        let enabled = self
            .graphql(
                "mutation($id: ID!, $method: PullRequestMergeMethod!, $head: GitObjectID!) { enablePullRequestAutoMerge(input: { pullRequestId: $id, mergeMethod: $method, expectedHeadOid: $head }) { clientMutationId } }",
                json!({ "id": id, "method": method.0, "head": head }),
            )
            .await;
        let Err(err) = enabled else {
            info!(
                "pull request #{} merges ({}) once its required checks pass",
                pull.number, method.1
            );
            return;
        };
        match self.merge_if_clean(pull.number, id, method.0, head).await {
            Ok(true) => info!(
                "merged pull request #{} ({}): nothing branch protection requires was left",
                pull.number, method.1
            ),
            Ok(false) => warn!(
                "could not turn on auto-merge for pull request #{}: {err:#}",
                pull.number
            ),
            Err(merge_err) => warn!(
                "could not merge pull request #{}: {merge_err:#} (auto-merge: {err:#})",
                pull.number
            ),
        }
    }

    /// Merges pull request `number` at `head` when GitHub calls it `CLEAN`:
    /// mergeable, with everything branch protection requires done. Returns
    /// whether it merged.
    async fn merge_if_clean(
        &self,
        number: u64,
        id: &str,
        method: &str,
        head: &str,
    ) -> Result<bool> {
        let data = self
            .graphql(
                "query($owner: String!, $name: String!, $number: Int!) { repository(owner: $owner, name: $name) { pullRequest(number: $number) { mergeStateStatus } } }",
                json!({ "owner": self.owner, "name": self.name, "number": number }),
            )
            .await?;
        if data["repository"]["pullRequest"]["mergeStateStatus"] != "CLEAN" {
            return Ok(false);
        }
        // GitHub refuses it when the branch has moved past `head`.
        self.graphql(
            "mutation($id: ID!, $method: PullRequestMergeMethod!, $head: GitObjectID!) { mergePullRequest(input: { pullRequestId: $id, mergeMethod: $method, expectedHeadOid: $head }) { clientMutationId } }",
            json!({ "id": id, "method": method, "head": head }),
        )
        .await?;
        Ok(true)
    }

    /// Turns off auto-merge for `pull`, if it is on. Only warns when it
    /// cannot.
    async fn disable_auto_merge(&self, pull: &PullRequest) -> Result<()> {
        if !pull.merges_automatically() {
            return Ok(());
        }
        let id = pull
            .node_id
            .as_deref()
            .ok_or_else(|| eyre!("GitHub named no node id for pull request #{}", pull.number))?;
        self.graphql(
            "mutation($id: ID!) { disablePullRequestAutoMerge(input: { pullRequestId: $id }) { clientMutationId } }",
            json!({ "id": id }),
        )
        .await
        .wrap_err_with(|| format!("turning off auto-merge for pull request #{}", pull.number))?;
        info!("turned off auto-merge for pull request #{}", pull.number);
        Ok(())
    }

    /// The first of squash, merge commit and rebase that the repository
    /// allows, as GitHub's GraphQL name and a readable one, if the repository
    /// allows auto-merge.
    async fn merge_method(&self) -> Result<(&'static str, &'static str)> {
        let data = self
            .graphql(
                "query($owner: String!, $name: String!) { repository(owner: $owner, name: $name) { autoMergeAllowed squashMergeAllowed mergeCommitAllowed rebaseMergeAllowed } }",
                json!({ "owner": self.owner, "name": self.name }),
            )
            .await?;
        let settings = &data["repository"];
        if settings["autoMergeAllowed"] != true {
            bail!("the repository does not allow auto-merge (Settings, General, Allow auto-merge)");
        }
        let (method, name) = [
            ("squashMergeAllowed", "SQUASH", "squash"),
            ("mergeCommitAllowed", "MERGE", "merge commit"),
            ("rebaseMergeAllowed", "REBASE", "rebase"),
        ]
        .into_iter()
        .find(|(setting, _, _)| settings[*setting] == true)
        .map(|(_, method, name)| (method, name))
        .ok_or_else(|| eyre!("the repository allows no merge method"))?;
        Ok((method, name))
    }

    /// The open pull request from `branch` to `base`, if there is one.
    async fn open_pull(&self, branch: &str, base: &str) -> Result<Option<PullRequest>> {
        let mut url = self.url("pulls")?;
        url.query_pairs_mut()
            .append_pair("state", "open")
            .append_pair("head", &format!("{}:{branch}", self.owner))
            .append_pair("base", base);
        let open: Vec<PullRequest> = self.request(Method::GET, url, None).await?;
        Ok(open.into_iter().next())
    }

    /// The target's open pull request. With `only`, another one than that
    /// counts as none, so that a run for one leaves its successor alone.
    async fn open_target_pull(
        &self,
        target: &Target,
        only: Option<u64>,
    ) -> Result<Option<PullRequest>> {
        let open = self.open_pull(&target.branch, &target.base).await?;
        Ok(open.filter(|pull| only.is_none_or(|number| pull.number == number)))
    }

    /// The number and branch of each open pull request to `base` that mise
    /// opened from a branch of this repository.
    async fn open_mise_pulls(&self, base: &str) -> Result<Vec<(u64, String)>> {
        #[derive(Deserialize)]
        struct Pull {
            number: u64,
            body: Option<String>,
            head: PullHead,
        }
        #[derive(Deserialize)]
        struct PullHead {
            #[serde(rename = "ref")]
            branch: String,
            /// None once a fork is deleted.
            repo: Option<HeadRepo>,
        }
        #[derive(Deserialize)]
        struct HeadRepo {
            full_name: String,
        }
        let ours = format!("{}/{}", self.owner, self.name);
        let mut found = vec![];
        for page in 1.. {
            let mut url = self.url("pulls")?;
            url.query_pairs_mut()
                .append_pair("state", "open")
                .append_pair("base", base)
                .append_pair("per_page", "100")
                .append_pair("page", &page.to_string());
            let pulls: Vec<Pull> = self.request(Method::GET, url, None).await?;
            let last = pulls.len() < 100;
            found.extend(
                pulls
                    .into_iter()
                    .filter(|pull| {
                        let repo = pull.head.repo.as_ref();
                        repo.is_some_and(|repo| repo.full_name.eq_ignore_ascii_case(&ours))
                            && pull
                                .body
                                .as_deref()
                                .is_some_and(|b| b.contains(BODY_MARKER))
                    })
                    .map(|pull| (pull.number, pull.head.branch)),
            );
            if last {
                break;
            }
        }
        Ok(found)
    }

    /// The number and text of the open issue that is the dependency dashboard,
    /// which starts with `marker`. The newest if there are several: an old one
    /// that someone reopened does not take over from the one that replaced it.
    /// Anyone can open an issue that looks like it, so only one by someone the
    /// repository let in counts.
    async fn dashboard(&self, marker: &str) -> Result<Option<(u64, String)>> {
        #[derive(Deserialize)]
        struct Issue {
            number: u64,
            /// Set for a pull request, which GitHub lists as an issue too.
            pull_request: Option<serde_json::Value>,
            #[serde(flatten)]
            text: Comment,
        }
        for page in 1.. {
            let mut url = self.url("issues")?;
            url.query_pairs_mut()
                .append_pair("state", "open")
                .append_pair("sort", "created")
                .append_pair("direction", "desc")
                .append_pair("per_page", "100")
                .append_pair("page", &page.to_string());
            let issues: Vec<Issue> = self.request(Method::GET, url, None).await?;
            let last = issues.len() < 100;
            let found = issues.into_iter().find(|issue| {
                let body = issue.text.body.as_deref().unwrap_or_default();
                issue.pull_request.is_none() && body.starts_with(marker) && issue.text.is_trusted()
            });
            if let Some(issue) = found {
                return Ok(Some((issue.number, issue.text.body.unwrap_or_default())));
            }
            if last {
                break;
            }
        }
        Ok(None)
    }

    /// The address of this repository in a browser.
    fn page(&self) -> String {
        // An Enterprise Server has both on one origin; github.com does not.
        let server = match self.api_url.strip_suffix("/api/v3") {
            Some(server) => server.to_string(),
            None => format!("https://{}", self.host),
        };
        format!("{server}/{}/{}", self.owner, self.name)
    }

    async fn open_issue(&self, title: &str, body: &str) -> Result<()> {
        let url = self.url("issues")?;
        let _: serde_json::Value = self
            .request(
                Method::POST,
                url,
                Some(json!({ "title": title, "body": body })),
            )
            .await?;
        Ok(())
    }

    async fn edit_issue(&self, number: u64, body: &str) -> Result<()> {
        let url = self.url(&format!("issues/{number}"))?;
        let _: serde_json::Value = self
            .request(Method::PATCH, url, Some(json!({ "body": body })))
            .await?;
        Ok(())
    }

    /// Whether pull request `number` has merge conflicts. GitHub works that
    /// out in the background after a push to either branch and says null
    /// until then. One it doesn't settle counts as having none: the next run
    /// looks again.
    async fn has_conflicts(&self, number: u64) -> Result<bool> {
        #[derive(Deserialize)]
        struct Pull {
            mergeable: Option<bool>,
        }
        for wait in [1, 2, 4, 8, 16, 0] {
            let url = self.url(&format!("pulls/{number}"))?;
            let pull: Pull = self.request(Method::GET, url, None).await?;
            if let Some(mergeable) = pull.mergeable {
                return Ok(!mergeable);
            }
            tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
        }
        warn!("GitHub has not worked out whether pull request #{number} has merge conflicts");
        Ok(false)
    }

    /// Whether `commit` is `base` or one of its ancestors, as GitHub sees
    /// them. GitHub can't compare a commit it doesn't have.
    async fn contains(&self, base: &str, commit: &str) -> Result<bool> {
        #[derive(Deserialize)]
        struct Comparison {
            status: String,
        }
        let url = self.url(&format!("compare/{commit}...{base}"))?;
        let comparison: Comparison = self.request(Method::GET, url, None).await?;
        Ok(matches!(comparison.status.as_str(), "ahead" | "identical"))
    }

    /// How many commits pull request `number` has.
    async fn commit_count(&self, number: u64) -> Result<u64> {
        #[derive(Deserialize)]
        struct Commits {
            commits: u64,
        }
        let url = self.url(&format!("pulls/{number}"))?;
        let pull: Commits = self.request(Method::GET, url, None).await?;
        Ok(pull.commits)
    }

    /// A page of the closed pull requests from `branch` to `base`, the latest
    /// first, without the merged ones, and whether there can be more pages.
    async fn closed_pulls(
        &self,
        branch: &str,
        base: &str,
        page: usize,
    ) -> Result<(Vec<PullRequest>, bool)> {
        let mut url = self.url("pulls")?;
        url.query_pairs_mut()
            .append_pair("state", "closed")
            .append_pair("head", &format!("{}:{branch}", self.owner))
            .append_pair("base", base)
            .append_pair("sort", "created")
            .append_pair("direction", "desc")
            .append_pair("per_page", "100")
            .append_pair("page", &page.to_string());
        let mut closed: Vec<PullRequest> = self.request(Method::GET, url, None).await?;
        let more = closed.len() >= 100;
        closed.retain(|pull| pull.state == "closed" && pull.merged_at.is_none());
        Ok((closed, more))
    }

    /// The commits of pull request `number` that its base lacks. None when
    /// they fill a page, which mise's commit and its fixups cannot.
    async fn pull_commits(&self, number: u64) -> Result<Option<Vec<PullCommit>>> {
        let mut url = self.url(&format!("pulls/{number}/commits"))?;
        url.query_pairs_mut().append_pair("per_page", "100");
        let commits: Vec<PullCommit> = self.request(Method::GET, url, None).await?;
        Ok((commits.len() < 100).then_some(commits))
    }

    /// Unticks the rebase box of pull request `number`, if mise wrote its
    /// description and the box is ticked.
    async fn untick_rebase(&self, number: u64, seen: &str) -> Result<()> {
        let url = self.url(&format!("pulls/{number}"))?;
        let pull: PullRequest = self.request(Method::GET, url.clone(), None).await?;
        if !pull.is_mise() {
            return Ok(());
        }
        let Some(body) = pull.body.as_deref().filter(|body| rebase_ticked(body)) else {
            return Ok(());
        };
        if body != seen {
            debug!(
                "the description of pull request #{number} changed during the run, so its rebase box was left as it is"
            );
            return Ok(());
        }
        let _: serde_json::Value = self
            .request(
                Method::PATCH,
                url,
                Some(json!({ "body": untick_rebase(body) })),
            )
            .await?;
        Ok(())
    }

    /// The comments of pull request `number` that hold a rebase box. Only one
    /// by `author`, who opened the pull request, counts: anyone can comment,
    /// and only they and those with write access can tick theirs.
    async fn rebase_comment(&self, number: u64, author: Option<&User>) -> Result<MiseComments> {
        self.comments_with(number, author, has_rebase_box).await
    }

    /// The comments of pull request `number` whose text `wanted` accepts,
    /// told apart by whether `author` wrote them.
    async fn comments_with(
        &self,
        number: u64,
        author: Option<&User>,
        wanted: impl Fn(&str) -> bool,
    ) -> Result<MiseComments> {
        let mut found = MiseComments::default();
        for page in 1.. {
            let mut url = self.url(&format!("issues/{number}/comments"))?;
            url.query_pairs_mut()
                .append_pair("per_page", "100")
                .append_pair("page", &page.to_string());
            let comments: Vec<Comment> = self.request(Method::GET, url, None).await?;
            let last = comments.len() < 100;
            for comment in comments {
                if !comment.body.as_deref().is_some_and(&wanted) {
                    continue;
                }
                if author.is_some() && comment.user.as_ref() == author {
                    found.own.push(comment);
                } else {
                    found.other |= comment.is_trusted();
                }
            }
            if last {
                break;
            }
        }
        Ok(found)
    }

    /// The boxes the author commented on the open pull request mise made for
    /// `branch`.
    async fn rebase_boxes(&self, branch: &str, base: &str) -> Result<Vec<Comment>> {
        match self.open_pull(branch, base).await? {
            Some(pull) if pull.is_mise() => {
                let found = self.rebase_comment(pull.number, pull.user.as_ref());
                Ok(found.await?.own)
            }
            _ => Ok(Vec::new()),
        }
    }

    /// Comments the rebase box on mise's pull request `pull` if it has none.
    /// Resets those of `answered` that have not changed since they were read,
    /// once the pull request holds a new commit.
    /// Only warns when it cannot: the pull request is published either way.
    async fn offer_rebase(&self, pull: &PullRequest, base: &str, answered: &[Comment]) {
        if !pull.is_mise() {
            return;
        }
        let offer = async {
            let found = self.rebase_comment(pull.number, pull.user.as_ref()).await?;
            let wanted = rebase_box(base);
            if !found.own.is_empty() {
                let stale = answered
                    .iter()
                    .filter(|comment| comment.body.as_deref() != Some(wanted.as_str()));
                // One that cannot be reset must not leave the rest ticked.
                let mut done = Ok(());
                for comment in stale {
                    done = done.and(self.replace_comment(comment, &wanted).await);
                }
                return done;
            }
            // Someone else's box does not count. When this run's token is not
            // the author's either, another comment from each run would not
            // count.
            if found.other && !self.comments_as(pull.user.as_ref()).await? {
                debug!(
                    "pull request #{} has a rebase box its author did not comment, and this token is not theirs, so no other was added",
                    pull.number
                );
                return Ok(());
            }
            self.comment(pull.number, &wanted).await
        };
        if let Err(err) = offer.await {
            warn!(
                "could not update the rebase box of pull request #{}: {err:#}",
                pull.number
            );
        }
    }

    /// Writes the comment on `pull` that holds the release notes, or edits it.
    /// `body` makes its text from the one it has. Without notes (`empty`) only
    /// a comment that is there already changes.
    async fn put_notes(
        &self,
        pull: &PullRequest,
        body: impl Fn(&str) -> String,
        empty: bool,
    ) -> Result<()> {
        let found = self
            .comments_with(pull.number, pull.user.as_ref(), |body| {
                body.starts_with(notes::MARKER)
            })
            .await?;
        if let Some(comment) = found.own.first() {
            let now = comment.body.as_deref().unwrap_or_default();
            let body = body(now);
            // GitHub can send a comment back without its last line break.
            return match now.replace("\r\n", "\n").trim_end() == body.trim_end() {
                true => Ok(()),
                false => self.edit_comment(comment.id, &body).await,
            };
        }
        // As with the rebase box, a token that is not the author's would add
        // another comment on each run.
        if empty || (found.other && !self.comments_as(pull.user.as_ref()).await?) {
            return Ok(());
        }
        self.comment(pull.number, &body("")).await
    }

    /// The commit pull request `number` is at.
    async fn head(&self, number: u64) -> Result<String> {
        let url = self.url(&format!("pulls/{number}"))?;
        let pull: serde_json::Value = self.request(Method::GET, url, None).await?;
        let sha = pull["head"]["sha"].as_str();
        Ok(sha
            .ok_or_else(|| eyre!("GitHub did not say what commit it is at"))?
            .to_string())
    }

    /// The latest 100 published releases of this repository, and whether there
    /// may be more.
    async fn releases(&self) -> Result<(Vec<notes::Release>, bool)> {
        const LATEST: usize = 100;
        let fields = format!(
            "releases(first: {LATEST}, orderBy: {{ field: CREATED_AT, direction: DESC }}) {{ nodes {{ ...notes }} }}"
        );
        let mut found = self.query_releases("", &fields, json!({})).await?;
        let nodes = match found["releases"]["nodes"].take() {
            serde_json::Value::Array(nodes) => nodes,
            _ => vec![],
        };
        let more = nodes.len() == LATEST;
        Ok((published(nodes), more))
    }

    /// The published releases of this repository with one of `tags`.
    async fn tagged_releases(&self, tags: &[String]) -> Result<Vec<notes::Release>> {
        let mut variables = json!({});
        let (mut parameters, mut fields) = (String::new(), String::new());
        for (i, tag) in tags.iter().enumerate() {
            variables[format!("t{i}")] = tag.as_str().into();
            let _ = write!(parameters, ", $t{i}: String!");
            let _ = write!(fields, "t{i}: release(tagName: $t{i}) {{ ...notes }} ");
        }
        let mut found = self.query_releases(&parameters, &fields, variables).await?;
        let nodes = (0..tags.len()).map(|i| found[format!("t{i}")].take());
        Ok(published(nodes))
    }

    /// Asks for `fields` of this repository, in one GraphQL request: that has a
    /// rate limit apart from REST's, which updating needs. Null for a
    /// repository that is not public: whoever can read the pull request may not
    /// be allowed to read its releases.
    async fn query_releases(
        &self,
        parameters: &str,
        fields: &str,
        mut variables: serde_json::Value,
    ) -> Result<serde_json::Value> {
        variables["owner"] = self.owner.as_str().into();
        variables["name"] = self.name.as_str().into();
        let query = format!(
            "query($owner: String!, $name: String!{parameters}) {{ repository(owner: $owner, name: $name) {{ visibility {fields} }} }} fragment notes on Release {{ tagName isDraft isPrerelease publishedAt url description }}"
        );
        let mut data = self.graphql(&query, variables).await?;
        let repository = data["repository"].take();
        if repository["visibility"] != "PUBLIC" {
            debug!(
                "{}/{} is not public, so its release notes are left out",
                self.owner, self.name
            );
            return Ok(serde_json::Value::Null);
        }
        Ok(repository)
    }

    /// Whether this run's token comments as `user`. A token of GitHub Actions
    /// or of an App cannot ask REST who it is, but GraphQL answers any.
    async fn comments_as(&self, user: Option<&User>) -> Result<bool> {
        let data = self
            .graphql("query { viewer { login } }", json!({}))
            .await?;
        let login = data["viewer"]["login"]
            .as_str()
            .ok_or_else(|| eyre!("GitHub did not say whose token this is"))?;
        let name = |login: &str| login.trim_end_matches("[bot]").to_ascii_lowercase();
        Ok(user.is_some_and(|user| name(&user.login) == name(login)))
    }

    /// Unticks the box in `seen`, unless the comment changed since.
    async fn untick_comment(&self, seen: &Comment) -> Result<()> {
        let body = untick_rebase(seen.body.as_deref().unwrap_or_default());
        self.replace_comment(seen, &body).await
    }

    /// Writes `body` over the comment `seen`, unless it changed since it was
    /// read, as when someone ticks its box in the meantime.
    async fn replace_comment(&self, seen: &Comment, body: &str) -> Result<()> {
        let url = self.url(&format!("issues/comments/{}", seen.id))?;
        let comment: Comment = self.request(Method::GET, url, None).await?;
        if comment.body != seen.body || comment.updated_at != seen.updated_at {
            debug!("a rebase box changed during the run, so it was left as it is");
            return Ok(());
        }
        self.edit_comment(seen.id, body).await
    }

    async fn edit_comment(&self, id: u64, body: &str) -> Result<()> {
        let url = self.url(&format!("issues/comments/{id}"))?;
        let _: serde_json::Value = self
            .request(Method::PATCH, url, Some(json!({ "body": body })))
            .await?;
        Ok(())
    }

    /// Closes pull request `number`, which has nothing left to update. Its
    /// description no longer names its updates, which would read as someone
    /// turning them down. Returns the description before and after, or none
    /// when someone closed it first, which does turn them down.
    async fn close(&self, number: u64) -> Result<Option<(String, String)>> {
        let url = self.url(&format!("pulls/{number}"))?;
        // Read now: another run may have updated it since this one looked. An
        // edit between the two requests is still lost, as GitHub takes no
        // condition on one.
        let pull: PullRequest = self.request(Method::GET, url, None).await?;
        if pull.state == "closed" {
            return Ok(None);
        }
        let before = pull.body.unwrap_or_default();
        let after = closed::without_updates(&before);
        let body = (after != before).then_some(after.as_str());
        self.set_state(number, "closed", body).await?;
        Ok(Some((before, after)))
    }

    /// Reopens pull request `number`, and gives it back the description it had
    /// before `close`, unless someone changed it since.
    async fn reopen(&self, number: u64, (before, after): &(String, String)) -> Result<()> {
        let url = self.url(&format!("pulls/{number}"))?;
        // Opening it again matters more than its description.
        let ours = before != after
            && match self.request::<PullRequest>(Method::GET, url, None).await {
                Ok(pull) => pull.body.as_ref() == Some(after),
                Err(err) => {
                    warn!(
                        "could not read the description of #{number}, leaving it as it is: {err:#}"
                    );
                    false
                }
            };
        self.set_state(number, "open", ours.then_some(before.as_str()))
            .await
    }

    async fn set_state(&self, number: u64, state: &str, body: Option<&str>) -> Result<()> {
        let url = self.url(&format!("pulls/{number}"))?;
        let mut change = json!({ "state": state });
        if let Some(body) = body {
            change["body"] = body.into();
        }
        let _: serde_json::Value = self.request(Method::PATCH, url, Some(change)).await?;
        Ok(())
    }

    /// Comments on pull request `number`.
    async fn comment(&self, number: u64, body: &str) -> Result<()> {
        let url = self.url(&format!("issues/{number}/comments"))?;
        let _: serde_json::Value = self
            .request(Method::POST, url, Some(json!({ "body": body })))
            .await?;
        Ok(())
    }

    /// Labels a pull request, which creates the label when there is none. The
    /// token may not be able to, which is no reason to fail.
    async fn add_label(&self, number: u64, label: &str) {
        let added = async {
            let url = self.url(&format!("issues/{number}/labels"))?;
            let body = json!({ "labels": [label] });
            self.request::<serde_json::Value>(Method::POST, url, Some(body))
                .await
        };
        if let Err(err) = added.await {
            warn!("could not label pull request #{number} {label}: {err:#}");
        }
    }

    /// Fails when `branch` is already the head of an open pull request
    /// against another base: pushing would change what that one shows.
    async fn check_base(&self, branch: &str, base: &str) -> Result<()> {
        let mut url = self.url("pulls")?;
        url.query_pairs_mut()
            .append_pair("state", "open")
            .append_pair("head", &format!("{}:{branch}", self.owner));
        let open: Vec<serde_json::Value> = self.request(Method::GET, url, None).await?;
        if let Some(other) = open
            .iter()
            .filter_map(|pull| pull["base"]["ref"].as_str())
            .find(|other| *other != base)
        {
            bail!(
                "{branch} already has a pull request against {other}; pass --pr-branch to update {base} from another branch"
            );
        }
        Ok(())
    }

    /// Updates the target's open pull request, or opens one. None when `known`,
    /// the one that was open before the push, closed since: it gets no other in
    /// its place. A `rebase`, which redoes that one, fails then.
    async fn open_or_update(
        &self,
        target: &Target,
        title: &str,
        body: &str,
        known: Option<u64>,
        rebase: bool,
    ) -> Result<Option<PullRequest>> {
        let Target { branch, base } = target;
        let existing = self.open_pull(branch, base).await?;
        if let Some(number) = known
            && existing.as_ref().map(|pr| pr.number) != Some(number)
        {
            if rebase {
                bail!(
                    "pull request #{number} closed while it was rebased, so no pull request was opened or updated; {branch} already holds the rebased commit"
                );
            }
            info!(
                "pull request #{number} was closed while {branch} was pushed, so no other was opened"
            );
            return Ok(None);
        }
        if let Some(existing) = existing {
            // A pull request someone else opened keeps its title and
            // description, so mise never marks one as its own.
            if !existing.is_mise() {
                info!(
                    "pull request #{} was not opened by mise, so its title and description were left as they are",
                    existing.number
                );
                return Ok(Some(existing));
            }
            info!("updating pull request #{}", existing.number);
            let url = self.url(&format!("pulls/{}", existing.number))?;
            return self
                .request(
                    Method::PATCH,
                    url,
                    Some(json!({ "title": title, "body": body })),
                )
                .await
                .map(Some);
        }
        info!("opening a pull request from {branch} to {base}");
        self.request(
            Method::POST,
            self.url("pulls")?,
            Some(json!({ "title": title, "body": body, "head": branch, "base": base })),
        )
        .await
        .map(Some)
    }
}

#[derive(PartialEq, Eq)]
struct Head {
    commit: String,
    branch: Option<String>,
}

/// The git commands the pull request needs, run in the repository's root.
struct GitRepo {
    root: PathBuf,
    project_deps: bool,
    empty_hooks_dir: Option<tempfile::TempDir>,
}

impl GitRepo {
    fn new(root: PathBuf, project_deps: bool) -> Result<Self> {
        Ok(Self {
            root,
            project_deps,
            empty_hooks_dir: project_deps.then(tempfile::tempdir).transpose()?,
        })
    }

    fn cmd(&self) -> Command {
        let mut cmd = Command::new("git");
        crate::git::sanitize_git_command(&mut cmd);
        cmd.env("GIT_NO_REPLACE_OBJECTS", "1")
            .arg("-C")
            .arg(&self.root);
        // Never let the publisher run a hook installed by a resolver.
        if let Some(hooks) = &self.empty_hooks_dir {
            let mut path = std::ffi::OsString::from("core.hooksPath=");
            path.push(hooks.path());
            cmd.arg("-c").arg(path);
        }
        cmd
    }

    fn read(&self, mut cmd: Command, stdin: Option<&str>) -> Result<String> {
        use std::io::Write;
        let shown = format!("{cmd:?}");
        cmd.stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        let mut child = cmd.spawn().wrap_err_with(|| format!("running {shown}"))?;
        if let Some(input) = stdin
            && let Some(mut pipe) = child.stdin.take()
        {
            pipe.write_all(input.as_bytes())?;
        }
        let output = child.wait_with_output()?;
        if !output.status.success() {
            bail!(
                "{shown} failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        // Only the end: a status line can start with a space.
        Ok(String::from_utf8_lossy(&output.stdout)
            .trim_end()
            .to_string())
    }

    fn git(&self, args: &[&str]) -> Result<String> {
        let mut cmd = self.cmd();
        cmd.args(args);
        self.read(cmd, None)
    }

    /// Include active repository-local Git configuration fragments. A
    /// system or user config outside the checkout is never ours to rewrite.
    fn config_files(&self) -> Result<BTreeSet<PathBuf>> {
        let mut files = BTreeSet::new();
        for name in ["config", "config.worktree"] {
            files.insert(
                self.root
                    .join(self.git(&["rev-parse", "--git-path", name])?),
            );
        }
        let origins = self.git(&[
            "config",
            "--includes",
            "--show-scope",
            "--show-origin",
            "-z",
            "--list",
        ])?;
        // Linked worktrees have separate administrative and shared Git
        // directories. Both may contain include files outside the checkout.
        let mut roots = vec![canonical(&self.root)];
        for path in &files {
            if let Some(dir) = path.parent() {
                roots.push(canonical(dir));
            }
        }
        for (scope, origin, entry) in origins.split_terminator('\0').tuples() {
            if matches!(scope, "local" | "worktree")
                && let Some(file) = origin.strip_prefix("file:")
                && let path = self.root.join(file)
            {
                let mut record = |file: &Path| {
                    let resolved = canonical(file);
                    if roots.iter().any(|root| resolved.starts_with(root)) {
                        files.insert(file.to_owned());
                    }
                };
                record(&path);
                // Empty or absent includes have no origins of their own.
                if let Some((key, value)) = entry.split_once('\n')
                    && (key == "include.path"
                        || (key.starts_with("includeif.") && key.ends_with(".path")))
                    && !value.is_empty()
                    && let Some(dir) = path.parent()
                {
                    record(&dir.join(value));
                }
            }
        }
        for path in &files {
            if path.is_symlink() {
                bail!("expected a regular Git config at {}", path.display());
            }
        }
        Ok(files)
    }

    fn head(&self) -> Result<Head> {
        Ok(Head {
            commit: self.git(&["rev-parse", "--verify", "HEAD"])?,
            branch: self.current_branch()?,
        })
    }

    fn check_head(&self, expected: &Head) -> Result<()> {
        if self.head()? != *expected {
            bail!(
                "HEAD changed during the upgrade in {} (started at {}); inspect the checkout before retrying",
                self.root.display(),
                expected.commit
            );
        }
        Ok(())
    }

    fn current_branch(&self) -> Result<Option<String>> {
        let branch = self.git(&["branch", "--show-current"])?;
        Ok((!branch.is_empty()).then_some(branch))
    }

    /// The URL the remote fetches from.
    fn remote_url(&self, remote: &str) -> Result<String> {
        self.git(&["remote", "get-url", remote])
            .wrap_err_with(|| format!("`mise upgrade --pr` pushes to the {remote} remote"))
    }

    /// Every URL `git push` sends to for the remote.
    fn push_urls(&self, remote: &str) -> Result<Vec<String>> {
        Ok(self
            .git(&["remote", "get-url", "--push", "--all", remote])
            .wrap_err_with(|| format!("`mise upgrade --pr` pushes to the {remote} remote"))?
            .lines()
            .map(str::to_string)
            .collect())
    }

    /// Tracked files that differ from HEAD (false) and untracked files git does
    /// not ignore (true), relative to the root.
    fn changed_paths(&self) -> Result<BTreeMap<PathBuf, bool>> {
        let mut args = vec!["status", "--porcelain=v1", "-z", "--untracked-files=all"];
        if self.project_deps {
            args.push("--ignore-submodules=none");
        }
        let out = self.git(&args)?;
        let mut paths = BTreeMap::new();
        let mut entries = out.split('\0');
        while let Some(entry) = entries.next() {
            if entry.len() < 4 {
                continue;
            }
            let (status, path) = entry.split_at(3);
            paths.insert(PathBuf::from(path), status.starts_with("??"));
            // A rename or copy lists where it came from next. A renamed
            // file is gone from where it was, which is a change too.
            if status.starts_with('R') || status.starts_with('C') {
                let from = entries.next();
                if status.starts_with('R')
                    && let Some(from) = from.filter(|from| !from.is_empty())
                {
                    paths.insert(PathBuf::from(from), false);
                }
            }
        }
        Ok(paths)
    }

    /// Commits `files` as they are in the working tree, and the submodules
    /// among them at the commits `gitlinks` has, on top of HEAD, without
    /// moving HEAD, touching the index or running hooks, and returns the commit.
    fn commit_paths(
        &self,
        head: &str,
        (files, gitlinks): (&[PathBuf], &deps_upgrade::submodules::Gitlinks),
        message: &str,
        branch: &str,
        verify_tree: bool,
    ) -> Result<String> {
        let tmp = tempfile::tempdir()?;
        let index = tmp.path().join("index");
        let with_index = |args: &[&str]| {
            let mut cmd = self.cmd();
            cmd.env("GIT_INDEX_FILE", &index).args(args);
            cmd
        };
        self.read(with_index(&["read-tree", head]), None)?;
        // The paths are file names, not patterns: `[` or `*` in one must not
        // stage another file.
        let (links, files): (Vec<_>, Vec<_>) =
            files.iter().partition(|file| gitlinks.contains_key(*file));
        if !files.is_empty() {
            let mut add = with_index(&["--literal-pathspecs", "add", "--all", "--"]);
            add.args(files);
            self.read(add, None)?;
        }
        if !links.is_empty() {
            // Not from the working tree, where they may not be checked out.
            let links = links.iter().map(|path| (*path, &gitlinks[*path].1));
            deps_upgrade::submodules::set_index(&mut with_index(&[]), links)?;
        }
        if verify_tree {
            // Compare against the private index, populated from the original
            // tree plus only the PR paths. The checkout index may suppress
            // changes via assume-unchanged, or stage just one end of a rename.
            let changes = self.read(
                with_index(&[
                    "diff",
                    "--name-only",
                    "--no-renames",
                    "--ignore-submodules=none",
                    "-z",
                    "--",
                ]),
                None,
            )?;
            if let Some(path) = changes.split_terminator('\0').next() {
                bail!(
                    "{path} changed outside the upgrade commit; refusing to verify a different tree"
                );
            }
        }
        let tree = self.read(with_index(&["write-tree"]), None)?;
        let mut commit = self.cmd();
        // Unsigned: a signing prompt has no terminal here, and the commit is
        // replaced by the next run anyway.
        commit.args(["commit-tree", "--no-gpg-sign", &tree, "-p", head, "-F", "-"]);
        if self.git(&["config", "user.email"]).is_err()
            && std::env::var_os("GITHUB_ACTIONS").is_some()
        {
            // GitHub Actions checks out with no identity; commit as its bot.
            for (key, value) in [
                ("GIT_AUTHOR_NAME", "github-actions[bot]"),
                (
                    "GIT_AUTHOR_EMAIL",
                    "41898282+github-actions[bot]@users.noreply.github.com",
                ),
                ("GIT_COMMITTER_NAME", "github-actions[bot]"),
                (
                    "GIT_COMMITTER_EMAIL",
                    "41898282+github-actions[bot]@users.noreply.github.com",
                ),
            ] {
                commit.env(key, value);
            }
        }
        self.read(commit, Some(&with_trailers(message, branch, &tree)))
    }

    fn check_push_urls(&self, repo: &GithubRepo) -> Result<()> {
        // `git push origin` force-pushes to every push URL, so each has to be the
        // repository the pull request is opened in.
        // The fetch URL has to stay the same too: a fetched base decides
        // whether to close a pull request there.
        let fetch = self.git(&["remote", "get-url", REMOTE])?;
        if !GithubRepo::from_remote_url(&fetch).is_ok_and(|fetched| fetched.same_repository(repo)) {
            bail!(
                "the {REMOTE} remote now fetches from {}, not {}/{} on {}, so no pull request was changed",
                mise_util::redactions::redact_url_userinfo_in_arg(&fetch),
                repo.owner,
                repo.name,
                repo.host
            );
        }
        for url in self.push_urls(REMOTE)? {
            if !GithubRepo::from_remote_url(&url).is_ok_and(|pushed| pushed.same_repository(repo)) {
                bail!(
                    "the {REMOTE} remote pushes to {}, which is not {}/{} on {}, the repository it fetches from; `mise upgrade --pr` pushes only to the repository it opens the pull request in",
                    mise_util::redactions::redact_url_userinfo_in_arg(&url),
                    repo.owner,
                    repo.name,
                    repo.host
                );
            }
        }
        Ok(())
    }

    /// A git command that talks to the remote with mise's credentials.
    fn remote_cmd(&self, repo: &GithubRepo) -> Result<Command> {
        // A package manager or verification task may have changed the remote.
        self.check_push_urls(repo)?;
        let mut cmd = self.cmd();
        // For dependency PRs, reset the helper list before selecting mise.
        // A resolver could have changed user-level Git credential settings.
        // GitHub Enterprise Server still uses its own Git authentication.
        if repo.host == "github.com" {
            if self.empty_hooks_dir.is_some() {
                cmd.args(["-c", "credential.helper="]);
            }
            cmd.arg("-c")
                .arg(crate::git::github_credential_config("github.com"));
        }
        Ok(cmd)
    }

    /// Fetches `branch`, which the remote had at `expected`, and returns that
    /// commit. A shallow checkout gets the commit's parent too, to see what
    /// it changed.
    fn fetch_tip(&self, repo: &GithubRepo, branch: &str, expected: &str) -> Result<String> {
        self.fetch_tip_with(repo, branch, expected, 2)
    }

    /// Fetches `branch` as [`Self::fetch_tip`] does, with `depth` commits of
    /// its history in a shallow checkout.
    fn fetch_tip_with(
        &self,
        repo: &GithubRepo,
        branch: &str,
        expected: &str,
        depth: usize,
    ) -> Result<String> {
        let shallow = self.git(&["rev-parse", "--is-shallow-repository"])? == "true";
        let mut cmd = self.remote_cmd(repo)?;
        cmd.args(["fetch", "--quiet", "--no-tags", "--no-recurse-submodules"]);
        if shallow {
            cmd.arg(format!("--depth={depth}"));
        }
        cmd.args([REMOTE, &format!("refs/heads/{branch}")]);
        self.read(cmd, None)?;
        // FETCH_HEAD is shared with any other fetch in the checkout, and the
        // branch may have moved since it was listed.
        let fetched = self.git(&["rev-parse", "--verify", "FETCH_HEAD^0"])?;
        if fetched != expected {
            bail!("{branch} changed while mise was reading it; run again");
        }
        Ok(fetched)
    }

    /// The files that differ between commits `from` and `to`.
    fn changed_between(&self, from: &str, to: &str) -> Result<Vec<String>> {
        // A gitlink counts too, whatever the checkout's config says.
        let changed = self.git(&[
            "diff",
            "--name-only",
            "--no-renames",
            "--ignore-submodules=none",
            "-z",
            from,
            to,
        ])?;
        Ok(changed.split_terminator('\0').map(str::to_string).collect())
    }

    /// The message of the commit `tip`.
    fn message(&self, tip: &str) -> Result<String> {
        self.git(&["show", "-s", "--format=%B", tip])
    }

    /// The `[upgrade_prs]` group mise's commit `tip` names, if any.
    fn group_of(&self, tip: &str) -> Result<Option<String>> {
        Ok(group_trailer(&self.message(tip)?))
    }

    /// The commit mise made for `branch` at `tip`, which the remote has at
    /// `tip`, or under fixup commits on top of it. mise's commit has one
    /// parent and the trailers naming the branch and the commit's own tree,
    /// which an amended commit no longer matches. A fixup has one parent, and
    /// a trailer naming the branch or an author `authors` lists. None when
    /// anything else is on the branch.
    fn own_commit(
        &self,
        repo: &GithubRepo,
        branch: &str,
        tip: &str,
        authors: &[String],
    ) -> Result<Option<OwnCommit>> {
        let shallow = self.git(&["rev-parse", "--is-shallow-repository"])? == "true";
        let mut commit = tip.to_string();
        let mut fixups = vec![];
        while fixups.len() <= MAX_FIXUPS {
            let shown = self.git(&["show", "-s", "--format=%T %P%n%ae%n%B", &commit])?;
            let (ids, rest) = shown.split_once('\n').unwrap_or((&shown, ""));
            let (author, message) = rest.split_once('\n').unwrap_or((rest, ""));
            let mut ids = ids.split_whitespace();
            let tree = ids.next().unwrap_or_default();
            // A root commit has no parent to count, and a merge is not mise's.
            let (Some(parent), None) = (ids.next(), ids.next()) else {
                return Ok(None);
            };
            if has_trailers(message, branch, tree) {
                return Ok(Some(OwnCommit { commit, fixups }));
            }
            if !is_fixup(message, author, branch, authors) {
                return Ok(None);
            }
            // A shallow checkout needs the next commit's parent too.
            if shallow {
                self.fetch_tip_with(repo, branch, tip, fixups.len() + 3)?;
            }
            let parent = parent.to_string();
            fixups.push(std::mem::replace(&mut commit, parent));
        }
        Ok(None)
    }

    /// Whether `files` are the same in commits `a` and `b`.
    fn same_files(&self, files: &[String], a: &str, b: &str) -> Result<bool> {
        if files.is_empty() {
            return Ok(true);
        }
        // Without a diff driver or text conversion from the checkout's
        // config or attributes, which could call different contents equal.
        let mut cmd = self.cmd();
        cmd.args([
            "--literal-pathspecs",
            "diff",
            "--quiet",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "--ignore-submodules=none",
            a,
            b,
            "--",
        ])
        .args(files);
        let shown = format!("{cmd:?}");
        match cmd.output()?.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => bail!("{shown} failed"),
        }
    }

    /// The commit `branch` points at on the remote, if it exists there.
    fn remote_tip(&self, repo: &GithubRepo, branch: &str) -> Result<Option<String>> {
        let mut cmd = self.remote_cmd(repo)?;
        let refname = format!("refs/heads/{branch}");
        cmd.args(["ls-remote", "--quiet", REMOTE, &refname]);
        let out = self.read(cmd, None)?;
        Ok(out
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .find(|(_, name)| *name == refname)
            .map(|(sha, _)| sha.to_string()))
    }

    /// Force-pushes `commit` to `branch`, which belongs to `mise upgrade --pr`,
    /// as long as the remote branch is still at `tip` (or still missing).
    fn push(&self, repo: &GithubRepo, commit: &str, branch: &str, tip: Option<&str>) -> Result<()> {
        let mut cmd = self.remote_cmd(repo)?;
        cmd.args([
            "push",
            &format!(
                "--force-with-lease=refs/heads/{branch}:{}",
                tip.unwrap_or_default()
            ),
            "--quiet",
            REMOTE,
            &format!("{commit}:refs/heads/{branch}"),
        ]);
        info!("pushing the upgrade to {branch}");
        self.read(cmd, None)?;
        Ok(())
    }

    /// Fails when the index marks a file assume-unchanged or skip-worktree,
    /// which hides its changes from git status.
    fn check_unflagged(&self, command: &str) -> Result<()> {
        let flagged = self.flagged()?.into_iter().take(5).collect_vec();
        if !flagged.is_empty() {
            bail!(
                "{command} needs every file in the index without the assume-unchanged or skip-worktree flag, which hides changes from git status; clear it with `git update-index --no-assume-unchanged` and then `git update-index --no-skip-worktree` on:\n{}",
                flagged.iter().map(|p| format!("  {p}")).join("\n")
            );
        }
        Ok(())
    }

    /// The files the index marks assume-unchanged or skip-worktree.
    fn flagged(&self) -> Result<Vec<String>> {
        let mut list = self.cmd();
        list.args(["ls-files", "-v", "-z"]);
        let files = self.read(list, None)?;
        Ok(files
            .split_terminator('\0')
            .filter_map(|entry| entry.split_once(' '))
            .filter(|(tag, _)| tag.chars().any(|c| c.is_ascii_lowercase() || c == 'S'))
            .map(|(_, path)| path.to_string())
            .collect())
    }

    /// Puts the index and every tracked file back as HEAD has them, and
    /// removes the untracked files that were not there in `before`. The
    /// checkout had no tracked changes to begin with, so its index was HEAD's.
    fn restore(&self, before: &BTreeMap<PathBuf, bool>) -> Result<()> {
        // The checkout started with no flagged files, so a flag was set during
        // the run and would hide that file's change from the cleanup.
        let flagged = self.flagged()?;
        if !flagged.is_empty() {
            // One call each: given both, git applies only the first.
            for flag in ["--no-assume-unchanged", "--no-skip-worktree"] {
                let mut clear = self.cmd();
                clear.args(["update-index", flag, "--"]).args(&flagged);
                self.read(clear, None)?;
            }
        }
        // Drops anything staged; a staged new file becomes untracked.
        self.git(&["reset", "--quiet"])?;
        let tracked = self
            .changed_paths()?
            .into_iter()
            .filter(|(_, untracked)| !untracked)
            .map(|(path, _)| path)
            .collect_vec();
        if !tracked.is_empty() {
            let mut cmd = self.cmd();
            cmd.args(["checkout", "HEAD", "--"]).args(&tracked);
            self.read(cmd, None)?;
        }
        // Listed again now that .gitignore is back as it was, so an ignored
        // file it stopped ignoring is not taken for a new one.
        let created = self
            .changed_paths()?
            .into_iter()
            .filter(|(path, untracked)| *untracked && !before.contains_key(path))
            .map(|(path, _)| self.root.join(path))
            .collect_vec();
        let mut failures = vec![];
        for path in created {
            if let Err(err) = std::fs::remove_file(&path) {
                failures.push(format!("{}: {err}", display_path(&path)));
            }
        }
        if !failures.is_empty() {
            bail!("could not remove {}", failures.join("; "));
        }
        Ok(())
    }
}

// Git can normalize a CRLF checkout to LF in the committed blob.
// Keep every other byte significant, including the final newline.
fn matches_verified_lockfile(blob: &[u8], verified: &str) -> bool {
    blob == verified.as_bytes()
        || std::str::from_utf8(blob)
            .is_ok_and(|text| text.replace("\r\n", "\n") == verified.replace("\r\n", "\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verified_cargo_blob_allows_only_line_ending_conversion() {
        let verified = "version = 4\r\npackage = []\r\n";
        assert!(matches_verified_lockfile(
            b"version = 4\npackage = []\n",
            verified
        ));
        assert!(!matches_verified_lockfile(
            b"version = 4\npackage = []",
            verified
        ));
        assert!(!matches_verified_lockfile(
            b"version = 3\npackage = []\n",
            verified
        ));
    }

    fn repo(remote: &str) -> GithubRepo {
        GithubRepo::from_remote_url(remote).unwrap()
    }

    #[test]
    fn reads_github_remote_urls() {
        for remote in [
            "https://github.com/jdx/mise.git",
            "https://github.com/jdx/mise",
            "https://x-access-token:secret@github.com/jdx/mise.git",
            "git@github.com:jdx/mise.git",
            "ssh://git@github.com/jdx/mise.git",
            "ssh://git@github.com:22/jdx/mise",
        ] {
            let repo = repo(remote);
            assert_eq!(repo.host, "github.com", "{remote}");
            assert_eq!((repo.owner.as_str(), repo.name.as_str()), ("jdx", "mise"));
            assert_eq!(repo.api_url, "https://api.github.com", "{remote}");
        }
    }

    #[test]
    fn reads_enterprise_remote_urls() {
        assert_eq!(
            repo("https://git.example.com/team/app.git").api_url,
            "https://git.example.com/api/v3"
        );
        assert_eq!(
            repo("git@git.example.com:team/app.git").api_url,
            "https://git.example.com/api/v3"
        );
        assert_eq!(
            repo("https://acme.ghe.com/team/app").api_url,
            "https://api.acme.ghe.com"
        );
        assert_eq!(
            repo("http://127.0.0.1:8080/team/app.git").api_url,
            "http://127.0.0.1:8080/api/v3"
        );
        assert_eq!(
            repo("https://git.example.com:8443/team/app.git").api_url,
            "https://git.example.com:8443/api/v3"
        );
        assert_eq!(
            repo("ssh://git@git.example.com:2222/team/app.git").api_url,
            "https://git.example.com/api/v3"
        );
        assert_eq!(
            repo("ssh://git@ssh.github.com:443/jdx/mise.git").host,
            "github.com"
        );
    }

    #[test]
    fn same_repository_compares_web_ports() {
        let https = repo("https://git.example.com:8443/team/app.git");
        assert!(https.same_repository(&repo("https://git.example.com:8443/team/App")));
        assert!(!https.same_repository(&repo("https://git.example.com:9443/team/app.git")));
        assert!(https.same_repository(&repo("git@git.example.com:team/app.git")));
        assert!(!https.same_repository(&repo("https://git.example.com:8443/team/other.git")));
        let default = repo("https://git.example.com/team/app.git");
        assert!(default.same_repository(&repo("https://git.example.com:443/team/app.git")));
        assert_eq!(
            repo("https://git.example.com:443/team/app.git").api_url,
            "https://git.example.com/api/v3"
        );
    }

    #[test]
    fn lockfile_names() {
        for name in [
            "mise.lock",
            "mise.local.lock",
            "mise.staging.lock",
            ".mise.lock",
        ] {
            assert!(is_lockfile_name(name), "{name}");
        }
        for name in ["misenotes.lock", "mise.toml", "Cargo.lock", "mise.lock.bak"] {
            assert!(!is_lockfile_name(name), "{name}");
        }
    }

    #[test]
    fn saved_files_put_back_what_changed() {
        let tmp = tempfile::tempdir().unwrap();
        let kept = tmp.path().join("kept.toml");
        let gone = tmp.path().join("gone.lock");
        let sidecars = tmp.path().join(".mise/locks/mise.lock");
        std::fs::write(&kept, "a").unwrap();
        let saved = SavedFiles::read([kept.clone(), gone.clone()], [sidecars.clone()]).unwrap();
        assert!(saved.changed().is_empty());

        std::fs::write(&kept, "b").unwrap();
        std::fs::write(&gone, "new").unwrap();
        std::fs::create_dir_all(&sidecars).unwrap();
        std::fs::write(sidecars.join("node.toml"), "graph").unwrap();
        assert_eq!(saved.changed().len(), 3);

        saved.restore().unwrap();
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "a");
        assert!(!gone.exists());
        assert!(!tmp.path().join(".mise").exists());
        assert!(saved.changed().is_empty());
    }

    // Creating a symlink on Windows needs a privilege CI may not have.
    #[cfg(unix)]
    #[test]
    fn untracked_files_keep_links_and_skip_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("notes.txt");
        let link = tmp.path().join("link");
        let nested = tmp.path().join("nested");
        std::fs::write(&file, "notes").unwrap();
        crate::file::make_symlink(&file, &link).unwrap();
        std::fs::create_dir(&nested).unwrap();
        let saved = UntrackedFiles::read([file.clone(), link.clone(), nested.clone()]).unwrap();
        assert_eq!(saved.0.len(), 2);

        std::fs::write(&file, "changed").unwrap();
        std::fs::remove_file(&link).unwrap();
        std::fs::write(&link, "a file now").unwrap();
        saved.restore().unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "notes");
        assert_eq!(std::fs::read_link(&link).unwrap(), file);

        use std::os::unix::fs::PermissionsExt;
        let notes = UntrackedFiles::read([file.clone()]).unwrap();
        std::fs::write(&file, "edited").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o444)).unwrap();
        notes.restore().unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "notes");
        assert!(!std::fs::metadata(&file).unwrap().permissions().readonly());

        let script = tmp.path().join("run.sh");
        std::fs::write(&script, "#!/bin/sh").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let saved = UntrackedFiles::read([script.clone()]).unwrap();
        std::fs::remove_file(&script).unwrap();
        std::fs::write(&script, "changed").unwrap();
        saved.restore().unwrap();
        let mode = std::fs::metadata(&script).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
    }

    #[cfg(unix)]
    #[test]
    fn saved_files_put_back_links() {
        let tmp = tempfile::tempdir().unwrap();
        let path = |name: &str| tmp.path().join(name);
        let link = |to: &str, name: &str| std::os::unix::fs::symlink(to, path(name)).unwrap();
        std::fs::write(path("shared"), "mine").unwrap();
        std::fs::write(path("other"), "other").unwrap();
        for name in ["same", "replaced", "removed", "moved"] {
            link("shared", name);
        }
        link("missing", "dangling");
        let names = ["same", "replaced", "removed", "moved", "dangling"];
        let saved = SavedFiles::read(names.map(path), []).unwrap();
        assert!(saved.changed().is_empty());

        // The first has the same bytes, so only the link is gone.
        for name in ["same", "replaced", "removed", "moved"] {
            std::fs::remove_file(path(name)).unwrap();
        }
        std::fs::write(path("same"), "mine").unwrap();
        std::fs::write(path("replaced"), "new").unwrap();
        link("other", "moved");
        std::fs::write(path("dangling"), "new").unwrap();
        assert_eq!(saved.changed(), names.map(path));

        saved.restore().unwrap();
        assert!(saved.changed().is_empty());
        for name in ["same", "replaced", "removed", "moved"] {
            assert_eq!(std::fs::read_link(path(name)).unwrap(), Path::new("shared"));
        }
        assert!(path("dangling").is_symlink());
        assert!(!path("missing").exists());
        assert_eq!(std::fs::read_to_string(path("shared")).unwrap(), "mine");
        assert_eq!(std::fs::read_to_string(path("other")).unwrap(), "other");
    }

    #[cfg(unix)]
    #[test]
    fn saved_files_skip_directories_and_replace_new_links() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join(".mise.toml");
        let config = tmp.path().join("mise.local.toml");
        let other = tmp.path().join("other.toml");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(&config, "mine").unwrap();
        std::fs::write(&other, "other").unwrap();
        let saved = SavedFiles::read([dir, config.clone()], []).unwrap();
        assert_eq!(saved.files.len(), 1);

        std::fs::remove_file(&config).unwrap();
        std::os::unix::fs::symlink(&other, &config).unwrap();
        assert_eq!(saved.changed(), vec![config.clone()]);
        saved.restore().unwrap();
        assert!(!config.is_symlink());
        assert_eq!(std::fs::read_to_string(&config).unwrap(), "mine");
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "other");
    }

    #[test]
    fn candidates_keep_the_sidecar_dirs_from_before_the_upgrade() {
        // The lockfile kept its graphs in `locks/`. The upgrade removed the
        // last one, so it now names only its default `.mise/locks/`, but the
        // removal under `locks/` must still be committed.
        let tmp = tempfile::tempdir().unwrap();
        let lockfile = tmp.path().join("mise.lock");
        std::fs::write(&lockfile, "").unwrap();
        let known = BTreeSet::from([lockfile]);
        let before = canonical(tmp.path()).join("locks");
        let removed = tmp.path().join("locks/npm-cowsay/1.6.0/aube-lock.yaml");
        assert!(!Candidates::new(&known, &[]).contains(&removed));
        assert!(Candidates::new(&known, std::slice::from_ref(&before)).contains(&removed));
    }

    #[cfg(unix)]
    #[test]
    fn sidecar_dirs_leave_out_a_linked_directory() {
        // `.mise` links out of the checkout. mise writes no graphs through it,
        // so the upgrade neither commits nor snapshots and restores its target.
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(outside.join("locks")).unwrap();
        let lockfile = project.join("mise.lock");
        std::fs::write(&lockfile, "").unwrap();
        let known = BTreeSet::from([lockfile]);
        assert_eq!(
            sidecar_dirs(&known),
            vec![canonical(&project).join(".mise/locks")]
        );
        std::os::unix::fs::symlink(&outside, project.join(".mise")).unwrap();
        assert_eq!(sidecar_dirs(&known), Vec::<PathBuf>::new());
    }

    #[cfg(unix)]
    #[test]
    fn sidecar_restore_keeps_links_that_were_there() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("locks");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("graph.json"), "old").unwrap();
        std::os::unix::fs::symlink("missing", dir.join("link")).unwrap();
        let saved = SavedFiles::read([], [dir.clone()]).unwrap();

        std::fs::write(dir.join("graph.json"), "new").unwrap();
        std::fs::write(dir.join("added.json"), "added").unwrap();
        std::fs::remove_file(dir.join("link")).unwrap();
        std::os::unix::fs::symlink("elsewhere", dir.join("link")).unwrap();
        assert!(saved.changed().contains(&dir.join("link")));
        saved.restore().unwrap();
        assert_eq!(
            std::fs::read_link(dir.join("link")).unwrap(),
            Path::new("missing")
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("graph.json")).unwrap(),
            "old"
        );
        assert!(!dir.join("added.json").exists());
        assert!(dir.join("link").is_symlink());
    }

    #[test]
    fn a_config_under_a_file_counts_as_missing() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("mise"), "").unwrap();
        assert_eq!(
            read_file(&tmp.path().join("mise/config.toml")).unwrap(),
            None
        );
    }

    #[test]
    fn invalid_remote_errors_hide_credentials() {
        let err = GithubRepo::from_remote_url("https://user:secret@github.com/jdx")
            .unwrap_err()
            .to_string();
        assert!(!err.contains("secret"), "{err}");
    }

    #[test]
    fn rejects_remotes_that_name_no_repository() {
        for remote in [
            "/srv/git/app.git",
            "https://github.com/jdx",
            "https://github.com/a/b/c",
        ] {
            assert!(GithubRepo::from_remote_url(remote).is_err(), "{remote}");
        }
    }

    fn change(name: &str, from: &[&str], to: &[&str]) -> ToolChange {
        ToolChange {
            name: name.to_string(),
            from: from.iter().map(|s| s.to_string()).collect(),
            to: to.iter().map(|s| s.to_string()).collect(),
            release_urls: vec![None; to.len()],
        }
    }

    #[test]
    fn titles_name_one_tool_or_count_several() {
        assert_eq!(
            default_title(&[change("node", &["20.1.0"], &["22.3.0"])]),
            "Upgrade node to 22.3.0"
        );
        assert_eq!(
            default_title(&[
                change("node", &["20.1.0"], &["22.3.0"]),
                change("python", &["3.12.0"], &["3.13.1"]),
            ]),
            "Upgrade 2 tools (node, python)"
        );
    }

    #[test]
    fn body_lists_versions_release_notes_advisories_and_files() {
        let mut node = change("node", &["20.1.0"], &["22.3.0"]);
        node.release_urls = vec![Some("https://example.com/v22.3.0".into())];
        let body = pr_body(
            &[node, change("a|b", &[], &["1.0.0"])],
            &[],
            (&[], &BTreeSet::new()),
            &[FixedAdvisory {
                id: "GHSA-1".into(),
                tool: "node".into(),
                version: "20.1.0".into(),
                lockfile: None,
                summary: "bad".into(),
                url: "https://osv.dev/GHSA-1".into(),
            }],
            &[PathBuf::from("mise.toml"), PathBuf::from("mise.lock")],
            "`mise upgrade --pr`",
            &closed::Updates::default(),
        );
        assert!(
            body.contains("| node | 20.1.0 | 22.3.0 | [22.3.0](https://example.com/v22.3.0) |")
        );
        assert!(body.contains("| a\\|b | - | 1.0.0 |  |"));
        assert!(body.contains("- [GHSA-1](https://osv.dev/GHSA-1) in node@20.1.0: bad"));
        assert!(body.contains("- `mise.lock`"));
        assert!(body.ends_with(&format!("{BODY_MARKER}\n")));
        assert!(!body.contains(REBASE_MARKER));
    }

    #[test]
    fn rebase_box_is_read_and_unticked() {
        let body = format!("table\n\n- [x] {REBASE_MARKER} Tick\n\n{BODY_MARKER}\n");
        assert!(rebase_ticked(&body));
        assert!(rebase_ticked(&body.replace("[x]", "[X]")));
        let unticked = untick_rebase(&body);
        assert_eq!(unticked, body.replace("[x]", "[ ]"));
        assert!(!rebase_ticked(&unticked));
        // Another ticked box, or the marker quoted elsewhere, is not the box.
        assert!(!rebase_ticked(&format!("- [x] other\n`{REBASE_MARKER}`\n")));
        let crlf = format!("- [x] {REBASE_MARKER} Tick\r\n{BODY_MARKER}\r\n");
        assert_eq!(untick_rebase(&crlf), crlf.replace("[x]", "[ ]"));
    }

    #[test]
    fn rebase_box_comment_is_found() {
        let comment = rebase_box("main");
        assert!(comment.contains("from the latest `main`"));
        assert!(has_rebase_box(&comment));
        assert!(!rebase_ticked(&comment));
        let ticked = comment.replace("[ ]", "[x]");
        assert!(has_rebase_box(&ticked));
        assert!(rebase_ticked(&ticked));
        assert_eq!(untick_rebase(&ticked), comment);
        // A reply that quotes the box is not one.
        assert!(!has_rebase_box(&format!("> {ticked}")));
    }

    #[test]
    fn commit_message_lists_each_tool() {
        assert_eq!(
            commit_message(
                "Upgrade node to 22.3.0",
                &[change("node", &["20.1.0"], &["22.3.0"])],
                &[]
            ),
            "Upgrade node to 22.3.0\n\n- node: 20.1.0 -> 22.3.0\n"
        );
    }

    #[test]
    fn a_group_commit_names_its_group_with_the_other_trailers() {
        let message = with_trailers(
            "Update plug\n\n- plug: 1 -> 2\n\nMise-Upgrade-Update: plug 1 -> 2 (breaking)\nMise-Upgrade-Update: plug 1 -> 1.5\nMise-Upgrade-Group: mix\n",
            "mise/upgrade-mix--mix/plug",
            "abc",
        );
        assert_eq!(
            message,
            "Update plug\n\n- plug: 1 -> 2\n\nMise-Upgrade-Update: plug 1 -> 2 (breaking)\nMise-Upgrade-Update: plug 1 -> 1.5\nMise-Upgrade-Group: mix\nMise-Upgrade-Branch: mise/upgrade-mix--mix/plug\nMise-Upgrade-Tree: abc\n"
        );
        assert!(has_trailers(&message, "mise/upgrade-mix--mix/plug", "abc"));
        assert_eq!(group_trailer(&message).as_deref(), Some("mix"));
        assert_eq!(group_trailer("Update plug\n"), None);
        // A line in the body is not a trailer.
        assert_eq!(
            group_trailer("Update plug\n\nMise-Upgrade-Group: mix\n\nMise-Upgrade-Tree: abc\n"),
            None
        );
    }

    #[test]
    fn a_split_retires_only_once_its_updates_are_published_elsewhere() {
        let ids = |ids: &[&str]| ids.iter().map(|id| id.to_string()).collect_vec();
        let split = "Update plug\n\nMise-Upgrade-Update: mix plug 1 -> 2 (breaking)\nMise-Upgrade-Update: mix plug 1 -> 1.5\nMise-Upgrade-Group: mix\n";
        assert!(carries_its_update(split, &ids(&["mix plug 1 -> 2"])));
        // The companion update alone does not carry the breaking one.
        assert!(!carries_its_update(split, &ids(&["mix plug 1 -> 1.5"])));
        assert!(!carries_its_update(split, &ids(&["mix plu 1 -> 2"])));
        // Nor does the same update from another provider.
        assert!(!carries_its_update(split, &ids(&["hex plug 1 -> 2"])));
        assert!(!carries_its_update(split, &[]));
        // Without a breaking update, every update has to be carried, each
        // as many times as the commit names it.
        let minor = "Update\n\nMise-Upgrade-Update: a 1 -> 2\nMise-Upgrade-Update: a 1 -> 2\nMise-Upgrade-Update: b -> 3\n";
        assert!(carries_its_update(
            minor,
            &ids(&["a 1 -> 2", "a 1 -> 2", "b -> 3"])
        ));
        assert!(!carries_its_update(minor, &ids(&["a 1 -> 2", "b -> 3"])));
        assert!(!carries_its_update("Update a\n", &ids(&["a 1 -> 2"])));
        // Only the trailer block names updates.
        let body = "Update\n\nMise-Upgrade-Update: a 1 -> 2\n\nMise-Upgrade-Group: mix\n";
        assert!(!carries_its_update(body, &ids(&["a 1 -> 2"])));
        assert_eq!(
            update_id("mix", Some("mix.exs"), "plug", Some("1"), "2"),
            r#"["mix","mix.exs","plug","1","2"]"#
        );
        assert_eq!(
            update_id("cargo", None, "a\nMise-Upgrade-Group: x", None, "2"),
            r#"["cargo",null,"a\nMise-Upgrade-Group: x",null,"2"]"#
        );
        // The same change in another file is another update.
        let plug = |path: &str| update_id("mix", Some(path), "plug", Some("1"), "2");
        let split = format!(
            "Update plug\n\n{UPDATE_TRAILER}: {}\n{UPDATE_TRAILER}: {}\n",
            plug("a.lock"),
            plug("b.lock")
        );
        assert!(carries_its_update(
            &split,
            &[plug("a.lock"), plug("b.lock")]
        ));
        assert!(!carries_its_update(
            &split,
            &[plug("a.lock"), plug("c.lock")]
        ));
    }

    #[test]
    fn a_fixup_names_the_branch_in_a_trailer_or_has_a_listed_author() {
        let branch = "mise/upgrade-cargo";
        let authors = vec!["Fixer[bot]@Users.noreply.github.com".to_string()];
        let marked = "Relock\n\nMise-Upgrade-Fixup: mise/upgrade-cargo\n";
        assert!(is_fixup(marked, "dev@example.com", branch, &[]));
        let case_and_space = "Relock\n\nmise-upgrade-fixup:   mise/upgrade-cargo\n";
        assert!(is_fixup(case_and_space, "dev@example.com", branch, &[]));
        let with_other_trailer = "Relock\n\nMise-Upgrade-Fixup: mise/upgrade-cargo\nSigned-off-by: Bot <bot@example.com>\n";
        assert!(is_fixup(with_other_trailer, "dev@example.com", branch, &[]));
        let with_empty_trailer = "Relock\n\nMise-Upgrade-Fixup: mise/upgrade-cargo\nRefs:\n";
        assert!(is_fixup(with_empty_trailer, "dev@example.com", branch, &[]));
        // Only in an actual terminal trailer block, and only for this branch.
        let with_continuation =
            "Fix build\n\nMise-Upgrade-Fixup: mise/upgrade-cargo\n continuation\n";
        assert!(!is_fixup(with_continuation, "dev@example.com", branch, &[]));
        let with_prose =
            "Fix build\n\nMise-Upgrade-Fixup: mise/upgrade-cargo\nThis is explanatory prose.\n";
        assert!(!is_fixup(with_prose, "dev@example.com", branch, &[]));
        let subject_only = "Mise-Upgrade-Fixup: mise/upgrade-cargo\n";
        assert!(!is_fixup(subject_only, "dev@example.com", branch, &[]));
        let in_body = "Relock\n\nMise-Upgrade-Fixup: mise/upgrade-cargo\n\nSigned-off-by: x\n";
        assert!(!is_fixup(in_body, "dev@example.com", branch, &[]));
        let other = "Relock\n\nMise-Upgrade-Fixup: mise/upgrade-npm\n";
        assert!(!is_fixup(other, "dev@example.com", branch, &[]));
        assert!(is_fixup(
            "Relock",
            "fixer[bot]@users.noreply.github.com",
            branch,
            &authors
        ));
        assert!(!is_fixup("Relock", "dev@example.com", branch, &authors));
        assert!(!is_fixup("Relock", "", branch, &[" ".to_string()]));
    }

    #[test]
    fn the_trailers_name_the_branch_and_tree() {
        let message = with_trailers(
            "Update GitHub Actions\n\n- a: 1 -> 2\n",
            "mise/deps-x",
            "abc",
        );
        assert_eq!(
            message,
            "Update GitHub Actions\n\n- a: 1 -> 2\n\nMise-Upgrade-Branch: mise/deps-x\nMise-Upgrade-Tree: abc\n"
        );
        assert!(has_trailers(&message, "mise/deps-x", "abc"));
        assert!(!has_trailers(&message, "mise/deps", "abc"));
        assert!(!has_trailers(&message, "mise/deps-x", "def"));
        assert!(!has_trailers("fix the build\n", "mise/deps-x", "abc"));
    }

    fn planned(name: &str, from: &str, to: &str) -> deps_upgrade::PlannedChange {
        deps_upgrade::PlannedChange {
            path: PathBuf::from(".github/workflows/ci.yml"),
            name: name.into(),
            from: from.into(),
            to: to.into(),
            shown: None,
            release: None,
            planner: None,
        }
    }

    #[test]
    fn many_advisories_leave_room_for_the_rest_of_the_body() {
        let advisories = (0..300).map(|i| FixedAdvisory {
            id: format!("GHSA-{}", i / 2),
            tool: "a".into(),
            version: "1.0.0".into(),
            lockfile: Some("Cargo.lock".into()),
            summary: "s".repeat(500),
            url: "https://osv.dev/x".into(),
        });
        let body = pr_body(
            &[],
            &[],
            (&[], &BTreeSet::new()),
            &advisories.collect_vec(),
            &[PathBuf::from("Cargo.lock")],
            "`mise upgrade --pr`",
            &closed::Updates::default(),
        );
        assert!(body.len() < BODY_LIMIT / 3);
        assert_eq!(body.matches("[GHSA-0]").count(), 1);
        let listed = body.matches("- [GHSA-").count();
        assert!(
            body.contains(&format!("\nAnd {} more.\n", 150 - listed)),
            "{body}"
        );
    }

    #[test]
    fn a_long_tool_table_leaves_room_for_the_dependencies() {
        let tools = (0..3000).map(|i| change(&format!("tool-{i}"), &["1.0.0"], &["2.0.0"]));
        let changes = (0..3000).map(|i| planned(&format!("package-{i}"), "1.0.0", "2.0.0"));
        let body = pr_body(
            &tools.collect_vec(),
            &changes.collect_vec(),
            (&[], &BTreeSet::new()),
            &[],
            &[PathBuf::from("Cargo.lock")],
            "`mise upgrade --pr`",
            &closed::Updates::default(),
        );
        assert!(body.contains("| tool-0 |"), "{body}");
        assert!(body.contains("package-0"), "{body}");
        assert!(body.contains("- `Cargo.lock`"), "{body}");
        assert!(body.len() <= BODY_LIMIT);
    }

    #[test]
    fn a_long_description_keeps_its_end() {
        let many = |prefix: &str| {
            let paths = (0..2000).map(|i| PathBuf::from(format!("{prefix}/{i}/Cargo.toml")));
            paths.collect_vec()
        };
        let changes = (0..2000).map(|i| planned(&format!("package-{i}"), "1.0.0", "2.0.0"));
        let changes = changes.collect_vec();
        let advisories = (0..500).map(|i| FixedAdvisory {
            id: format!("GHSA-{i}"),
            tool: "a".into(),
            version: "1.0.0".into(),
            lockfile: Some("Cargo.lock".into()),
            summary: "s".repeat(100),
            url: "https://osv.dev/x".into(),
        });
        let updates =
            closed::Updates::new(Path::new("."), &[], &BTreeSet::new(), &[], &changes, &[]);
        assert!(!updates.to_string().is_empty());
        let body = pr_body(
            &[],
            &changes,
            (&[], &BTreeSet::new()),
            &advisories.collect_vec(),
            &many("a/long/path/to/a/member/of/the/workspace"),
            "`mise deps upgrade --pr`",
            &updates,
        );
        assert!(body.len() < BODY_LIMIT, "{}", body.len());
        for part in [
            "| package-0 |",
            "- [GHSA-0]",
            "/workspace/0/Cargo.toml`",
            "\nOpened by `mise deps upgrade --pr`.",
        ] {
            assert!(body.contains(part), "{part}");
        }
        assert_eq!(body.matches("\nAnd ").count(), 3);
        assert!(body.ends_with(&format!("{updates}{BODY_MARKER}\n")));
    }

    #[test]
    fn dependency_changes_go_in_the_body_and_commit() {
        let changes = [planned("actions/checkout", "abc", "def")];
        let body = pr_body(
            &[],
            &changes,
            (&[], &BTreeSet::new()),
            &[],
            &[PathBuf::from(".github/workflows/ci.yml")],
            "`mise deps upgrade --pr`",
            &closed::Updates::default(),
        );
        assert!(body.starts_with("| Dependency | From | To | Release | Files |"));
        assert!(body.contains("| actions/checkout | abc | def |  | `.github/workflows/ci.yml` |"));
        assert!(body.contains("Opened by `mise deps upgrade --pr`."));
        assert!(!body.contains(REBASE_MARKER));
        assert_eq!(
            commit_message("Update GitHub Actions", &[], &changes),
            "Update GitHub Actions\n\n- actions/checkout: abc -> def\n"
        );
    }

    #[test]
    fn a_dependency_has_one_row_for_all_its_files() {
        let commit = |c: char| c.to_string().repeat(40);
        let changes = ["a", "b", "c", "d"].map(|file| deps_upgrade::PlannedChange {
            path: format!(".github/workflows/{file}.yml").into(),
            shown: Some(("v5.0.0".into(), "v6.0.0".into())),
            release: links::page(links::Source::GitHub, "actions/cache/save", "v6.0.0"),
            ..planned("actions/cache/save", &commit('1'), &commit('2'))
        });
        let rows = dependency_rows(&changes, &[], &BTreeSet::new());
        assert_eq!(
            rows,
            [
                "| actions/cache/save | v5.0.0 | v6.0.0 | [v6.0.0](https://github.com/actions/cache/releases/tag/v6.0.0) | `.github/workflows/a.yml`, `.github/workflows/b.yml`, `.github/workflows/c.yml` and 1 more |\n"
            ]
        );
        let message = commit_message("Update GitHub Actions", &[], &changes);
        assert_eq!(
            message,
            "Update GitHub Actions\n\n- actions/cache/save: v5.0.0 -> v6.0.0\n"
        );
        // A requirement links the release its lockfile moved to.
        let lock = |version: &str| {
            format!(
                "[[package]]\nname = \"toml\"\nversion = \"{version}\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n"
            )
        };
        let path = Path::new("Cargo.lock");
        let locked = lock_changes::changes(path, &lock("0.8.23"), &lock("1.1.2")).unwrap();
        let toml = deps_upgrade::PlannedChange {
            path: "Cargo.toml".into(),
            ..planned("toml", "0.8", "1")
        };
        // Another release line, or a package manager with a package of the
        // same name, has its own.
        let locked = [
            locked,
            lock_changes::changes(path, &lock("0.9.1"), &lock("0.9.2")).unwrap(),
            lock_changes::changes(Path::new("other/Cargo.lock"), &lock("0.8.2"), &lock("1.4.0"))
                .unwrap(),
            lock_changes::changes(
                Path::new("package-lock.json"),
                r#"{"lockfileVersion":3,"packages":{}}"#,
                r#"{"lockfileVersion":3,"packages":{"":{"dependencies":{"toml":"1"}},"node_modules/toml":{"version":"1.5.0"}}}"#,
            )
            .unwrap(),
        ]
        .into_iter()
        .flatten()
        .collect_vec();
        assert_eq!(locked.len(), 4);
        let lockfiles = |files: &[&str]| files.iter().map(PathBuf::from).collect::<BTreeSet<_>>();
        let all = lockfiles(&[
            "Cargo.lock",
            "other/Cargo.lock",
            "same/Cargo.lock",
            "package-lock.json",
        ]);
        assert_eq!(
            dependency_rows(&[toml], &locked, &all),
            ["| toml | 0.8 | 1 | [1.1.2](https://crates.io/crates/toml/1.1.2) | `Cargo.toml` |\n"]
        );
        // The nearest lockfile above a manifest is its own.
        let release = |file: &str, lockfiles: &BTreeSet<PathBuf>| {
            let toml = deps_upgrade::PlannedChange {
                path: file.into(),
                ..planned("toml", "0.8", "1")
            };
            dependency_rows(&[toml], &locked, lockfiles).remove(0)
        };
        assert!(release("crates/a/Cargo.toml", &all).contains("| [1.1.2]("));
        assert!(release("other/a/Cargo.toml", &all).contains("| [1.4.0]("));
        // One that did not change does not give way to another above it.
        assert!(release("same/Cargo.toml", &all).contains("| 1 |  |"));
        // A workspace's member can be beside it.
        let other = lockfiles(&["other/Cargo.lock"]);
        assert!(release("sibling/Cargo.toml", &other).contains("| [1.4.0]("));
        // An npm requirement reads as npm does: a bare version is exact.
        assert!(!lock_changes::allows(
            Path::new("package.json"),
            "1.0.0",
            "1.5.0"
        ));
        assert!(lock_changes::allows(
            Path::new("package.json"),
            "^1.0.0 || 2.x",
            "2.5.0"
        ));
        assert!(lock_changes::allows(
            Path::new("Cargo.toml"),
            "1.0.0",
            "1.5.0"
        ));
    }
}
