//! A skill's `patches`: unified diffs, as `git diff` writes them, applied to a
//! copy of the files mise fetched.

use std::path::{Path, PathBuf};

use diffy::patch_set::{FileMode, FileOperation, ParseOptions, PatchKind, PatchSet};
use eyre::{Result, bail, ensure, eyre};

use crate::file;

/// Apply `patch` to the skill in `dir`. Its paths are relative to the skill's
/// directory, under the one leading directory every diff names them with, such
/// as git's `a/` and `b/`. Nothing it names may lie outside `dir`.
pub(super) fn apply(dir: &Path, patch: &[u8]) -> Result<()> {
    // git's own sections, or else plain `diff -u` ones, as `git apply` reads
    // them
    let is_git = patch
        .split(|b| *b == b'\n')
        .any(|line| line.starts_with(b"diff --git "));
    let format = if is_git {
        ParseOptions::gitdiff()
    } else {
        ParseOptions::unidiff()
    };
    let mut changed = 0;
    for file_patch in PatchSet::parse_bytes(patch, format) {
        let file_patch = file_patch?;
        let kind = file_patch.patch();
        let (from, to, keep_from) = match file_patch.operation().strip_prefix(1) {
            FileOperation::Create(path) => (None, Some(target(dir, &path)?), false),
            FileOperation::Delete(path) => (Some(target(dir, &path)?), None, false),
            FileOperation::Modify { original, modified } => {
                ensure!(
                    original == modified,
                    "{} and {} name different files; a rename needs git's `rename from` and `rename to` lines",
                    show(&original),
                    show(&modified)
                );
                let path = target(dir, &modified)?;
                (Some(path.clone()), Some(path), true)
            }
            FileOperation::Rename { from, to } => {
                (Some(target(dir, &from)?), Some(target(dir, &to)?), false)
            }
            FileOperation::Copy { from, to } => {
                (Some(target(dir, &from)?), Some(target(dir, &to)?), true)
            }
        };
        let name = |path: &Path| {
            path.strip_prefix(dir)
                .unwrap_or(path)
                .to_string_lossy()
                .replace('\\', "/")
        };
        let original = match &from {
            Some(from) if from.is_file() => file::read(from)?,
            Some(from) => bail!("{} is not in the skill", name(from)),
            None => vec![],
        };
        let changed_file = name(to.as_deref().or(from.as_deref()).unwrap_or(dir));
        let patched = match kind {
            PatchKind::Text(text) => {
                diffy::apply_bytes(&original, text).map_err(|err| eyre!("{changed_file}: {err}"))?
            }
            PatchKind::Binary(_) => {
                bail!("{changed_file}: mise applies text diffs, not binary ones")
            }
        };
        if let Some(to) = &to {
            if from.as_ref() != Some(to) {
                ensure!(!to.exists(), "{} is already in the skill", name(to));
            }
            if let Some(parent) = to.parent() {
                file::create_dir_all(parent)?;
            }
            file::write(to, &patched)?;
            set_mode(to, file_patch.new_mode(), name(to))?;
        } else {
            // a deletion names the whole file, which is how git checks it
            ensure!(
                patched.is_empty(),
                "{}: does not match the file it deletes",
                name(from.as_deref().unwrap_or(dir))
            );
        }
        if let Some(from) = from
            && !keep_from
        {
            file::remove_file(&from)?;
        }
        changed += 1;
    }
    ensure!(changed > 0, "it holds no diff");
    Ok(())
}

/// The file `path` names in the skill at `dir`. A path that could reach out
/// of it is refused, as is one Windows would read differently.
fn target(dir: &Path, path: &[u8]) -> Result<PathBuf> {
    let text = std::str::from_utf8(path).map_err(|_| eyre!("{} is not UTF-8", show(path)))?;
    let plain = !text.is_empty()
        && !text.contains(['\\', ':'])
        && !text.chars().any(char::is_control)
        && text.split('/').all(|part| !matches!(part, "" | "." | ".."));
    ensure!(
        plain,
        "{} is not a path inside the skill's directory",
        show(path)
    );
    Ok(text
        .split('/')
        .fold(dir.to_path_buf(), |p, part| p.join(part)))
}

fn show(path: &[u8]) -> String {
    format!("{:?}", String::from_utf8_lossy(path))
}

