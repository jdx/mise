//! A `[skills]` entry whose `path` ends in `*` declares every skill in a
//! directory of a repository.
//!
//! Its key only labels it: each skill is linked under its directory's name.
//! One commit holds for the whole group, and a commit's listing never changes,
//! so which skills it has follows from the commit. The lockfile pins the
//! commit and a digest of their names under the label, and each skill under its
//! own name, as for a skill declared on its own.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use eyre::{Result, bail, ensure};
use itertools::Itertools;
use jiff::Timestamp;
use mise_config::skills::{self, ROOT_PATH, SkillDecl, group_dir};

use super::{Declaration, Pin};
use crate::config::Config;
use crate::config::config_file::config_root::config_root;
use crate::{file, github, hash, packslip};

/// What a skill takes from the group it belongs to.
#[derive(Clone, Debug)]
pub(super) struct Member {
    /// The label of the group's entry.
    pub(super) group: String,
    /// The commit the whole group stands at.
    pub(super) pin: Pin,
}

/// Whether the listing is of a skill's directory.
pub(super) fn holds_skill_md(listing: &github::RepoDir) -> bool {
    listing
        .entries
        .iter()
        .any(|entry| entry.name == "SKILL.md" && entry.kind == "file")
}

/// List one directory, refusing a listing that may have been cut short.
async fn list(repo: &str, commit: &str, dir: &str) -> Result<github::RepoDir> {
    let listing = github::list_repo_dir(repo, commit, skills::dir_in_repo(dir)).await?;
    ensure!(
        listing.entries.len() < packslip::CONTENTS_API_LIMIT,
        "{dir} in {repo} lists {} entries, as many as GitHub returns for a directory, so some may be missing",
        listing.entries.len()
    );
    Ok(listing)
}

/// The skills a directory holds.
pub(super) struct DirSkills {
    /// The directories in the repository that hold a SKILL.md, sorted.
    pub(super) paths: Vec<String>,
    /// Whether the directory is itself a skill.
    pub(super) is_skill: bool,
}

