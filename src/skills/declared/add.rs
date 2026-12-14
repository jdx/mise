//! `mise skills add`: turn a GitHub URL, or a repository and the paths in it,
//! into `[skills]` entries, once the skills they name have been fetched.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use eyre::{Report, Result, bail, ensure, eyre};
use indexmap::IndexMap;
use itertools::Itertools;
use jiff::Timestamp;
use mise_config::skills::{ROOT_PATH, SkillDecl, group_dir};
use mise_util::remote_source::RemoteSource;

use super::group::{holds_skill_md, skills_in};
use super::{Declaration, Fetched, Origin, Pin, fetch, is_shared, write_entries, writes};
use crate::config::config_file::mise_toml::MiseToml;
use crate::config::config_file::{self, ConfigFile};
use crate::config::{
    Config, Settings, global_config_path, is_global_config, is_override_config, is_system_config,
};
use crate::file::display_path;
use crate::lockfile::skills::LockedSkill;
use crate::lockfile::{self, Lockfile};
use crate::toolset::ToolSource;
use crate::ui::multi_progress_report::MultiProgressReport;
use crate::{file, github, http, versions_host};

/// What the command line asked to add.
#[derive(Debug)]
pub struct AddRequest<'a> {
    /// A GitHub URL, or `github:owner/repo`.
    pub source: &'a str,
    /// The skill directories in the repository, unless the URL names one.
    pub paths: &'a [String],
    /// The `ref` to write, over the one a URL carries.
    pub git_ref: Option<&'a str>,
    /// The name of the one skill being added, over its directory's.
    pub name: Option<&'a str>,
    /// Add every skill in the directories named, rather than the directories
    /// themselves.
    pub all: bool,
}

impl AddRequest<'_> {
    /// The names the skills would be added under, which with `all` are not
    /// known until the repository has been listed.
    pub fn names(&self) -> Result<Vec<String>> {
        if self.all {
            parse_location(self.source, self.paths)?;
            return Ok(vec![]);
        }
        // every way of reading a URL ends in the same directory
        let (_, candidates) = candidates(self)?;
        Ok(candidates[0].iter().map(|(name, _)| name.clone()).collect())
    }
}

/// Where to look for the skills.
#[derive(Debug, PartialEq, Eq)]
struct Location {
    /// The `source` the entries take.
    source: String,
    /// The `ref` a `git::` source carries.
    git_ref: Option<String>,
    /// Whether a `git::` source names a directory after `//`.
    names_dir: bool,
    skills: Skills,
}

#[derive(Debug, PartialEq, Eq)]
enum Skills {
    /// Directories given beside the repository.
    Paths(Vec<String>),
    /// What follows `tree/` or `blob/` in a URL: a ref and then a directory,
    /// with nothing to say where one ends if the ref has a `/`.
    Tree(Vec<String>),
}

/// One way to read what was asked for: the entries to add.
type Candidate = Vec<(String, SkillDecl)>;

fn parse_location(source: &str, paths: &[String]) -> Result<Location> {
    let expected = || {
        eyre!(
            "invalid skill source {source:?}: expected a GitHub URL such as \
             https://github.com/owner/repo/tree/main/skills/name, or github:owner/repo. A \
             GitHub Enterprise host has to be listed in `github.enterprise_hosts`"
        )
    };
    if source.starts_with("git::") {
        return parse_git_location(source, paths);
    }
    let (host, rest, is_url) = if let Some(rest) = source.strip_prefix("github:") {
        // no GitHub owner has a `.`, so a first part with one is a host
        match rest.split_once('/') {
            Some((host, rest)) if host.contains('.') => (Some(host), rest, false),
            _ => (None, rest, false),
        }
    } else {
        let (host, rest) = source
            .strip_prefix("https://")
            .and_then(|url| url.split_once('/'))
            .ok_or_else(expected)?;
        let public = ["github.com", "www.github.com"].contains(&host);
        let enterprise = Settings::get()
            .github
            .enterprise_hosts
            .iter()
            .any(|l| l.trim().trim_end_matches('.').eq_ignore_ascii_case(host));
        ensure!(public || enterprise, expected());
        // a query or an anchor says how the page is shown
        let rest = rest.split(['?', '#']).next().unwrap_or_default();
        ((!public).then_some(host), rest, true)
    };
    let mut segments = rest.trim_end_matches('/').split('/');
    let (Some(owner), Some(repo)) = (segments.next(), segments.next()) else {
        return Err(expected());
    };
    let repo = if is_url {
        repo.strip_suffix(".git").unwrap_or(repo)
    } else {
        repo
    };
    ensure!(!owner.is_empty() && !repo.is_empty(), expected());
    let repo = match host {
        Some(host) => format!("{host}/{owner}/{repo}"),
        None => format!("{owner}/{repo}"),
    };
    let skills = match segments.next() {
        // a repository alone is the skill at its root
        None if paths.is_empty() => Skills::Paths(vec![ROOT_PATH.to_string()]),
        None => {
            // an unset variable is not a request for the root, which `.` names
            ensure!(
                paths.iter().all(|p| !p.trim_end_matches('/').is_empty()),
                "an empty path names no skill directory; give `.` for the root of {repo}"
            );
            Skills::Paths(paths.iter().map(|p| skill_path(p).to_string()).collect())
        }
        Some(kind @ ("tree" | "blob")) if is_url => {
            ensure!(
                paths.is_empty(),
                "the URL already names a skill directory, so give no paths beside it"
            );
            let mut tail = segments
                .map(|s| Ok(urlencoding::decode(s)?.into_owned()))
                .collect::<Result<Vec<_>>>()?;
            if kind == "blob" {
                ensure!(
                    tail.pop().as_deref() == Some("SKILL.md"),
                    "{source} is a file; give the URL of a skill's directory or of its SKILL.md"
                );
            }
            Skills::Tree(tail)
        }
        Some(_) => return Err(expected()),
    };
    Ok(Location {
        source: format!("github:{repo}"),
        git_ref: None,
        names_dir: false,
        skills,
    })
}

