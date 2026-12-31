//! arbitre owns release selection and editing. Keep its work in a
//! scratch repo until every workflow and the optional lockfile agree.
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use async_trait::async_trait;
use itertools::Itertools;
use jdx_err::{Result, WrapErr, bail};
use mise_util::yaml;
use regex::Regex;
use serde::Deserialize;
use std::sync::{Arc, LazyLock};

use super::super::planner::{Change, Plan, Planner, Takes, cutoff};
use super::super::{DepsUpgrade, advisories};
use super::{files, workflow};
use crate::args::ToolArg;
use crate::audit::Release;
use crate::cli::upgrade_pr::{SavedFiles, links, sidecar_dirs};
use crate::config::Config;
use crate::toolset::env_cache::CachedEnv;
use crate::toolset::{Toolset, ToolsetBuilder};

/// The GitHub Actions that workflows and composite actions use.
pub(in super::super) struct Actions;

#[async_trait(?Send)]
impl Planner for Actions {
    fn name(&self) -> &'static str {
        "github-actions"
    }

    fn title(&self) -> &'static str {
        "Update GitHub Actions"
    }

    fn takes(&self) -> Takes {
        Takes {
            bump: true,
            release_age: true,
            exclude_path: false,
        }
    }

    fn used(&self, root: &Path) -> Result<bool> {
        used(root)
    }

    // Only arbitre can read the names, so they come from a full preview.
    async fn plan(&self, root: &Path, opts: &DepsUpgrade) -> Result<Plan> {
        plan(root, opts).await
    }
}

const LOCK: &str = ".github/workflows/actions.lock";

/// The repository config files arbitre reads its update policy from, in
/// its order: the jactionlint and actionlint names apply only when no
/// arbitre file exists. mise passes the first one with --config-file, so
/// jactionlint also honors an arbitre file and relative `extends` entries
/// resolve against the project rather than the scratch repo.
const CONFIGS: [&str; 6] = [
    "arbitre.yaml",
    "arbitre.yml",
    "jactionlint.yaml",
    "jactionlint.yml",
    "actionlint.yaml",
    "actionlint.yml",
];

pub(super) fn is_config(path: &Path) -> bool {
    path.parent() == Some(Path::new(".github"))
        && path
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|name| CONFIGS.contains(&name))
}

/// What mise reads of arbitre's config file.
#[derive(Deserialize, Default)]
#[serde(default)]
struct TagConfig {
    extends: Vec<PathBuf>,
    update: Option<TagUpdate>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "kebab-case")]
struct TagUpdate {
    include_tags: Option<Globs>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Globs {
    One(String),
    Many(Vec<String>),
}

/// The deepest chain of config files that arbitre follows.
const MAX_EXTENDS: usize = 10;

/// `update.include-tags` of the arbitre config file at `path`, or else of the files
/// it extends, the last one first.
fn include_tags(path: &Path, depth: usize) -> Result<Option<Vec<String>>> {
    if depth > MAX_EXTENDS {
        bail!("{} extends too many files", path.display());
    }
    let read = || format!("reading {}", path.display());
    let text = std::fs::read_to_string(path).wrap_err_with(read)?;
    let config: Option<TagConfig> = mise_util::yaml::from_str(&text).wrap_err_with(read)?;
    let config = config.unwrap_or_default();
    match config.update.and_then(|update| update.include_tags) {
        Some(Globs::One(glob)) => return Ok(Some(vec![glob])),
        Some(Globs::Many(globs)) => return Ok(Some(globs)),
        None => {}
    }
    let dir = path.parent().unwrap_or(Path::new("."));
    for extended in config.extends.iter().rev() {
        if let Some(globs) = include_tags(&dir.join(extended), depth + 1)? {
            return Ok(Some(globs));
        }
    }
    Ok(None)
}

/// The config file arbitre reads when a project has none.
fn global_config() -> Option<PathBuf> {
    let dir = crate::env::XDG_CONFIG_HOME.as_path();
    let mut paths = CONFIGS.iter().map(|name| {
        let program = name.split('.').next().unwrap_or_default();
        dir.join(program).join(name)
    });
    paths.find(|path| path.is_file())
}

/// Which of `tags` the arbitre config file at `path` lets an update take. A tag
/// given on the command line would replace that choice.
fn allowed_tags(path: Option<&Path>, tags: [String; 2]) -> Result<Vec<String>> {
    let globs = path.map(|path| include_tags(path, 0)).transpose()?;
    let globs = globs.flatten().unwrap_or_default();
    if globs.is_empty() {
        return Ok(tags.into());
    }
    let mut set = globset::GlobSetBuilder::new();
    for glob in &globs {
        set.add(globset::Glob::new(glob)?);
    }
    let set = set.build()?;
    Ok(tags.into_iter().filter(|tag| set.is_match(tag)).collect())
}

#[derive(Deserialize)]
struct Finding {
    kind: String,
    message: String,
}

/// A line that uses an action, with what is before it, its name, its reference
/// and the version in the comment.
static USE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r##"^([ \t]*(?:- )?uses:[ \t]*['"]?)([\w./-]+)@([^\s'"#]+)['"]?[ \t]*(?:#[ \t]*(v?[0-9][\w.+-]*))?"##
    ).unwrap()
});

/// Whether what follows an action's `@` is a commit rather than a tag.
fn is_commit(reference: &str) -> bool {
    reference.len() == 40
}

/// The version of the action that `USE` found in a line: the one the comment next
/// to a commit gives, or else the tag. Next to a tag, a comment can say anything.
fn version<'a>(uses: &regex::Captures<'a>) -> Option<&'a str> {
    let found = if is_commit(&uses[3]) { 4 } else { 3 };
    Some(uses.get(found)?.as_str())
}

