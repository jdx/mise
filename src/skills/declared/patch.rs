//! A skill's `patches`: unified diffs, as `git diff` writes them, applied to a
//! copy of the files mise fetched.

use std::path::{Path, PathBuf};

use diffy::patch_set::{FileMode, FileOperation, ParseOptions, PatchKind, PatchSet};
use eyre::{Result, bail, ensure, eyre};

use crate::file;

/// One file's change, worked out before anything is written.
struct Change {
    /// The file it reads, which it removes unless `keep_from`.
    from: Option<PathBuf>,
    /// The file it writes, with `content` and `mode`.
    to: Option<PathBuf>,
    keep_from: bool,
    content: Vec<u8>,
    /// The permissions of the file a rename or copy reads, which the file it
    /// writes keeps unless `mode` says otherwise.
    permissions: Option<std::fs::Permissions>,
    mode: Option<FileMode>,
}

/// Apply `patch` to the skill in `dir`. Its paths are relative to the skill's
/// directory: under the one leading directory every diff names them with, such
/// as git's `a/` and `b/`, except in git's `rename` and `copy` lines, which
/// have none. Nothing it names may lie outside `dir`.
///
/// As with `git apply`, every file is read as it was before the patch, so a
/// patch may swap two names, and nothing is written unless all of it applies.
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
    // A plain diff names some changes without a hunk to apply: `diff -r`
    // without `-N` the files one side lacks, and any binary file. Leaving
    // them out would install a skill the patch does not describe.
    if !is_git {
        for line in patch.split(|b| *b == b'\n') {
            let line = String::from_utf8_lossy(line);
            let line = line.trim_end_matches('\r');
            if line.starts_with("Only in ") {
                bail!(
                    "it lists files with `Only in`, which it does not add or remove; write it with `diff -ruN` or `git diff`"
                );
            }
            if line.starts_with("Binary files ") && line.ends_with(" differ") {
                bail!("{line}: mise applies text diffs, not binary ones");
            }
        }
    }
    let name = |path: &Path| {
        path.strip_prefix(dir)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/")
    };
    let mut changes = vec![];
    for file_patch in PatchSet::parse_bytes(patch, format) {
        let file_patch = file_patch?;
        let mut plain_change = false;
        let (mut from, to, keep_from) = match file_patch.operation() {
            FileOperation::Rename { from, to } => {
                (Some(target(dir, from)?), Some(target(dir, to)?), false)
            }
            FileOperation::Copy { from, to } => {
                (Some(target(dir, from)?), Some(target(dir, to)?), true)
            }
            operation => match operation.strip_prefix(1) {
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
                    plain_change = !is_git;
                    (Some(path.clone()), Some(path), true)
                }
                FileOperation::Rename { .. } | FileOperation::Copy { .. } => {
                    unreachable!("matched above")
                }
            },
        };
        let changed_file = name(to.as_deref().or(from.as_deref()).unwrap_or(dir));
        let text = match file_patch.patch() {
            PatchKind::Text(text) => text,
            PatchKind::Binary(_) => {
                bail!("{changed_file}: mise applies text diffs, not binary ones")
            }
        };
        // A plain diff has no line that says a file is new or gone: `diff -N`
        // writes a missing file as an empty one. One that only adds lines to
        // a file the skill lacks makes it; one that takes every line out of a
        // file may mean to delete it or to empty it, so it needs git's
        // `deleted file mode` to say which.
        if plain_change
            && from.as_ref().is_some_and(|from| !from.exists())
            && text.hunks().iter().all(|h| h.old_range().is_empty())
        {
            from = None;
        }
        let original = match &from {
            Some(from) if from.is_file() => file::read(from)?,
            Some(from) => bail!("{} is not in the skill", name(from)),
            None => vec![],
        };
        let content =
            diffy::apply_bytes(&original, text).map_err(|err| eyre!("{changed_file}: {err}"))?;
        ensure!(
            !(plain_change && !original.is_empty() && content.is_empty()),
            "{changed_file}: a plain diff that removes every line does not say whether to delete the file or leave it empty; write it with `git diff`"
        );
        let permissions = match &from {
            Some(from) if to.as_ref() != Some(from) => Some(std::fs::metadata(from)?.permissions()),
            _ => None,
        };
        // a deletion names the whole file, which is how git checks it
        ensure!(
            to.is_some() || content.is_empty(),
            "{changed_file}: does not match the file it deletes"
        );
        changes.push(Change {
            from,
            to,
            keep_from,
            content,
            permissions,
            mode: file_patch.new_mode().copied(),
        });
    }
    ensure!(!changes.is_empty(), "it holds no diff");
    let removed: Vec<&PathBuf> = changes
        .iter()
        .filter(|c| !c.keep_from || c.to.is_none())
        .filter_map(|c| c.from.as_ref())
        .collect();
    let mut written: Vec<&PathBuf> = vec![];
    for change in &changes {
        let Some(to) = &change.to else { continue };
        // a skill is linked on every platform, and macOS and Windows keep
        // names that differ only in case as one file
        let folded = name(to).to_lowercase();
        if let Some(other) = written.iter().find(|w| name(w).to_lowercase() == folded) {
            ensure!(*other != to, "{} is written twice by the patch", name(to));
            bail!(
                "{} and {} differ only in case, which a case-insensitive file system keeps as one file",
                name(other),
                name(to)
            );
        }
        written.push(to);
        // a file that is there stays there unless the patch moves it away
        let replaces = change.from.as_ref() == Some(to) || removed.contains(&to);
        ensure!(
            replaces || !to.exists(),
            "{} is already in the skill",
            name(to)
        );
    }
    for from in removed {
        file::remove_file(from)?;
    }
    for change in &changes {
        let Some(to) = &change.to else { continue };
        if let Some(parent) = to.parent() {
            file::create_dir_all(parent)?;
        }
        file::write(to, &change.content)?;
        if let Some(permissions) = &change.permissions {
            std::fs::set_permissions(to, permissions.clone())?;
        }
        set_mode(to, change.mode.as_ref(), name(to))?;
    }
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
    fn git_renames_and_copies_name_paths_without_prefixes() {
        let dir = skill(&[("SKILL.md", SKILL), ("one.md", "1\n"), ("two.md", "2\n")]);
        let patch = "\
diff --git a/one.md b/two.md
similarity index 100%
rename from one.md
rename to two.md
diff --git a/two.md b/one.md
similarity index 100%
rename from two.md
rename to one.md
diff --git a/SKILL.md b/notes/SKILL.md
similarity index 100%
copy from SKILL.md
copy to notes/SKILL.md
";
        apply(dir.path(), patch.as_bytes()).unwrap();
        assert_eq!(read(&dir, "one.md"), "2\n");
        assert_eq!(read(&dir, "two.md"), "1\n");
        assert_eq!(read(&dir, "notes/SKILL.md"), SKILL);
        assert_eq!(read(&dir, "SKILL.md"), SKILL);
    }

    #[test]
    fn a_patch_that_fails_part_way_writes_nothing() {
        let dir = skill(&[("SKILL.md", SKILL)]);
        let patch = "\
diff --git a/new.md b/new.md
new file mode 100644
--- /dev/null
+++ b/new.md
@@ -0,0 +1 @@
+new
diff --git a/SKILL.md b/SKILL.md
--- a/SKILL.md
+++ b/SKILL.md
@@ -1,2 +1,2 @@
 ---
-name: other
+name: web
";
        assert!(apply(dir.path(), patch.as_bytes()).is_err());
        assert!(!dir.path().join("new.md").exists());
    }

    #[test]
    fn diff_n_adds_files_and_what_it_cannot_say_is_refused() {
        let dir = skill(&[("SKILL.md", SKILL), ("old.md", "gone\n")]);
        let patch = "\
diff -ruN orig/team.md changed/team.md
--- orig/team.md\t1969-12-31 18:00:00.000000000 -0600
+++ changed/team.md\t2026-12-07 08:57:12.709816060 -0600
@@ -0,0 +1 @@
+new
diff -ruN \"orig/team notes.md\" \"changed/team notes.md\"
--- \"orig/team notes.md\"\t1969-12-31 18:00:00.000000000 -0600
+++ \"changed/team notes.md\"\t2026-12-07 08:57:12.709816060 -0600
@@ -0,0 +1 @@
+notes
";
        apply(dir.path(), patch.as_bytes()).unwrap();
        assert_eq!(read(&dir, "team.md"), "new\n");
        assert_eq!(read(&dir, "team notes.md"), "notes\n");

        // deleting or emptying: a plain diff cannot say which
        let patch = "\
diff -ruN orig/old.md changed/old.md
--- orig/old.md\t2026-12-07 08:57:12.709816060 -0600
+++ changed/old.md\t1969-12-31 18:00:00.000000000 -0600
@@ -1 +0,0 @@
-gone
";
        let err = apply(dir.path(), patch.as_bytes()).unwrap_err();
        assert!(
            err.to_string().contains("write it with `git diff`"),
            "{err}"
        );
        assert_eq!(read(&dir, "old.md"), "gone\n");

        // `diff -U0` takes lines out with no context, which empties nothing
        std::fs::write(dir.path().join("old.md"), "first\nsecond\n").unwrap();
        let patch = "--- orig/old.md\n+++ changed/old.md\n@@ -1 +0,0 @@\n-first\n";
        apply(dir.path(), patch.as_bytes()).unwrap();
        assert_eq!(read(&dir, "old.md"), "second\n");

        let patch = "\
diff -ru orig/SKILL.md changed/SKILL.md
--- orig/SKILL.md\t2026-12-07 08:57:12.709816060 -0600
+++ changed/SKILL.md\t2026-12-07 08:57:12.709816060 -0600
@@ -6,3 +6,3 @@
 # Web
 
-Be thorough.
+Be brief.
Only in changed: more.md
";
        let err = apply(dir.path(), patch.as_bytes()).unwrap_err();
        assert!(err.to_string().contains("diff -ruN"), "{err}");
        let patch = patch.replace(
            "Only in changed: more.md",
            "Binary files orig/logo.png and changed/logo.png differ",
        );
        let err = apply(dir.path(), patch.as_bytes()).unwrap_err();
        assert!(err.to_string().contains("not binary ones"), "{err}");
        assert!(read(&dir, "SKILL.md").ends_with("Be thorough.\n"));
    }

    #[test]
    fn names_that_differ_only_in_case_are_refused() {
        let dir = skill(&[("SKILL.md", SKILL)]);
        let patch = "\
--- /dev/null
+++ b/notes.md
@@ -0,0 +1 @@
+a
--- /dev/null
+++ b/Notes.md
@@ -0,0 +1 @@
+b
";
        let err = apply(dir.path(), patch.as_bytes()).unwrap_err();
        assert!(err.to_string().contains("differ only in case"), "{err}");
        assert!(!dir.path().join("notes.md").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_renamed_script_stays_executable() {
        use std::os::unix::fs::PermissionsExt;

        let dir = skill(&[("SKILL.md", SKILL), ("run.sh", "echo hi\n")]);
        let script = dir.path().join("run.sh");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let patch = "\
diff --git a/run.sh b/scripts/run.sh
similarity index 100%
rename from run.sh
rename to scripts/run.sh
";
        apply(dir.path(), patch.as_bytes()).unwrap();
        let mode = std::fs::metadata(dir.path().join("scripts/run.sh"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0o111);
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