/// `git::<url>[//directory][?ref=name]`, as a plugin source is written.
fn parse_git_location(source: &str, paths: &[String]) -> Result<Location> {
    let (url, git_ref) = RemoteSource::parse_git_repo(source)?;
    // the `//` of a scheme is not the one before a directory
    let start = url.find("://").map_or(0, |at| at + 3);
    let (url, dir) = match url[start..].find("//") {
        Some(at) => (&url[..start + at], Some(&url[start + at + 2..])),
        None => (url.as_str(), None),
    };
    let names_dir = dir.is_some();
    let skills = match dir {
        Some(dir) => {
            ensure!(
                paths.is_empty(),
                "the source already names a skill directory, so give no paths beside it"
            );
            Skills::Paths(vec![skill_path(dir).to_string()])
        }
        None if paths.is_empty() => Skills::Paths(vec![ROOT_PATH.to_string()]),
        None => {
            // an unset variable is not a request for the root, which `.` names
            ensure!(
                paths.iter().all(|p| !p.trim_end_matches('/').is_empty()),
                "an empty path names no skill directory; give `.` for the root of {url}"
            );
            Skills::Paths(paths.iter().map(|p| skill_path(p).to_string()).collect())
        }
    };
    Ok(Location {
        source: format!("git::{url}"),
        git_ref,
        names_dir,
        skills,
    })
}

/// The `ref` to write: the one given beside the source, or in it.
fn requested_ref(request: &AddRequest, location: &Location) -> Result<Option<String>> {
    let carried = location.git_ref.as_deref();
    ensure!(
        request.git_ref.is_none() || carried.is_none_or(|r| request.git_ref == Some(r)),
        "--ref is not the ref the source names"
    );
    Ok(request.git_ref.or(carried).map(str::to_string))
}

/// A skill's directory, however it was typed.
fn skill_path(path: &str) -> &str {
    let path = path.trim_end_matches('/');
    let path = match path {
        "SKILL.md" => "",
        _ => path.strip_suffix("/SKILL.md").unwrap_or(path),
    };
    if path.is_empty() { ROOT_PATH } else { path }
}

fn entry(
    source: &str,
    path: &str,
    git_ref: Option<&str>,
    name: Option<&str>,
) -> Result<(String, SkillDecl)> {
    // the skill at the root takes the repository's name
    let dir = match path {
        ROOT_PATH => {
            let repo = source.trim_end_matches('/');
            repo.strip_suffix(".git").unwrap_or(repo)
        }
        _ => path,
    };
    let name = name.unwrap_or_else(|| dir.rsplit(['/', ':']).next().unwrap_or(dir));
    ensure!(
        group_dir(path).is_none(),
        "{path:?} stands for several skills: add them with --all, or write the `path` in mise.toml to follow the directory"
    );
    // the default branch is what no `ref` means
    let git_ref = git_ref.filter(|r| *r != "HEAD");
    let decl = SkillDecl::new(name, source, path, git_ref)
        .map_err(|err| eyre!("cannot add skill {name:?}: {}", err.message()))?;
    Ok((name.to_string(), decl))
}

/// Every way to read `request`, the likeliest first. Only a URL has more than
/// one, as many as the places its ref could end.
fn candidates(request: &AddRequest) -> Result<(String, Vec<Candidate>)> {
    let location = parse_location(request.source, request.paths)?;
    let source = &location.source;
    let git_ref = requested_ref(request, &location)?;
    let git_ref = git_ref.as_deref();
    let one_name = |count: usize| {
        ensure!(
            request.name.is_none() || count == 1,
            "--name names one skill, and {count} paths were given"
        );
        Ok(())
    };
    let candidates = match &location.skills {
        Skills::Paths(paths) => {
            one_name(paths.len())?;
            let entries = paths
                .iter()
                .map(|path| entry(source, path, git_ref, request.name))
                .collect::<Result<Candidate>>()?;
            if let Some(name) = entries.iter().map(|(name, _)| name).duplicates().next() {
                bail!("two skills would be named {name}; add them one at a time with --name");
            }
            vec![entries]
        }
        Skills::Tree(tail) => {
            let splits = splits(tail, git_ref)?;
            let candidates = splits
                .map(|at| {
                    let (git_ref, path) = split_at(tail, at);
                    let path = path.unwrap_or_else(|| ROOT_PATH.to_string());
                    entry(source, &path, Some(&git_ref), request.name).map(|e| vec![e])
                })
                .collect::<Vec<_>>();
            // a split that cannot be written is only an error if no other can
            if candidates.iter().any(Result::is_ok) {
                candidates.into_iter().filter_map(Result::ok).collect()
            } else {
                candidates.into_iter().collect::<Result<Vec<_>>>()?
            }
        }
    };
    ensure!(
        !candidates.is_empty(),
        "{} names no skill directory; give the URL of the directory that holds SKILL.md",
        request.source
    );
    Ok((location.source, candidates))
}

/// Where the ref of a URL's `tail` could end, the likeliest first.
fn splits(tail: &[String], git_ref: Option<&str>) -> Result<std::ops::Range<usize>> {
    Ok(match git_ref {
        Some(git_ref) => {
            // by what the segments spell, as one may hold an encoded `/`
            let at = (1..=tail.len())
                .find(|at| tail[..*at].join("/") == git_ref)
                .ok_or_else(|| {
                    eyre!("--ref {git_ref} is not the ref the URL names a skill directory under")
                })?;
            at..at + 1
        }
        // a commit has no `/` to be mistaken about
        None if tail.first().is_some_and(|s| github::is_full_commit_sha(s)) => 1..2,
        // The root only when the URL names nothing past a ref: every
        // reading of one URL must give the skill the same name, which
        // picks the config file before the repository says which
        // reading holds the skill. `--ref` names the root of a ref
        // that holds a `/`.
        None if tail.len() == 1 => 1..2,
        None => 1..tail.len(),
    })
}

/// The ref and the directory of a URL's `tail`, the ref ending at `at`.
fn split_at(tail: &[String], at: usize) -> (String, Option<String>) {
    // a blob URL has had its SKILL.md taken off already
    let path = tail[at..].join("/");
    (tail[..at].join("/"), (!path.is_empty()).then_some(path))
}

/// The directory `--all` looks in when none is named.
const DEFAULT_DIR: &str = "skills";

/// One way to read where `--all` is to look.
#[derive(Debug, PartialEq, Eq)]
struct Search {
    git_ref: Option<String>,
    dirs: Vec<String>,
    /// No directory was named, so the whole repository is searched if
    /// [`DEFAULT_DIR`] holds no skill.
    anywhere: bool,
}

