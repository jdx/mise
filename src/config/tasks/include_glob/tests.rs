use super::*;
use crate::config::is_task_path_excluded;
use jdx_err::Result;
use std::fs;
use tempfile::TempDir;

/// Inside the project, the safe-mode walk of a task include glob finds what `glob` finds, in
/// the same order.
#[test]
fn test_glob_task_include_within_matches_glob() -> Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path().canonicalize()?;
    for file in [
        "tasks/a.toml",
        "tasks/b.sh",
        "tasks/.hidden.toml",
        "tasks/x/build.toml",
        "tasks/x/y/deep.toml",
        "tasks/z/build.toml",
        "tasks/.dot/build.toml",
        "tasks/z.toml/build.toml",
        "other/build.toml",
    ] {
        let path = root.join(file);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(path, "")?;
    }
    std::os::unix::fs::symlink(root.join("tasks/x"), root.join("tasks/inside"))?;
    let bounds = vec![root.clone()];
    for pattern in [
        "tasks/*.toml",
        "tasks/*",
        "tasks/*/",
        "tasks/*/build.toml",
        "tasks/*/*.toml",
        "tasks/**/*.toml",
        "tasks/**/build.toml",
        "*/build.toml",
        "**/*.toml",
        "./tasks/*/build.toml",
        "tasks/[xz]/build.toml",
        "missing/*.toml",
    ] {
        assert_eq!(
            glob_task_include_within(&root, pattern, &[], &bounds),
            Some(glob(&root, pattern)?),
            "{pattern}"
        );
    }
    for pattern in ["tasks/*/../a.toml", "tasks/.*", "tasks/**"] {
        assert_eq!(
            glob_task_include_within(&root, pattern, &[], &bounds),
            None,
            "{pattern}"
        );
    }
    Ok(())
}

/// A link back to a folder above it inside the project is followed as `glob` follows it, for
/// the rest of a glob of fixed depth. `**` does not go round: it stops at a link back to a
/// folder it is already in, whose files it finds by the shorter path.
#[test]
fn test_glob_task_include_within_follows_a_link_back_up() -> Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path().canonicalize()?;
    fs::create_dir_all(root.join("tasks/own"))?;
    fs::write(root.join("tasks/own/build.toml"), "")?;
    std::os::unix::fs::symlink(&root, root.join("tasks/up"))?;
    let bounds = vec![root.clone()];
    for pattern in [
        "tasks/*/tasks/*/build.toml",
        "tasks/up/tasks/own/build.toml",
    ] {
        let found = glob_task_include_within(&root, pattern, &[], &bounds);
        assert_eq!(found, Some(glob(&root, pattern)?), "{pattern}");
    }
    assert_eq!(
        glob_task_include_within(&root, "tasks/*/tasks/*/build.toml", &[], &bounds),
        Some(vec![root.join("tasks/up/tasks/own/build.toml")])
    );
    assert_eq!(
        walk_task_include_glob(&root, "tasks/**/build.toml", &[], &bounds, 1_000),
        Some(TaskGlobWalk {
            // `tasks/up/tasks` is `tasks` again, which `**` is already in
            paths: vec![root.join("tasks/own/build.toml")],
            incomplete: false,
            skipped_outside: false,
        })
    );
    Ok(())
}

