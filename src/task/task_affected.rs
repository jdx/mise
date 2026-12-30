//! Selects tasks for `mise run --affected`. Outside a monorepo, the changed files are matched
//! against each task's `sources`. In a monorepo, projects are selected by the workspace graph,
//! and [`MonorepoAffected`] adds the tasks that reach a change through what they declare.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use jdx_err::{Result, err};
use serde::{Serialize, Serializer};

use crate::config::Config;
use crate::dirs;
use crate::git::Git;
use crate::task::Task;
use crate::task::deps::Deps;
use crate::task::task_source_checker::{
    build_source_matcher, expand_source_braces, is_source, lexical_normalize, names_one_place,
    parent_dir_pops_glob, task_cwd,
};
use crate::task::task_source_gitignore::is_gitignore_entry;
use crate::task::workspace::git::{WorkspaceChanges, WorkspaceGitRevisions};
use crate::task::workspace::{AffectedProjects, WorkspaceProjectGraph};

/// Why `--affected` selected a task in a project without a monorepo root.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum AffectedTaskReason {
    /// A changed file matches the task's `sources`.
    ChangedSource {
        #[serde(serialize_with = "serialize_lossy")]
        path: PathBuf,
    },
    /// A changed file is a config file that defines the task.
    TaskConfig {
        #[serde(serialize_with = "serialize_lossy")]
        path: PathBuf,
    },
    /// A changed file is the script the task's `file` names.
    TaskFile {
        #[serde(serialize_with = "serialize_lossy")]
        path: PathBuf,
    },
    /// The task declares no `sources`, so any change may affect it.
    NoSources,
    /// A `sources` entry uses the task's arguments, which are not known yet.
    ArgumentSources,
}

/// Why `--affected` selected a monorepo task whose own project is not affected.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum AffectedTaskCause {
    /// A changed file matches the task's `sources`.
    ChangedSource {
        #[serde(serialize_with = "serialize_lossy")]
        path: PathBuf,
    },
    /// A task it depends on, directly or transitively, is affected.
    AffectedDependency { task: String },
    /// The task's config root is not a project, and a changed file is in it.
    ChangedPath {
        #[serde(serialize_with = "serialize_lossy")]
        path: PathBuf,
    },
    /// The task's config root is not a project, and a changed file selects every project.
    GlobalPath {
        #[serde(serialize_with = "serialize_lossy")]
        path: PathBuf,
    },
}

/// What a monorepo's changed files select, for judging one task at a time.
///
/// The workspace graph only has edges between projects, taken from manifests and
/// `[monorepo.projects]`. A task states more: the tasks it depends on and the files it reads.
/// Those select that task alone, and add no edge to the project graph.
pub struct MonorepoAffected {
    root: PathBuf,
    project_roots: BTreeSet<PathBuf>,
    affected_roots: BTreeSet<PathBuf>,
    changed_paths: BTreeSet<PathBuf>,
    source_paths: BTreeSet<PathBuf>,
    global_paths: BTreeSet<PathBuf>,
}

impl MonorepoAffected {
    /// `changed_paths` are the changes that are not ignored, and `source_paths` those of
    /// them a task's `sources` may select: a lockfile or root workspace manifest that a
    /// provider attributes to projects is not among them. All paths are relative to `root`.
    pub fn new(
        root: &Path,
        graph: &WorkspaceProjectGraph,
        affected: &AffectedProjects,
        changed_paths: BTreeSet<PathBuf>,
        source_paths: BTreeSet<PathBuf>,
    ) -> Self {
        let root = crate::file::desymlink_path(root);
        let project_root = |project: &crate::task::workspace::WorkspaceProject| {
            crate::file::desymlink_path(&root.join(&project.root))
        };
        let project_roots = graph.projects().map(project_root).collect();
        let affected_roots = affected
            .projects()
            .filter_map(|(id, _)| graph.get(id))
            .map(project_root)
            .collect();
        Self {
            project_roots,
            affected_roots,
            changed_paths,
            source_paths,
            global_paths: affected.global_paths().clone(),
            root,
        }
    }

