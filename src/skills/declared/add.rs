//! `mise skills add`: turn a GitHub URL, or a repository and the paths in it,
//! into `[skills]` entries, once the skills they name have been fetched.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use eyre::{Report, Result, bail, ensure, eyre};
use indexmap::IndexMap;
use itertools::Itertools;
use jiff::Timestamp;
use mise_config::skills::{self, ROOT_PATH, SkillDecl};

use super::{Declaration, Fetched, Pin, fetch, is_shared, write_entries, writes};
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
use crate::{file, github, http, packslip, versions_host};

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
    /// `owner/repo`
    repo: String,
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
    Ok(Location { repo, skills })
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
    repo: &str,
    path: &str,
    git_ref: Option<&str>,
    name: Option<&str>,
) -> Result<(String, SkillDecl)> {
    // the skill at the root takes the repository's name
    let dir = match path {
        ROOT_PATH => repo,
        _ => path,
    };
    let name = name.unwrap_or_else(|| dir.rsplit('/').next().unwrap_or(dir));
    // the default branch is what no `ref` means
    let git_ref = git_ref.filter(|r| *r != "HEAD");
    let decl = SkillDecl::new(name, repo, path, git_ref)
        .map_err(|err| eyre!("cannot add skill {name:?}: {}", err.message()))?;
    Ok((name.to_string(), decl))
}

