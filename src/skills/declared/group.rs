//! A `[skills]` entry whose `path` ends in `*` declares every skill in a
//! directory of a repository.
//!
//! Its key only labels it: each skill is linked under its directory's name.
//! One commit holds for the whole group, and a commit's listing never changes,
//! so which skills it has follows from the commit. The lockfile pins the
//! commit and their names under the label, and each skill under its own name,
//! as for a skill declared on its own.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use itertools::Itertools;
use jdx_err::{Result, bail, ensure};
use jiff::Timestamp;
use mise_config::skills::{ROOT_PATH, SkillDecl, group_dir};

use super::add::is_not_found;
use super::{Declaration, Layer, Origin, Pin, is_global_config};
use crate::config::Config;
use crate::config::config_file::config_root::config_root;
use crate::lockfile::Lockfile;
use crate::lockfile::skills::LockedSkill;
use crate::{file, github, hash, packslip};

/// What a skill takes from the group it belongs to.
#[derive(Clone, Debug)]
pub(super) struct Member {
    /// The label of the group's entry.
    pub(super) group: String,
    /// The commit the whole group stands at, which a group of an npm package
    /// has none of.
    pub(super) pin: Option<Pin>,
}

/// A group's skills at a commit it has just been listed at.
#[derive(Clone, Debug)]
pub(super) struct Listed {
    pub(super) pin: Pin,
    pub(super) names: Vec<String>,
}

/// Whether the listing is of a skill's directory.
pub(super) fn holds_skill_md(listing: &github::RepoDir) -> bool {
    listing
        .entries
        .iter()
        .any(|entry| entry.name == "SKILL.md" && entry.kind == "file")
}

/// A listing that may have been cut short, which says nothing about what is
/// not in it.
#[derive(Debug, thiserror::Error)]
#[error(
    "{dir} in {repo} lists {count} entries, as many as GitHub returns for a directory, so some may be missing"
)]
pub(super) struct Truncated {
    dir: String,
    repo: String,
    count: usize,
}

/// List one directory, refusing a listing that may have been cut short.
async fn list(origin: &Origin, commit: &str, dir: &str) -> Result<github::RepoDir> {
    let listing = origin.list_dir(commit, dir).await?;
    let repo = origin.repo();
    // only GitHub cuts a listing short; git gives the whole tree
    if matches!(origin, Origin::GitHub { .. })
        && listing.entries.len() >= packslip::CONTENTS_API_LIMIT
    {
        return Err(Truncated {
            dir: dir.to_string(),
            repo: repo.to_string(),
            count: listing.entries.len(),
        }
        .into());
    }
    Ok(listing)
}

/// The skills a directory holds.
pub(super) struct DirSkills {
    /// The directories in the repository that hold a SKILL.md, sorted.
    pub(super) paths: Vec<String>,
    /// Whether the directory is itself a skill.
    pub(super) is_skill: bool,
}

/// A directory inside the one being searched could not be listed, which says
/// nothing about whether that one is there, whatever the status was.
#[derive(Debug, thiserror::Error)]
#[error("could not list {path} of {repo}: {cause}")]
pub(super) struct ChildListing {
    path: String,
    repo: String,
    cause: String,
}

/// The direct children of `dir` that hold a SKILL.md.
pub(super) async fn skills_in(origin: &Origin, commit: &str, dir: &str) -> Result<DirSkills> {
    let repo = origin.repo();
    let listing = list(origin, commit, dir).await?;
    let mut paths = vec![];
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
        let child = list(origin, commit, &path)
            .await
            .map_err(|err| ChildListing {
                path: path.clone(),
                repo: repo.to_string(),
                cause: format!("{err:#}"),
            })?;
        if holds_skill_md(&child) {
            paths.push(path);
        }
    }
    paths.sort();
    Ok(DirSkills {
        is_skill: holds_skill_md(&listing),
        paths,
    })
}

/// The name a skill of a group is linked under.
fn member_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

const MEMBERS_PREFIX: &str = "members:";

/// What the group's lock entry records of which skills it has. No name holds a
/// `/`.
pub(super) fn record_members(names: &[String]) -> String {
    format!("{MEMBERS_PREFIX}{}", names.join("/"))
}

/// The names a group's lock entry records.
fn recorded_members(record: &str) -> Option<Vec<String>> {
    let names = record.strip_prefix(MEMBERS_PREFIX)?;
    names
        .split('/')
        .filter(|name| !name.is_empty())
        // each becomes part of a path
        .map(|name| file::is_plain_file_name(name).then(|| name.to_string()))
        .collect()
}