    fn in_affected_project(&self, task: &Task) -> bool {
        task.config_root
            .as_deref()
            .map(crate::file::desymlink_path)
            .is_some_and(|root| self.affected_roots.contains(&root))
    }

    /// Why the changes select `task` by itself, apart from its project and dependencies.
    async fn direct_causes(
        &self,
        task: &Task,
        config: &Arc<Config>,
    ) -> Result<BTreeSet<AffectedTaskCause>> {
        let mut causes = BTreeSet::new();
        // A config root without a manifest or `[monorepo.projects]` entry is in no
        // project, so nothing else would ever select its tasks.
        if let Some(config_root) = task.config_root.as_deref() {
            let config_root = crate::file::desymlink_path(config_root);
            if !self.project_roots.contains(&config_root) {
                causes.extend(
                    self.global_paths
                        .iter()
                        .cloned()
                        .map(|path| AffectedTaskCause::GlobalPath { path }),
                );
                // Every change is under the monorepo root, so only global ones count there.
                if config_root != self.root {
                    causes.extend(
                        self.changed_paths
                            .iter()
                            .filter(|path| self.root.join(path).starts_with(&config_root))
                            .cloned()
                            .map(|path| AffectedTaskCause::ChangedPath { path }),
                    );
                }
            }
        }
        // A source that uses the task's arguments cannot be known yet; the others can.
        // A dependency's are already rendered with its arguments' values, so the template
        // each was rendered from says so too.
        let raw_sources = task.raw_sources.as_deref().unwrap_or_default();
        let sources = task
            .sources
            .iter()
            .enumerate()
            .filter(|(index, source)| {
                !std::iter::once(*source)
                    .chain(raw_sources.get(*index))
                    .any(|source| super::tera_template_has_usage_ref(source))
            })
            .map(|(_, source)| source)
            .collect::<Vec<_>>();
        if !sources.is_empty() && !self.source_paths.is_empty() {
            // A `dir` that cannot render fails when the task runs; it keeps the other causes.
            let cwd = match task_cwd(task, config).await {
                Ok(cwd) => cwd,
                Err(err) => {
                    warn!(
                        "--affected: cannot match the sources of {}: {err:#}",
                        task.display_name
                    );
                    return Ok(causes);
                }
            };
            let cwd = resolve_dirs(&lexical_normalize(&self.root.join(cwd)));
            let patterns = sources
                .iter()
                .flat_map(|source| resolve_pattern(&cwd, source))
                .collect::<Vec<_>>();
            causes.extend(
                changed_sources(
                    &resolve_dirs(&self.root),
                    &cwd,
                    &patterns,
                    &self.source_paths,
                )
                .into_iter()
                .map(|path| AffectedTaskCause::ChangedSource { path }),
            );
        }
        Ok(causes)
    }

    /// The affected tasks that `task` depends on, directly or transitively.
    async fn affected_dependencies(
        &self,
        task: &Task,
        config: &Arc<Config>,
        args_last: &[String],
    ) -> Result<BTreeSet<AffectedTaskCause>> {
        let mut causes = BTreeSet::new();
        if task.depends.is_empty() {
            return Ok(causes);
        }
        let mut task = task.clone();
        if !args_last.is_empty() {
            task.args.extend(args_last.iter().cloned());
            task.trailing_args = args_last.to_vec();
        }
        let deps = Deps::new_for_depends(config, task).await?;
        for dependency in deps.depends_of_first_root() {
            if dependency.global {
                continue;
            }
            // One that cannot be checked does not hide the others.
            let affected = self.in_affected_project(dependency)
                || match self.direct_causes(dependency, config).await {
                    Ok(found) => !found.is_empty(),
                    Err(err) => {
                        warn!(
                            "--affected: cannot check whether {} is affected: {err:#}",
                            dependency.display_name
                        );
                        false
                    }
                };
            if affected {
                causes.insert(AffectedTaskCause::AffectedDependency {
                    task: dependency.display_name.clone(),
                });
            }
        }
        Ok(causes)
    }