/// The direct children of `dir` that hold a SKILL.md.
pub(super) async fn skills_in(repo: &str, commit: &str, dir: &str) -> Result<DirSkills> {
    let listing = list(repo, commit, dir).await?;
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
        if holds_skill_md(&list(repo, commit, &path).await?) {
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

/// What the group's lock entry records of which skills it has.
pub(super) fn names_digest(names: &[String]) -> String {
    format!(
        "blake3:{}",
        blake3::hash(names.join("\0").as_bytes()).to_hex()
    )
}

/// The `[skills]` entry a skill of the group would have on its own, or `None`
/// for a name that cannot be linked.
fn member_decl(group: &SkillDecl, dir: &str, name: &str) -> Option<SkillDecl> {
    let path = match dir {
        ROOT_PATH => name.to_string(),
        _ => format!("{dir}/{name}"),
    };
    let mut decl = SkillDecl::new(name, group.repo(), &path, group.git_ref.as_deref()).ok()?;
    decl.path = Some(path);
    decl.version = group.version.clone();
    Some(decl)
}

impl Declaration {
    /// The directory a group's entry names, or `None` for one skill.
    pub(super) fn group_dir(&self) -> Option<String> {
        self.decl
            .path
            .as_deref()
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

    /// The commit and names of the group's skills, if both are known and the
    /// names are the ones a lockfile pins.
    pub(super) fn members(&self) -> Option<(Pin, Vec<String>)> {
        let pin = self.known()?;
        let names = self.listed_members(&pin.commit)?;
        let locked = self
            .locked
            .as_ref()
            .filter(|l| l.commit.eq_ignore_ascii_case(&pin.commit));
        locked
            .is_none_or(|l| l.checksum == names_digest(&names))
            .then_some((pin, names))
    }

    /// List the group's skills at `commit` and keep their names.
    pub(super) async fn list_members(&self, commit: &str) -> Result<Vec<String>> {
        let repo = self.decl.repo();
        let dir = self.group_dir().unwrap_or_else(|| ROOT_PATH.to_string());
        let mut names = vec![];
        for path in skills_in(repo, commit, &dir).await?.paths {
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
        ensure!(
            !names.is_empty(),
            "{dir} in {repo} holds no directory with a SKILL.md"
        );
        if let Some(locked) = self
            .locked
            .as_ref()
            .filter(|l| l.commit.eq_ignore_ascii_case(commit))
        {
            ensure!(
                locked.checksum == names_digest(&names),
                "the skills in {dir} of {repo} at {commit} are not the ones the lockfile names"
            );
        }
        let file = self.members_file(commit);
        let _lock = super::store_lock(&file).lock()?;
        file::write_atomic(&file, names.join("\n"))?;
        Ok(names)
    }

    /// The skill called `name` of this group at `pin`.
    pub(super) fn member(&self, config: &Config, name: &str, pin: &Pin) -> Option<Declaration> {
        let decl = member_decl(&self.decl, &self.group_dir()?, name)?;
        let mut member = Declaration::new(config, &self.config, name.to_string(), decl);
        // an entry for another commit is one the group has moved past
        member
            .locked
            .take_if(|l| !l.commit.eq_ignore_ascii_case(&pin.commit));
        member.member = Some(Member {
            group: self.name.clone(),
            pin: pin.clone(),
        });
        Some(member)
    }
}

/// `declarations` with each group followed by its skills, as far as they are
/// known. A skill declared on its own wins over one of a group, and a group of
/// a file that ranks higher over a later one. With `by_project` each project of
/// a monorepo has its own names.
pub(super) fn expand(
    config: &Config,
    declarations: Vec<Declaration>,
    by_project: bool,
) -> Result<Vec<Declaration>> {
    let project = |path: &Path| by_project.then(|| config_root(path));
    let own: HashSet<(String, Option<PathBuf>)> = declarations
        .iter()
        .filter(|d| d.member.is_none() && !d.is_group())
        .map(|d| (d.name.clone(), project(&d.config)))
        .collect();
    // the group each name was taken by
    let mut taken: HashMap<(String, Option<PathBuf>), (String, PathBuf)> = HashMap::new();
    let mut expanded = vec![];
    for declaration in declarations {
        // skills of a group are made anew from what it stands at now
        if declaration.member.is_some() {
            continue;
        }
        let members = declaration
            .is_group()
            .then(|| declaration.members())
            .flatten();
        let Some((pin, names)) = members else {
            expanded.push(declaration);
            continue;
        };
        let mut found = vec![];
        for name in &names {
            let key = (name.clone(), project(&declaration.config));
            if own.contains(&key) {
                continue;
            }
            if let Some((group, file)) = taken.get(&key) {
                if *file == declaration.config {
                    bail!(
                        "skills {group} and {} both hold a skill called {name}; declare it on its own to say which one to use",
                        declaration.name
                    );
                }
                continue;
            }
            taken.insert(key, (declaration.name.clone(), declaration.config.clone()));
            found.extend(declaration.member(config, name, &pin));
        }
        expanded.push(declaration);
        expanded.extend(found);
    }
    Ok(expanded)
}

/// Resolve and list every group of `declarations`, with `bump` at what its
/// `ref` or `version` names now, and give each its skills. A group that cannot
/// be listed is reported and its label returned.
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
            declaration.list_members(&pin.commit).await?;
            Ok::<_, eyre::Report>(pin)
        }
        .await;
        match listed {
            Ok(pin) => {
                if !bump && declaration.locked.is_none() {
                    declaration.remember(&pin, false)?;
                }
                declaration.settled = Some(pin);
            }
            Err(err) => {
                warn!(
                    "could not list skills {} from {}: {err:#}",
                    declaration.name, declaration.decl.source
                );
                failed.push(declaration.name.clone());
            }
        }
    }
    let declarations = expand(config, declarations, by_project)?;
    Ok((declarations, failed))
}

/// The names of `names` that `others` does not hold, for a message.
pub(super) fn without(names: &[String], others: &[String]) -> String {
    names.iter().filter(|n| !others.contains(n)).join(", ")
}