/// The `[skills]` entry a skill of the group would have on its own, or `None`
/// for a name that cannot be linked.
pub(super) fn member_decl(group: &SkillDecl, dir: &str, name: &str) -> Option<SkillDecl> {
    let path = match dir {
        ROOT_PATH => name.to_string(),
        _ => format!("{dir}/{name}"),
    };
    let mut decl = SkillDecl::new(name, &group.source, &path, group.git_ref.as_deref()).ok()?;
    decl.path = Some(path);
    decl.version = group.version.clone();
    decl.exclude = group.exclude.clone();
    decl.dirs = group.dirs.clone();
    decl.frontmatter = group.frontmatter.clone();
    decl.frontmatter_remove = group.frontmatter_remove.clone();
    Some(decl)
}

impl Declaration {
    /// The directory of the repository a group's entry names, or `None` for one
    /// skill. A group of an [npm package](Self::is_package_group) is not one of
    /// these, as it has no commit to list, pin or move.
    pub(super) fn group_dir(&self) -> Option<String> {
        self.decl
            .path
            .as_deref()
            .filter(|_| self.is_remote())
            .and_then(group_dir)
            .map(str::to_string)
    }

    pub(super) fn is_group(&self) -> bool {
        self.group_dir().is_some()
    }

    /// Where the names of the group's skills at `commit` are kept.
    fn members_file(&self, commit: &str) -> PathBuf {
        let key = format!("{commit}\0{}", self.path());
        self.repo_dir()
            .join("members")
            .join(hash::hash_sha256_to_str(&key))
    }

    /// The names of the group's skills at `commit`, if mise has listed it.
    pub(super) fn listed_members(&self, commit: &str) -> Option<Vec<String>> {
        let text = file::read_to_string(self.members_file(commit)).ok()?;
        Some(text.lines().map(str::to_string).collect())
    }

    /// The commit and names of the group's skills, if both are known. A lock
    /// entry says which they are, and without one what mise listed before does.
    pub(super) fn members(&self) -> Option<(Pin, Vec<String>)> {
        if let Some(listed) = &self.settled {
            return Some((listed.pin.clone(), listed.names.clone()));
        }
        let pin = self.known()?;
        let locked = self
            .locked
            .as_ref()
            .filter(|l| l.commit.eq_ignore_ascii_case(&pin.commit));
        let names = match locked {
            Some(locked) => recorded_members(&locked.checksum)?,
            None => self.listed_members(&pin.commit)?,
        };
        Some((pin, names))
    }

    /// The names of the group's skills at `commit`, which writes nothing. For a
    /// group that `held` skills before, a directory that is gone holds none.
    pub(super) async fn list_members(&self, commit: &str, held: bool) -> Result<Vec<String>> {
        let repo = self.decl.repo();
        let dir = self.group_dir().unwrap_or_else(|| ROOT_PATH.to_string());
        let mut names = vec![];
        let paths = match skills_in(&self.origin()?, commit, &dir).await {
            Ok(found) => found.paths,
            Err(err) if held && is_not_found(&err) => vec![],
            Err(err) => return Err(err),
        };
        for path in paths {
            let name = member_name(&path);
            if member_decl(&self.decl, &dir, name).is_some() {
                names.push(name.to_string());
            } else {
                warn!(
                    "skills {}: leaving out {path} of {repo}, which no skill can be named after",
                    self.name
                );
            }
        }
        if let Some(locked) = self
            .locked
            .as_ref()
            .filter(|l| l.commit.eq_ignore_ascii_case(commit))
        {
            ensure!(
                locked.checksum == record_members(&names),
                "the skills in {dir} of {repo} at {commit} are not the ones the lockfile names"
            );
        }
        Ok(names)
    }

    /// Keep the names of the group's skills at `commit`, so that they need no
    /// listing again.
    pub(super) fn keep_members(&self, commit: &str, names: &[String]) -> Result<()> {
        let file = self.members_file(commit);
        let _lock = super::store_lock(&file).lock()?;
        file::write_atomic(&file, names.join("\n"))?;
        Ok(())
    }

    /// The skill called `name` of this group at `pin`.
    pub(super) fn member(&self, config: &Config, name: &str, pin: &Pin) -> Option<Declaration> {
        let decl = member_decl(&self.decl, &self.group_dir()?, name)?;
        let mut member = Declaration::new(config, &self.config, name.to_string(), decl);
        member.include = self.include.clone();
        // an entry for another commit is one the group has moved past
        member
            .locked
            .take_if(|l| !l.commit.eq_ignore_ascii_case(&pin.commit));
        member.was = match &self.was {
            Some((pin, Some(names))) if names.iter().any(|n| n == name) => {
                Some((pin.clone(), None))
            }
            _ => None,
        };
        member.member = Some(Member {
            group: self.name.clone(),
            pin: Some(pin.clone()),
        });
        Some(member)
    }
}