    /// Whether the changes select `task`, and why. The causes are empty for a task its
    /// affected project selects, whose reasons are the project's. `args_last` are the
    /// arguments after `--`, which can name a dependency.
    ///
    /// This looks at every matching task, including ones the changes have nothing to do
    /// with, so a task that cannot be checked warns instead of failing the command.
    pub async fn select(
        &self,
        task: &Task,
        config: &Arc<Config>,
        args_last: &[String],
    ) -> Option<BTreeSet<AffectedTaskCause>> {
        if self.in_affected_project(task) {
            return Some(BTreeSet::new());
        }
        let mut causes = BTreeSet::new();
        for found in [
            self.direct_causes(task, config).await,
            self.affected_dependencies(task, config, args_last).await,
        ] {
            match found {
                Ok(found) => causes.extend(found),
                Err(err) => warn!(
                    "--affected: cannot check whether {} is affected: {err:#}",
                    task.display_name
                ),
            }
        }
        (!causes.is_empty()).then_some(causes)
    }
}

/// The files that changed inside the changed submodules of the checkout at `root`, which
/// `changes` lists only as the submodules' own paths.
pub fn submodule_file_changes(root: &Path, changes: &WorkspaceChanges) -> BTreeSet<PathBuf> {
    let mut expanded = changes.clone();
    add_submodule_changes(root, &mut expanded, 0);
    expanded.paths.difference(&changes.paths).cloned().collect()
}

/// The changed files of each Git checkout a task's files are in, read once per checkout.
///
/// The model: a checkout's changed files are what Git reports in it, with each changed
/// submodule's own changed files added under the submodule's path, recursively. Every
/// glob and path is matched against that one list, so a pattern reaches into submodules
/// like any other directory. The root is the checkout `mise` runs in, and only submodules
/// beneath it are expanded, so a submodule there never counts as a checkout of its own:
/// its files belong to its outermost superproject at or below that root. A checkout
/// outside the root, such as a parent repository when running inside a submodule, or an
/// unrelated checkout nested in another one, such as an ignored clone, is read
/// separately.
///
/// Untracked files: Git lists neither a submodule whose only change is untracked files
/// nor the files themselves, so when untracked files count, each initialized submodule
/// checked out at the commit its parent records in the head tree (not the staged one) is
/// listed as well.
pub struct AffectedRepos<'a> {
    revisions: &'a WorkspaceGitRevisions,
    /// Canonical checkout roots and their changes; the first is the default checkout.
    repos: Vec<(PathBuf, WorkspaceChanges)>,
    /// Which entry of `repos` holds each directory looked up so far.
    dirs: BTreeMap<PathBuf, usize>,
}

impl<'a> AffectedRepos<'a> {
    /// Reads the changes of the checkout `mise` runs in, or failing that, the one that
    /// holds the project root (a config above the checkout, outside Git).
    pub fn new(revisions: &'a WorkspaceGitRevisions, config: &Config) -> Result<Self> {
        let root = dirs::CWD
            .iter()
            .chain(config.project_root.iter())
            .find_map(|dir| checkout_root(dir, None))
            .ok_or_else(|| err!("--affected needs a Git repository"))?;
        let mut changes = revisions.changed_paths(&root)?;
        add_submodule_changes(&root, &mut changes, 0);
        Ok(Self {
            revisions,
            repos: vec![(root, changes)],
            dirs: BTreeMap::new(),
        })
    }

    /// Describes what was compared in the default checkout, for an explanation header.
    pub fn compared(&self) -> String {
        self.repos[0].1.compared(self.revisions)
    }

    /// The index of the checkout that holds `dir`, or of the default checkout when no
    /// checkout does.
    fn index_for(&mut self, dir: &Path) -> usize {
        if let Some(index) = self.dirs.get(dir) {
            return *index;
        }
        let index = match checkout_root(dir, Some(&self.repos[0].0)) {
            Some(root) => match self.repos.iter().position(|(r, _)| *r == root) {
                Some(index) => index,
                None => {
                    let mut changes = self.nested_changes(&root);
                    add_submodule_changes(&root, &mut changes, 0);
                    self.repos.push((root, changes));
                    self.repos.len() - 1
                }
            },
            None => 0,
        };
        self.dirs.insert(dir.to_path_buf(), index);
        index
    }

