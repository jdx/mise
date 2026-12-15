//! The skill mise provides for itself: `skills/mise/SKILL.md` and, under
//! `docs/`, every page of the documentation as Markdown. `build.rs` packs
//! both into the binary, so that what an agent reads describes the mise that
//! is running, however that mise was installed and without a network.
//!
//! A skill is linked as a directory, so the files are written under mise's
//! data directory and the links point there. That path has no version in
//! it: an upgrade rewrites the files in place and every link made before it
//! keeps working.

use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};

use eyre::{Result, eyre};

use super::Skill;
use crate::config::Settings;
use crate::lock_file::LockFile;
use crate::{dirs, file};

/// The name of the skill, and of the tool `mise skills ls` says it belongs to.
const NAME: &str = "mise";

/// The files of the skill, as `pack_builtin_skill` in `build.rs` writes them.
static ARCHIVE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/builtin_skill.gz"));

/// What the directory of a skill written by this mise holds in [`STAMP_FILE`]:
/// the version, and a hash of the files, which differs between two builds of
/// one version whose docs differ.
const STAMP: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " ",
    env!("MISE_BUILTIN_SKILL_HASH")
);
const STAMP_FILE: &str = ".mise-version";

/// Where the built-in skill is written, in a directory named after it.
pub(super) fn store_dir() -> PathBuf {
    dirs::DATA.join("builtin-skills")
}

/// The built-in skill, written under [`store_dir`] as this mise has it. Empty
/// with `skills.builtin` off, and when it cannot be written, with a warning:
/// the skills of the tools are still there to list.
pub(super) fn skills() -> Vec<Skill> {
    if !Settings::get().skills.builtin {
        return vec![];
    }
    skills_in(&store_dir())
}

fn skills_in(root: &Path) -> Vec<Skill> {
    let dir = root.join(NAME);
    if let Err(err) = write(&dir) {
        warn!(
            "could not write mise's own skill to {}: {err:#}",
            file::display_path(&dir)
        );
        return vec![];
    }
    vec![Skill {
        name: NAME.to_string(),
        tool: NAME.to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        path: dir,
        local: false,
        dirs: vec![],
        excluded: vec![],
    }]
}

/// Whether `skill` is mise's own, not one a tool ships or a config declares.
pub(super) fn is_builtin(skill: &Skill) -> bool {
    skill.path.starts_with(store_dir())
}

/// Whether `dir` links the name of mise's own skill to something else: a
/// tool's skill of that name, which comes before this one, or a link a person
/// made.
pub(super) fn name_is_taken_in(dir: &Path) -> bool {
    taken_in(dir, &store_dir())
}

fn taken_in(dir: &Path, store: &Path) -> bool {
    let link = dir.join(NAME);
    file::is_symlink_or_junction(&link) && !file::is_symlink_to(&link, &store.join(NAME))
}

/// Bring a built-in skill that was written before up to date with this mise.
/// An upgrade of mise changes what it says, and the links to it are only
/// remade by `mise skills sync`; this keeps what those links show current
/// without one. A skill never written is not written here.
pub(super) fn refresh() {
    if !Settings::get().skills.builtin {
        return;
    }
    refresh_in(&store_dir());
}

fn refresh_in(root: &Path) {
    let dir = root.join(NAME);
    if !dir.is_dir() {
        return;
    }
    if let Err(err) = write(&dir) {
        debug!("could not update mise's own skill: {err:#}");
    }
}

/// The files of the skill: each path below its directory, and the contents.
fn files() -> Result<Vec<(String, String)>> {
    let mut archive = vec![];
    flate2::read::GzDecoder::new(ARCHIVE).read_to_end(&mut archive)?;
    let mut rest = archive.as_slice();
    let mut files = vec![];
    while !rest.is_empty() {
        let path = field(&mut rest)?;
        files.push((path, field(&mut rest)?));
    }
    Ok(files)
}

/// The next path or contents of the archive: its length as four little-endian
/// bytes, then the text.
fn field(rest: &mut &[u8]) -> Result<String> {
    let cut_short = || eyre!("the built-in skill is cut short");
    let (len, after) = rest.split_first_chunk::<4>().ok_or_else(cut_short)?;
    let (bytes, after) = after
        .split_at_checked(u32::from_le_bytes(*len) as usize)
        .ok_or_else(cut_short)?;
    *rest = after;
    Ok(String::from_utf8(bytes.to_vec())?)
}