/// A path round a loop `**` cuts off is not under an exclude written for the shorter path, so
/// `glob` finds a task in an excluded folder by it when the task is a link to a file no exclude
/// covers. The walk does not look for it, so it counts as incomplete, and `mise prune` keeps
/// the tools such a task could need.
#[test]
fn test_walk_task_include_glob_is_incomplete_when_a_loop_hides_an_excluded_folder() -> Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path().canonicalize()?;
    fs::create_dir_all(root.join("allowed"))?;
    fs::write(root.join("allowed/t.toml"), "")?;
    fs::create_dir_all(root.join("tasks/a"))?;
    std::os::unix::fs::symlink(root.join("allowed/t.toml"), root.join("tasks/a/t.toml"))?;
    fs::create_dir_all(root.join("tasks/b"))?;
    std::os::unix::fs::symlink(root.join("tasks"), root.join("tasks/b/loop"))?;
    let bounds = vec![root.clone()];
    let excludes = vec![root.join("tasks/a")];
    let longer = root.join("tasks/b/loop/a/t.toml");
    assert!(!is_task_path_excluded(&longer, &excludes, None));
    assert_eq!(glob(&root, "tasks/b/loop/a/*.toml")?, vec![longer]);
    let walk = |pattern: &str, excludes: &[PathBuf]| {
        walk_task_include_glob(&root, pattern, excludes, &bounds, 1_000).unwrap()
    };
    assert!(walk("tasks/**/*.toml", &excludes).incomplete);
    // nothing is excluded, so the shorter path finds every task
    assert!(!walk("tasks/**/*.toml", &[]).incomplete);
    // from `tasks/b` the walk reaches the task by the longer path itself
    let from_b = walk("tasks/b/**/*.toml", &excludes);
    assert!(!from_b.incomplete);
    assert_eq!(from_b.paths, vec![root.join("tasks/b/loop/a/t.toml")]);
    fs::remove_file(root.join("tasks/b/loop"))?;
    // no loop: the exclude covers every path to the task
    assert!(!walk("tasks/**/*.toml", &excludes).incomplete);
    // a loop back to `tasks/b` only goes round `tasks/b`, not the excluded `tasks/a`
    std::os::unix::fs::symlink(root.join("tasks/b"), root.join("tasks/b/self"))?;
    assert!(!walk("tasks/**/*.toml", &excludes).incomplete);
    // an excluded folder below a loop's folder is found by its ancestors
    fs::create_dir_all(root.join("tasks/b/c/d"))?;
    let below = vec![root.join("tasks/b/c/d")];
    assert!(walk("tasks/**/*.toml", &below).incomplete);
    Ok(())
}

/// A folder the walk cannot list, or listing past the entry limit, makes the walk incomplete,
/// so safe mode records the include as skipped.
#[test]
fn test_walk_task_include_glob_reports_what_it_could_not_list() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new()?;
    let root = tmp.path().canonicalize()?;
    for dir in ["tasks/a", "tasks/b", "tasks/locked"] {
        fs::create_dir_all(root.join(dir))?;
        fs::write(root.join(dir).join("build.toml"), "")?;
    }
    let bounds = vec![root.clone()];
    let walk = |pattern: &str, limit: usize| {
        walk_task_include_glob(&root, pattern, &[], &bounds, limit).unwrap()
    };
    assert!(!walk("tasks/*/build.toml", 1_000).incomplete);
    assert!(walk("tasks/**/build.toml", 3).incomplete);

    let locked = root.join("tasks/locked");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000))?;
    // root can list any folder, so only check where the folder is really unreadable
    let unreadable = fs::read_dir(&locked).is_err();
    let result = walk("tasks/*/*.toml", 1_000);
    let recursive = walk("tasks/**/*.toml", 1_000);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755))?;
    if unreadable {
        assert!(result.incomplete);
        assert!(recursive.incomplete);
        assert_eq!(
            result.paths,
            vec![
                root.join("tasks/a/build.toml"),
                root.join("tasks/b/build.toml")
            ]
        );
    }
    Ok(())
}

/// A folder with more entries than the walk may still list makes it incomplete, and the walk
/// stops reading it there.
#[test]
fn test_task_glob_walker_stops_at_its_entry_limit() -> Result<()> {
    let tmp = TempDir::new()?;
    for n in 0..5 {
        fs::write(tmp.path().join(format!("{n}.toml")), "")?;
    }
    let mut walker = TaskGlobWalker::new(tmp.path(), &[], &[], &[], 2);
    assert!(walker.list(tmp.path()).is_empty());
    assert!(walker.incomplete);
    assert_eq!(walker.budget, 0);

    // A folder listed again, as `**` and the component after it do, is read once, but each
    // listing counts against the cap on work, which is the entry limit for each component.
    let segments = vec![TaskGlobSegment::AnyFolders, TaskGlobSegment::AnyFolders];
    let mut walker = TaskGlobWalker::new(tmp.path(), &segments, &[], &[], 5);
    assert_eq!(walker.list(tmp.path()).len(), 5);
    assert_eq!(walker.list(tmp.path()).len(), 5);
    assert_eq!(walker.budget, 0);
    assert!(!walker.incomplete);
    assert!(walker.list(tmp.path()).is_empty());
    assert!(walker.incomplete);
    Ok(())
}