    /// Changes in an unrelated checkout nested in the default one.
    ///
    /// It shares no history with the default checkout, so it tries the same revision
    /// names. When they do not resolve there, only the working tree counts, and only if it
    /// counted in the default checkout.
    fn nested_changes(&self, root: &Path) -> WorkspaceChanges {
        let default_changes = &self.repos[0].1;
        let mut candidates =
            vec![default_changes.revisions_for(&self.revisions.base, &self.revisions.head)];
        candidates.extend(default_changes.working_tree_revisions());
        for revisions in candidates {
            match revisions.changed_paths(root) {
                Ok(changes) => return changes,
                Err(err) => debug!(
                    "--affected: cannot compare {}...{} in {}: {err}",
                    revisions.base,
                    revisions.head,
                    root.display()
                ),
            }
        }
        warn!(
            "--affected: no changes could be read in {}; its tasks count as unchanged",
            root.display()
        );
        WorkspaceChanges::default()
    }
}

/// Adds the changed files of each changed submodule of the checkout at `root` to
/// `changes`, under the submodule's path, following the rule on
/// [`WorkspaceChanges::submodule_changes`]: the commits the checkout records for the
/// submodule at its merge base and head are diffed directly, and the submodule's working
/// tree counts only when it is checked out at the head commit.
///
/// Git lists a changed submodule as one path, a directory with its own `.git`. A
/// submodule removed in the range has no head commit and stays that single path.
fn add_submodule_changes(root: &Path, changes: &mut WorkspaceChanges, depth: usize) {
    // Submodules nest rarely; the bound only stops a cycle of symlinks.
    if depth > 16 {
        return;
    }
    let git = Git::new(root);
    if depth == 0 && changes.counts_untracked() {
        let head = changes.head().to_string();
        let mut untracked = BTreeSet::new();
        add_submodule_untracked(root, &head, Path::new(""), &mut untracked, 0);
        changes.add_submodule_paths(Path::new(""), &untracked);
    }
    let submodules = changes
        .paths
        .iter()
        .filter(|path| root.join(path).join(".git").exists())
        .cloned()
        .collect::<Vec<_>>();
    for submodule in submodules {
        let Ok(Some(to)) = git.object_at(changes.head(), &submodule) else {
            continue;
        };
        let from = changes
            .merge_base()
            .and_then(|merge_base| git.object_at(merge_base, &submodule).ok().flatten());
        let sub_root = root.join(&submodule);
        match changes.submodule_changes(&sub_root, from.as_deref(), &to) {
            Ok(mut sub_changes) => {
                add_submodule_changes(&sub_root, &mut sub_changes, depth + 1);
                changes.add_submodule_paths(&submodule, &sub_changes.paths);
            }
            Err(err) => debug!(
                "--affected: cannot compare the commits recorded for {}: {err}",
                sub_root.display()
            ),
        }
    }
}

/// Adds to `untracked` the untracked files of each initialized submodule of the checkout
/// at `root` that is checked out at the commit `root` records for it in `head`, under
/// `prefix` and the submodule's path, then does the same inside it with its own `HEAD`.
/// This is the working-tree rule of [`WorkspaceChanges::submodule_changes`], applied to
/// submodules whose recorded commit did not change, which Git does not list.
fn add_submodule_untracked(
    root: &Path,
    head: &str,
    prefix: &Path,
    untracked: &mut BTreeSet<PathBuf>,
    depth: usize,
) {
    if depth > 16 {
        return;
    }
    let git = Git::new(root);
    let submodules = match git.submodule_paths() {
        Ok(submodules) => submodules,
        Err(err) => {
            debug!(
                "--affected: cannot list the submodules of {}: {err}",
                root.display()
            );
            return;
        }
    };
    for submodule in submodules {
        let sub_root = root.join(&submodule);
        // Without its own `.git`, Git would answer for the parent instead.
        if !sub_root.join(".git").exists() {
            continue;
        }
        let recorded = git.object_at(head, &submodule).ok().flatten();
        let checked_out = Git::new(&sub_root).resolve_commit("HEAD").ok().flatten();
        if recorded.is_none() || recorded != checked_out {
            continue;
        }
        let sub_prefix = prefix.join(&submodule);
        match Git::new(&sub_root).untracked_paths() {
            Ok(paths) => untracked.extend(paths.iter().map(|path| sub_prefix.join(path))),
            Err(err) => debug!(
                "--affected: cannot list untracked files in {}: {err}",
                sub_root.display()
            ),
        }
        add_submodule_untracked(&sub_root, "HEAD", &sub_prefix, untracked, depth + 1);
    }
}