/// `declarations` with each group followed by its skills, as far as they are
/// known. A skill declared on its own wins over one of a group, and a group of
/// a file that ranks higher over a later one, where an include ranks below its file. With `by_project` each project of
/// a monorepo has its own names. With `strict`, two groups of one file that
/// hold the same name are an error, and without it each gives its skill. So does
/// each where one is of an npm package: what that holds changes without mise, and
/// must not stop what has nothing to do with it. Nor does it take a name from a
/// repository's group of a lower file, whose skills are locked the same whether or
/// not the package is installed. [`super::skills`] picks the one to link.
pub(super) fn expand(
    config: &Config,
    declarations: Vec<Declaration>,
    by_project: bool,
    strict: bool,
) -> Result<Vec<Declaration>> {
    let project = |path: &Path| by_project.then(|| config_root(path));
    let own: HashSet<(String, Option<PathBuf>)> = declarations
        .iter()
        .filter(|d| d.is_standalone())
        .map(|d| (d.name.clone(), project(&d.config)))
        .collect();
    // the file whose group gives a name, and the one whose group of a repository
    // does
    let mut taken: HashMap<(String, Option<PathBuf>), Layer> = HashMap::new();
    let mut fetched: HashMap<(String, Option<PathBuf>), Layer> = HashMap::new();
    // the group of a repository that holds a name in each file, whether or not
    // it gives it
    let mut held: HashMap<(String, Layer), String> = HashMap::new();
    let mut expanded = vec![];
    for mut declaration in declarations {
        // skills of a group are made anew from what it stands at now
        if declaration.member.is_some() {
            continue;
        }
        let members = if declaration.is_group() {
            declaration.members().map(|(pin, names)| (Some(pin), names))
        } else {
            declaration.list_package();
            let names = declaration.package_members();
            names.map(|names| (None, names.to_vec()))
        };
        let Some((pin, names)) = members else {
            expanded.push(declaration);
            continue;
        };
        let mut found = vec![];
        let layer = declaration.layer();
        for name in &names {
            let key = (name.clone(), project(&declaration.config));
            if own.contains(&key) {
                continue;
            }
            let clash = pin.as_ref().and_then(|_| {
                let in_file = (name.clone(), layer.clone());
                held.insert(in_file, declaration.name.clone())
            });
            if let Some(group) = &clash
                && strict
            {
                bail!(
                    "skills {group} and {} both hold a skill called {name}; declare it on its own to say which one to use",
                    declaration.name
                );
            }
            // not strict, only lock entries are being weighed, and either
            // group of a clashing file may hold one
            let first = taken.entry(key.clone()).or_insert_with(|| layer.clone());
            let giver = match &pin {
                Some(_) => fetched.entry(key).or_insert_with(|| layer.clone()),
                None => first,
            };
            if *giver == layer || clash.is_some() {
                found.extend(match &pin {
                    Some(pin) => declaration.member(config, name, pin),
                    None => declaration.package_member(config, name),
                });
            }
        }
        expanded.push(declaration);
        expanded.extend(found);
    }
    Ok(expanded)
}

/// [`expand`], with the project's and the global declarations apart, as each
/// links its own skills.
pub(super) fn expand_scopes(
    config: &Config,
    declarations: Vec<Declaration>,
    by_project: bool,
) -> Result<Vec<Declaration>> {
    let (global, project): (Vec<_>, Vec<_>) = declarations
        .into_iter()
        .partition(|d| is_global_config(&d.config));
    let mut expanded = expand(config, project, by_project, true)?;
    expanded.extend(expand(config, global, by_project, true)?);
    Ok(expanded)
}