/// Several `**` reach the same folders many times: the walk goes through each once per
/// component and gives each match once.
#[test]
fn test_walk_task_include_glob_with_several_any_folders() -> Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path().canonicalize()?;
    let mut expected = vec![];
    for a in ["x", "y", "z"] {
        for b in ["x", "y", "z"] {
            for c in ["x", "y", "z"] {
                let dir = root.join("tasks").join(a).join(b).join(c);
                fs::create_dir_all(&dir)?;
                for path in [dir.join("build.toml"), dir.parent().unwrap().join("b.toml")] {
                    if !expected.contains(&path) {
                        fs::write(&path, "")?;
                        expected.push(path);
                    }
                }
            }
        }
    }
    expected.sort();
    let bounds = vec![root.clone()];
    let pattern = "tasks/**/**/**/*.toml";
    let walk = walk_task_include_glob(&root, pattern, &[], &bounds, 1_000).unwrap();
    assert_eq!(walk.paths, expected);
    assert!(!walk.incomplete);
    let mut globbed = glob(&root, pattern)?;
    globbed.sort();
    globbed.dedup();
    assert_eq!(walk.paths, globbed);

    // The tree has 75 entries. Each component goes through each folder once, so the folders
    // listed again by every `**` fit in the cap on work as long as the tree fits in the limit.
    let deep = "tasks/**/**/**/**/**/*.toml";
    let walk = walk_task_include_glob(&root, deep, &[], &bounds, 75).unwrap();
    assert_eq!(walk.paths, expected);
    assert!(!walk.incomplete);
    assert!(
        walk_task_include_glob(&root, deep, &[], &bounds, 74)
            .unwrap()
            .incomplete
    );
    Ok(())
}

/// The matchers go through each name of a path once for each segment, so many `**` stay quick.
#[test]
fn test_task_glob_matchers_with_many_any_folders() -> Result<()> {
    let mut segments = (0..30).map(|_| TaskGlobSegment::AnyFolders).collect_vec();
    segments.push(TaskGlobSegment::Literal("build.toml".into()));
    let deep = (0..40).map(|n| format!("d{n}")).collect_vec();
    let mut file = deep.clone();
    file.push("build.toml".into());
    let mut other = deep.clone();
    other.push("other.toml".into());

    assert!(task_glob_matches(&file, &segments));
    assert!(!task_glob_matches(&other, &segments));
    assert!(!task_glob_matches(&deep, &segments));
    assert!(task_glob_matches_below(&deep, &segments));
    assert!(task_glob_matches_below(&file, &segments));
    assert!(!task_glob_matches(&[], &segments));
    assert!(task_glob_matches(&["build.toml".into()], &segments));

    let fixed = vec![
        TaskGlobSegment::Name(glob::Pattern::new("d*")?),
        TaskGlobSegment::Literal("build.toml".into()),
    ];
    assert!(task_glob_matches(
        &["d1".into(), "build.toml".into()],
        &fixed
    ));
    assert!(!task_glob_matches_below(
        &["d1".into(), "build.toml".into()],
        &fixed
    ));
    assert!(task_glob_matches_below(&["d1".into()], &fixed));
    assert!(!task_glob_matches_below(&["x".into()], &fixed));
    // Every `**` stays reachable down the whole path, which is the most work there can be.
    let (_, steps) = task_glob_positions_counted(&file, &segments);
    assert!(steps <= file.len() * segments.len(), "{steps}");
    assert!(steps >= file.len() * 30, "{steps}");
    Ok(())
}