/// The canonical root of the checkout holding `dir`, or its nearest existing ancestor.
///
/// With `top`, the root of the checkout `mise` runs in, a submodule climbs to its
/// superproject while that superproject is at or below `top`, so a submodule's files are
/// matched in the same list as the rest of the project. It never climbs above `top`:
/// running inside a submodule compares that submodule's own history.
/// dunce, because Git does not accept the `\\?\` paths `canonicalize` gives on Windows.
fn checkout_root(dir: &Path, top: Option<&Path>) -> Option<PathBuf> {
    let dir = dir.ancestors().find(|dir| dir.is_dir())?;
    let root = Git::new(dir).toplevel().ok()?;
    let mut root = dunce::canonicalize(&root).unwrap_or(root);
    if let Some(top) = top {
        while root != top
            && let Ok(Some(parent)) = Git::new(&root).superproject()
        {
            let parent = dunce::canonicalize(&parent).unwrap_or(parent);
            if !parent.starts_with(top) {
                break;
            }
            root = parent;
        }
    }
    Some(root)
}

/// Paths come from Git and need not be UTF-8, which serde refuses for `PathBuf`.
fn serialize_lossy<S: Serializer>(path: &Path, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&path.to_string_lossy())
}

/// Returns why the changed files affect `task`, or an empty set when they do not.
///
/// Changes are read from every Git checkout that holds one of the task's files: its
/// directory, its config files and `file` script, and the leading directories of its
/// `sources`. A submodule's files count as part of its outermost superproject (see
/// [`AffectedRepos`]), so paths are reported relative to that checkout. A file outside every checkout
/// counts against the checkout `mise` runs in. Freshness checks treat a task without
/// `sources` as always stale, so such a task is affected by any change in those
/// checkouts; with no change at all, nothing is.
pub async fn affected_task_reasons(
    task: &Task,
    config: &Arc<Config>,
    repos: &mut AffectedRepos<'_>,
) -> Result<BTreeSet<AffectedTaskReason>> {
    let mut reasons = BTreeSet::new();
    let cwd = task_cwd(task, config).await?;
    let cwd = lexical_normalize(&if cwd.is_absolute() {
        cwd
    } else {
        dirs::CWD.clone().unwrap_or_default().join(cwd)
    });
    let config_paths = task
        .config_sources()
        .into_iter()
        .map(|source| {
            if source.is_absolute() {
                source.to_path_buf()
            } else {
                cwd.join(source)
            }
        })
        .collect::<Vec<_>>();
    // A `file` that cannot render yet, such as one using the task's arguments, is left to
    // fail when the task runs; it only drops the script check here, as in freshness.
    let file = match task.file_path(config).await {
        Ok(file) => file.map(|file| lexical_normalize(&file)),
        Err(err) => {
            debug!(
                "--affected: cannot resolve the file of {}: {err}",
                task.name
            );
            None
        }
    };
    let argument_sources = task
        .sources
        .iter()
        .any(|source| super::tera_template_has_usage_ref(source));
    // Git reports each file by its path in the repository, with no symlink in it. The
    // up-to-date check reaches the same files through whatever links the task's directory
    // and patterns go through, so resolve those links before matching.
    let real_cwd = resolve_dirs(&cwd);
    let patterns = if argument_sources {
        Vec::new()
    } else {
        task.sources
            .iter()
            .flat_map(|source| resolve_pattern(&cwd, source))
            .collect::<Vec<_>>()
    };

    let mut dirs = vec![cwd.clone()];
    dirs.extend(
        config_paths
            .iter()
            .chain(&file)
            .filter_map(|p| p.parent().map(Path::to_path_buf)),
    );
    dirs.extend(
        patterns
            .iter()
            .filter(|pattern| !is_gitignore_entry(pattern))
            .map(|pattern| real_cwd.join(literal_dir(pattern))),
    );
    let indexes = dirs
        .iter()
        .map(|dir| repos.index_for(dir))
        .collect::<BTreeSet<_>>();

    let mut any_change = false;
    for index in indexes {
        let (repo_root, changes) = &repos.repos[index];
        let changes = &changes.paths;
        if changes.is_empty() {
            continue;
        }
        any_change = true;
        reasons.extend(
            changed_sources(repo_root, &real_cwd, &patterns, changes)
                .into_iter()
                .map(|path| AffectedTaskReason::ChangedSource { path }),
        );
        for path in &config_paths {
            for path in changed_definition(repo_root, path, changes) {
                reasons.insert(AffectedTaskReason::TaskConfig { path });
            }
        }
        if let Some(file) = &file {
            for path in changed_definition(repo_root, file, changes) {
                reasons.insert(AffectedTaskReason::TaskFile { path });
            }
        }
    }
    if any_change && task.sources.is_empty() {
        reasons.insert(AffectedTaskReason::NoSources);
    } else if any_change && argument_sources {
        reasons.insert(AffectedTaskReason::ArgumentSources);
    }
    Ok(reasons)
}