fn changed(tool: &str, path: &Path, old: &str, new: &str) -> Result<Change> {
    let (Some(before), Some(after)) = (USE.captures(old), USE.captures(new)) else {
        bail!("unexpected {tool} edit in {}", path.display());
    };
    if before[1] != after[1] || before[2] != after[2] {
        bail!("{tool} changed an action name in {}", path.display());
    }
    let major = |m: &regex::Captures<'_>| {
        // A commit without a version says nothing about breaking changes.
        let part = version(m)?.trim_start_matches('v').split('.').next()?;
        part.parse::<u64>().ok()
    };
    // A commit reads as the version its comment gives.
    let shown = |m: &regex::Captures<'_>| version(m).unwrap_or_else(|| &m[3][..7]).to_owned();
    let breaking = major(&before)
        .zip(major(&after))
        .is_some_and(|(a, b)| a != b);
    let release = (after.get(4).is_some() || !is_commit(&after[3]))
        .then(|| links::page(links::Source::GitHub, &after[2], &shown(&after)))
        .flatten();
    Ok(Change {
        path: path.to_owned(),
        name: before[2].to_owned(),
        from: before[3].to_owned(),
        to: after[3].to_owned(),
        breaking,
        deferred: false,
        undated: false,
        shown: Some((shown(&before), shown(&after))),
        release,
    })
}

/// The actions that workflows and composite actions at `root` use, each with its
/// version.
pub(in crate::cli) fn references(root: &Path) -> Result<BTreeSet<(String, String)>> {
    let mut used = BTreeSet::new();
    for path in files(root, false) {
        let path = path?;
        if workflow(&path) || is_action(&path) {
            let text = std::fs::read_to_string(root.join(&path))?;
            let found = references_in(&text);
            used.extend(found.wrap_err_with(|| format!("could not read {}", path.display()))?);
        }
    }
    Ok(used)
}

/// The actions that the jobs and steps of a workflow or composite action use, such
/// as `- {uses: a/b@v1}`, each with its version. For a commit, that is in the comment
/// next to it, which the YAML does not have. A script can have such a line too, so
/// each one gets a mark in place of its commit, and the YAML tells which are uses.
fn references_in(text: &str) -> Result<BTreeSet<(String, String)>> {
    const MARK: &str = "mise-line-";
    let mut versions = vec![];
    let lines = text.lines().map(|line| {
        // Nothing but a commit, as what follows can be YAML: `uses: a/b@v1}`.
        let is_hash = |at: &str| is_commit(at) && at.bytes().all(|b| b.is_ascii_hexdigit());
        let uses = USE.captures(line).filter(|uses| is_hash(&uses[3]));
        let Some((at, version)) = uses.and_then(|uses| Some((uses.get(3)?, version(&uses)?)))
        else {
            return line.to_string();
        };
        versions.push(version);
        let index = versions.len() - 1;
        format!("{}{MARK}{index}{}", &line[..at.start()], &line[at.end()..])
    });
    let marked = lines.collect_vec().join("\n");
    let file = yaml::from_str::<Option<yaml::Value>>(&marked)?.unwrap_or(yaml::Value::Null);
    let jobs = file.get("jobs").and_then(|jobs| jobs.as_mapping());
    let jobs = jobs.into_iter().flatten().map(|(_, job)| job).collect_vec();
    let steps = jobs.iter().copied().chain(file.get("runs"));
    let steps = steps.filter_map(|job| job.get("steps")?.as_sequence());
    let users = jobs.iter().copied().chain(steps.flatten());
    let used = users
        .filter_map(|user| user.get("uses")?.as_str())
        .filter(|action| !action.starts_with("./") && !action.starts_with("docker://"))
        .filter_map(|action| action.split_once('@'));
    let used = used.map(|(name, at)| {
        let index = at.strip_prefix(MARK).and_then(|index| index.parse().ok());
        let version = index.and_then(|index: usize| versions.get(index).copied());
        (name.to_string(), version.unwrap_or(at).to_string())
    });
    Ok(used.collect())
}

/// Whether a workflow or composite action at `root` uses an action of another
/// repository.
fn used(root: &Path) -> Result<bool> {
    static USED: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r##"(?m)^[ \t]*(?:- )?uses:[ \t]*['"]?[\w-]+/[\w./-]+@"##).unwrap()
    });
    for path in files(root, false) {
        let path = path?;
        if (workflow(&path) || is_action(&path))
            && USED.is_match(&std::fs::read_to_string(root.join(&path))?)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn is_action(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(|s| s.to_str()),
        Some("action.yml" | "action.yaml")
    )
}

/// Where to look for arbitre and gh-actions-lock. A shim would rediscover
/// tools from the temporary repository. Resolve the project's binaries first,
/// then tools supplied by an outer mise x.
pub(in super::super) fn tool_paths(mut project: Vec<PathBuf>) -> Vec<PathBuf> {
    project.extend(crate::env::PATH_NON_PRISTINE.iter().cloned());
    project.retain(|dir| {
        !crate::file::is_mise_shims_dir(dir) && !crate::file::is_command_wrapper_dir(dir)
    });
    project
}