/// Every way to read `request` with `all`, the likeliest first.
fn searches(request: &AddRequest) -> Result<(String, Vec<Search>)> {
    ensure!(
        request.name.is_none(),
        "--name names one skill, and --all adds each under its directory's name"
    );
    let location = parse_location(request.source, request.paths)?;
    let git_ref = requested_ref(request, &location)?;
    let searches = match location.skills {
        // `parse_location` reads no paths as the root, which is not a request
        // to search it
        Skills::Paths(paths) => vec![Search {
            git_ref: git_ref.clone(),
            dirs: match request.paths {
                [] if !location.names_dir => vec![DEFAULT_DIR.to_string()],
                _ => paths,
            },
            // a directory the source names is the only place to look
            anywhere: request.paths.is_empty() && !location.names_dir,
        }],
        Skills::Tree(tail) => splits(&tail, git_ref.as_deref())?
            .map(|at| {
                let (git_ref, dir) = split_at(&tail, at);
                Search {
                    git_ref: Some(git_ref),
                    anywhere: dir.is_none(),
                    dirs: vec![dir.unwrap_or_else(|| DEFAULT_DIR.to_string())],
                }
            })
            .collect(),
    };
    ensure!(
        !searches.is_empty(),
        "{} names no ref to search",
        request.source
    );
    Ok((location.source, searches))
}

/// The skills `--all` finds in `dir`, or why there are none to add.
async fn search_dir(
    origin: &Origin,
    commit: &str,
    dir: &str,
) -> Result<Result<Vec<String>, NoSkills>> {
    let none = |why, is_skill| Ok(Err(NoSkills { why, is_skill }));
    let found = match skills_in(origin, commit, dir).await {
        Ok(found) => found,
        Err(err) if is_not_found(&err) => return none(format!("{dir}: {err:#}"), false),
        Err(err) => return Err(err),
    };
    match (found.paths.is_empty(), found.is_skill) {
        (false, _) => Ok(Ok(found.paths)),
        (true, true) => none(
            format!("{dir} is a skill itself, so add it without --all"),
            true,
        ),
        (true, false) => none(format!("{dir} holds no directory with a SKILL.md"), false),
    }
}

/// Why a directory `--all` searched has no skills to add.
struct NoSkills {
    why: String,
    /// It is a skill itself, which is added by its own path.
    is_skill: bool,
}

/// The skills of each of `dirs`, or why one of them holds none.
async fn skills_in_each(
    origin: &Origin,
    commit: &str,
    dirs: &[String],
) -> Result<Result<Vec<String>, NoSkills>> {
    let mut found = vec![];
    for dir in dirs {
        match search_dir(origin, commit, dir).await? {
            Ok(skills) => found.extend(skills),
            Err(why) => return Ok(Err(why)),
        }
    }
    Ok(Ok(found))
}

/// The skill directories among `files`, the paths of a repository's files, and
/// whether its root is a skill. A directory inside a skill is part of that
/// skill, and one under a directory whose name starts with a `.` is taken to
/// be for work on the repository itself, so neither is listed.
fn skill_dirs(files: &[String]) -> (Vec<String>, bool) {
    let found: HashSet<&str> = files
        .iter()
        .filter_map(|file| file.strip_suffix("/SKILL.md"))
        .collect();
    let inside_a_skill = |dir: &str| {
        dir.match_indices('/')
            .any(|(at, _)| found.contains(&dir[..at]))
    };
    let dirs = found
        .iter()
        .filter(|dir| dir.split('/').all(|part| !part.starts_with('.')))
        .filter(|dir| !inside_a_skill(dir))
        .map(|dir| dir.to_string())
        .sorted()
        .collect();
    (dirs, files.iter().any(|file| file == "SKILL.md"))
}

/// Whether `[skills]` can hold the skill in `dir`, under its directory's name.
fn addable(source: &str, dir: &str, git_ref: Option<&str>) -> bool {
    dir.split('/').all(file::is_plain_file_name) && entry(source, dir, git_ref, None).is_ok()
}

/// Every skill of the repository, wherever it is, or why there is none to add.
async fn skills_anywhere(
    origin: &Origin,
    commit: &str,
    writable: impl Fn(&str) -> bool,
) -> Result<Result<Vec<String>, String>> {
    let repo = origin.repo();
    let (mut dirs, root) = skill_dirs(&origin.list_files(commit).await?);
    // one that `[skills]` cannot hold does not keep the rest from being added
    dirs.retain(|dir| {
        let writable = writable(dir);
        if !writable {
            warn!("left out {dir}: `[skills]` cannot hold its path or its name");
        }
        writable
    });
    if let Some((name, paths)) = dirs
        .iter()
        .into_group_map_by(|dir| dir.rsplit('/').next().unwrap_or(dir))
        .into_iter()
        .sorted()
        .find(|(_, paths)| paths.len() > 1)
    {
        bail!(
            "{repo} has more than one skill named {name}: {}. Name the directory to search, or \
             add one of them on its own with --name",
            paths.iter().join(", ")
        );
    }
    Ok(match (dirs.is_empty(), root) {
        (false, _) => Ok(dirs),
        (true, true) => Err("its root is a skill itself, so add it without --all".to_string()),
        (true, false) => Err("no directory in it holds a SKILL.md".to_string()),
    })
}

/// Where the skills of a repository are, to say when its root was asked for
/// and is not one. `None` if the root is a skill, or if that cannot be found
/// out: this is only told beside the error that was already there.
async fn skills_elsewhere(
    config: &Config,
    path: &Path,
    (name, decl): &(String, SkillDecl),
    cutoff: Option<Timestamp>,
) -> Option<Vec<String>> {
    let declaration = Declaration::new(config, path, name.clone(), decl.clone());
    let pin = match declaration.known() {
        Some(pin) => pin,
        None => declaration.resolve(cutoff, None, None).await.ok()?,
    };
    let files = declaration
        .origin()
        .ok()?
        .list_files(&pin.commit)
        .await
        .ok()?;
    let (mut dirs, root) = skill_dirs(&files);
    // only what naming it would add
    dirs.retain(|dir| addable(&decl.source, dir, decl.git_ref.as_deref()));
    (!root && !dirs.is_empty()).then_some(dirs)
}