/// The directory a resolved pattern starts from: its components before the first glob.
fn literal_dir(pattern: &str) -> PathBuf {
    let body = pattern.strip_prefix('!').unwrap_or(pattern);
    let mut dir = PathBuf::new();
    for component in Path::new(body).components() {
        if component
            .as_os_str()
            .to_string_lossy()
            .contains(['*', '?', '[', '{'])
        {
            break;
        }
        dir.push(component);
    }
    dir
}

/// Returns the changed paths that name the file at `path`: the file itself, which Git
/// reports when it is a symlink that changed, and the file it links to.
fn changed_definition(repo_root: &Path, path: &Path, changes: &BTreeSet<PathBuf>) -> Vec<PathBuf> {
    let mut candidates = vec![resolve_parent(path)];
    if let Ok(target) = dunce::canonicalize(path) {
        candidates.push(target);
    }
    candidates
        .into_iter()
        .filter_map(|candidate| {
            candidate
                .strip_prefix(repo_root)
                .ok()
                .filter(|relative| changes.contains(*relative))
                .map(Path::to_path_buf)
        })
        .collect()
}

/// Resolves the symlinks in the existing part of `path` and appends the rest unchanged.
fn resolve_dirs(path: &Path) -> PathBuf {
    for ancestor in path.ancestors() {
        if let Ok(real) = dunce::canonicalize(ancestor) {
            return match path.strip_prefix(ancestor) {
                Ok(rest) if !rest.as_os_str().is_empty() => real.join(rest),
                _ => real,
            };
        }
    }
    path.to_path_buf()
}

/// Resolves the symlinks in the directories leading to `path`, keeping its last component,
/// so a symlinked file keeps the name Git reports it by.
fn resolve_parent(path: &Path) -> PathBuf {
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => resolve_dirs(parent).join(name),
        _ => resolve_dirs(path),
    }
}

/// Rewrites a `sources` entry as an absolute pattern whose literal leading directories have
/// their symlinks resolved, so it selects files by the paths Git reports for them. A bare
/// name or glob that no link redirects is returned as written.
///
/// Braces are expanded first, as the source matcher does, so a bare alternative stays bare
/// next to one with a directory (`{go.mod,src/**}`).
///
/// The part from the first glob component on stays as written. A pattern whose `..` would
/// collapse a glob component is returned unchanged, as the source matcher does.
fn resolve_pattern(task_cwd: &Path, pattern: &str) -> Vec<String> {
    let (prefix, body) = if pattern.starts_with("\\!") || is_gitignore_entry(pattern) {
        return vec![pattern.to_string()];
    } else if let Some(rest) = pattern.strip_prefix('!') {
        ("!", rest)
    } else {
        ("", pattern)
    };
    // The matcher warns about and skips a pattern that does not expand.
    let Ok(alternatives) = expand_source_braces(task_cwd, body) else {
        return vec![pattern.to_string()];
    };
    alternatives
        .iter()
        .flat_map(|body| resolve_alternative(task_cwd, prefix, body))
        .collect()
}