/// The project's tools, with the ones the update runs. One that neither the
/// project nor PATH has comes from the registry: mise installs its latest
/// release, for this run and without adding it to the project's config.
async fn toolset(config: &mut Arc<Config>, lock: bool) -> Result<Toolset> {
    let tools = ToolsetBuilder::new().build(config).await?;
    let (_, _, paths) = tools.env_with_path_removals_and_paths(config).await?;
    let paths = tool_paths(paths);
    let missing = |names: &[&'static str]| {
        let found = |name: &&str| crate::file::which_spawnable_in(name, &paths).is_some();
        (!names.iter().any(found)).then(|| {
            // One the project names but has not installed, such as a lazy one,
            // comes in the version it names.
            let named = tools.versions.keys().find(|tool| {
                let name = tool.short.rsplit(['/', ':']).next().unwrap_or_default();
                names.contains(&name)
            });
            match named {
                Some(tool) => (names[0], tool.short.clone(), false),
                None => (names[0], format!("{}@latest", names[0]), true),
            }
        })
    };
    // jactionlint is arbitre under its old name.
    let missing = [
        missing(&["arbitre", "jactionlint"]),
        missing(&["gh-actions-lock"]).filter(|_| lock),
    ];
    let missing = missing.into_iter().flatten().collect_vec();
    if missing.is_empty() {
        return Ok(tools);
    }
    info!(
        "installing {} to update GitHub Actions",
        missing.iter().map(|(_, tool, _)| tool).join(" and ")
    );
    install(config, missing.iter().map(|(_, tool, _)| tool.as_str()))?;
    // A cached environment does not tell a tool that was missing from one that
    // is installed.
    CachedEnv::clear()?;
    *config = Config::reset().await?;
    let latest = missing.iter().filter(|(_, _, latest)| *latest);
    let latest = latest
        .map(|(_, tool, _)| tool.parse())
        .collect::<Result<Vec<ToolArg>>>()?;
    let tools = ToolsetBuilder::new()
        .with_args(&latest)
        .build(config)
        .await?;
    let (_, _, paths) = tools.env_with_path_removals_and_paths(config).await?;
    let paths = tool_paths(paths);
    let absent = missing
        .iter()
        .map(|(name, _, _)| *name)
        // The project can still have it under its old name.
        .filter(|name| {
            let old = if *name == "arbitre" {
                "jactionlint"
            } else {
                name
            };
            [*name, old]
                .iter()
                .all(|name| crate::file::which_spawnable_in(name, &paths).is_none())
        })
        .join(" ");
    if !absent.is_empty() {
        bail!("could not install {absent}; add it with `mise use {absent}`");
    }
    Ok(tools)
}

/// Installs `tools` and nothing else, in a process that has no GitHub token to
/// give to what an install runs. This can be for a preview, so it runs none of
/// the project's hooks and leaves its lockfiles and linked skills as they are.
fn install<'a>(config: &Config, tools: impl Iterator<Item = &'a str>) -> Result<()> {
    let monorepo_root = config.monorepo_lockfile_root();
    let lockfiles = config.config_files.keys();
    let lockfiles = lockfiles
        .map(|path| crate::lockfile::lockfile_path_for_config(path, monorepo_root.as_deref()).0)
        // An install moves these into the monorepo's lockfile.
        .chain(
            crate::lockfile::monorepo_lockfile_migration_paths(config)
                .into_iter()
                .flat_map(|(from, to)| [from, to]),
        )
        .collect();
    let sidecars = sidecar_dirs(&lockfiles);
    let saved = SavedFiles::read(lockfiles, sidecars)?;
    let mut cmd = Command::new(&*crate::env::MISE_BIN);
    cmd.args(["--no-hooks", "install"])
        .args(tools)
        .envs(crate::env::mise_env_for_child())
        .env("MISE_SKILLS_AUTO_SYNC", "0")
        .stdout(Stdio::null());
    for key in super::super::publishing_token_vars() {
        cmd.env_remove(key);
    }
    // One that fails is reported there, and is missing afterwards.
    let status = cmd.status().wrap_err("running mise install");
    // The lockfile chooses the version, and the install can add to it.
    saved.restore()?;
    debug!("mise install: {}", status?);
    Ok(())
}

/// Runs `update`, arbitre, which edits the workflows of its directory. It fails
/// on an action whose releases arbitre could not verify.
fn run(tool: &str, mut update: Command) -> Result<()> {
    let output = update
        .output()
        .wrap_err_with(|| format!("running {tool} update"))?;
    if !output.status.success() {
        bail!("{tool} update failed with {}", output.status);
    }
    for finding in
        serde_json::from_slice::<Option<Vec<Finding>>>(&output.stdout)?.unwrap_or_default()
    {
        if finding.kind == "update-unverified" {
            bail!("{}", finding.message);
        }
    }
    Ok(())
}

/// `current` with the lines of `updated` that `takes` accepts, given the change
/// from `before` and the current line. All three have the same lines but for the
/// versions of actions.
fn merge(
    tool: &str,
    path: &Path,
    [before, current, updated]: [&str; 3],
    takes: impl Fn(&Change, &str) -> bool,
) -> Result<String> {
    if updated == current {
        return Ok(updated.to_string());
    }
    let mut result = String::new();
    let mut lines = updated.split_inclusive('\n');
    for (old, current) in before
        .split_inclusive('\n')
        .zip(current.split_inclusive('\n'))
    {
        let Some(new) = lines.next() else {
            bail!("{tool} removed workflow lines")
        };
        let is_taken = current != new && takes(&changed(tool, path, old, new)?, current);
        result.push_str(if is_taken { new } else { current });
    }
    if lines.next().is_some() {
        bail!("{tool} added workflow lines")
    }
    Ok(result)
}

/// The references to tags that actions.lock ties to a commit, as `owner/repo@tag`
/// in lowercase, for each workflow it lists.
#[derive(Default)]
struct Locked(BTreeMap<PathBuf, BTreeSet<String>>);

impl Locked {
    /// What gh-actions-lock cannot read is its error to report, once it runs.
    fn read(text: &str) -> Self {
        let file = yaml::from_str::<yaml::Value>(text).unwrap_or(yaml::Value::Null);
        let workflows = file.get("workflows").and_then(|w| w.as_mapping());
        let workflows = workflows.into_iter().flatten().filter_map(|(path, uses)| {
            let uses = uses.as_sequence()?.iter().filter_map(|u| u.as_str());
            Some((
                PathBuf::from(path.as_str()?),
                uses.map(str::to_ascii_lowercase).collect(),
            ))
        });
        Self(workflows.collect())
    }

    /// `updated`, where arbitre pinned every action of `current` to a commit, with
    /// the new tag instead for each action whose tag in `before`, the project's own
    /// file, the lockfile covers: it holds the commit.
    fn keep_tags(&self, path: &Path, before: &str, current: &str, updated: String) -> String {
        let Some(locked) = self.0.get(path) else {
            return updated;
        };
        // `merge` refuses an update that adds or removes lines.
        let count = updated.lines().count();
        if [before, current].iter().any(|t| t.lines().count() != count) {
            return updated;
        }
        let lines = before
            .split_inclusive('\n')
            .zip(current.split_inclusive('\n'))
            .zip(updated.split_inclusive('\n'));
        lines
            .map(|((before, current), new)| {
                let is_kept = is_locked(locked, before);
                match is_kept.then(|| with_tag(current, new)).flatten() {
                    Some(line) => Cow::Owned(line),
                    None => Cow::Borrowed(new),
                }
            })
            .collect()
    }
}