/// The skills `--all` found, and the one commit they were listed at.
struct Discovered {
    source: String,
    entries: Candidate,
    pin: Pin,
}

async fn discover(
    config: &Config,
    path: &Path,
    request: &AddRequest<'_>,
    cutoff: Option<Timestamp>,
) -> Result<Discovered> {
    let (source, searches) = searches(request)?;
    let mut missing = vec![];
    for search in searches {
        let git_ref = search.git_ref.as_deref().filter(|r| *r != "HEAD");
        // an entry for the root stands for the repository while its ref is
        // resolved, which checks the ref as writing it would
        let (name, decl) = entry(&source, ROOT_PATH, git_ref, Some("all"))?;
        let declaration = Declaration::new(config, path, name, decl);
        let pin = match declaration.resolve(cutoff, None, None).await {
            Ok(pin) => pin,
            Err(err) if is_not_found(&err) => {
                missing.push(format!("{err:#}"));
                continue;
            }
            Err(err) => return Err(err),
        };
        let origin = declaration.origin()?;
        let found = match skills_in_each(&origin, &pin.commit, &search.dirs).await? {
            Ok(found) => Ok(found),
            // a `skills` that is one skill is still not what `--all` adds
            Err(none) if search.anywhere && !none.is_skill => {
                debug!("{}, so searching all of {source}", none.why);
                let writable = |dir: &str| addable(&source, dir, git_ref);
                skills_anywhere(&origin, &pin.commit, writable).await?
            }
            Err(none) => Err(none.why),
        };
        let found = match found {
            Ok(found) => found,
            Err(why) => {
                missing.push(why);
                continue;
            }
        };
        let entries = found
            .iter()
            .map(|skill| entry(&source, skill, git_ref, None))
            .collect::<Result<Candidate>>()?;
        return Ok(Discovered {
            source,
            entries,
            pin,
        });
    }
    bail!("no skill found in {source}:\n{}", missing.join("\n"))
}

/// The names `[skills]` already declares for the config file at `path`: its own
/// and, for a global one, those of the user's other global files. An override
/// file is there to replace what this one says, so its names do not count.
async fn declared_names(config: &Config, path: &Path) -> Result<HashSet<String>> {
    let mut names = HashSet::new();
    // the target is read from disk, as it may have changed since it was loaded
    let other = |p: &Path| !is_override_config(p) && !file::same_file(p, path);
    // a file that shares the lockfile, such as one in `conf.d`, has its pins
    // in the same entries
    if let Some((lockfile, _)) =
        lockfile::lockfile_path_for_tool_source(config, &ToolSource::MiseToml(path.to_path_buf()))
    {
        names.extend(
            config
                .config_files
                .iter()
                .filter(|(p, _)| other(p) && writes(config, p, &lockfile))
                .map(|(p, _)| skill_names_on_disk(p))
                .flatten_ok()
                .collect::<Result<Vec<_>>>()?,
        );
    }
    // whatever its name, the target is written as TOML
    if path.exists() {
        names.extend(MiseToml::from_file(path)?.skills_config().into_keys());
    }
    // a global file that is still to be made is not listed as one yet
    if is_global_config(path) || file::same_file(path, &global_config_path()) {
        names.extend(
            config
                .config_files
                .iter()
                .filter(|(p, _)| other(p) && is_global_config(p) && !is_system_config(p))
                .map(|(p, _)| skill_names_on_disk(p))
                .flatten_ok()
                .collect::<Result<Vec<_>>>()?,
        );
    }
    Ok(names)
}

/// The names `[skills]` declares in the file at `path` as it is now, which
/// may no longer be as it was loaded. Only a TOML config holds any.
fn skill_names_on_disk(path: &Path) -> Result<Vec<String>> {
    let toml = config_file::is_mise_toml_filename(path)
        || path.extension().is_some_and(|ext| ext == "toml");
    if !toml || !path.exists() {
        return Ok(vec![]);
    }
    let cf = MiseToml::from_file(path)?;
    Ok(cf.skills_config().into_keys().collect())
}

/// Whether an override file declares `name`, and so may be what holds its lock
/// entry.
fn overridden(config: &Config, name: &str) -> bool {
    config
        .config_files
        .iter()
        .any(|(path, cf)| is_override_config(path) && cf.skills_config().contains_key(name))
}

/// Refuse what could not be installed once written.
fn check_policy(config: &Config, declaration: &Declaration) -> Result<()> {
    let name = &declaration.name;
    if Settings::get().paranoid.config() && declaration.pins_a_name() {
        bail!(
            "paranoid mode binds trust to content, so skill {name} needs --ref set to a full commit SHA"
        );
    }
    if declaration.held_by_locked_mode() {
        bail!("`locked` is on, so skill {name} cannot be added");
    }
    if declaration.in_locked_root {
        let Some(lockfile) = declaration.maintained_lockfile(config) else {
            bail!(
                "`tool_config.locked` needs a lock entry for skill {name}, and there is no \
                 lockfile to keep one in. Run `mise lock` first"
            );
        };
        ensure!(
            !lockfile.exists() || Lockfile::read(lockfile)?.can_record_skills(),
            "`tool_config.locked` needs a lock entry for skill {name}, and {} cannot record \
             skills in its revision. Run `mise lock --upgrade` first",
            display_path(lockfile)
        );
    }
    Ok(())
}

/// Whether `err` says that what was asked for is not there.
pub(super) fn is_not_found(err: &Report) -> bool {
    // their messages hold names, which may read as a status
    if err.downcast_ref::<super::group::ChildListing>().is_some()
        || err.downcast_ref::<super::group::Truncated>().is_some()
    {
        return false;
    }
    versions_host::is_not_found(err)
        || err.downcast_ref::<super::git::NotFound>().is_some()
        // GitHub answers 422 for a ref that names no commit
        || matches!(http::error_code(err), Some(404 | 422))
        // mise-versions answers 404 for a file, GitHub with the file
        || github::is_not_a_directory(err)
}