/// [`resolve_pattern`] for one brace alternative. `prefix` is the entry's own negation: an
/// alternative that begins with `!` or `#` names a file, as does `@gitignore` in an exclusion.
fn resolve_alternative(task_cwd: &Path, prefix: &str, body: &str) -> Vec<String> {
    let as_is = || {
        // `./` keeps a file's name from reading as a negation, a comment or `!@gitignore`.
        // An escaped `\!` or `\#` is written the same way, without its backslash.
        let marked = |name: &str| name.starts_with('!') || name.starts_with('#');
        let name = body
            .strip_prefix('\\')
            .filter(|name| prefix.is_empty() && marked(name))
            .unwrap_or(body);
        let literal =
            (prefix.is_empty() && marked(name)) || is_gitignore_entry(&format!("{prefix}{name}"));
        let dot = if literal { "./" } else { "" };
        format!("{prefix}{dot}{name}")
    };
    let body_path = Path::new(body);
    if parent_dir_pops_glob(task_cwd, body) {
        return vec![as_is()];
    }
    let absolute = lexical_normalize(&task_cwd.join(body_path));
    let mut literal = PathBuf::new();
    let mut rest = PathBuf::new();
    for component in absolute.components() {
        let part = component.as_os_str();
        if rest.as_os_str().is_empty() && !part.to_string_lossy().contains(['*', '?', '[', '{']) {
            literal.push(part);
        } else {
            rest.push(part);
        }
    }
    let mut resolved = if !rest.as_os_str().is_empty() {
        vec![resolve_dirs(&literal).join(&rest)]
    } else if literal.is_dir() {
        vec![resolve_dirs(&literal)]
    } else {
        vec![resolve_parent(&literal)]
    };
    // A literal file that is a symlink is matched by both names: Git reports the link when
    // it is retargeted and the target when its contents change, and the up-to-date check
    // follows the link. A glob that matches a link is matched by the link's name only.
    // Only an inclusion reaches the target: excluding the link must not exclude a file
    // that another pattern includes under its own name.
    if prefix.is_empty()
        && rest.as_os_str().is_empty()
        && literal.is_symlink()
        && let Ok(target) = dunce::canonicalize(&literal)
        && !resolved.contains(&target)
    {
        resolved.push(target);
    }
    let trailing_slash = if body.ends_with('/') { "/" } else { "" };
    // A bare name or glob matches at any depth, and an absolute path would pin it to one
    // place, so it stays as written unless a link leads it elsewhere.
    let as_written = (!names_one_place(body))
        .then(|| Path::new(body).file_name())
        .flatten()
        .map(|name| resolve_dirs(task_cwd).join(name));
    resolved
        .into_iter()
        .map(|path| {
            if as_written.as_ref() == Some(&path) {
                as_is()
            } else {
                format!("{prefix}{}{trailing_slash}", path.to_string_lossy())
            }
        })
        .collect()
}