/// Every way to read `request`, the likeliest first. Only a URL has more than
/// one, as many as the places its ref could end.
fn candidates(request: &AddRequest) -> Result<(String, Vec<Candidate>)> {
    let location = parse_location(request.source, request.paths)?;
    let repo = &location.repo;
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
                .map(|path| entry(repo, path, request.git_ref, request.name))
                .collect::<Result<Candidate>>()?;
            if let Some(name) = entries.iter().map(|(name, _)| name).duplicates().next() {
                bail!("two skills would be named {name}; add them one at a time with --name");
            }
            vec![entries]
        }
        Skills::Tree(tail) => {
            let splits = splits(tail, request.git_ref)?;
            let candidates = splits
                .map(|at| {
                    let (git_ref, path) = split_at(tail, at);
                    let path = path.unwrap_or_else(|| ROOT_PATH.to_string());
                    entry(repo, &path, Some(&git_ref), request.name).map(|e| vec![e])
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
    Ok((location.repo, candidates))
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
    let searches = match location.skills {
        // `parse_location` reads no paths as the root, which is not a request
        // to search it
        Skills::Paths(paths) => vec![Search {
            git_ref: request.git_ref.map(str::to_string),
            dirs: match request.paths {
                [] => vec![DEFAULT_DIR.to_string()],
                _ => paths,
            },
            anywhere: request.paths.is_empty(),
        }],
        Skills::Tree(tail) => splits(&tail, request.git_ref)?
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
    Ok((location.repo, searches))
}

/// Whether the listing is of a skill's directory.
fn holds_skill_md(listing: &github::RepoDir) -> bool {
    listing
        .entries
        .iter()
        .any(|entry| entry.name == "SKILL.md" && entry.kind == "file")
}

/// List one directory, refusing a listing that may have been cut short.
async fn list(api_url: &str, repo: &str, commit: &str, dir: &str) -> Result<github::RepoDir> {
    let listing = github::list_repo_dir(api_url, repo, commit, skills::dir_in_repo(dir)).await?;
    ensure!(
        listing.entries.len() < packslip::CONTENTS_API_LIMIT,
        "{dir} in {repo} lists {} entries, as many as GitHub returns for a directory, so some may be missing",
        listing.entries.len()
    );
    Ok(listing)
}

/// The directories of `dir` that hold a SKILL.md. Only its direct children are
/// looked at.
async fn skills_in(
    api_url: &str,
    repo: &str,
    commit: &str,
    dir: &str,
) -> Result<Result<Vec<String>, String>> {
    let listing = match list(api_url, repo, commit, dir).await {
        Ok(listing) => listing,
        Err(err) if is_not_found(&err) => return Ok(Err(format!("{dir}: {err:#}"))),
        Err(err) => return Err(err),
    };
    let mut found = vec![];
    for child in &listing.entries {
        if child.kind != "dir"
            || child.name.starts_with('.')
            || !file::is_plain_file_name(&child.name)
        {
            continue;
        }
        let path = match dir {
            ROOT_PATH => child.name.clone(),
            _ => format!("{dir}/{}", child.name),
        };
        if holds_skill_md(&list(api_url, repo, commit, &path).await?) {
            found.push(path);
        }
    }
    Ok(match (found.is_empty(), holds_skill_md(&listing)) {
        (false, _) => Ok(found),
        (true, true) => Err(format!("{dir} is a skill itself, so add it without --all")),
        (true, false) => Err(format!("{dir} holds no directory with a SKILL.md")),
    })
}

/// The skills of each of `dirs`, or why one of them holds none.
async fn skills_in_each(
    api_url: &str,
    repo: &str,
    commit: &str,
    dirs: &[String],
) -> Result<Result<Vec<String>, String>> {
    let mut found = vec![];
    for dir in dirs {
        match skills_in(api_url, repo, commit, dir).await? {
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
        .filter(|dir| {
            dir.split('/')
                .all(|part| !part.starts_with('.') && file::is_plain_file_name(part))
        })
        .filter(|dir| !inside_a_skill(dir))
        .map(|dir| dir.to_string())
        .sorted()
        .collect();
    (dirs, files.iter().any(|file| file == "SKILL.md"))
}

/// Every skill of the repository, wherever it is, or why there is none to add.
async fn skills_anywhere(
    api_url: &str,
    repo: &str,
    commit: &str,
) -> Result<Result<Vec<String>, String>> {
    let (dirs, root) = skill_dirs(&github::list_repo_files(api_url, repo, commit).await?);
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
    let api_url = declaration.api_url().ok()?;
    let files = github::list_repo_files(&api_url, declaration.decl.repo(), &pin.commit)
        .await
        .ok()?;
    let (dirs, root) = skill_dirs(&files);
    (!root && !dirs.is_empty()).then_some(dirs)
}

/// The skills `--all` found, and the one commit they were listed at.
struct Discovered {
    repo: String,
    entries: Candidate,
    pin: Pin,
}

async fn discover(
    config: &Config,
    path: &Path,
    request: &AddRequest<'_>,
    cutoff: Option<Timestamp>,
) -> Result<Discovered> {
    let (repo, searches) = searches(request)?;
    let mut missing = vec![];
    for search in searches {
        let git_ref = search.git_ref.as_deref().filter(|r| *r != "HEAD");
        // an entry for the root stands for the repository while its ref is
        // resolved, which checks the ref as writing it would
        let (name, decl) = entry(&repo, ROOT_PATH, git_ref, Some("all"))?;
        let declaration = Declaration::new(config, path, name, decl);
        let pin = match declaration.resolve(cutoff, None, None).await {
            Ok(pin) => pin,
            Err(err) if is_not_found(&err) => {
                missing.push(format!("{err:#}"));
                continue;
            }
            Err(err) => return Err(err),
        };
        // `repo` names an Enterprise host too, which the API takes apart
        let api_url = declaration.api_url()?;
        let source = declaration.decl.repo();
        let mut found = skills_in_each(&api_url, source, &pin.commit, &search.dirs).await?;
        if let Err(why) = &found
            && search.anywhere
        {
            debug!("{why}, so searching all of {repo}");
            found = skills_anywhere(&api_url, source, &pin.commit).await?;
        }
        let found = match found {
            Ok(found) => found,
            Err(why) => {
                missing.push(why);
                continue;
            }
        };
        let entries = found
            .iter()
            .map(|skill| entry(&repo, skill, git_ref, None))
            .collect::<Result<Candidate>>()?;
        return Ok(Discovered { repo, entries, pin });
    }
    bail!("no skill found in {repo}:\n{}", missing.join("\n"))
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
fn is_not_found(err: &Report) -> bool {
    versions_host::is_not_found(err)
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
        let repo = declaration.decl.repo();
        let api_url = declaration.api_url()?;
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
            github::list_repo_dir(&api_url, repo, &commit, skills::dir_in_repo(&dir)).await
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
    bail!("no skill found:\n{}", missing.join("\n"))
}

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
            repo,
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
    let elsewhere = match &root {
        Some(root) => skills_elsewhere(config, path, root, cutoff).await,
        None => None,
    };
    match elsewhere {
        Some(dirs) => err.wrap_err(format!(
            "{repo} has no skill at its root. Its skills are in {}: name one of those \
             directories after the repository, or add them all with --all",
            dirs.join(", ")
        )),
        None => err.wrap_err(format!("could not add a skill from {repo}")),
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