/// Give `path` the mode the diff gives it. A skill mise fetched holds only
/// files and directories, so a patch does not add links to it.
fn set_mode(path: &Path, mode: Option<&FileMode>, name: String) -> Result<()> {
    match mode {
        None => Ok(()),
        Some(FileMode::Symlink | FileMode::Gitlink) => {
            bail!("{name}: a skill holds only files and directories, not links or submodules")
        }
        Some(FileMode::Executable) => file::make_executable(path),
        Some(FileMode::Regular) => make_regular(path),
    }
}

#[cfg(unix)]
fn make_regular(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let mode = std::fs::metadata(path)?.permissions().mode();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode & !0o111))?;
    Ok(())
}

#[cfg(not(unix))]
fn make_regular(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skill(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, content) in files {
            let path = dir.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        dir
    }

    fn read(dir: &tempfile::TempDir, name: &str) -> String {
        std::fs::read_to_string(dir.path().join(name)).unwrap()
    }

    const SKILL: &str =
        "---\nname: web\ndescription: Use for any web work.\n---\n\n# Web\n\nBe thorough.\n";

    #[test]
    fn a_git_diff_changes_creates_and_deletes_files() {
        let dir = skill(&[("SKILL.md", SKILL), ("old.md", "gone\n")]);
        let patch = "\
diff --git a/SKILL.md b/SKILL.md
index 1111111..2222222 100644
--- a/SKILL.md
+++ b/SKILL.md
@@ -1,4 +1,4 @@
 ---
 name: web
-description: Use for any web work.
+description: Use only for our landing pages.
 ---
diff --git a/refs/team.md b/refs/team.md
new file mode 100644
index 0000000..3333333
--- /dev/null
+++ b/refs/team.md
@@ -0,0 +1 @@
+Our rules.
diff --git a/old.md b/old.md
deleted file mode 100644
index 4444444..0000000
--- a/old.md
+++ /dev/null
@@ -1 +0,0 @@
-gone
";
        apply(dir.path(), patch.as_bytes()).unwrap();
        assert!(read(&dir, "SKILL.md").contains("description: Use only for our landing pages."));
        assert!(read(&dir, "SKILL.md").ends_with("Be thorough.\n"));
        assert_eq!(read(&dir, "refs/team.md"), "Our rules.\n");
        assert!(!dir.path().join("old.md").exists());
    }

    #[test]
    fn a_plain_unified_diff_applies() {
        let dir = skill(&[("SKILL.md", SKILL)]);
        let patch = "\
--- web.orig/SKILL.md\t2026-12-01 10:00:00
+++ web/SKILL.md\t2026-12-01 10:01:00
@@ -6,3 +6,3 @@
 # Web

-Be thorough.
+Be brief.
";
        apply(dir.path(), patch.as_bytes()).unwrap();
        assert!(read(&dir, "SKILL.md").ends_with("Be brief.\n"));
    }

    #[test]
    fn a_hunk_that_no_longer_matches_fails() {
        let dir = skill(&[("SKILL.md", SKILL)]);
        let patch = "\
--- a/SKILL.md
+++ b/SKILL.md
@@ -1,3 +1,3 @@
 ---
-name: other
+name: web
 description: Use for any web work.
";
        let err = apply(dir.path(), patch.as_bytes()).unwrap_err();
        assert!(err.to_string().contains("SKILL.md"), "{err}");
        assert!(err.to_string().contains("hunk #1"), "{err}");
    }

    #[test]
    fn paths_out_of_the_skill_are_refused() {
        for path in ["../x", "/etc/x", "a//x", "./x", "c:x", "a\\x"] {
            let dir = skill(&[("SKILL.md", SKILL)]);
            let patch = format!("--- /dev/null\n+++ b/{path}\n@@ -0,0 +1 @@\n+x\n");
            assert!(apply(dir.path(), patch.as_bytes()).is_err(), "{path}");
        }
    }

    #[test]
    fn a_missing_file_or_an_empty_patch_fails() {
        let dir = skill(&[("SKILL.md", SKILL)]);
        let patch = "--- a/missing.md\n+++ b/missing.md\n@@ -1 +1 @@\n-a\n+b\n";
        let err = apply(dir.path(), patch.as_bytes()).unwrap_err();
        assert!(
            err.to_string().contains("missing.md is not in the skill"),
            "{err}"
        );
        assert!(apply(dir.path(), b"just words\n").is_err());
        let patch = "--- /dev/null\n+++ b/SKILL.md\n@@ -0,0 +1 @@\n+x\n";
        let err = apply(dir.path(), patch.as_bytes()).unwrap_err();
        assert!(err.to_string().contains("already in the skill"), "{err}");
    }
}