/// Why `candidate` is not what the repository holds, or `None` if its ref
/// names a commit with each of its skills. Nothing is fetched or kept. A
/// failure to find out is an error, so that it is never taken for an answer.
async fn missing_from(
    config: &Config,
    path: &Path,
    candidate: &Candidate,
    cutoff: Option<Timestamp>,
) -> Result<Option<String>> {
    for (name, decl) in candidate {
        let declaration = Declaration::new(config, path, name.clone(), decl.clone());
        check_policy(config, &declaration)?;
        let origin = declaration.origin()?;
        let dir = declaration.path();
        let shown = match dir.as_str() {
            ROOT_PATH => "the root",
            dir => dir,
        };
        let git_ref = declaration.decl.git_ref.as_deref().unwrap_or("HEAD");
        let found = async {
            let pin = match declaration.known() {
                Some(pin) => pin,
                None => declaration.resolve(cutoff, None, None).await?,
            };
            let commit = pin.commit;
            origin.list_dir(&commit, &dir).await
        }
        .await;
        match found {
            Ok(listing) => {
                if !holds_skill_md(&listing) {
                    return Ok(Some(format!("{shown} at {git_ref} holds no SKILL.md")));
                }
            }
            Err(err) if is_not_found(&err) => {
                return Ok(Some(format!("{shown} at {git_ref}: {err:#}")));
            }
            Err(err) => return Err(err),
        }
    }
    Ok(None)
}

/// The candidate the repository holds. The only reading of a request is taken
/// as it is, and fetching it says what is wrong with it, except in a dry run,
/// which fetches nothing.
async fn select(
    config: &Config,
    path: &Path,
    mut candidates: Vec<Candidate>,
    cutoff: Option<Timestamp>,
    dry_run: bool,
) -> Result<Candidate> {
    if candidates.len() == 1 && !dry_run {
        return Ok(candidates.remove(0));
    }
    let mut missing = vec![];
    for candidate in candidates {
        match missing_from(config, path, &candidate, cutoff).await? {
            None => return Ok(candidate),
            Some(why) => missing.push(why),
        }
    }
    Err(NoSkillFound(missing.join("\n")).into())
}

/// No reading of what was asked for names a skill of the repository.
#[derive(Debug, thiserror::Error)]
#[error("no skill found:\n{0}")]
struct NoSkillFound(String);

/// Fetch the skills of `entries` into the store.
async fn fetch_all(
    config: &Config,
    path: &Path,
    entries: &Candidate,
    cutoff: Option<Timestamp>,
    listed: Option<&Pin>,
) -> Result<Vec<Fetched>> {
    let mut fetched = vec![];
    for (name, decl) in entries {
        let declaration = Declaration::new(config, path, name.clone(), decl.clone());
        check_policy(config, &declaration)?;
        // `--all` takes every skill from the commit it listed, which also saves
        // resolving the ref once for each. What a lockfile still holds of a
        // name that is no longer declared gives way to it.
        let locked = declaration.locked.as_ref().filter(|locked| {
            listed.is_none_or(|pin| pin.commit.eq_ignore_ascii_case(&locked.commit))
        });
        let expected = locked.map(|l| l.checksum.as_str());
        let pr = MultiProgressReport::get().add(&format!("skill {name}"));
        let pin = listed.cloned().or_else(|| declaration.known());
        let skill = fetch(&declaration, pin, cutoff, expected, pr.as_ref())
            .await
            .inspect_err(|_| pr.finish_with_message("not fetched".into()))?;
        pr.finish_with_message(format!("fetched {}", skill.pin.label()));
        fetched.push(skill);
    }
    Ok(fetched)
}

/// Add the skills `request` names to the config file at `path`. Each is fetched
/// first, so one that is not there leaves the file as it was.
pub async fn add_declared(
    config: &Arc<Config>,
    path: &Path,
    request: AddRequest<'_>,
    cutoff: Option<Timestamp>,
    dry_run: bool,
) -> Result<Vec<String>> {
    let settings = Settings::get();
    settings.ensure_experimental(mise_config::experimental::SKILLS.what)?;
    ensure!(
        settings.skills.fetch,
        "skills.fetch is off, so mise cannot check that the skill is there"
    );
    config_file::ensure_writable_as_toml(path).await?;
    // refused before anything is fetched, and checked again by the save
    if !dry_run {
        config_file::symlink_check_before_write(path)?;
    }
    let mut root = None;
    let (repo, entries, listed) = if request.all {
        let Discovered {
            source: repo,
            mut entries,
            pin,
        } = discover(config, path, &request, cutoff).await?;
        // left as they are, with whatever `ref` or `patches` they carry
        let declared = declared_names(config, path).await?;
        let skipped = entries
            .iter()
            .filter(|(name, _)| declared.contains(name))
            .map(|(name, _)| name.as_str())
            .join(", ");
        if !skipped.is_empty() {
            info!("already declared, so left as they are: {skipped}");
        }
        entries.retain(|(name, _)| !declared.contains(name));
        // Another project of a monorepo may be using a pin in the lockfile
        // they share, which `--all` therefore never moves.
        entries.retain(|(name, decl)| {
            let declaration = Declaration::new(config, path, name.clone(), decl.clone());
            let Some(lockfile) = declaration.maintained_lockfile(config) else {
                return true;
            };
            let elsewhere = declaration
                .locked
                .as_ref()
                .is_some_and(|l| !l.commit.eq_ignore_ascii_case(&pin.commit));
            if elsewhere && (is_shared(config, lockfile) || overridden(config, name)) {
                warn!(
                    "left out skill {name}: {} locks it to another commit. If no project declares it any more, `mise lock` drops that entry",
                    display_path(lockfile)
                );
                return false;
            }
            true
        });
        if let Some(name) = entries.iter().map(|(name, _)| name).duplicates().next() {
            bail!("two skills would be named {name}; add one of them on its own with --name");
        }
        if dry_run {
            for (name, decl) in &entries {
                check_policy(
                    config,
                    &Declaration::new(config, path, name.clone(), decl.clone()),
                )?;
            }
        }
        (repo, entries, Some(pin))
    } else {
        let (repo, candidates) = candidates(&request)?;
        // the repository alone was asked for, which is the skill at its root
        root = candidates
            .first()
            .and_then(|entries| entries.iter().exactly_one().ok())
            .filter(|(name, decl)| decl.path_for(name) == ROOT_PATH)
            .cloned();
        let entries = match select(config, path, candidates, cutoff, dry_run).await {
            Ok(entries) => entries,
            Err(err) => return Err(not_at_root(config, path, &repo, root, cutoff, err).await),
        };
        (repo, entries, None)
    };
    let names = entries.iter().map(|(name, _)| name.clone()).collect_vec();
    if entries.is_empty() {
        return Ok(names);
    }
    if dry_run {
        for (name, decl) in &entries {
            miseprintln!(
                "Would add skill {name} to {}: source = \"{}\", path = \"{}\"{}",
                display_path(path),
                decl.source,
                decl.path_for(name),
                decl.git_ref
                    .as_ref()
                    .map(|r| format!(", ref = \"{r}\""))
                    .unwrap_or_default()
            );
        }
        return Ok(names);
    }
    let fetched = match fetch_all(config, path, &entries, cutoff, listed.as_ref()).await {
        Ok(fetched) => fetched,
        Err(err) => return Err(not_at_root(config, path, &repo, root, cutoff, err).await),
    };
    // Re-read under the lock, as fetching leaves time for another write, and
    // held until the pins are written: another run replacing an entry in
    // between would have its pin replaced by ours.
    let (_lock, _) = config_file::lock_and_parse_or_init(path).await?;
    let mut cf = if path.exists() {
        MiseToml::from_file(path)?
    } else {
        MiseToml::init(path)
    };
    let mut added = entries.into_iter().zip(fetched).collect_vec();
    // another run may have declared one of them while they were fetched
    if request.all {
        let declared = declared_names(config, path).await?;
        added.retain(|((name, _), _)| !declared.contains(name));
    }
    let names = added
        .iter()
        .map(|((name, _), _)| name.clone())
        .collect_vec();
    if added.is_empty() {
        return Ok(names);
    }
    // where the save goes, which for a linked config is not `path` itself
    let destination = config_file::checked_write_destination(path)?;
    let before = destination
        .exists()
        .then(|| file::read_to_string(&destination))
        .transpose()?;
    for ((name, decl), _) in &added {
        cf.set_skill(name, decl)?;
    }
    // what the save writes, taken first so that no step after it can fail
    // before the lock
    let saved = cf.dump()?;
    cf.save()?;
    let recorded = record_added(path, &added, listed.as_ref(), request.all).await;
    if let Err(err) = recorded {
        // declared and not locked, `--all` would pass these over when run again
        if request.all
            && let Err(restore) = restore_config(path, &destination, &saved, before.as_deref())
        {
            warn!(
                "left the new skills in {}, so run `mise lock` to lock them: {restore:#}",
                display_path(path)
            );
        }
        return Err(err);
    }
    Ok(names)
}

