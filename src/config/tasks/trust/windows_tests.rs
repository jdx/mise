//! Safe mode skips a task path that leads to a network share, and does not follow it to find out.
//!
//! The server these tests name does not exist, so following a path to it fails, and a path that
//! was followed would be dropped as missing instead of being skipped.

use super::*;
use crate::config::tasks::include_glob::{
    expand_bounded_task_include, task_glob_reaches_network_share,
};
use crate::config::tasks::includes::{collect_task_files_within, may_follow_to_compare};
use crate::test::SettingsGuard;
use std::fs;
use std::os::windows::fs::{symlink_dir, symlink_file};
use tempfile::TempDir;

const SHARE: &str = r"\\mise-test.invalid\share";

/// A project with links to the share, or `None` when this account may not create symlinks. The
/// first part is to be kept: the folder, and the lock of the tests that read what was skipped,
/// since looking at the project records that.
fn project() -> Result<Option<((TempDir, SettingsGuard), PathBuf)>> {
    let settings = SettingsGuard::lock();
    let tmp = TempDir::new()?;
    let root = file::desymlink_path(tmp.path());
    fs::create_dir_all(root.join("tasks/sub/deep"))?;
    fs::create_dir_all(root.join("shared"))?;
    fs::write(root.join("tasks/a.toml"), "")?;
    fs::write(root.join("tasks/sub/b.toml"), "")?;
    fs::write(root.join("shared/c.toml"), "")?;
    if symlink_dir(SHARE, root.join("linked")).is_err() {
        return Ok(None);
    }
    symlink_file(format!(r"{SHARE}\x.toml"), root.join("tasks/x.toml"))?;
    symlink_dir(SHARE, root.join("tasks/dir"))?;
    symlink_dir(root.join("shared"), root.join("tasks/inside"))?;
    symlink_dir(root.join("tasks"), root.join("shared/back"))?;
    Ok(Some(((tmp, settings), root)))
}

#[test]
fn a_share_path_is_outside_the_project() {
    // `SafeMode::on` clears the record that this reads.
    let _settings = SettingsGuard::lock();
    let tmp = TempDir::new().unwrap();
    let root = file::desymlink_path(tmp.path());
    // Even with the share itself as a bound, it is refused before it is resolved.
    let bounds = [root.clone(), PathBuf::from(SHARE)];
    for path in [
        format!(r"{SHARE}\x.toml"),
        "//mise-test.invalid/share/x.toml".into(),
        r"\\?\UNC\mise-test.invalid\share\x.toml".into(),
    ] {
        let path = Path::new(&path);
        assert_eq!(resolve_within(path, Some(&bounds)), None, "{path:?}");
        assert!(skip_task_file_outside(path, Some(&bounds)), "{path:?}");
        assert!(!skip_task_file_outside(path, None), "{path:?}");
    }
    assert!(resolve_within(&root.join("missing.toml"), Some(&bounds)).is_some());
    assert!(safe_mode_skipped_source().is_some());
}

#[test]
fn a_link_to_a_share_is_outside_the_project() -> Result<()> {
    let Some((_tmp, root)) = project()? else {
        return Ok(());
    };
    let bounds = [root.clone(), PathBuf::from(SHARE)];
    for path in ["linked", "linked/x.toml", "tasks/x.toml", "tasks/dir/x"] {
        let path = root.join(path);
        assert_eq!(resolve_within(&path, Some(&bounds)), None, "{path:?}");
        assert!(skip_task_file_outside(&path, Some(&bounds)), "{path:?}");
    }
    assert!(!skip_task_file_outside(
        &root.join("tasks/inside/c.toml"),
        Some(&bounds)
    ));
    Ok(())
}