/// Whether `line` uses an action by a tag that is in `locked`. The lockfile has no
/// calls of reusable workflows, only maybe an action of the same repository.
fn is_locked(locked: &BTreeSet<String>, line: &str) -> bool {
    let Some(uses) = USE.captures(line) else {
        return false;
    };
    let is_workflow = [".yml", ".yaml"].iter().any(|ext| uses[2].ends_with(ext));
    // An action in a directory is locked by its repository.
    let repo = uses[2].splitn(3, '/').take(2).join("/");
    !is_workflow
        && !is_commit(&uses[3])
        && locked.contains(&format!("{repo}@{}", &uses[3]).to_ascii_lowercase())
}

/// The line `current` with the tag of the release that `new` pins to a commit, if
/// the comment that arbitre wrote gives it in full.
fn with_tag(current: &str, new: &str) -> Option<String> {
    let (old, after) = (USE.captures(current)?, USE.captures(new)?);
    if old[2] != after[2] || is_commit(&old[3]) || !is_commit(&after[3]) {
        return None;
    }
    let tag = after.get(4)?.as_str();
    let parts = |tag: &str| tag.split('.').count();
    let comment = old.get(4).map(|comment| comment.as_str());
    // arbitre keeps a comment that is still true, so the one of `@v1.2.0 # v1` can
    // say less than the tag did, and the one of `@v1 # v1` hides a new release.
    if parts(tag) < parts(&old[3]) || (comment == Some(tag) && parts(tag) < 3) {
        return None;
    }
    let (at, pin) = (old.get(3)?.range(), after.get(3)?.range());
    // arbitre updates a version in the comment, and adds one where there is none.
    let rest = match comment {
        Some(_) => &new[pin.end..],
        None => &current[at.end..],
    };
    Some(format!("{}{tag}{rest}", &current[..at.start]))
}

/// The action a line uses, and its version. A commit without one is its own.
fn reference(line: &str) -> Option<(&str, &str)> {
    let uses = USE.captures(line)?;
    let version = version(&uses).or(uses.get(3).map(|m| m.as_str()))?;
    Some((uses.get(2)?.as_str(), version))
}

/// For each repository of actions, a version that `files` use, as the last of
/// each has it, and the release that fixes an advisory for it. A failed lookup
/// only means that the fixes wait.
async fn action_fixes(files: &[(PathBuf, String, String)]) -> BTreeSet<(String, String, String)> {
    let lines = files.iter().flat_map(|(_, _, after)| after.lines());
    let used = lines.filter_map(reference);
    let used = used.map(|(name, version)| (name.to_string(), version.to_string()));
    let used: BTreeSet<_> = used.collect();
    match advisories::ActionAdvisories::read().await {
        Ok(Some(known)) => known.fixes(&used),
        Ok(None) => BTreeSet::new(),
        Err(err) => {
            warn_once!(
                "could not look up advisories for GitHub Actions, so releases that fix one wait for the release age too: {err:#}"
            );
            BTreeSet::new()
        }
    }
}

/// An action in use at a version with an advisory.
#[derive(Debug)]
pub(in super::super) struct Vulnerable {
    pub name: String,
    pub version: String,
    /// The release that fixes it, if one does.
    pub fix: Option<String>,
}

/// The actions in the workflows at `root` whose version has an advisory, and whether
/// that is known of every one.
pub(in super::super) async fn vulnerable(root: &Path) -> Result<(Vec<Vulnerable>, bool)> {
    let mut used = BTreeSet::new();
    let mut is_complete = true;
    for path in files(root, true) {
        let path = path?;
        if !is_config(&path) && (workflow(&path) || is_action(&path)) {
            let text = std::fs::read_to_string(root.join(&path))?;
            match references_in(&text) {
                Ok(references) => used.extend(references),
                Err(err) => {
                    warn!(
                        "could not read {}, so advisories for the actions it uses are not looked up: {err:#}",
                        path.display()
                    );
                    is_complete = false;
                }
            }
        }
    }
    if used.is_empty() {
        return Ok((vec![], is_complete));
    }
    let known = advisories::ActionAdvisories::read().await;
    let known = known.wrap_err("looking up advisories for GitHub Actions")?;
    let Some(known) = known else {
        bail!("mise is offline, so it cannot look up advisories");
    };
    let fixes = known.fixes(&used);
    let fix = |name: &str, version: &str| {
        let repo = advisories::action_repo(name);
        let mut fixes = fixes.iter().filter(|(r, v, _)| r == repo && v == version);
        fixes.next().map(|(.., fix)| fix.clone())
    };
    is_complete &= !used
        .iter()
        .any(|(name, version)| known.is_unknown(name, version));
    let used = used.into_iter();
    let vulnerable = used.filter(|(name, version)| known.is_affected(name, version));
    let vulnerable = vulnerable.map(|(name, version)| Vulnerable {
        fix: fix(&name, &version),
        name,
        version,
    });
    Ok((vulnerable.collect(), is_complete))
}

/// The versions of `name`, whose case GitHub ignores, that `text`, a workflow, uses.
/// None when it cannot be read.
pub(in super::super) fn versions_in(name: &str, text: &str) -> Option<BTreeSet<String>> {
    let references = references_in(text).ok()?.into_iter();
    let versions = references.filter(|(used, _)| used.eq_ignore_ascii_case(name));
    Some(versions.map(|(_, version)| version).collect())
}