/// `err`, which kept a skill of `repo` from being added, with where the skills
/// of the repository are if it was `root` that was asked for and they are not
/// there.
async fn not_at_root(
    config: &Config,
    path: &Path,
    repo: &str,
    root: Option<(String, SkillDecl)>,
    cutoff: Option<Timestamp>,
    err: Report,
) -> Report {
    // only where that is what went wrong: a skill that policy refuses, or that
    // could not be fetched, is not helped by another path
    let not_a_skill = err.downcast_ref::<crate::packslip::NoSkillMd>().is_some()
        || err.downcast_ref::<NoSkillFound>().is_some();
    let repo = repo
        .strip_prefix("github:")
        .or_else(|| repo.strip_prefix("git::"))
        .unwrap_or(repo);
    let elsewhere = match &root {
        Some(root) if not_a_skill => skills_elsewhere(config, path, root, cutoff).await,
        _ => None,
    };
    match (elsewhere, &root) {
        (Some(dirs), Some((_, decl))) => err.wrap_err(format!(
            "{repo} has no skill at its root. Its skills are in {}. Add them with: {}",
            dirs.join(", "),
            add_command(decl, &dirs)
        )),
        _ => err.wrap_err(format!("could not add a skill from {repo}")),
    }
}

/// The command that adds the skills in `dirs` of the repository `root` names.
/// The repository is written as `[skills]` holds it, which takes paths beside
/// it where a URL of the repository's page does not.
fn add_command(root: &SkillDecl, dirs: &[String]) -> String {
    let mut args = vec!["mise".to_string(), "skills".into(), "add".into()];
    if let Some(git_ref) = &root.git_ref {
        args.extend(["--ref".to_string(), git_ref.clone()]);
    }
    args.push(root.source.clone());
    // a path that starts with a `-` is not an option
    if dirs.iter().any(|dir| dir.starts_with('-')) {
        args.push("--".into());
    }
    args.extend(dirs.iter().map(|dir| as_argument(dir)));
    shell_words::join(args)
}

/// The skill directory `dir` as a path to give on the command line, where one
/// that ends in `SKILL.md` is read as the file of the directory above it.
fn as_argument(dir: &str) -> String {
    match skill_path(dir) == dir {
        true => dir.to_string(),
        false => format!("{dir}/SKILL.md"),
    }
}

/// Put the config file back as it was before the save, which wrote to
/// `destination` what is now `saved`: with `before`, or not there at all.
fn restore_config(
    path: &Path,
    destination: &Path,
    saved: &str,
    before: Option<&str>,
) -> Result<()> {
    // the checkout may have changed since, so where the file leads is checked
    // again, as for the save
    ensure!(
        config_file::checked_write_destination(path)? == destination,
        "it now leads somewhere else"
    );
    // an editor does not take the config lock
    ensure!(
        file::read_to_string(destination)? == saved,
        "it has been edited since"
    );
    match before {
        Some(before) => file::write_atomic(destination, before),
        None => file::remove_file(destination),
    }
}