#[test]
fn an_include_that_leads_to_a_share_is_left_for_the_caller_to_skip() -> Result<()> {
    let Some((_tmp, root)) = project()? else {
        return Ok(());
    };
    let bounds = [root.clone()];
    let expand = |pattern: &str| expand_bounded_task_include(&root, pattern, &[], Some(&bounds));
    // A path that was looked at would be missing here, and dropped without a record.
    for include in [
        format!(r"{SHARE}\tasks"),
        "linked".into(),
        "linked/tasks".into(),
    ] {
        let paths = expand(&include);
        assert_eq!(paths, vec![root.join(&include)], "{include}");
        assert!(skip_task_file_outside(&paths[0], Some(&bounds)));
    }
    for include in [format!(r"{SHARE}\*.toml"), "linked/*.toml".into()] {
        assert_eq!(expand(&include), Vec::<PathBuf>::new(), "{include}");
    }
    assert_eq!(
        expand("tasks/*.toml"),
        vec![root.join("tasks/a.toml"), root.join("tasks/x.toml")]
    );
    // Only folders the walk enters: not `tasks/dir`.
    assert_eq!(
        expand("tasks/*/*.toml"),
        vec![
            root.join("tasks/inside/c.toml"),
            root.join("tasks/sub/b.toml")
        ]
    );
    // `glob` expands these, and would follow the links below `tasks`.
    assert_eq!(expand("tasks/**"), Vec::<PathBuf>::new());
    // `glob` cannot read a `\\?\` path, which project folders are not written as.
    let plain = dunce::simplified(&root);
    assert_eq!(
        expand_bounded_task_include(plain, "tasks/sub/**", &[], Some(&bounds)),
        vec![plain.join("tasks/sub/deep")]
    );
    assert!(task_glob_reaches_network_share(&root, "tasks/*/x"));
    assert!(task_glob_reaches_network_share(&root, "tasks/*/../y"));
    // The links next to `.foo1`, which the pattern does not match, do not count.
    std::fs::create_dir(root.join(".foo1"))?;
    std::fs::write(root.join(".foo1/a.toml"), "")?;
    assert_eq!(expand(".foo*/*.toml"), vec![root.join(".foo1/a.toml")]);
    assert!(!task_glob_reaches_network_share(&root, ".foo*/*.toml"));
    assert!(!task_glob_reaches_network_share(&root, ".foo*"));
    // `.*` matches `..` too, which leaves the folder; `.foo*` cannot.
    assert!(task_glob_reaches_network_share(&root, "tasks/sub/.*/x"));
    assert!(!task_glob_reaches_network_share(&root, "tasks/sub/.foo*/x"));
    assert!(!task_glob_reaches_network_share(&root, "tasks/sub/*"));
    // `glob` refuses this one, so nothing is gone through for it.
    assert!(!task_glob_reaches_network_share(&root, "tasks/**["));
    // A link counts only where `glob` follows it: these end at the link, or do not match it.
    assert!(!task_glob_reaches_network_share(&root, "tasks/*"));
    assert!(!task_glob_reaches_network_share(&root, "tasks/s*/x"));
    assert!(task_glob_reaches_network_share(&root, "tasks/*/"));
    assert!(task_glob_reaches_network_share(&root, "tasks/**/x"));
    assert!(!task_glob_reaches_network_share(&root, "tasks/sub/**/x"));
    // `glob` opens a name without a wildcard, and Windows does not mind its case.
    std::fs::create_dir_all(root.join("tasks/sub/inner"))?;
    symlink_dir(SHARE, root.join("tasks/sub/inner/remote"))?;
    assert!(task_glob_reaches_network_share(
        &root,
        "tasks/sub/*/REMOTE/*"
    ));
    assert!(task_glob_reaches_network_share(
        &root,
        "tasks/s*/INNER/r*/*"
    ));
    assert!(!task_glob_reaches_network_share(
        &root,
        "tasks/sub/*/OTHER/*"
    ));
    // The `glob` crate follows a link that is itself a match, which is not done otherwise.
    assert!(!task_glob_reaches_network_share(&root, "tasks/s*/inner/r*"));
    assert!(!task_glob_reaches_network_share(
        &root,
        "tasks/s*/inner/remote"
    ));
    for start in [plain.join("tasks"), plain.join("other/../tasks")] {
        for end in ["s*/inner/r*", "s*/inner/remote"] {
            let pattern = start.join(end);
            assert!(
                task_glob_reaches_network_share(&root, &pattern.to_string_lossy()),
                "{pattern:?}"
            );
        }
    }
    assert!(task_glob_reaches_network_share(
        &root,
        "other/../tasks/s*/inner/r*"
    ));
    Ok(())
}

#[test]
fn the_walk_of_a_task_folder_does_not_enter_a_share() -> Result<()> {
    let Some((_tmp, root)) = project()? else {
        return Ok(());
    };
    let mut files =
        collect_task_files_within(&root.join("tasks"), &[], Some(std::slice::from_ref(&root)))?;
    files.sort();
    assert_eq!(
        files,
        vec![
            root.join("tasks/a.toml"),
            root.join("tasks/inside/c.toml"),
            root.join("tasks/sub/b.toml"),
        ]
    );
    Ok(())
}

#[test]
fn an_exclude_is_followed_only_to_a_share_its_path_is_on() -> Result<()> {
    let Some((_tmp, root)) = project()? else {
        return Ok(());
    };
    let bounds = [root.clone()];
    let share = Path::new(SHARE);
    let local = root.join("tasks/a.toml");
    // Neither side of a project's include may lead to a share.
    assert!(may_follow_to_compare(&local, &root, Some(&bounds)));
    assert!(!may_follow_to_compare(&local, share, Some(&bounds)));
    assert!(!may_follow_to_compare(
        &root.join("linked"),
        share,
        Some(&bounds)
    ));
    // Global config's include, which has no bounds, is on the share already.
    assert!(may_follow_to_compare(&root.join("linked"), share, None));
    assert!(!may_follow_to_compare(&local, share, None));
    Ok(())
}

#[test]
fn a_git_link_to_a_share_marks_a_checkout_without_being_followed() -> Result<()> {
    let Some((_tmp, root)) = project()? else {
        return Ok(());
    };
    assert!(!is_checkout(&root));
    symlink_dir(SHARE, root.join(".git"))?;
    // The share does not exist, so a link that was followed would not count.
    assert!(is_checkout(&root));
    Ok(())
}
