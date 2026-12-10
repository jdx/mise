//! `mise skills add`: turn a GitHub URL, or a repository and the paths in it,
//! into `[skills]` entries, once the skills they name have been fetched.

use std::path::Path;
use std::sync::Arc;

use eyre::{Report, Result, WrapErr, bail, ensure, eyre};
use itertools::Itertools;
use jiff::Timestamp;
use mise_config::skills::{self, ROOT_PATH, SkillDecl};

use super::{Declaration, Fetched, fetch, write_entries};
use crate::config::config_file::mise_toml::MiseToml;
use crate::config::config_file::{self, ConfigFile};
use crate::config::{Config, Settings};
use crate::file::display_path;
use crate::lockfile::Lockfile;
use crate::ui::multi_progress_report::MultiProgressReport;
use crate::{github, http, versions_host};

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
}

impl AddRequest<'_> {
    /// The names the skills would be added under.
    pub fn names(&self) -> Result<Vec<String>> {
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
            let splits = match request.git_ref {
                Some(git_ref) => {
                    // by what the segments spell, as one may hold an encoded `/`
                    let at = (1..=tail.len())
                        .find(|at| tail[..*at].join("/") == git_ref)
                        .ok_or_else(|| {
                            eyre!(
                                "--ref {git_ref} is not the ref the URL names a skill directory under"
                            )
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
            };
            let candidates = splits
                .map(|at| {
                    let git_ref = tail[..at].join("/");
                    // a blob URL has had its SKILL.md taken off already
                    let path = match tail[at..].join("/") {
                        path if path.is_empty() => ROOT_PATH.to_string(),
                        path => path,
                    };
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
                if !listing
                    .entries
                    .iter()
                    .any(|entry| entry.name == "SKILL.md" && entry.kind == "file")
                {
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
) -> Result<Vec<Fetched>> {
    let mut fetched = vec![];
    for (name, decl) in entries {
        let declaration = Declaration::new(config, path, name.clone(), decl.clone());
        check_policy(config, &declaration)?;
        let expected = declaration.locked.as_ref().map(|l| l.checksum.as_str());
        let pr = MultiProgressReport::get().add(&format!("skill {name}"));
        let skill = fetch(
            &declaration,
            declaration.known(),
            cutoff,
            expected,
            pr.as_ref(),
        )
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
) -> Result<()> {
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
    let (repo, candidates) = candidates(&request)?;
    let from_repo = || format!("could not add a skill from {repo}");
    let entries = select(config, path, candidates, cutoff, dry_run)
        .await
        .wrap_err_with(from_repo)?;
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
        return Ok(());
    }
    let fetched = fetch_all(config, path, &entries, cutoff)
        .await
        .wrap_err_with(from_repo)?;
    // Re-read under the lock, as fetching leaves time for another write, and
    // held until the pins are written: another run replacing an entry in
    // between would have its pin replaced by ours.
    let (_lock, _) = config_file::lock_and_parse_or_init(path).await?;
    let mut cf = if path.exists() {
        MiseToml::from_file(path)?
    } else {
        MiseToml::init(path)
    };
    for (name, decl) in &entries {
        cf.set_skill(name, decl)?;
    }
    cf.save()?;
    let config = Config::reset().await?;
    for ((name, decl), fetched) in entries.into_iter().zip(&fetched) {
        let declaration = Declaration::new(&config, path, name, decl);
        if let Some(lockfile) = declaration.maintained_lockfile(&config) {
            write_entries(
                &config,
                lockfile,
                vec![(&declaration.name, declaration.lock_entry(fetched))],
                true,
            )?;
        }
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