/// Whether `text`, a workflow, uses `name` only at versions that fix what is in
/// `vulnerable`, or that have no advisory, as `is_affected` tells. Not when it does
/// not use it: another workflow may have it now.
pub(in super::super) fn is_fixed_in(
    name: &str,
    vulnerable: &[Vulnerable],
    is_affected: impl Fn(&str) -> bool,
    text: &str,
) -> bool {
    let release = |version: &str| Release::parse(advisories::ACTIONS, version);
    let known = || {
        vulnerable
            .iter()
            .filter(|v| v.name.eq_ignore_ascii_case(name))
    };
    let is_fix = |version: &str| {
        let mut fixes = known().filter_map(|v| release(v.fix.as_ref()?));
        release(version).is_some_and(|version| fixes.any(|fix| fix == version))
    };
    let is_bad = |version: &str| {
        // Nothing says what a commit without a version has.
        release(version).is_none()
            || known().any(|v| v.version == version)
            || (is_affected(version) && !is_fix(version))
    };
    versions_in(name, text)
        .is_some_and(|versions| !versions.is_empty() && !versions.iter().any(|v| is_bad(v)))
}

async fn plan(root: &Path, opts: &DepsUpgrade) -> Result<Plan> {
    let lock = root.join(LOCK);
    if lock.is_symlink() || (lock.try_exists()? && dunce::canonicalize(&lock)? != lock) {
        bail!("expected a regular actions.lock without symlinks");
    }
    if !used(root)? {
        return Ok(Plan::default());
    }
    let mut config = Config::get().await?;
    // Only an update runs gh-actions-lock, so a preview does not install it.
    let tools = toolset(&mut config, lock.exists() && !opts.dry_run).await?;
    let (env, removed, paths) = tools.env_with_path_removals_and_paths(&config).await?;
    let paths = tool_paths(paths);
    let temp = super::super::private_tempdir()?;
    let work = temp.path();
    // A pull request run keeps the token that publishes it away from the
    // tools the project picks, as the lockfile providers do.
    let tokens = if opts.pr {
        super::super::publishing_token_vars()
    } else {
        Default::default()
    };
    let command = |name: &str| {
        let program = crate::file::which_spawnable_in(name, &paths).unwrap_or_else(|| name.into());
        let mut cmd = Command::new(program);
        for key in &removed {
            cmd.env_remove(key);
        }
        cmd.envs(&env).current_dir(work).stderr(Stdio::inherit());
        for key in &tokens {
            cmd.env_remove(key);
        }
        for key in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_COMMON_DIR",
            "GIT_OBJECT_DIRECTORY",
        ] {
            cmd.env_remove(key);
        }
        cmd
    };
    let mut inputs = Vec::new();
    let mut configs = Vec::new();
    for path in files(root, true) {
        let path = path?;
        if is_config(&path) {
            configs.push((path.clone(), std::fs::read_to_string(root.join(&path))?));
            continue;
        }
        if !workflow(&path) && !is_action(&path) {
            continue;
        }
        let text = std::fs::read_to_string(root.join(&path))?;
        let copy = work.join(&path);
        std::fs::create_dir_all(copy.parent().expect("project file"))?;
        std::fs::write(&copy, &text)?;
        inputs.push((path, text));
    }
    if inputs.is_empty() {
        return Ok(Plan::default());
    }
    inputs.sort();
    // Exclude actions.lock until the final selection. Otherwise arbitre
    // would relock every candidate through the gh extension before filtering.
    if !command("git").args(["init", "-q"]).status()?.success() {
        bail!("could not initialize a temporary Git repository");
    }
    // jactionlint v2 takes the same update options and prints the same
    // findings, so a project that has not switched yet keeps working.
    let tool = if crate::file::which_spawnable_in("arbitre", &paths).is_none()
        && crate::file::which_spawnable_in("jactionlint", &paths).is_some()
    {
        deprecated_at!(
            "2026.12.11",
            "2027.12.11",
            "deps-upgrade-jactionlint",
            "jactionlint was renamed to arbitre. Run `mise packslip forget github.com/jdx/jactionlint`, then `mise use arbitre` so `mise deps upgrade github-actions` uses it."
        );
        "jactionlint"
    } else {
        "arbitre"
    };
    let policy = configs.iter().min_by_key(|(path, _)| {
        CONFIGS
            .iter()
            .position(|name| path.file_name().is_some_and(|f| f == *name))
    });
    let arbitre = || {
        let mut update = command(tool);
        update.args(["update", "--apply", "--format=json"]);
        // Without it, a reference that names a tag gets the new tag, and one that
        // names a commit still gets a commit. The project's policy can ask for it.
        // With it, `Locked` restores the tags that actions.lock covers.
        if !opts.keep_tags {
            update.arg("--freeze");
        }
        if let Some((path, _)) = policy {
            let mut arg = std::ffi::OsString::from("--config-file=");
            arg.push(root.join(path));
            update.arg(arg);
        }
        update
    };
    let mut update = arbitre();
    let now = crate::duration::process_now();
    let deadline = cutoff(opts)?;
    if let Some(deadline) = deadline {
        let day = 86_400_000_000_000_i128;
        let age = (now.as_nanosecond() - deadline.as_nanosecond()).max(0);
        update.arg(format!("--min-age={}", (age + day - 1) / day));
    } else if opts.minimum_release_age.is_some() {
        update.arg("--min-age=0");
    }
    for name in &opts.package {
        update.arg(format!("--include-action=^{}$", regex::escape(name)));
    }
    for name in &opts.exclude_package {
        update.arg(format!("--exclude-action=^{}$", regex::escape(name)));
    }
    for name in &opts.age_exclude {
        update.arg(format!(
            "--action-rule=^{}[/@]=cooldown:0",
            regex::escape(name)
        ));
    }
    // An update for advisories takes only what the runs below find.
    if !opts.security {
        run(tool, update)?;
    }
    let takes = |change: &Change| {
        (opts.package.is_empty() || opts.package.contains(&change.name))
            && !opts.exclude_package.contains(&change.name)
            && (opts.bump || !change.breaking)
    };
    let locked = match root.join(LOCK).try_exists()? {
        true => Locked::read(&std::fs::read_to_string(root.join(LOCK))?),
        false => Locked::default(),
    };
    let mut files = Vec::new();
    for (path, before) in inputs {
        let copy = work.join(&path);
        let updated = locked.keep_tags(&path, &before, &before, std::fs::read_to_string(&copy)?);
        let after = merge(tool, &path, [&before, &before, &updated], |change, _| {
            takes(change)
        })?;
        std::fs::write(copy, &after)?;
        files.push((path, before, after));
    }
    // A release that fixes an advisory does not wait, so each gets a run of its
    // own that takes that release at any age, and no other.
    if deadline.is_some() || opts.security {
        let config = policy
            .map(|(path, _)| root.join(path))
            .or_else(global_config);
        for (repo, vulnerable, fix) in action_fixes(&files).await {
            let tags = [format!("v{fix}"), fix.clone()];
            let tags = match allowed_tags(config.as_deref(), tags) {
                Ok(tags) if tags.is_empty() => {
                    warn!(
                        "{repo} {fix} fixes an advisory, but `include-tags` in the {tool} config leaves it out"
                    );
                    continue;
                }
                Ok(tags) => tags,
                Err(err) => {
                    warn!(
                        "{repo} {fix} fixes an advisory, but waits for the release age, as mise cannot tell whether the {tool} config allows it: {err:#}"
                    );
                    continue;
                }
            };
            let mut update = arbitre();
            let name = regex::escape(&repo);
            update.args([
                "--min-age=0".into(),
                format!("--include-action=^{name}(/.*)?$"),
                format!("--action-rule=^{name}[/@]=cooldown:0"),
                match tags.as_slice() {
                    [tag] => format!("--include-tag={tag}"),
                    tags => format!("--include-tag={{{}}}", tags.join(",")),
                },
            ]);
            if let Err(err) = run(tool, update) {
                warn!(
                    "{repo} {fix} fixes an advisory, but {tool} could not take it before the release age: {err:#}"
                );
                // It can have written a release that it then refused.
                for (path, _, after) in &files {
                    std::fs::write(work.join(path), after)?;
                }
                continue;
            }
            for (path, before, after) in &mut files {
                let copy = work.join(&*path);
                let updated = std::fs::read_to_string(&copy)?;
                let updated = locked.keep_tags(path, before, after, updated);
                *after = merge(tool, path, [before, after, &updated], |change, current| {
                    takes(change)
                        && advisories::action_repo(&change.name) == repo
                        && reference(current).is_some_and(|(_, version)| version == vulnerable)
                        && Release::parse("GitHub Actions", change.shown_to())
                            == Release::parse("GitHub Actions", &fix)
                })?;
                std::fs::write(copy, &*after)?;
            }
        }
    }
    let mut plan = Plan::default();
    // The policy chose these pins: stop if it changes before they are written.
    for (path, text) in &configs {
        plan.edit(root, path, text.clone(), text.clone());
    }
    for (path, before, after) in files {
        for (old, new) in before.lines().zip(after.lines()) {
            if old != new {
                plan.changes.push(changed(tool, &path, old, new)?);
            }
        }
        plan.edit(root, &path, before, after);
    }
    if !opts.dry_run && !plan.changes.is_empty() && root.join(LOCK).try_exists()? {
        let original = std::fs::read_to_string(root.join(LOCK))?;
        std::fs::write(work.join(LOCK), &original)?;
        for args in [
            &["--no-interactive", "--no-narrow"][..],
            &["--verify-local"],
        ] {
            let status = command("gh-actions-lock")
                .args(args)
                .stdout(Stdio::inherit())
                .status()
                .wrap_err("updating actions.lock")?;
            if !status.success() {
                bail!("gh-actions-lock failed with {status}");
            }
        }
        plan.edit(
            root,
            Path::new(LOCK),
            original,
            std::fs::read_to_string(work.join(LOCK))?,
        );
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_files_are_the_ones_arbitre_reads() {
        for name in [
            ".github/arbitre.yaml",
            ".github/arbitre.yml",
            ".github/jactionlint.yaml",
            ".github/jactionlint.yml",
            ".github/actionlint.yml",
        ] {
            assert!(is_config(Path::new(name)), "{name}");
        }
        for name in [
            "arbitre.yaml",
            ".github/workflows/arbitre.yaml",
            ".github/arbitre-baseline.json",
            "sub/.github/arbitre.yaml",
        ] {
            assert!(!is_config(Path::new(name)), "{name}");
        }
    }

    #[test]
    fn every_way_to_write_a_use_is_found() {
        let commit = "a".repeat(40);
        let text = format!(
            "jobs:
  a:
    uses: acme/flows/.github/workflows/a.yml@v1
  b:
    steps:
      - {{uses: acme/scan/analyze@v3.27.0}}
      - {{name: x, uses: \"acme/scan/init@{commit}\"}}
      - uses:
          acme/files@v45
      # - uses: acme/old@v1
      - uses: ./local
        with:
          uses: acme/input@v1
        env: {{uses: acme/env@v1}}
      - uses: docker://alpine@sha256
      - run: 'echo uses: acme/text@v1'
      - run: |
          cat <<EOF

          uses: acme/scan/init@{commit} # v3.28.3
          EOF
        name: y
      - run: &script !!str |
          uses: acme/scan/init@{commit} # v3.28.3
      - uses: acme/last@v2
"
        );
        let used = references_in(&text).unwrap();
        let used = used
            .iter()
            .map(|(name, version)| format!("{name}@{version}"));
        // Nothing gives the version of the commit in braces.
        let unknown = format!("acme/scan/init@{commit}");
        let expected = [
            "acme/files@v45",
            "acme/flows/.github/workflows/a.yml@v1",
            "acme/last@v2",
            "acme/scan/analyze@v3.27.0",
            &unknown,
        ];
        assert_eq!(used.collect_vec(), expected);
        // A comment gives the version of the commit next to it, and of no other.
        let commented = format!("runs:\n steps:\n  - uses: acme/scan@{commit} # v3.28.3\n");
        let used = references_in(&commented).unwrap();
        assert_eq!(used, [("acme/scan".into(), "v3.28.3".into())].into());
        let both = references_in(&format!("{commented}  - {{uses: acme/scan@{commit}}}\n"));
        assert_eq!(both.unwrap().len(), 2);
        let disabled = references_in(&format!("{commented}  # - uses: acme/scan@{commit} # v1\n"));
        assert_eq!(disabled.unwrap(), used);
        for at in ["v1.2.3", &commit] {
            let split = format!("runs:\n steps:\n  - {{name: x,\n    uses: acme/scan@{at}}}\n");
            let used = references_in(&split).unwrap();
            assert_eq!(used, [("acme/scan".into(), at.to_string())].into());
        }
        // A script's line is no such comment, however the script and the use are written.
        let uses = [
            format!("{{uses: acme/scan@{commit}}}"),
            format!("uses: \"acme/scan\\x40{commit}\""),
            format!("uses: \"acme/scan@\\\n      {commit}\""),
        ];
        let blocks = [
            "|",
            ">-",
            "&script |",
            "\n      |",
            "\n      !!str\n      |2-",
        ];
        for (uses, block) in uses.iter().cartesian_product(blocks) {
            let script = format!("  - run: {block}\n        uses: acme/scan@{commit} # v3.28.3\n");
            let text = format!("runs:\n steps:\n  - {uses}\n{script}");
            let used = references_in(&text).unwrap();
            assert_eq!(
                used,
                [("acme/scan".into(), commit.clone())].into(),
                "{text}"
            );
        }
        assert!(references_in("").unwrap().is_empty());
        assert!(references_in("a: [").is_err());
    }

    #[test]
    fn a_comment_next_to_a_tag_does_not_hide_a_new_major_version() {
        let breaking = |old: &str| {
            let new = "      - uses: a/b@bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb # v2.0.0\n";
            changed("arbitre", Path::new("ci.yml"), old, new)
                .unwrap()
                .breaking
        };
        assert!(breaking("      - uses: a/b@v1 # 2 jobs need it\n"));
        assert!(breaking("      - uses: a/b@v1 # v2.0.0\n"));
        assert!(!breaking("      - uses: a/b@v2 # 1 job needs it\n"));
    }

    #[test]
    fn changed_names_the_tool_in_errors() {
        let path = Path::new(".github/workflows/ci.yaml");
        let Err(err) = changed(
            "arbitre",
            path,
            "      - uses: a/b@v1\n",
            "      - uses: a/c@v1\n",
        ) else {
            panic!("a renamed action must be refused");
        };
        assert!(err.to_string().starts_with("arbitre changed"), "{err}");
        let change = changed(
            "arbitre",
            path,
            "      - uses: a/b@v1.2\n",
            "      - uses: a/b@bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb # v2.0.0\n",
        )
        .unwrap();
        assert_eq!(change.name, "a/b");
        assert!(change.breaking);
        assert_eq!(change.shown, Some(("v1.2".into(), "v2.0.0".into())));
        assert_eq!(
            change.release.as_deref(),
            Some("https://github.com/a/b/releases/tag/v2.0.0")
        );
        // A commit without a version is shown by its start.
        let change = changed(
            "arbitre",
            path,
            "      - uses: a/b@aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n",
            "      - uses: a/b@bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb # v2.0.0\n",
        )
        .unwrap();
        assert!(!change.breaking);
        assert_eq!(change.shown, Some(("aaaaaaa".into(), "v2.0.0".into())));
    }

    #[test]
    fn a_comment_gives_the_version_of_a_commit_only() {
        let commit = "a".repeat(40);
        let line = format!("      - uses: a/b@{commit} # v1.0.0\n");
        assert_eq!(reference(&line), Some(("a/b", "v1.0.0")));
        let line = "      - uses: a/b@v1.0.0 # 2026 upgrade\n";
        assert_eq!(reference(line), Some(("a/b", "v1.0.0")));
    }

    #[test]
    fn a_tag_in_the_lockfile_stays_a_tag() {
        let locked = Locked::read(
            "workflows:
    '.github/workflows/ci.yml':
        - 'Acme/scan@v1.2.0'
        - 'acme/major@v1'
        - 'acme/vague@v1.2.0'
        - 'acme/pinned@cccccccccccccccccccccccccccccccccccccccc'
        - 'acme/flows@v1.2.0'
",
        );
        let commit = "a".repeat(40);
        let ci = Path::new(".github/workflows/ci.yml");
        let keep = |path: &Path, old: &str, new: &str| {
            let old = format!("steps:\n      - uses: {old}\n");
            let new = format!("steps:\n      - uses: {new}\n");
            let kept = locked.keep_tags(path, &old, &old, new);
            let uses = kept.strip_prefix("steps:\n      - uses: ").unwrap();
            uses.trim_end().to_string()
        };
        let pinned = |name: &str, tag: &str| format!("{name}@{commit} # {tag}");

        let new = pinned("acme/scan/init", "v1.3.0");
        assert_eq!(
            keep(ci, "acme/scan/init@v1.2.0", &new),
            "acme/scan/init@v1.3.0"
        );
        // The quotes and a comment about something else stay.
        let new = format!("'acme/scan@{commit}' # v1.3.0");
        assert_eq!(
            keep(ci, "'acme/scan@v1.2.0' # for SARIF", &new),
            "'acme/scan@v1.3.0' # for SARIF"
        );
        // A version in the comment is updated with the tag.
        let new = pinned("acme/scan", "v1.3.0 for SARIF");
        assert_eq!(
            keep(ci, "acme/scan@v1.2.0 # v1.2.0 for SARIF", &new),
            "acme/scan@v1.3.0 # v1.3.0 for SARIF"
        );
        let new = pinned("acme/scan", "v1.2.0");
        let old = "acme/scan@v1.2.0 # v1.2.0";
        assert_eq!(keep(ci, old, &new), old);
        // Without a new release, nothing changes.
        let new = pinned("acme/scan", "v1.2.0");
        assert_eq!(keep(ci, "acme/scan@v1.2.0", &new), "acme/scan@v1.2.0");
        let new = pinned("acme/major", "v2.0.1");
        assert_eq!(keep(ci, "acme/major@v1", &new), "acme/major@v2.0.1");

        // A fix for an advisory can come after an update that the lockfile does not
        // have yet.
        let line = |uses: &str| format!("      - uses: {uses}\n");
        let (before, current) = (line("acme/scan@v1.2.0"), line("acme/scan@v1.3.0"));
        let new = line(&pinned("acme/scan", "v1.3.1"));
        assert_eq!(
            locked.keep_tags(ci, &before, &current, new),
            line("acme/scan@v1.3.1")
        );

        // These get a commit: a reusable workflow, also when an action of its
        // repository is in the lockfile, a tag that is not there, one in a workflow
        // it does not list, a commit, and a comment that may hide the new version.
        let new = pinned("acme/flows/.github/workflows/a.yml", "v1.3.0");
        let old = "acme/flows/.github/workflows/a.yml@v1.2.0";
        assert_eq!(keep(ci, old, &new), new);
        let new = pinned("acme/other", "v1.3.0");
        assert_eq!(keep(ci, "acme/other@v1.2.0", &new), new);
        let new = pinned("acme/scan", "v1.3.0");
        assert_eq!(keep(Path::new("action.yml"), "acme/scan@v1.2.0", &new), new);
        let new = pinned("acme/pinned", "v1.3.0");
        let old = format!("acme/pinned@{} # v1.2.0", "c".repeat(40));
        assert_eq!(keep(ci, &old, &new), new);
        let new = pinned("acme/vague", "v1");
        assert_eq!(keep(ci, "acme/vague@v1.2.0 # v1", &new), new);
        let new = pinned("acme/major", "v1");
        assert_eq!(keep(ci, "acme/major@v1 # v1", &new), new);
    }

    #[test]
    fn a_lockfile_that_cannot_be_read_keeps_no_tags() {
        for text in ["", "old", "a: [", "workflows: 1", "workflows: {a.yml: 1}"] {
            assert!(Locked::read(text).0.is_empty(), "{text}");
        }
    }

    #[test]
    fn a_fix_has_to_be_a_tag_the_project_takes() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, text: &str| {
            std::fs::write(dir.path().join(name), text).unwrap();
        };
        let allowed = |name: &str| {
            let tags = ["v1.1.0".to_string(), "1.1.0".to_string()];
            allowed_tags(Some(&dir.path().join(name)), tags).ok()
        };
        let both = Some(vec!["v1.1.0".to_string(), "1.1.0".to_string()]);
        let one = Some(vec!["v1.1.0".to_string()]);
        write("none.yaml", "rules: {}\n");
        write("empty.yaml", "");
        assert_eq!(allowed("none.yaml"), both);
        assert_eq!(allowed("empty.yaml"), both);
        write("line.yaml", "update:\n  include-tags: v1.0.*\n");
        assert_eq!(allowed("line.yaml"), Some(vec![]));
        write("list.yaml", "update:\n  include-tags: ['v{1,2}.*']\n");
        assert_eq!(allowed("list.yaml"), one);
        // The last file it extends wins, and the file itself over all of them.
        write(
            "extends.yaml",
            "extends: [list.yaml, line.yaml, none.yaml]\n",
        );
        assert_eq!(allowed("extends.yaml"), Some(vec![]));
        write(
            "own.yaml",
            "extends: [line.yaml]\nupdate:\n  include-tags: v1.*\n",
        );
        assert_eq!(allowed("own.yaml"), one);
        // Nothing says what one that cannot be read allows.
        write("broken.yaml", "extends: [missing.yaml]\n");
        assert_eq!(allowed("broken.yaml"), None);
        write("loop.yaml", "extends: [loop.yaml]\n");
        assert_eq!(allowed("loop.yaml"), None);
    }

    #[test]
    fn a_workflow_is_fixed_without_the_versions_that_have_an_advisory() {
        let vulnerable = [Vulnerable {
            name: "a/b".into(),
            version: "v1.0.0".into(),
            fix: Some("v1.0.1".into()),
        }];
        // An advisory came for v1.0.2 since, and v1.0.1 keeps an old one.
        let is_affected = |version: &str| matches!(version, "v1.0.0" | "v1.0.1" | "v1.0.2");
        let is_fixed = |steps: &str| {
            let text = format!("jobs:\n  test:\n    steps:\n{steps}");
            is_fixed_in("a/b", &vulnerable, is_affected, &text)
        };
        assert!(!is_fixed("      - uses: a/b@v1.0.2\n"));
        assert!(is_fixed("      - uses: a/b@v1.0.3\n"));
        assert!(!is_fixed(
            "      - uses: a/b@v1.0.1\n      - uses: a/b@v1.0.0\n"
        ));
        assert!(is_fixed(
            "      - uses: a/b@v1.0.1\n      - uses: a/c@v1.0.0\n"
        ));
        // It may have moved to another workflow.
        assert!(!is_fixed("      - uses: a/c@v1.0.0\n"));
        // GitHub ignores the case of a name.
        assert!(!is_fixed("      - uses: A/B@v1.0.0\n"));
        assert!(is_fixed("      - uses: A/B@v1.0.1\n"));
        // A commit is known by the version in its comment.
        let pinned = |version| format!("      - uses: a/b@{} # {version}\n", "a".repeat(40));
        assert!(!is_fixed(&pinned("v1.0.0")));
        assert!(is_fixed(&pinned("v1.0.1")));
        // But not without one, and a use in braces counts like any other.
        assert!(!is_fixed(&pinned("")));
        let fixed = "      - uses: a/b@v1.0.1\n";
        assert!(!is_fixed(&format!("{fixed}      - {{uses: a/b@v1.0.0}}\n")));
        assert!(is_fixed(&format!("{fixed}      - {{uses: a/b@v1.0.3}}\n")));
        assert!(!is_fixed("      - uses: [\n"));
    }
}
