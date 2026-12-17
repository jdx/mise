//! `[[skills.<name>]]`: the commit and the content each declared skill is
//! locked to.
//!
//! A name can hold more than one entry, since the subprojects of a monorepo
//! write one lockfile and may declare a name differently.

use std::collections::BTreeMap;
use std::path::Path;

use eyre::{Result, bail};
use serde::{Deserialize, Serialize};

use super::Lockfile;
use crate::file::display_path;
use crate::github;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockedSkill {
    /// The repository, as the config names it.
    pub source: String,
    /// The skill's directory in the repository.
    pub path: String,
    /// The config's `ref`, absent for the default branch.
    #[serde(rename = "ref", default, skip_serializing_if = "Option::is_none")]
    pub git_ref: Option<String>,
    /// The config's `version`, for a skill that follows releases.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// The tag of the release `version` selected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    pub commit: String,
    /// A digest of the files mise fetched. The entry of a directory
    /// (`path = "skills/*"`) has the names of the skills it held at `commit`
    /// instead, as `members:a/b`: a field of its own would keep an older mise
    /// from reading the lockfile at all.
    pub checksum: String,
}

impl LockedSkill {
    /// Whether this entry answers a declaration of `source`, `path`, `git_ref`
    /// and `version`. A changed declaration is locked afresh, and a `ref` that
    /// names a commit is only answered by that commit.
    pub fn answers(
        &self,
        source: &str,
        path: &str,
        git_ref: Option<&str>,
        version: Option<&str>,
    ) -> bool {
        self.source == source
            && self.path == path
            && self.version.as_deref() == version
            && self.git_ref.as_deref() == git_ref
            && git_ref
                .filter(|r| github::is_full_commit_sha(r))
                .is_none_or(|sha| sha.eq_ignore_ascii_case(&self.commit))
    }

    /// Whether the two entries answer the same declaration.
    fn answers_as(&self, other: &Self) -> bool {
        self.answers(
            &other.source,
            &other.path,
            other.git_ref.as_deref(),
            other.version.as_deref(),
        )
    }
}

pub(super) type LockedSkills = BTreeMap<String, Vec<LockedSkill>>;

pub(super) fn parse(value: toml::Value) -> Result<LockedSkills> {
    let skills: LockedSkills = value.try_into()?;
    // The commit becomes part of a directory and of a URL.
    for (name, entries) in &skills {
        if entries
            .iter()
            .any(|entry| !github::is_full_commit_sha(&entry.commit))
        {
            bail!("skill {name} is locked to something that is not a commit SHA");
        }
    }
    Ok(skills)
}

/// Add the entries of `other` that `root` has no answer of its own for.
pub(super) fn merge(root: &mut LockedSkills, other: LockedSkills) {
    for (name, entries) in other {
        let kept = root.entry(name).or_default();
        for entry in entries {
            if !kept.iter().any(|k| k.answers_as(&entry)) {
                kept.push(entry);
            }
        }
    }
}

impl Lockfile {
    pub fn locked_skills(&self) -> impl Iterator<Item = (&str, &LockedSkill)> {
        self.skills
            .iter()
            .flat_map(|(name, entries)| entries.iter().map(move |entry| (name.as_str(), entry)))
    }

    pub fn locked_skill(
        &self,
        name: &str,
        source: &str,
        path: &str,
        git_ref: Option<&str>,
        version: Option<&str>,
    ) -> Option<&LockedSkill> {
        self.skills
            .get(name)?
            .iter()
            .find(|entry| entry.answers(source, path, git_ref, version))
    }

    /// Record `entry` for `name`, in place of the one that answered the same
    /// declaration.
    pub fn lock_skill(&mut self, name: &str, entry: LockedSkill) {
        let entries = self.skills.entry(name.to_string()).or_default();
        entries.retain(|e| !e.answers_as(&entry));
        entries.push(entry);
        entries.sort_by(|a, b| {
            (&a.source, &a.path, &a.git_ref, &a.version)
                .cmp(&(&b.source, &b.path, &b.git_ref, &b.version))
        });
    }

    /// Drop the entries `keep` rejects.
    pub fn retain_skills(&mut self, keep: impl Fn(&str, &LockedSkill) -> bool) {
        self.skills.retain(|name, entries| {
            entries.retain(|entry| keep(name, entry));
            !entries.is_empty()
        });
    }