/// A match that is a link out of the project, with nothing below it that could also match, is
/// left to the caller, which can exclude it by where it resolves: the walk records no
/// safe-mode skip for it. One that a `**` could match below is recorded.
#[test]
fn test_walk_task_include_glob_leaves_a_matching_link_out_to_the_caller() -> Result<()> {
    let tmp = TempDir::new()?;
    let base = tmp.path().canonicalize()?;
    let project = base.join("project");
    let outside = base.join("outside");
    fs::create_dir_all(project.join("tasks/own"))?;
    fs::create_dir_all(&outside)?;
    std::os::unix::fs::symlink(&outside, project.join("tasks/own/out"))?;
    let bounds = vec![project.clone()];
    let segments = vec![
        TaskGlobSegment::AnyFolders,
        TaskGlobSegment::Name(glob::Pattern::new("out")?),
    ];
    let root = project.join("tasks");
    let walker = TaskGlobWalker::new(&root, &segments, &[], &bounds, 1_000);
    let link = walker.names(&root.join("own/out"));
    assert!(task_glob_matches(&link, &segments));
    // `own/out/x/out` would match too
    assert!(task_glob_matches_below(&link, &segments));
    assert!(!task_glob_matches(
        &walker.names(&root.join("own")),
        &segments
    ));
    let fixed = vec![
        TaskGlobSegment::Name(glob::Pattern::new("*")?),
        TaskGlobSegment::Name(glob::Pattern::new("out")?),
    ];
    assert!(task_glob_matches(&link, &fixed));
    assert!(!task_glob_matches_below(&link, &fixed));

    assert_eq!(
        walk_task_include_glob(&project, "tasks/*/out", &[], &bounds, 1_000),
        Some(TaskGlobWalk {
            paths: vec![project.join("tasks/own/out")],
            incomplete: false,
            skipped_outside: false,
        })
    );
    // A deeper match could be below the link, so the walk records it as skipped.
    assert_eq!(
        walk_task_include_glob(&project, "tasks/**/out", &[], &bounds, 1_000),
        Some(TaskGlobWalk {
            paths: vec![project.join("tasks/own/out")],
            incomplete: false,
            skipped_outside: true,
        })
    );
    // The caller excludes it by where it resolves.
    let excludes = vec![outside.clone()];
    let found = expand_bounded_task_include(&project, "tasks/*/out", &excludes, Some(&bounds));
    assert!(
        found
            .iter()
            .all(|path| is_task_path_excluded(path, &excludes, None)),
        "{found:?}"
    );
    Ok(())
}

/// The walk does not enter a folder an exclude covers as written, so one it cannot read does
/// not make it incomplete.
#[test]
fn test_walk_task_include_glob_skips_an_excluded_folder() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new()?;
    let root = tmp.path().canonicalize()?;
    for dir in ["tasks/a", "tasks/locked"] {
        fs::create_dir_all(root.join(dir))?;
        fs::write(root.join(dir).join("build.toml"), "")?;
    }
    let bounds = vec![root.clone()];
    let excludes = vec![root.join("tasks/locked")];
    let locked = root.join("tasks/locked");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000))?;
    let unreadable = fs::read_dir(&locked).is_err();
    let fixed = walk_task_include_glob(&root, "tasks/*/*.toml", &excludes, &bounds, 1_000);
    let recursive = walk_task_include_glob(&root, "tasks/**/*.toml", &excludes, &bounds, 1_000);
    let unexcluded = walk_task_include_glob(&root, "tasks/*/*.toml", &[], &bounds, 1_000);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755))?;
    for walk in [fixed, recursive] {
        assert_eq!(
            walk,
            Some(TaskGlobWalk {
                paths: vec![root.join("tasks/a/build.toml")],
                incomplete: false,
                skipped_outside: false,
            })
        );
    }
    // root can list any folder, so only check where the folder is really unreadable
    if unreadable {
        assert!(unexcluded.unwrap().incomplete);
    }
    Ok(())
}

