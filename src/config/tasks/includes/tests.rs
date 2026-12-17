use super::*;
use std::fs;
use tempfile::TempDir;

#[test]
fn test_collect_task_files_skips_dangling_symlinks() -> Result<()> {
    let tmp = TempDir::new()?;
    let task = tmp.path().join("task");
    fs::write(&task, "echo ok")?;
    std::os::unix::fs::symlink("missing", tmp.path().join("dangling"))?;

    assert_eq!(collect_task_files(tmp.path(), &[])?, vec![task]);

    Ok(())
}

#[test]
fn test_collect_task_files_prunes_excluded_directories() -> Result<()> {
    let tmp = TempDir::new()?;
    let excluded = tmp.path().join("excluded");
    fs::create_dir(&excluded)?;
    fs::write(excluded.join("pyproject.toml"), "[project]")?;
    let task = tmp.path().join("task");
    fs::write(&task, "echo ok")?;

    assert_eq!(
        collect_task_files(tmp.path(), std::slice::from_ref(&excluded))?,
        vec![task]
    );

    Ok(())
}

#[test]
fn test_collect_task_files_follows_valid_directory_symlinks() -> Result<()> {
    let tmp = TempDir::new()?;
    let target = tmp.path().join("target");
    fs::create_dir(&target)?;
    fs::write(target.join("task"), "echo ok")?;
    let root = tmp.path().join("root");
    fs::create_dir(&root)?;
    std::os::unix::fs::symlink(&target, root.join("linked"))?;

    assert_eq!(
        collect_task_files(&root, &[])?,
        vec![root.join("linked/task")]
    );

    Ok(())
}

/// Safe mode would skip every file below a link to a directory outside the project, so the
/// walk does not go into it: it could be large, or unreadable and fail the walk. A link that
/// stays inside is still followed.
#[test]
fn test_collect_task_files_within_does_not_follow_links_out_of_bounds() -> Result<()> {
    let tmp = TempDir::new()?;
    let base = fs::canonicalize(tmp.path())?;
    let project = base.join("project");
    let root = project.join("mise-tasks");
    fs::create_dir_all(project.join("shared"))?;
    fs::create_dir_all(&root)?;
    fs::create_dir_all(base.join("outside"))?;
    fs::write(project.join("shared/inside"), "echo ok")?;
    fs::write(base.join("outside/private"), "echo private")?;
    std::os::unix::fs::symlink(project.join("shared"), root.join("shared"))?;
    std::os::unix::fs::symlink(base.join("outside"), root.join("outside"))?;

    // control: without bounds both links are followed
    assert_eq!(
        collect_task_files(&root, &[])?.len(),
        2,
        "{:?}",
        collect_task_files(&root, &[])?
    );
    assert_eq!(
        collect_task_files_within(&root, &[], Some(std::slice::from_ref(&project)))?,
        vec![root.join("shared/inside")]
    );

    Ok(())
}

#[test]
fn test_collect_task_files_skips_links_back_into_the_walk() -> Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path().join("tasks");
    fs::create_dir(&root)?;
    let task = root.join("healthy");
    fs::write(&task, "echo ok")?;

    // The control: the same tree one link earlier. Without it, "the loop changed nothing"
    // is not something this test can claim.
    let before = collect_task_files(&root, &[])?;
    assert_eq!(before, vec![task]);

    // A `current`-style link pointing at the directory being walked. Nothing under it is
    // lost -- it is the same directory, already visited -- so it must not fail the walk.
    std::os::unix::fs::symlink(&root, root.join("current"))?;

    assert_eq!(collect_task_files(&root, &[])?, before);

    Ok(())
}

/// Links that only ever lead forward are not loops to walkdir, but each level of
/// four links to the next one multiplies the paths to the last level by four.
/// The walk stops at its entry limit instead of following every route.
#[test]
fn test_collect_task_files_stops_at_the_entry_limit() -> Result<()> {
    fn maze(base: &Path, links_per_level: usize) -> Result<PathBuf> {
        let root = base.join("mise-tasks");
        fs::create_dir_all(&root)?;
        let levels = 8;
        for n in 0..=levels {
            fs::create_dir_all(base.join(format!("maze/{n}")))?;
        }
        std::os::unix::fs::symlink(base.join("maze/0"), root.join("all"))?;
        for n in 0..levels {
            for l in 0..links_per_level {
                std::os::unix::fs::symlink(
                    base.join(format!("maze/{}", n + 1)),
                    base.join(format!("maze/{n}/{l}")),
                )?;
            }
        }
        fs::write(base.join(format!("maze/{levels}/task")), "echo ok")?;
        Ok(root)
    }

    let control = TempDir::new()?;
    let root = maze(control.path(), 1)?;
    assert_eq!(
        collect_task_files_with_limit(&root, &[], None, 1_000)?.len(),
        1
    );

    let hostile = TempDir::new()?;
    let root = maze(hostile.path(), 4)?;
    let err = collect_task_files_with_limit(&root, &[], None, 1_000).unwrap_err();
    assert!(err.to_string().contains("more than 1000 entries"), "{err}");

    Ok(())
}

#[test]
fn test_collect_task_files_preserves_unresolvable_symlink_errors() -> Result<()> {
    // Renamed from `..._preserves_symlink_loop_errors`: what it pins is a link that cannot be
    // resolved at all. `fs::metadata` fails with ELOOP before walkdir gets as far as its own
    // ancestor check, so this arrives as an io error rather than a `loop_ancestor` one and is
    // deliberately still fatal -- unlike the case above, nothing was reached through it.
    let tmp = TempDir::new()?;
    std::os::unix::fs::symlink("loop", tmp.path().join("loop"))?;

    assert!(collect_task_files(tmp.path(), &[]).is_err());

    Ok(())
}