    /// Whether this lockfile's revision has room for skills. An older one is
    /// only moved forward by `mise lock --upgrade`.
    pub fn can_record_skills(&self) -> bool {
        self.lockfile_version >= super::CURRENT_LOCKFILE_VERSION
    }
}

/// Apply `change` to the lockfile at `path` under its lock, writing it if that
/// changed its skills. Returns whether it did.
pub fn update_skills(path: &Path, change: impl FnOnce(&mut Lockfile)) -> Result<bool> {
    let target = super::transaction::write_target(path)?;
    let _lock = crate::lock_file::LockFile::new(&target)
        .with_callback(|l| debug!("waiting for lock on {}", display_path(l)))
        .lock()?;
    let mut lockfile = Lockfile::read(path)?;
    if !change_skills(&mut lockfile, path, change) {
        return Ok(false);
    }
    lockfile.save(path)?;
    Ok(true)
}

/// Apply `change` to `lockfile`, read from `path`, for the caller to write.
/// Returns whether its skills changed, which they do not in a revision that has
/// no room for them.
pub fn change_skills(
    lockfile: &mut Lockfile,
    path: &Path,
    change: impl FnOnce(&mut Lockfile),
) -> bool {
    let before = lockfile.skills.clone();
    change(lockfile);
    if lockfile.skills == before {
        return false;
    }
    if !lockfile.can_record_skills() {
        warn!(
            "{} cannot record skills in its lockfile revision; run `mise lock --upgrade`",
            display_path(path)
        );
        lockfile.skills = before;
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "0fcd81954543cce79e4777fda01ad3d32872efcf";

    fn entry(git_ref: Option<&str>) -> LockedSkill {
        LockedSkill {
            source: "github:o/r".into(),
            path: "skills/web".into(),
            git_ref: git_ref.map(str::to_string),
            version: None,
            tag: None,
            commit: SHA.into(),
            checksum: "blake3:00".into(),
        }
    }

    #[test]
    fn skills_survive_a_write_and_mark_the_revision() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mise.lock");
        assert!(update_skills(&path, |l| l.lock_skill("web", entry(Some("main")))).unwrap());
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("lockfile_version = 6"), "{text}");
        assert!(text.contains("[[skills.web]]"), "{text}");

        let lockfile = Lockfile::read(&path).unwrap();
        assert!(lockfile.can_record_skills());
        assert!(!lockfile.needs_upgrade());
        let locked = lockfile.locked_skill("web", "github:o/r", "skills/web", Some("main"), None);
        assert_eq!(locked, Some(&entry(Some("main"))));
        // a changed declaration is not answered
        assert!(
            lockfile
                .locked_skill("web", "github:o/r", "skills/web", Some("v2"), None)
                .is_none()
        );

        // without skills the file goes back to the revision older mise reads
        assert!(update_skills(&path, |l| l.retain_skills(|_, _| false)).unwrap());
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("lockfile_version = 5"), "{text}");
    }

    #[test]
    fn an_older_revision_is_not_moved_forward() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mise.lock");
        std::fs::write(&path, "lockfile_version = 2\n").unwrap();
        assert!(!update_skills(&path, |l| l.lock_skill("web", entry(None))).unwrap());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "lockfile_version = 2\n"
        );
    }

    #[test]
    fn a_commit_ref_is_only_answered_by_that_commit() {
        let other = "1111111111111111111111111111111111111111";
        assert!(entry(Some(SHA)).answers("github:o/r", "skills/web", Some(SHA), None));
        assert!(!entry(Some(other)).answers("github:o/r", "skills/web", Some(other), None));
    }

    #[test]
    fn a_version_is_only_answered_by_the_same_version() {
        let mut locked = entry(None);
        locked.version = Some("2".into());
        locked.tag = Some("v2.1.0".into());
        let answers = |version| locked.answers("github:o/r", "skills/web", None, version);
        assert!(answers(Some("2")));
        assert!(!answers(Some("3")));
        assert!(!answers(None));
    }

    #[test]
    fn a_locked_commit_must_be_a_sha() {
        let value: toml::Value = toml::from_str::<toml::Table>(
            "[[web]]\nsource = \"github:o/r\"\npath = \"s\"\ncommit = \"../x\"\nchecksum = \"blake3:00\"\n",
        )
        .unwrap()
        .into();
        assert!(parse(value).is_err());
    }
}