/// In safe mode a task include glob does not walk into a link to a folder outside the
/// project: nothing below it is listed. A link that is itself a match is still returned, for
/// the caller to skip.
#[test]
fn test_bounded_task_include_does_not_enter_a_link_outside() -> Result<()> {
    let tmp = TempDir::new()?;
    let base = tmp.path().canonicalize()?;
    let project = base.join("project");
    let outside = base.join("outside");
    fs::create_dir_all(project.join("tasks/own"))?;
    fs::write(project.join("tasks/own/build.toml"), "")?;
    fs::create_dir_all(outside.join("nested"))?;
    fs::write(outside.join("build.toml"), "")?;
    fs::write(outside.join("nested/build.toml"), "")?;
    std::os::unix::fs::symlink(&outside, project.join("tasks/out"))?;
    let bounds = vec![project.clone()];

    let unbounded = expand_task_include(&project, "tasks/**/build.toml");
    assert!(unbounded.contains(&project.join("tasks/out/nested/build.toml")));
    assert_eq!(
        expand_bounded_task_include(&project, "tasks/**/build.toml", &[], Some(&bounds)),
        vec![project.join("tasks/own/build.toml")]
    );
    assert_eq!(
        expand_bounded_task_include(&project, "tasks/*/build.toml", &[], Some(&bounds)),
        vec![project.join("tasks/own/build.toml")]
    );
    assert_eq!(
        expand_bounded_task_include(&project, "tasks/*", &[], Some(&bounds)),
        vec![project.join("tasks/out"), project.join("tasks/own")]
    );
    Ok(())
}

/// An exclude that covers a glob's fixed folder drops the glob only when it cannot climb back
/// out of that folder with `..`.
#[test]
fn test_bounded_task_include_climbing_out_of_an_excluded_folder() -> Result<()> {
    let tmp = TempDir::new()?;
    let project = tmp.path().canonicalize()?;
    fs::create_dir_all(project.join("vendor/pkg"))?;
    fs::write(project.join("vendor/pkg/build.toml"), "")?;
    fs::create_dir_all(project.join("allowed"))?;
    fs::write(project.join("allowed/build.toml"), "")?;
    let bounds = vec![project.clone()];
    let excludes = vec![project.join("vendor")];

    assert!(
        expand_bounded_task_include(&project, "vendor/*/*.toml", &excludes, Some(&bounds))
            .is_empty()
    );
    // A `..` in the fixed folder does not climb out of it.
    let allowed = project.join("allowed");
    assert!(
        expand_bounded_task_include(
            &allowed,
            "../vendor/*/*.toml",
            &[allowed.join("../vendor")],
            Some(&bounds)
        )
        .is_empty()
    );
    // `.*` matches `..` as well.
    for pattern in ["vendor/*/../../allowed/*.toml", "vendor/.*/allowed/*.toml"] {
        let found = expand_bounded_task_include(&project, pattern, &excludes, Some(&bounds));
        assert_eq!(found.len(), 1, "{pattern}: {found:?}");
        assert_eq!(found[0].canonicalize()?, project.join("allowed/build.toml"));
    }
    Ok(())
}

/// A glob that starts with a wildcard has no fixed folder: it starts in the folder of the
/// config that names it, which a linked `conf.d` can resolve outside the project. Safe mode
/// does not list that folder either.
#[test]
fn test_bounded_task_include_with_no_fixed_folder_checks_where_it_starts() -> Result<()> {
    let tmp = TempDir::new()?;
    let base = tmp.path().canonicalize()?;
    let project = base.join("project");
    let outside = base.join("outside");
    fs::create_dir_all(project.join("own"))?;
    fs::write(project.join("own/build.toml"), "")?;
    fs::create_dir_all(&outside)?;
    fs::write(outside.join("build.toml"), "")?;
    std::os::unix::fs::symlink(&outside, project.join("conf.d"))?;
    let bounds = vec![project.clone()];

    let linked = project.join("conf.d");
    assert_eq!(
        expand_task_include(&linked, "*.toml"),
        vec![linked.join("build.toml")]
    );
    assert!(expand_bounded_task_include(&linked, "*.toml", &[], Some(&bounds)).is_empty());
    assert_eq!(
        expand_bounded_task_include(&project.join("own"), "*.toml", &[], Some(&bounds)),
        vec![project.join("own/build.toml")]
    );
    Ok(())
}