/// Returns the paths in `changes`, relative to `match_root`, that `sources` select for a
/// task running in `task_cwd`.
fn changed_sources(
    match_root: &Path,
    task_cwd: &Path,
    sources: &[String],
    changes: &BTreeSet<PathBuf>,
) -> BTreeSet<PathBuf> {
    let matcher = build_source_matcher(match_root, task_cwd, sources).without_gitignore();
    changes
        .iter()
        .filter(|path| is_source(&matcher, &match_root.join(path)))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matches(task_cwd: &str, sources: &[&str], changes: &[&str]) -> Vec<String> {
        let sources = sources.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let changes = changes.iter().map(PathBuf::from).collect();
        changed_sources(Path::new("/repo"), Path::new(task_cwd), &sources, &changes)
            .into_iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect()
    }

    #[cfg(unix)]
    #[test]
    fn bare_root_sources_still_match_nested_files() {
        let changes = ["a/go.mod", "a/main.go", "a/#x", "a/shared.txt"];
        let selected = ["go.mod", "*.go", "./#x", "./shared.txt"]
            .iter()
            .flat_map(|source| resolve_pattern(Path::new("/repo"), source))
            .collect::<Vec<_>>();
        let selected = selected.iter().map(String::as_str).collect::<Vec<_>>();
        assert_eq!(
            matches("/repo", &selected, &changes),
            ["a/#x", "a/go.mod", "a/main.go"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn bare_brace_alternatives_still_match_nested_files() {
        let selected = resolve_pattern(Path::new("/repo"), "{go.mod,src/**}");
        let selected = selected.iter().map(String::as_str).collect::<Vec<_>>();
        assert_eq!(
            matches("/repo", &selected, &["a/go.mod", "a/src/x", "src/x"]),
            ["a/go.mod", "src/x"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn excluded_brace_alternative_named_gitignore_is_a_file() {
        let mut selected = vec!["**".to_string()];
        selected.extend(resolve_pattern(Path::new("/repo"), "!{@gitignore,other}"));
        let selected = selected.iter().map(String::as_str).collect::<Vec<_>>();
        assert!(!selected.iter().any(|source| is_gitignore_entry(source)));
        assert_eq!(
            matches("/repo", &selected, &["@gitignore", "kept", "other"]),
            ["kept"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn escaped_brace_alternative_stays_in_the_task_directory() {
        let selected = resolve_pattern(Path::new("/repo/a"), r"{\!x,other}");
        let matcher = build_source_matcher(Path::new("/repo"), Path::new("/repo/a"), &selected);
        assert!(is_source(&matcher, Path::new("/repo/a/!x")));
        assert!(!is_source(&matcher, Path::new("/repo/b/!x")));

        let selected = resolve_pattern(Path::new("/repo"), r"{\!x,other}");
        let selected = selected.iter().map(String::as_str).collect::<Vec<_>>();
        assert_eq!(matches("/repo", &selected, &["a/!x"]), ["a/!x"]);

        // A `./` the user wrote still pins the name to the task directory.
        let selected = resolve_pattern(Path::new("/repo"), r"./\!x");
        let selected = selected.iter().map(String::as_str).collect::<Vec<_>>();
        assert_eq!(matches("/repo", &selected, &["!x", "a/!x"]), ["!x"]);
    }

    #[test]
    fn sources_select_only_matching_changes() {
        assert_eq!(
            matches("/repo", &["src/**"], &["docs/index.md", "src/lib.rs"]),
            ["src/lib.rs"]
        );
    }

    #[test]
    fn negated_sources_exclude_changes() {
        assert_eq!(
            matches(
                "/repo",
                &["src/**", "!src/**/*.snap"],
                &["src/a.snap", "src/b.rs"]
            ),
            ["src/b.rs"]
        );
    }

    #[test]
    fn sources_are_relative_to_the_task_directory() {
        assert_eq!(
            matches(
                "/repo/app",
                &["src/**", "../shared/*.rs"],
                &["src/lib.rs", "app/src/lib.rs", "shared/util.rs"]
            ),
            ["app/src/lib.rs", "shared/util.rs"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn patterns_resolve_symlinked_directories() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(root.join("real/src")).unwrap();
        std::os::unix::fs::symlink("real", root.join("link")).unwrap();
        std::fs::write(root.join("real/mise.toml"), "").unwrap();
        std::os::unix::fs::symlink("real/mise.toml", root.join("mise.toml")).unwrap();
        let link = root.join("link");

        assert_eq!(
            resolve_pattern(&link, "src/**"),
            [format!("{}", root.join("real/src/**").display())]
        );
        assert_eq!(
            resolve_pattern(&link, "!src/*.snap"),
            [format!("!{}", root.join("real/src/*.snap").display())]
        );
        // A symlinked file matches by its own name, the path Git reports when the link
        // changes, and by its target, the path Git reports when the contents change.
        assert_eq!(
            resolve_pattern(&root, "mise.toml"),
            [
                "mise.toml".to_string(),
                format!("{}", root.join("real/mise.toml").display())
            ]
        );
        let changes = [PathBuf::from("mise.toml"), PathBuf::from("real/mise.toml")]
            .into_iter()
            .collect();
        assert_eq!(
            changed_definition(&root, &root.join("mise.toml"), &changes),
            [PathBuf::from("mise.toml"), PathBuf::from("real/mise.toml")]
        );
    }
}