/// Remember and lock the skills just written to the config file at `path`.
async fn record_added(
    path: &Path,
    added: &[((String, SkillDecl), Fetched)],
    listed: Option<&Pin>,
    all: bool,
) -> Result<()> {
    let config = Config::reset().await?;
    // one update of each lockfile, so that it takes all of them or none
    let mut locks: IndexMap<PathBuf, Vec<(&str, LockedSkill)>> = IndexMap::new();
    for ((name, decl), fetched) in added {
        let declaration = Declaration::new(&config, path, name.clone(), decl.clone());
        if listed.is_some() {
            declaration.remember(&fetched.pin, true)?;
        }
        if let Some(lockfile) = declaration.maintained_lockfile(&config) {
            locks
                .entry(lockfile.to_path_buf())
                .or_default()
                .push((name, declaration.lock_entry(fetched)));
        }
    }
    for (lockfile, entries) in locks {
        // only a lockfile of this project alone has a leftover replaced
        let keep_pins = !all || is_shared(&config, &lockfile);
        write_entries(&config, &lockfile, entries, keep_pins)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(source: &str, paths: &[&str], git_ref: Option<&str>) -> Result<Vec<Candidate>> {
        let paths = paths.iter().map(|p| p.to_string()).collect::<Vec<_>>();
        let request = AddRequest {
            source,
            paths: &paths,
            git_ref,
            name: None,
            all: false,
        };
        Ok(candidates(&request)?.1)
    }

    fn written(candidate: &Candidate) -> Vec<(&str, String, Option<&str>)> {
        candidate
            .iter()
            .map(|(name, decl)| (name.as_str(), decl.path_for(name), decl.git_ref.as_deref()))
            .collect()
    }

    #[test]
    fn a_tree_url_may_end_its_ref_at_any_slash() {
        let found = read("https://github.com/o/r/tree/release/1.x/pdf", &[], None).unwrap();
        assert_eq!(
            found.iter().map(written).collect::<Vec<_>>(),
            vec![
                vec![("pdf", "1.x/pdf".to_string(), Some("release"))],
                vec![("pdf", "pdf".to_string(), Some("release/1.x"))],
            ]
        );
        let found = read(
            "https://github.com/o/r/tree/release/1.x/pdf",
            &[],
            Some("release/1.x"),
        )
        .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0][0].1.git_ref.as_deref(), Some("release/1.x"));
    }

    #[test]
    fn a_ref_may_be_encoded_in_the_url() {
        let url = "https://github.com/o/r/tree/release%2F1.x/skills/pdf";
        let found = read(url, &[], Some("release/1.x")).unwrap();
        assert_eq!(
            written(&found[0]),
            vec![("pdf", "skills/pdf".to_string(), Some("release/1.x"))]
        );
    }

    #[test]
    fn a_url_of_skill_md_names_its_directory() {
        let sha = "0fcd81954543cce79e4777fda01ad3d32872efcf";
        let url = format!("https://github.com/o/r/blob/{sha}/skills/pdf/SKILL.md?plain=1");
        let found = read(&url, &[], None).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(
            written(&found[0]),
            vec![("pdf", "skills/pdf".to_string(), Some(sha))]
        );
        assert_eq!(found[0][0].1.source, "github:o/r");
        assert_eq!(found[0][0].1.path, None);
    }

    #[test]
    fn a_skill_may_be_the_root_of_its_repository() {
        let sha = "0fcd81954543cce79e4777fda01ad3d32872efcf";
        for (source, paths, git_ref) in [
            ("github:o/my-skill", &[][..], None),
            ("https://github.com/o/my-skill", &[], None),
            ("https://github.com/o/my-skill.git/", &[], None),
            ("github:o/my-skill", &["."], None),
            ("github:o/my-skill", &["./"], None),
            ("github:o/my-skill", &["SKILL.md"], None),
            ("https://github.com/o/my-skill/tree/main", &[], Some("main")),
            (
                &format!("https://github.com/o/my-skill/blob/{sha}/SKILL.md"),
                &[],
                Some(sha),
            ),
        ] {
            let found = read(source, paths, None).unwrap();
            assert_eq!(
                written(&found[0]),
                vec![("my-skill", ".".to_string(), git_ref)],
                "{source} {paths:?}"
            );
            assert_eq!(found[0][0].1.path.as_deref(), Some("."));
        }
        // a ref with a `/` is read as one without the root, unless `--ref` says
        let found = read("https://github.com/o/r/tree/release/1.x", &[], None).unwrap();
        assert_eq!(
            found.iter().map(written).collect::<Vec<_>>(),
            vec![vec![("1.x", "1.x".to_string(), Some("release"))]]
        );
        let found = read(
            "https://github.com/o/r/tree/release/1.x",
            &[],
            Some("release/1.x"),
        )
        .unwrap();
        assert_eq!(
            written(&found[0]),
            vec![("r", ".".to_string(), Some("release/1.x"))]
        );
    }

    #[test]
    fn a_directory_called_skill_md_is_kept() {
        let found = read(
            "https://github.com/o/r/blob/main/SKILL.md/SKILL.md",
            &[],
            None,
        )
        .unwrap();
        assert_eq!(
            written(&found[0]),
            vec![("SKILL.md", "SKILL.md".to_string(), Some("main"))]
        );
    }

    #[test]
    fn every_reading_of_a_url_has_the_same_names() {
        for url in [
            "https://github.com/o/r/tree/main",
            "https://github.com/o/r/tree/release/1.x",
            "https://github.com/o/r/tree/a/b/c/d",
            "https://github.com/o/r/blob/a/b/c/SKILL.md",
        ] {
            let found = read(url, &[], None).unwrap();
            let names = |c: &Candidate| c.iter().map(|(name, _)| name.clone()).collect_vec();
            assert!(
                found.iter().all(|c| names(c) == names(&found[0])),
                "{url}: {:?}",
                found.iter().map(written).collect_vec()
            );
        }
    }

    #[test]
    fn a_repository_takes_several_paths() {
        for source in ["github:o/r", "https://github.com/o/r.git/"] {
            let found = read(source, &["skills/a/", "x/b/SKILL.md"], None).unwrap();
            assert_eq!(
                written(&found[0]),
                vec![
                    ("a", "skills/a".to_string(), None),
                    ("b", "x/b".to_string(), None)
                ]
            );
        }
    }

    #[test]
    fn all_searches_the_skills_directory_unless_one_is_named() {
        let search = |source: &str, paths: &[&str]| {
            let paths = paths.iter().map(|p| p.to_string()).collect::<Vec<_>>();
            let request = AddRequest {
                source,
                paths: &paths,
                git_ref: None,
                name: None,
                all: true,
            };
            searches(&request)
                .unwrap()
                .1
                .into_iter()
                .map(|s| {
                    let dirs = s.dirs.join(" ");
                    let dirs = match s.anywhere {
                        true => format!("{dirs}, then anywhere"),
                        false => dirs,
                    };
                    (s.git_ref, dirs)
                })
                .collect::<Vec<_>>()
        };
        for source in ["github:o/r", "https://github.com/o/r"] {
            assert_eq!(
                search(source, &[]),
                vec![(None, "skills, then anywhere".to_string())]
            );
        }
        assert_eq!(search("github:o/r", &["."]), vec![(None, ".".to_string())]);
        assert_eq!(
            search("git::git@host:r//custom", &[]),
            vec![(None, "custom".to_string())]
        );
        assert_eq!(
            search("git::git@host:r", &[]),
            vec![(None, "skills, then anywhere".to_string())]
        );
        assert_eq!(
            search("github:o/r", &["a/", "b"]),
            vec![(None, "a b".to_string())]
        );
        assert_eq!(
            search("https://github.com/o/r/tree/main", &[]),
            vec![(
                Some("main".to_string()),
                "skills, then anywhere".to_string()
            )]
        );
        assert_eq!(
            search("https://github.com/o/r/tree/release/1.x/s", &[]),
            vec![
                (Some("release".to_string()), "1.x/s".to_string()),
                (Some("release/1.x".to_string()), "s".to_string()),
            ]
        );
    }

    #[test]
    fn skills_are_found_wherever_a_repository_keeps_them() {
        let dirs = |files: &[&str]| {
            let files = files.iter().map(|f| f.to_string()).collect::<Vec<_>>();
            skill_dirs(&files)
        };
        let (found, root) = dirs(&[
            "README.md",
            "ark/type/skills/arktype/SKILL.md",
            "ark/type/skills/arktype/references/a.md",
            // part of the skill above
            "ark/type/skills/arktype/examples/inner/SKILL.md",
            // beside it, with a name that sorts between the two
            "ark/type/skills/arktype-extra/SKILL.md",
            // for work on the repository
            ".agents/skills/release/SKILL.md",
            "docs/.hidden/SKILL.md",
            // not a skill's own file
            "docs/NOT-SKILL.md",
            "docs/SKILL.md.txt",
        ]);
        assert_eq!(
            found,
            vec!["ark/type/skills/arktype", "ark/type/skills/arktype-extra"]
        );
        assert!(!root);
        // the root is not what `--all` adds, and the rest is not inside it
        let (found, root) = dirs(&["SKILL.md", "more/other/SKILL.md"]);
        assert_eq!(found, vec!["more/other"]);
        assert!(root);
        // what `[skills]` cannot hold is found, and left out with a warning
        assert!(addable("github:o/r", "pkg/deep", None));
        assert!(!addable("github:o/r", "pkg/a:b", None));
        // a directory called SKILL.md is named by the file in it
        assert_eq!(as_argument("pkg/deep"), "pkg/deep");
        assert_eq!(as_argument("pkg/SKILL.md"), "pkg/SKILL.md/SKILL.md");
        assert_eq!(skill_path(&as_argument("pkg/SKILL.md")), "pkg/SKILL.md");
        let command = |source: &str, git_ref, dirs: &[&str]| {
            let (_, root) = entry(source, ROOT_PATH, git_ref, None).unwrap();
            let dirs = dirs.iter().map(|d| d.to_string()).collect::<Vec<_>>();
            add_command(&root, &dirs)
        };
        assert_eq!(
            command("github:o/r", Some("v1"), &["pkg/my skill", "pkg/SKILL.md"]),
            "mise skills add --ref v1 github:o/r 'pkg/my skill' pkg/SKILL.md/SKILL.md"
        );
        assert_eq!(
            command("git::ssh://git@host/o/r.git", None, &["-pkg/deep"]),
            "mise skills add git::ssh://git@host/o/r.git -- -pkg/deep"
        );
        assert!(!addable("github:o/r", "pkg/a\\b", None));
    }

    #[test]
    fn a_git_source_may_carry_its_directory_and_ref() {
        let found = read(
            "git::ssh://git@host/org/repo.git//skills/pdf?ref=v1",
            &[],
            None,
        )
        .unwrap();
        assert_eq!(found[0][0].1.source, "git::ssh://git@host/org/repo.git");
        assert_eq!(
            written(&found[0]),
            vec![("pdf", "skills/pdf".to_string(), Some("v1"))]
        );
        // the skill at the root takes the repository's name
        let found = read("git::git@host:repo.git", &[], None).unwrap();
        assert_eq!(written(&found[0]), vec![("repo", ".".to_string(), None)]);
        let found = read("git::file:///srv/repo", &["a", "b"], Some("main")).unwrap();
        assert_eq!(
            written(&found[0]),
            vec![
                ("a", "a".to_string(), Some("main")),
                ("b", "b".to_string(), Some("main"))
            ]
        );
        assert!(read("git::git@host:r//a", &["b"], None).is_err());
        let dirs = |source| {
            let request = AddRequest {
                source,
                paths: &[],
                git_ref: None,
                name: None,
                all: true,
            };
            searches(&request).unwrap().1.remove(0).dirs
        };
        assert_eq!(dirs("git::git@host:r//custom"), ["custom"]);
        assert_eq!(dirs("git::git@host:r"), ["skills"]);
        assert!(read("git::git@host:r?ref=v1", &[], Some("v2")).is_err());
    }

    #[test]
    fn what_names_no_skill_is_refused() {
        for (source, paths) in [
            ("o/r", &["a"][..]),
            ("github:o", &["a"]),
            ("github:o/r/tree/main/a", &[]),
            ("https://github.com/o/r/tree", &[]),
            ("https://github.com/o/r/blob/SKILL.md", &[]),
            ("https://github.com/o/r/tree/main/a", &["b"]),
            ("github:o/.r", &[]),
            ("github:o/r", &[""]),
            ("github:o/r", &["/"]),
            ("github:o/r", &["a", ""]),
            ("https://github.com/o/r/blob/main/a/README.md", &[]),
            ("https://github.com/o/r/pull/1", &[]),
            ("https://gitlab.com/o/r/tree/main/a", &[]),
            ("github:o/r", &["a/x", "b/x"]),
            ("github:o/r", &["../x"]),
        ] {
            assert!(read(source, paths, None).is_err(), "{source} {paths:?}");
        }
        assert!(read("https://github.com/o/r/tree/main/a", &[], Some("dev")).is_err());
    }
}