/// Resolve and list every group of `declarations`, with `bump` at what its
/// `ref` or `version` names now, and give each its skills. A group that cannot
/// be listed is reported and its label returned. What each resolved to is for
/// the caller to remember, once its skills are in the store.
pub(super) async fn settle(
    config: &Config,
    mut declarations: Vec<Declaration>,
    bump: bool,
    cutoff: Option<Timestamp>,
    by_project: bool,
) -> Result<(Vec<Declaration>, Vec<String>)> {
    let mut failed = vec![];
    for declaration in declarations.iter_mut().filter(|d| d.is_group()) {
        if !bump && declaration.members().is_some() {
            continue;
        }
        let listed = async {
            let current = declaration.known();
            let pin = match current {
                Some(pin) if !bump => pin,
                current => declaration.resolve(cutoff, current.as_ref(), None).await?,
            };
            let held = declaration.locked.is_some() || declaration.members().is_some();
            let names = declaration.list_members(&pin.commit, held).await?;
            // a group that held skills may come to hold none, but one that
            // never did is more likely a wrong path
            ensure!(
                !names.is_empty() || held,
                "{} in {} holds no directory with a SKILL.md",
                declaration.group_dir().unwrap_or_default(),
                declaration.decl.repo()
            );
            declaration.keep_members(&pin.commit, &names)?;
            Ok::<_, jdx_err::Report>(Listed { pin, names })
        }
        .await;
        match listed {
            Ok(listed) => declaration.settled = Some(listed),
            Err(err) => {
                warn!(
                    "could not list skills {} from {}: {err:#}",
                    declaration.name, declaration.decl.source
                );
                failed.push(declaration.name.clone());
            }
        }
    }
    let declarations = expand_scopes(config, declarations, by_project)?;
    Ok((declarations, failed))
}

/// Give the groups whose skills mise does not know here the ones at the commit
/// they stand at, writing nothing.
pub(super) async fn list_unknown(
    config: &Config,
    mut declarations: Vec<Declaration>,
) -> Result<Vec<Declaration>> {
    for declaration in declarations.iter_mut().filter(|d| d.is_group()) {
        if declaration.members().is_some() {
            continue;
        }
        let Some(pin) = declaration.known() else {
            continue;
        };
        match declaration.list_members(&pin.commit, false).await {
            Ok(names) => declaration.settled = Some(Listed { pin, names }),
            Err(err) => warn!(
                "could not list skills {} from {}: {err:#}",
                declaration.name, declaration.decl.source
            ),
        }
    }
    expand_scopes(config, declarations, false)
}

/// The labels of the other groups in `lockfile` that take the directory of
/// `entry`, the lock entry of the group `label`, the same way. Their skills
/// share lock entries, which can hold one commit each.
pub(super) fn same_directory(lockfile: &Lockfile, label: &str, entry: &LockedSkill) -> Vec<String> {
    lockfile
        .locked_skills()
        .filter(|(name, other)| {
            *name != label
                && other.source == entry.source
                && other.path == entry.path
                && other.git_ref == entry.git_ref
                && other.version == entry.version
        })
        .map(|(name, _)| name.to_string())
        .collect()
}

/// One of those that pins it at another commit than `entry` does.
pub(super) fn pinned_elsewhere(
    lockfile: &Lockfile,
    label: &str,
    entry: &LockedSkill,
) -> Option<String> {
    same_directory(lockfile, label, entry)
        .into_iter()
        .find(|name| {
            lockfile
                .locked_skill(
                    name,
                    &entry.source,
                    &entry.path,
                    entry.git_ref.as_deref(),
                    entry.version.as_deref(),
                )
                .is_some_and(|other| !other.commit.eq_ignore_ascii_case(&entry.commit))
        })
}

/// The names of `names` that `others` does not hold, for a message.
pub(super) fn without(names: &[String], others: &[String]) -> String {
    names.iter().filter(|n| !others.contains(n)).join(", ")
}

/// The label of a group in `lockfile` that holds the skill `name` of `entry` at
/// another commit.
pub(super) fn holding(lockfile: &Lockfile, name: &str, entry: &LockedSkill) -> Option<String> {
    lockfile
        .locked_skills()
        .find(|(_, group)| {
            group.source == entry.source
                && group.git_ref == entry.git_ref
                && group.version == entry.version
                && !group.commit.eq_ignore_ascii_case(&entry.commit)
                && group_dir(&group.path).is_some_and(|dir| {
                    let path = match dir {
                        ROOT_PATH => name.to_string(),
                        _ => format!("{dir}/{name}"),
                    };
                    path == entry.path
                })
                && recorded_members(&group.checksum)
                    .is_some_and(|names| names.iter().any(|n| n == name))
        })
        .map(|(label, _)| label.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_child_listing_that_fails_is_not_a_missing_directory() {
        let err = jdx_err::Report::new(ChildListing {
            path: "skills/web".into(),
            repo: "o/r".into(),
            cause: "404 Not Found".into(),
        });
        assert!(!is_not_found(&err));
        let err = jdx_err::Report::new(Truncated {
            dir: "skills/404".into(),
            repo: "o/r".into(),
            count: 1000,
        });
        assert!(!is_not_found(&err));
    }
}