/// Make `dir` hold the skill as this mise has it. A directory this mise
/// already wrote costs one read, of its stamp; otherwise every file is
/// written, and a file an older mise wrote that this one no longer has is
/// removed.
///
/// The files are not synced one by one: that is a journal commit for each of
/// a few hundred files, which took minutes on a busy disk. The stamp is
/// written last and is synced, so a write that was interrupted is done again.
///
/// Two versions of mise can share this directory, and each removes the files
/// the other has that it lacks. A lock is held from the check of the stamp to
/// the new stamp, so one finishes before the other starts, and the stamp is
/// gone while the files change: a write that stopped halfway leaves no stamp
/// for either version to trust. The lock file is beside `dir`, not in the
/// cache: `mise cache clear` removes the cache, and a second mise would then
/// lock a new file while the first still held the one that was removed.
fn write(dir: &Path) -> Result<()> {
    let stamp = dir.join(STAMP_FILE);
    let current = || std::fs::read_to_string(&stamp).is_ok_and(|on_disk| on_disk == STAMP);
    if current() {
        return Ok(());
    }
    let _lock = LockFile::at(&dir.with_extension("lock")).lock()?;
    // another mise of this version may have written it while this one waited
    if current() {
        return Ok(());
    }
    if stamp.exists() {
        file::remove_file(&stamp)?;
    }
    let files = files()?;
    let mut kept = BTreeSet::new();
    for (name, contents) in &files {
        let path = dir.join(name);
        if let Some(parent) = path.parent() {
            file::create_dir_all(parent)?;
        }
        if !std::fs::read_to_string(&path).is_ok_and(|on_disk| on_disk == *contents) {
            file::write_atomic_unsynced(&path, contents)?;
        }
        kept.insert(path);
    }
    for entry in walkdir::WalkDir::new(dir).contents_first(true) {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type().is_dir() {
            // only an empty directory goes: one that held nothing but stale files
            let _ = std::fs::remove_dir(path);
        } else if !kept.contains(path) && path != stamp {
            file::remove_file(path)?;
        }
    }
    file::write_atomic(&stamp, STAMP)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The longest `SKILL.md` may be. It is loaded whenever the skill is, so
    /// what does not have to be there is left to the pages it links.
    const MAX_SKILL_MD_BYTES: usize = 7000;

    fn file(name: &str) -> String {
        files()
            .unwrap()
            .into_iter()
            .find(|(path, _)| path == name)
            .unwrap_or_else(|| panic!("the skill has no {name}"))
            .1
    }

    #[test]
    fn holds_the_skill_and_the_docs_as_markdown() {
        let files = files().unwrap();
        let has = |name: &str| files.iter().any(|(path, _)| path == name);
        for name in [
            "SKILL.md",
            "docs/index.md",
            "docs/configuration.md",
            "docs/configuration/reference.md",
            "docs/configuration/reference/vars.md",
            "docs/configuration/settings.md",
            "docs/tasks/index.md",
            "docs/cli/use.md",
        ] {
            assert!(has(name), "the skill has no {name}");
        }
        assert!(files.len() > 400, "only {} files", files.len());
        // a page is Markdown, not the source of the site's page
        let settings = file("docs/configuration/settings.md");
        assert!(settings.starts_with("# Settings\n"), "{}", &settings[..80]);
        assert!(settings.contains("- Environment variable: `MISE_JOBS`"));
        assert!(!settings.contains("<Settings"));
    }

    #[test]
    fn frontmatter_names_the_skill() {
        let skill_md = file("SKILL.md");
        let frontmatter = skill_md
            .strip_prefix("---\n")
            .and_then(|rest| rest.split_once("\n---\n"))
            .map(|(frontmatter, _)| frontmatter)
            .expect("SKILL.md has no frontmatter");
        let field = |key: &str| {
            frontmatter
                .lines()
                .find_map(|line| line.strip_prefix(&format!("{key}: ")))
                .unwrap_or_else(|| panic!("SKILL.md has no {key}"))
        };
        assert_eq!(field("name"), NAME);
        let description = field("description");
        // the limits of the Agent Skills format
        assert!(!description.is_empty() && description.len() <= 1024);
        assert!(NAME.len() <= 64);
    }

    #[test]
    fn skill_md_stays_small_and_links_files_that_exist() {
        let skill_md = file("SKILL.md");
        assert!(
            skill_md.len() <= MAX_SKILL_MD_BYTES,
            "SKILL.md is {} bytes, over {MAX_SKILL_MD_BYTES}: leave detail to the docs it links",
            skill_md.len()
        );
        let files = files().unwrap();
        let mentioned = regex::Regex::new(r"[(`](docs/[A-Za-z0-9_./-]+\.md)[)`]").unwrap();
        let mut targets: Vec<&str> = mentioned
            .captures_iter(&skill_md)
            .map(|found| found.get(1).unwrap().as_str())
            .collect();
        targets.dedup();
        assert!(targets.len() >= 5, "SKILL.md links {targets:?}");
        for target in targets {
            assert!(
                files.iter().any(|(path, _)| path == target),
                "SKILL.md names {target}, which the skill does not hold"
            );
        }
    }

    #[test]
    fn writes_the_files_and_removes_stale_ones() {
        let tmp = tempfile::tempdir().unwrap();
        let skills = skills_in(tmp.path());
        assert_eq!(skills.len(), 1);
        let skill = &skills[0];
        assert_eq!(skill.tool, "mise");
        assert_eq!(skill.version, env!("CARGO_PKG_VERSION"));
        let skill_md = skill.path.join("SKILL.md");
        assert_eq!(
            std::fs::read_to_string(&skill_md).unwrap(),
            file("SKILL.md")
        );
        assert!(skill.path.join("docs/tasks/index.md").is_file());

        // a copy this mise wrote is left as it is
        std::fs::write(&skill_md, "edited").unwrap();
        refresh_in(tmp.path());
        assert_eq!(std::fs::read_to_string(&skill_md).unwrap(), "edited");

        // what an older mise left: its stamp, a changed file and a page that is gone now
        std::fs::write(skill.path.join(STAMP_FILE), "2020.1.0 0").unwrap();
        std::fs::create_dir_all(skill.path.join("docs/gone")).unwrap();
        std::fs::write(skill.path.join("docs/gone/page.md"), "old").unwrap();
        refresh_in(tmp.path());
        assert_eq!(
            std::fs::read_to_string(&skill_md).unwrap(),
            file("SKILL.md")
        );
        assert!(!skill.path.join("docs/gone").exists());
        assert_eq!(
            std::fs::read_to_string(skill.path.join(STAMP_FILE)).unwrap(),
            STAMP
        );
    }

    #[test]
    fn a_copy_whose_write_stopped_halfway_is_written_again() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join(NAME);
        write(&dir).unwrap();
        // what a write leaves that removed the stamp and then stopped
        std::fs::remove_file(dir.join(STAMP_FILE)).unwrap();
        std::fs::write(dir.join("SKILL.md"), "half").unwrap();
        write(&dir).unwrap();
        let skill = std::fs::read_to_string(dir.join("SKILL.md")).unwrap();
        assert!(skill.starts_with("---\nname: mise\n"), "{skill}");
        assert_eq!(
            std::fs::read_to_string(dir.join(STAMP_FILE)).unwrap(),
            STAMP
        );
        // the lock is beside the skill: inside it, the cleanup would remove it
        assert!(tmp.path().join("mise.lock").is_file());
        assert!(!dir.join("mise.lock").exists());
    }

    #[test]
    fn a_link_to_another_skill_of_the_name_takes_it() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        let agents = tmp.path().join("agents");
        let tool = tmp.path().join("tool/skills").join(NAME);
        for dir in [&store.join(NAME), &agents, &tool] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let link = agents.join(NAME);
        assert!(!taken_in(&agents, &store));
        file::make_symlink(&store.join(NAME), &link).unwrap();
        assert!(!taken_in(&agents, &store));
        file::remove_all(&link).unwrap();
        file::make_symlink(&tool, &link).unwrap();
        assert!(taken_in(&agents, &store));
    }

    #[test]
    fn only_the_skill_in_the_store_is_mises_own() {
        let skill = |path: PathBuf| Skill {
            name: NAME.to_string(),
            tool: NAME.to_string(),
            version: "1".to_string(),
            path,
            local: false,
            dirs: vec![],
            excluded: vec![],
        };
        assert!(is_builtin(&skill(store_dir().join(NAME))));
        assert!(!is_builtin(&skill(
            dirs::INSTALLS.join("mise/1/skills/mise")
        )));
    }

    #[test]
    fn refresh_does_not_write_a_skill_nobody_asked_for() {
        let tmp = tempfile::tempdir().unwrap();
        refresh_in(tmp.path());
        assert!(std::fs::read_dir(tmp.path()).unwrap().next().is_none());
    }
}
