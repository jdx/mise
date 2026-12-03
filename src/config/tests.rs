use insta::assert_debug_snapshot;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use tempfile::TempDir;

use super::*;

#[test]
fn test_plugin_entry_to_url_keeps_ref_outside_shorthand_expansion() {
    assert_eq!(
        plugin_entry_to_url("owner/repo#v1.2.0"),
        "https://github.com/owner/repo.git#v1.2.0"
    );
    assert_eq!(
        plugin_entry_to_url("owner/repo"),
        "https://github.com/owner/repo.git"
    );
    assert_eq!(
        plugin_entry_to_url("https://example.com/repo.git#main"),
        "https://example.com/repo.git#main"
    );
    for entry in [
        "git::ssh://git@example.com:7999/org/repo.git//plugin?ref=v1.2.0",
        "git::https://example.com/org/repo.git//plugin?ref=v1.2.0",
        "git::https://example.com/org/repo.git//plugin",
    ] {
        assert_eq!(plugin_entry_to_url(entry), entry);
    }
}

#[test]
fn test_resolve_task_template_tracks_definition_sources() -> Result<()> {
    let project_root = PathBuf::from("/workspace/packages/app");
    let template_source = PathBuf::from("/workspace/mise.toml");
    let defaults_source = PathBuf::from("/workspace/mise.local.toml");
    let mut definitions = TaskDefinitions::default();
    definitions.templates.insert(
        "build-template".to_string(),
        SourcedTaskTemplate {
            template: TaskTemplate {
                run: vec![RunEntry::Script("echo build".to_string())],
                ..Default::default()
            },
            source: template_source.clone(),
        },
    );
    definitions.workspace_defaults = Some(WorkspaceTaskDefaults {
        project_roots: BTreeSet::from([project_root.clone()]),
        tasks: IndexMap::from([(
            "build".to_string(),
            SourcedTaskTemplate {
                template: TaskTemplate {
                    description: "default description".to_string(),
                    ..Default::default()
                },
                source: defaults_source.clone(),
            },
        )]),
    });
    let primary_source = project_root.join("mise.toml");
    let mut task = Task {
        name: "build".to_string(),
        extends: Some("build-template".to_string()),
        config_source: primary_source.clone(),
        config_root: Some(project_root),
        ..Default::default()
    };

    resolve_task_template(&mut task, &definitions)?;

    assert_eq!(
        task.config_sources(),
        vec![
            primary_source.as_path(),
            template_source.as_path(),
            defaults_source.as_path(),
        ]
    );
    Ok(())
}

#[test]
fn test_task_config_rust_cache_is_a_default() {
    let rust_default = Some(TaskRustCacheConfig::default());
    let mut inherited = Task::default();
    apply_task_config_rust_cache_default(&mut inherited, &rust_default);
    assert_eq!(inherited.rust_cache, rust_default);

    let mut disabled = Task {
        rust_cache: Some(TaskRustCacheConfig { enabled: false }),
        ..Default::default()
    };
    apply_task_config_rust_cache_default(&mut disabled, &rust_default);
    assert_eq!(
        disabled.rust_cache,
        Some(TaskRustCacheConfig { enabled: false })
    );
}

#[cfg(unix)]
#[test]
fn test_path_is_spelled_in_dir_does_not_follow_links_into_it() -> Result<()> {
    let tmp = TempDir::new()?;
    assert_path_spellings(tmp.path())?;
    // A link above everything, as macOS has in `/var` -> `/private/var` for every temp
    // directory: paths written below it still name the same files.
    let real_root = tmp.path().join("real-root");
    fs::create_dir_all(&real_root)?;
    std::os::unix::fs::symlink(&real_root, tmp.path().join("linked-root"))?;
    assert_path_spellings(&tmp.path().join("linked-root"))
}

#[cfg(unix)]
fn assert_path_spellings(root: &Path) -> Result<()> {
    use std::os::unix::fs::symlink;
    let real_home = root.join("real-home");
    let dotfiles = root.join("dotfiles");
    fs::create_dir_all(real_home.join(".config"))?;
    fs::create_dir_all(dotfiles.join("mise/tasks/setup"))?;
    File::create(dotfiles.join("mise/tasks/build"))?;
    symlink(dotfiles.join("mise"), real_home.join(".config/mise"))?;
    let home = root.join("home");
    symlink(&real_home, &home)?;
    let tasks = home.join(".config/mise/tasks");

    // the global directory under each of its spellings
    for spelling in [
        tasks.clone(),
        real_home.join(".config/mise/tasks"),
        dotfiles.join("mise/tasks"),
    ] {
        assert!(
            path_is_spelled_in_dir(&spelling.join("build"), &tasks),
            "{}",
            spelling.display()
        );
    }

    let project = root.join("project");
    fs::create_dir_all(project.join("mise-tasks"))?;
    fs::create_dir_all(project.join(".mise"))?;
    symlink(tasks.join("build"), project.join("mise-tasks/bootstrap"))?;
    symlink(tasks.join("setup"), project.join(".mise/tasks"))?;
    symlink(&tasks, project.join("mise-tasks/all"))?;
    symlink(home.join(".config/mise"), project.join("config"))?;
    for linked in [
        project.join("mise-tasks/bootstrap"),
        project.join(".mise/tasks/bootstrap"),
        project.join("mise-tasks/all/build"),
        project.join("config/tasks/build"),
    ] {
        assert!(
            !path_is_spelled_in_dir(&linked, &tasks),
            "{}",
            linked.display()
        );
    }

    // A `..` that goes up from a link: the system opens it beside where the link leads, here a
    // directory of the project's, though its components without the `..` spell the global one.
    fs::create_dir_all(project.join("a/b"))?;
    fs::create_dir_all(real_home.join("proj"))?;
    symlink(project.join("a/b"), real_home.join("proj/linked"))?;
    let through_link = home.join("proj/linked/../../.config/mise/tasks/build");
    assert!(!path_is_spelled_in_dir(&through_link, &tasks));
    // Without a link, `..` is resolved by name as the system resolves it.
    assert!(path_is_spelled_in_dir(
        &home.join("proj/../.config/mise/tasks/build"),
        &tasks
    ));
    Ok(())
}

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
    assert!(!is_task_path_excluded(&longer, &excludes));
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

/// `mise trust` counts a task directory's script only where discovery would load the
/// directory: a walk past the entry limit, or one that cannot list a folder, loads nothing, so
/// the script does not count.
#[test]
fn test_task_include_declares_script_only_where_the_walk_completes() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new()?;
    let root = tmp.path().canonicalize()?;
    let tasks = root.join("mise-tasks");
    fs::create_dir_all(tasks.join("locked"))?;
    let script = tasks.join("deploy");
    fs::write(&script, "#!/bin/sh\n")?;
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755))?;
    for n in 0..5 {
        fs::write(tasks.join(format!("other{n}")), "")?;
    }
    let declares = |limit: usize| {
        task_include_declares_script(&tasks, &root, &script, &[], None, false, limit)
    };
    assert!(declares(1_000));
    assert!(!declares(3));

    let locked = tasks.join("locked");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000))?;
    // root can list any folder, so only check where the folder is really unreadable
    let unreadable = fs::read_dir(&locked).is_err();
    let declared = declares(1_000);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755))?;
    if unreadable {
        assert!(!declared);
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
            .all(|path| is_task_path_excluded(path, &excludes)),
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
    let found = expand_bounded_task_include(
        &project,
        "vendor/*/../../allowed/*.toml",
        &excludes,
        Some(&bounds),
    );
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].canonicalize()?, project.join("allowed/build.toml"));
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

#[tokio::test]
async fn test_load() {
    let config = Config::reset().await.unwrap();
    assert_debug_snapshot!(config);
}

#[tokio::test]
async fn test_reset_reloads_settings() {
    let _settings = crate::test::SettingsGuard::lock();
    Settings::reset(None);
    let before = Settings::get();

    Config::reset().await.unwrap();
    let after = Settings::get();

    assert!(!Arc::ptr_eq(&before, &after));
}

#[test]
fn test_expand_task_inputs_supports_nested_groups() -> Result<()> {
    let task_inputs = ResolvedTaskInputs {
        input_groups: IndexMap::from([
            (
                "shared".to_string(),
                (
                    vec![
                        "Cargo.toml".to_string(),
                        "src/**/*.rs".to_string(),
                        "\\!important.txt".to_string(),
                    ],
                    PathBuf::from("/workspace"),
                    false,
                ),
            ),
            (
                "production".to_string(),
                (
                    vec![
                        "@group:shared".to_string(),
                        "!src/**/*_test.rs".to_string(),
                        "src/**/*.rs".to_string(),
                    ],
                    PathBuf::from("/project"),
                    false,
                ),
            ),
        ]),
        ..Default::default()
    };
    let root = Path::new("/workspace");

    assert_eq!(
        expand_task_inputs(
            &["local.txt".to_string(), "@group:production".to_string()],
            &task_inputs,
            root,
            "build",
            &mut vec![],
            false,
        )?,
        vec![
            "local.txt",
            "/workspace/Cargo.toml",
            "/workspace/src/**/*.rs",
            "/workspace/!important.txt",
            "!/project/src/**/*_test.rs",
            "/project/src/**/*.rs",
        ]
    );
    Ok(())
}

#[test]
fn test_expand_task_inputs_rejects_unknown_and_cyclic_groups() {
    let task_inputs = ResolvedTaskInputs {
        input_groups: IndexMap::from([
            (
                "a".to_string(),
                (
                    vec!["@group:b".to_string()],
                    PathBuf::from("/workspace"),
                    false,
                ),
            ),
            (
                "b".to_string(),
                (
                    vec!["@group:a".to_string()],
                    PathBuf::from("/workspace"),
                    false,
                ),
            ),
        ]),
        ..Default::default()
    };

    let unknown = expand_task_inputs(
        &["@group:missing".to_string()],
        &task_inputs,
        Path::new("/workspace"),
        "build",
        &mut vec![],
        false,
    )
    .unwrap_err();
    assert!(
        unknown
            .to_string()
            .contains("undefined input group \"missing\"")
    );

    let cycle = expand_task_inputs(
        &["@group:a".to_string()],
        &task_inputs,
        Path::new("/workspace"),
        "build",
        &mut vec![],
        false,
    )
    .unwrap_err();
    assert!(cycle.to_string().contains("a -> b -> a"));
}

#[test]
fn test_dir_is_in_enclosing_monorepo() {
    // https://github.com/jdx/mise/discussions/11276: a worktree checked out inside
    // the main checkout, both setting monorepo_root = true.
    let selected = Path::new("/repo/.worktrees/wt");
    let enclosing = vec![PathBuf::from("/repo")];

    // the enclosing root itself, and anything between it and the selected root
    assert!(dir_is_in_enclosing_monorepo(
        Path::new("/repo"),
        selected,
        &enclosing
    ));
    assert!(dir_is_in_enclosing_monorepo(
        Path::new("/repo/.worktrees"),
        selected,
        &enclosing
    ));

    // the selected root and its subprojects
    assert!(!dir_is_in_enclosing_monorepo(
        selected, selected, &enclosing
    ));
    assert!(!dir_is_in_enclosing_monorepo(
        Path::new("/repo/.worktrees/wt/packages/api"),
        selected,
        &enclosing
    ));

    // above the enclosing root: still inherits normally
    assert!(!dir_is_in_enclosing_monorepo(
        Path::new("/"),
        selected,
        &enclosing
    ));
    assert!(!dir_is_in_enclosing_monorepo(
        Path::new("/home/user"),
        selected,
        &enclosing
    ));

    // no enclosing monorepo: nothing is ever skipped
    assert!(!dir_is_in_enclosing_monorepo(
        Path::new("/repo"),
        selected,
        &[]
    ));
}

#[test]
#[cfg(unix)]
fn test_dir_is_in_enclosing_monorepo_across_symlinked_prefix() {
    // `dir` comes from the cwd walk and the roots from a config's project_root, so
    // they can be different symlink spellings of the same path (Fedora Atomic's
    // /home -> /var/home). The raw prefix check misses; the resolved one must not.
    let tmp = TempDir::new().unwrap();
    let real = tmp.path().join("real");
    let selected = real.join("repo/.worktrees/wt");
    fs::create_dir_all(&selected).unwrap();
    let link = tmp.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();

    let enclosing = vec![real.join("repo")];

    // the enclosing root, reached through the symlinked prefix
    let dir = link.join("repo");
    assert!(
        !dir.starts_with(&enclosing[0]),
        "raw check should miss here"
    );
    assert!(dir_is_in_enclosing_monorepo(&dir, &selected, &enclosing));

    // the selected root through that same prefix is still not skipped
    let dir = link.join("repo/.worktrees/wt");
    assert!(!dir_is_in_enclosing_monorepo(&dir, &selected, &enclosing));
}

#[test]
fn test_config_set_contains_matches_symlinked_prefix() {
    // Regression for https://github.com/jdx/mise/discussions/10483:
    // a global config discovered via a symlinked path prefix (e.g. Fedora
    // Atomic's `/home` -> `/var/home`) must still be recognized as global.
    let tmp = TempDir::new().unwrap();
    let real_dir = tmp.path().join("real");
    fs::create_dir_all(&real_dir).unwrap();
    let real_file = real_dir.join("config.toml");
    fs::write(&real_file, "").unwrap();
    // Symlinked alias of the dir, mimicking `/home` -> `/var/home`.
    let link_dir = tmp.path().join("link");
    std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();
    let aliased_file = link_dir.join("config.toml");

    let mut set = IndexSet::new();
    set.insert(real_file.clone());

    // exact match (fast path)
    assert!(config_set_contains(&set, &real_file));
    // same file reached via a symlinked prefix — false before the fix
    assert!(config_set_contains(&set, &aliased_file));
    // an unrelated path is not a member
    assert!(!config_set_contains(&set, &real_dir.join("other.toml")));
}

#[test]
fn test_has_mise_config_with_glob_filenames() -> Result<()> {
    let tmp = TempDir::new()?;
    for pattern in [
        ".config/mise/conf.d/*.toml",
        ".mise/conf.d/*.toml",
        "mise/conf.d/*.toml",
    ] {
        let confd = tmp.path().join(pattern.trim_end_matches("/*.toml"));
        fs::create_dir_all(&confd)?;
        fs::write(confd.join("tools.toml"), "[tools]\n")?;

        assert!(has_mise_config_with_filenames(
            tmp.path(),
            &[pattern.to_string()]
        ));
    }

    Ok(())
}

#[test]
fn test_project_visible_mise_conf_d_precedence() -> Result<()> {
    let tmp = TempDir::new()?;
    let confd = tmp.path().join("mise/conf.d");
    fs::create_dir_all(&confd)?;
    fs::write(confd.join("01-base.toml"), "[env]\nORDER = 'base'\n")?;
    fs::write(
        confd.join("02-override.toml"),
        "[env]\nORDER = 'override'\n",
    )?;
    fs::write(confd.join(".hidden.toml"), "[env]\nORDER = 'hidden'\n")?;
    fs::write(
        tmp.path().join("mise/config.toml"),
        "[env]\nORDER = 'config'\n",
    )?;

    let filenames = vec![
        "mise/conf.d/*.toml".to_string(),
        "mise/config.toml".to_string(),
    ];
    let paths = config_paths_in_dir_with_filenames(tmp.path(), &filenames);
    let relative = paths
        .iter()
        .map(|path| path.strip_prefix(tmp.path()).unwrap())
        .collect_vec();
    assert_eq!(
        relative,
        vec![
            Path::new("mise/config.toml"),
            Path::new("mise/conf.d/02-override.toml"),
            Path::new("mise/conf.d/01-base.toml"),
        ]
    );

    Ok(())
}

/// A checkout can ship a config name that links to a device, which would be
/// read without end. Discovery only keeps regular files, through a link or not.
#[cfg(unix)]
#[test]
fn test_config_discovery_skips_non_regular_files() -> Result<()> {
    let tmp = TempDir::new()?;
    let dir = tmp.path();
    std::os::unix::fs::symlink("/dev/zero", dir.join("mise.toml"))?;
    std::os::unix::fs::symlink("/dev/zero", dir.join(".tool-versions"))?;
    fs::create_dir_all(dir.join(".mise/conf.d"))?;
    std::os::unix::fs::symlink("/dev/zero", dir.join(".mise/conf.d/a.toml"))?;
    fs::write(dir.join("real.toml"), "[env]\n")?;
    std::os::unix::fs::symlink(dir.join("real.toml"), dir.join(".mise.toml"))?;

    let filenames = vec![
        ".tool-versions".to_string(),
        ".mise/conf.d/*.toml".to_string(),
        "mise.toml".to_string(),
        ".mise.toml".to_string(),
    ];
    assert_eq!(
        config_paths_in_dir_with_filenames(dir, &filenames),
        vec![dir.join(".mise.toml")]
    );
    assert!(load_config_glob(dir, "mise.toml").is_empty());
    assert!(!has_config_file_with_filenames(
        dir,
        &["mise.toml".to_string()]
    ));
    Ok(())
}

#[test]
fn test_project_conf_d_dotted_fragments_remain_unconditional() -> Result<()> {
    let tmp = TempDir::new()?;
    let confd = tmp.path().join(".mise/conf.d");
    fs::create_dir_all(&confd)?;
    for filename in [
        "01-base.toml",
        "02-local.local.toml",
        "03-dev.dev.toml",
        "04-dev-local.dev.local.toml",
        "05-ci.ci.toml",
    ] {
        fs::write(confd.join(filename), "[env]\n")?;
    }

    let filenames = vec![".mise/conf.d/*.toml".to_string()];
    let paths = config_paths_in_dir_with_filenames(tmp.path(), &filenames);
    let relative = paths
        .iter()
        .map(|path| path.strip_prefix(tmp.path()).unwrap())
        .collect_vec();
    assert_eq!(
        relative,
        vec![
            Path::new(".mise/conf.d/05-ci.ci.toml"),
            Path::new(".mise/conf.d/04-dev-local.dev.local.toml"),
            Path::new(".mise/conf.d/03-dev.dev.toml"),
            Path::new(".mise/conf.d/02-local.local.toml"),
            Path::new(".mise/conf.d/01-base.toml"),
        ]
    );

    assert!(is_environment_conf_d_file(&confd.join("03-dev.dev.toml")));
    assert_eq!(
        conf_d_file_environment(&confd.join("03-dev.dev.toml")),
        Some(("dev", false))
    );
    assert!(is_environment_conf_d_file(
        &confd.join("04-dev-local.dev.local.toml")
    ));
    assert_eq!(
        conf_d_file_environment(&confd.join("module.qa.prod.local.toml")),
        Some(("qa.prod", true))
    );
    assert!(!is_environment_conf_d_file(
        &confd.join("02-local.local.toml")
    ));

    Ok(())
}

#[test]
fn test_prefer_windows_file_task_siblings_keeps_windows_native_script() {
    let file_tasks = vec![
        Task {
            name: "pkl:gen".to_string(),
            config_source: PathBuf::from("mise-tasks/pkl/gen"),
            ..Default::default()
        },
        Task {
            name: "pkl:gen.ps1".to_string(),
            config_source: PathBuf::from("mise-tasks/pkl/gen.ps1"),
            ..Default::default()
        },
    ];

    let tasks = prefer_windows_file_task_siblings_inner(file_tasks);

    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].name, "pkl:gen");
    assert_eq!(
        tasks[0].config_source,
        PathBuf::from("mise-tasks/pkl/gen.ps1")
    );
}

#[test]
fn test_prefer_windows_file_task_siblings_ignores_non_windows_extension() {
    let file_tasks = vec![
        Task {
            name: "hello".to_string(),
            config_source: PathBuf::from("mise-tasks/hello"),
            ..Default::default()
        },
        Task {
            name: "hello.sh".to_string(),
            config_source: PathBuf::from("mise-tasks/hello.sh"),
            ..Default::default()
        },
    ];

    let names = prefer_windows_file_task_siblings_inner(file_tasks)
        .into_iter()
        .map(|task| task.name)
        .collect_vec();

    assert_eq!(names, vec!["hello", "hello.sh"]);
}

#[test]
fn test_prefer_windows_file_task_siblings_preserves_toml_overlay_stem() {
    let file_tasks = vec![
        Task {
            name: "hello".to_string(),
            config_source: PathBuf::from("mise-tasks/hello"),
            file: Some(PathBuf::from("mise-tasks/hello")),
            ..Default::default()
        },
        Task {
            name: "hello.ps1".to_string(),
            config_source: PathBuf::from("mise-tasks/hello.ps1"),
            file: Some(PathBuf::from("mise-tasks/hello.ps1")),
            ..Default::default()
        },
    ];
    let config_tasks = vec![Task {
        name: "hello".to_string(),
        description: "windows task metadata".to_string(),
        ..Default::default()
    }];

    let tasks = merge_file_and_config_tasks(
        prefer_windows_file_task_siblings_inner(file_tasks),
        config_tasks,
    );

    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].name, "hello");
    assert_eq!(
        tasks[0].config_source,
        PathBuf::from("mise-tasks/hello.ps1")
    );
    assert_eq!(tasks[0].description, "windows task metadata");
}

/// A file task built the way discovery builds one: the name carries the
/// script's extension and `file` points at the script.
fn file_task(name: &str) -> Task {
    Task {
        name: name.to_string(),
        config_source: PathBuf::from(format!("mise-tasks/{name}")),
        file: Some(PathBuf::from(format!("mise-tasks/{name}"))),
        name_from_file: true,
        ..Default::default()
    }
}

/// A `[tasks.<name>]` block carrying no command of its own.
fn inline_overlay(name: &str) -> Task {
    Task {
        name: name.to_string(),
        config_source: PathBuf::from("mise.toml"),
        ..Default::default()
    }
}

fn inline_task(name: &str, run: &str) -> Task {
    Task {
        run: vec![RunEntry::Script(run.to_string())],
        ..inline_overlay(name)
    }
}

#[test]
fn test_stripped_name_block_overlays_file_task() {
    let tasks = merge_file_and_config_tasks(
        vec![file_task("hello.sh")],
        vec![Task {
            name: "hello".to_string(),
            description: "overlaid".to_string(),
            ..Default::default()
        }],
    );

    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].name, "hello.sh");
    assert_eq!(tasks[0].file, Some(PathBuf::from("mise-tasks/hello.sh")));
    assert_eq!(tasks[0].description, "overlaid");
}

#[test]
fn test_stripped_name_block_overlays_every_file_task_sharing_the_stem() {
    let tasks = merge_file_and_config_tasks(
        vec![file_task("hello.sh"), file_task("hello.js")],
        vec![Task {
            name: "hello".to_string(),
            description: "overlaid".to_string(),
            ..Default::default()
        }],
    );

    assert_eq!(tasks.len(), 2);
    for task in &tasks {
        assert_eq!(task.description, "overlaid");
    }
}

#[test]
fn test_stripped_name_block_defers_to_an_inline_command_with_the_same_name() {
    // `mise.local.toml` contributes metadata, `mise.toml` the command. The
    // metadata block must overlay that inline base, not the file task, or
    // the base below it is dropped. The command also claims `hello.sh`,
    // since `[tasks.hello]` names that script.
    let tasks = merge_file_and_config_tasks(
        vec![file_task("hello.sh")],
        vec![
            Task {
                name: "hello".to_string(),
                description: "from local".to_string(),
                ..Default::default()
            },
            Task {
                name: "hello".to_string(),
                run: vec![RunEntry::Script("echo inline".to_string())],
                ..Default::default()
            },
        ],
    );

    let inline = tasks.iter().find(|t| t.name == "hello").unwrap();
    assert_eq!(inline.description, "from local");
    assert_eq!(
        inline.run,
        vec![RunEntry::Script("echo inline".to_string())]
    );
    assert!(
        !tasks.iter().any(|t| t.name == "hello.sh"),
        "the command claims the script its name reaches"
    );
}

#[test]
fn test_stripped_name_overlay_matches_the_block_name_against_the_stem_only() {
    // "my.app" is a task name that happens to contain a dot, not `my` with
    // an extension, so it must not reach `my.sh`.
    let tasks = merge_file_and_config_tasks(
        vec![file_task("my.sh")],
        vec![Task {
            name: "my.app".to_string(),
            description: "unrelated".to_string(),
            ..Default::default()
        }],
    );

    let names = tasks.iter().map(|t| t.name.as_str()).sorted().collect_vec();
    assert_eq!(names, vec!["my.app", "my.sh"]);
}

#[test]
fn test_dependency_group_is_the_base_when_no_command_shares_its_name() {
    // Nothing below contributes a command, so the group is the base the
    // metadata-only block above it overlays. It used to be dropped, leaving
    // the name a task with no executable content.
    let tasks = merge_file_and_config_tasks(
        vec![],
        vec![
            Task {
                name: "hello".to_string(),
                description: "from local".to_string(),
                ..Default::default()
            },
            Task {
                name: "hello".to_string(),
                depends: vec!["lint".to_string().into()],
                ..Default::default()
            },
        ],
    );

    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].description, "from local");
    assert_eq!(
        tasks[0]
            .depends
            .iter()
            .map(|d| d.task.as_str())
            .collect_vec(),
        vec!["lint"]
    );
}

#[test]
fn test_dependency_group_stays_an_overlay_on_a_lower_precedence_command() {
    // The documented inline layering rule: a block with only `depends` on
    // top of a command-bearing block of the same name contributes its
    // dependency to that command rather than replacing it.
    let tasks = merge_file_and_config_tasks(
        vec![],
        vec![
            Task {
                name: "x".to_string(),
                depends: vec!["a".to_string().into()],
                ..Default::default()
            },
            Task {
                name: "x".to_string(),
                run: vec![RunEntry::Script("echo x".to_string())],
                ..Default::default()
            },
        ],
    );

    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].run, vec![RunEntry::Script("echo x".to_string())]);
    assert_eq!(
        tasks[0]
            .depends
            .iter()
            .map(|d| d.task.as_str())
            .collect_vec(),
        vec!["a"]
    );
}

#[test]
fn test_mixed_overlay_spellings_keep_the_higher_precedence_block() {
    // `[tasks.hello]` and `[tasks."hello.sh"]` reach the same file task
    // under different names, so the lower-precedence spelling must neither
    // overwrite the higher one nor survive as a task shadowing the script.
    for (high, low) in [("hello.sh", "hello"), ("hello", "hello.sh")] {
        let tasks = merge_file_and_config_tasks(
            vec![file_task("hello.sh")],
            vec![
                Task {
                    name: high.to_string(),
                    description: "high".to_string(),
                    ..Default::default()
                },
                Task {
                    name: low.to_string(),
                    description: "low".to_string(),
                    ..Default::default()
                },
            ],
        );

        assert_eq!(tasks.len(), 1, "{high} over {low}");
        assert_eq!(tasks[0].name, "hello.sh", "{high} over {low}");
        assert_eq!(tasks[0].description, "high", "{high} over {low}");
    }
}

#[test]
fn test_every_dependency_field_stays_an_overlay_on_a_lower_command() {
    // Guards the split between `metadata_only` and
    // `task_has_executable_content`. Folding them together drops the
    // command here, so each dependency field is checked, not just
    // `depends`.
    for field in ["depends", "depends_post", "wait_for"] {
        let mut overlay = Task {
            name: "x".to_string(),
            ..Default::default()
        };
        let dep = vec!["a".to_string().into()];
        match field {
            "depends" => overlay.depends = dep,
            "depends_post" => overlay.depends_post = dep,
            _ => overlay.wait_for = dep,
        }

        let tasks = merge_file_and_config_tasks(
            vec![],
            vec![
                overlay,
                Task {
                    name: "x".to_string(),
                    run: vec![RunEntry::Script("echo x".to_string())],
                    ..Default::default()
                },
            ],
        );

        assert_eq!(tasks.len(), 1, "{field}");
        assert_eq!(
            tasks[0].run,
            vec![RunEntry::Script("echo x".to_string())],
            "{field} dropped the command"
        );
        let kept = match field {
            "depends" => &tasks[0].depends,
            "depends_post" => &tasks[0].depends_post,
            _ => &tasks[0].wait_for,
        };
        assert_eq!(
            kept.iter().map(|d| d.task.as_str()).collect_vec(),
            vec!["a"],
            "{field} dropped the dependency"
        );
    }
}

#[test]
fn test_wait_for_alone_overlays_the_file_task() {
    // `wait_for` orders tasks something else already scheduled and adds
    // none of its own, so a block carrying only `wait_for` is metadata.
    // Treating it as executable content left it shadowing the script as a
    // task that runs nothing -- the failure this branch exists to remove.
    let tasks = merge_file_and_config_tasks(
        vec![file_task("hello.sh")],
        vec![Task {
            name: "hello".to_string(),
            wait_for: vec!["other".to_string().into()],
            ..Default::default()
        }],
    );

    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].name, "hello.sh");
    assert_eq!(tasks[0].file, Some(PathBuf::from("mise-tasks/hello.sh")));
    assert_eq!(
        tasks[0]
            .wait_for
            .iter()
            .map(|d| d.task.as_str())
            .collect_vec(),
        vec!["other"]
    );
}

/// The name a block uses must not change what it does: `[tasks.hello]` and
/// `[tasks."hello.sh"]` are two spellings of one script.
fn merge_under_both_spellings(mut block: Task) -> Vec<Task> {
    let mut out = vec![];
    for spelling in ["hello", "hello.sh"] {
        block.name = spelling.to_string();
        let tasks = merge_file_and_config_tasks(vec![file_task("hello.sh")], vec![block.clone()]);
        assert_eq!(
            tasks.len(),
            1,
            "[tasks.\"{spelling}\"] did not overlay the script"
        );
        assert_eq!(tasks[0].name, "hello.sh", "{spelling}");
        assert_eq!(
            tasks[0].file,
            Some(PathBuf::from("mise-tasks/hello.sh")),
            "{spelling} lost the script"
        );
        out.push(tasks[0].clone());
    }
    out
}

#[test]
fn test_both_spellings_overlay_a_dependency_onto_the_script() {
    for task in merge_under_both_spellings(Task {
        depends: vec!["lint".to_string().into()],
        ..Default::default()
    }) {
        assert_eq!(
            task.depends.iter().map(|d| d.task.as_str()).collect_vec(),
            vec!["lint"]
        );
    }
}

#[test]
fn test_both_spellings_overlay_depends_post_onto_the_script() {
    for task in merge_under_both_spellings(Task {
        depends_post: vec!["post".to_string().into()],
        ..Default::default()
    }) {
        assert_eq!(
            task.depends_post
                .iter()
                .map(|d| d.task.as_str())
                .collect_vec(),
            vec!["post"]
        );
    }
}

#[test]
fn test_both_spellings_overlay_metadata_onto_the_script() {
    for task in merge_under_both_spellings(Task {
        description: "overlaid".to_string(),
        ..Default::default()
    }) {
        assert_eq!(task.description, "overlaid");
    }
}

#[test]
fn test_only_the_highest_precedence_block_reaches_the_script() {
    // A script takes one definition, not an accumulation: lower-precedence
    // blocks contribute nothing, not even additive fields (#11103). Because
    // the two spellings name one script they compete for that single slot,
    // so this holds across a mix of them just as it does for a repeat of
    // one.
    for (high, low) in [
        ("hello", "hello.sh"),
        ("hello.sh", "hello"),
        ("hello", "hello"),
        ("hello.sh", "hello.sh"),
    ] {
        let tasks = merge_file_and_config_tasks(
            vec![file_task("hello.sh")],
            vec![
                Task {
                    name: high.to_string(),
                    description: "high".to_string(),
                    ..Default::default()
                },
                Task {
                    name: low.to_string(),
                    description: "low".to_string(),
                    depends: vec!["lint".to_string().into()],
                    ..Default::default()
                },
            ],
        );

        let label = format!("{high} over {low}");
        assert_eq!(tasks.len(), 1, "{label}");
        assert_eq!(tasks[0].name, "hello.sh", "{label}");
        assert_eq!(tasks[0].description, "high", "{label}");
        assert!(
            tasks[0].depends.is_empty(),
            "{label} let a lower-precedence block contribute"
        );
    }
}

#[test]
fn test_an_inline_command_elsewhere_keeps_the_name_for_itself() {
    // `[tasks.hello] run = ...` makes `hello` a task of its own, so a
    // metadata block of that name layers onto it rather than onto the
    // script -- and the script it names is claimed by that command.
    let tasks = merge_file_and_config_tasks(
        vec![file_task("hello.sh")],
        vec![
            Task {
                name: "hello".to_string(),
                description: "from local".to_string(),
                ..Default::default()
            },
            Task {
                name: "hello".to_string(),
                run: vec![RunEntry::Script("echo inline".to_string())],
                ..Default::default()
            },
        ],
    );

    let inline = tasks.iter().find(|t| t.name == "hello").unwrap();
    assert_eq!(inline.description, "from local");
    assert_eq!(
        inline.run,
        vec![RunEntry::Script("echo inline".to_string())]
    );
    assert!(
        !tasks.iter().any(|t| t.name == "hello.sh"),
        "the command claims the script its name reaches"
    );
}

#[test]
fn test_stripped_name_overlay_keeps_the_monorepo_path_prefix() {
    let tasks = merge_file_and_config_tasks(
        vec![file_task("//projects/my.app:build.sh")],
        vec![Task {
            name: "//projects/my.app:build".to_string(),
            description: "overlaid".to_string(),
            ..Default::default()
        }],
    );

    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].name, "//projects/my.app:build.sh");
    assert_eq!(tasks[0].description, "overlaid");
}

#[test]
fn test_inline_command_replaces_a_matching_file_task() {
    let tasks = merge_file_and_config_tasks(
        vec![file_task("hello.sh")],
        vec![inline_task("hello.sh", "echo inline")],
    );

    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].name, "hello.sh");
    assert_eq!(
        tasks[0].run,
        vec![RunEntry::Script("echo inline".to_string())]
    );
    assert_eq!(tasks[0].file, None);
}

#[test]
fn test_inline_file_key_replaces_a_matching_file_task() {
    let redirected = Task {
        file: Some(PathBuf::from("scripts/other.sh")),
        ..inline_overlay("hello.sh")
    };

    let tasks = merge_file_and_config_tasks(vec![file_task("hello.sh")], vec![redirected]);

    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].file, Some(PathBuf::from("scripts/other.sh")));
}

/// A script is in the running because some config's `task_config.includes`
/// named its directory, so a block from a config below that one decorates
/// the script instead of taking it over.
#[test]
fn test_a_lower_precedence_command_still_only_overlays_a_file_task() {
    let script = Task {
        config_precedence: 0,
        ..file_task("hello.sh")
    };
    let block = Task {
        config_precedence: 1,
        description: "from a lower config".to_string(),
        ..inline_task("hello.sh", "echo inline")
    };

    let tasks = merge_file_and_config_tasks(vec![script], vec![block]);

    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].file, Some(PathBuf::from("mise-tasks/hello.sh")));
    assert_eq!(tasks[0].description, "from a lower config");
}

/// A command under the stem claims the scripts that stem names, so the two
/// spellings do the same thing. `mise tasks ls` shows the stem and
/// `mise run` takes it, so a script left beside the command would be
/// shadowed by exact-name matching anyway (#10393).
#[test]
fn test_a_command_under_the_stem_claims_the_scripts_it_names() {
    use crate::task::GetMatchingExt;

    let tasks = merge_file_and_config_tasks(
        vec![file_task("hello.sh")],
        vec![inline_task("hello", "echo inline")],
    )
    .into_iter()
    .map(|task| (task.name.clone(), task))
    .collect::<BTreeMap<_, _>>();

    assert_eq!(tasks.keys().collect_vec(), vec!["hello"]);

    let matches = tasks.get_matching("hello").unwrap();

    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].run, vec![RunEntry::Script("echo inline".into())]);
}

/// A stem names every script sharing it, and a command may have claimed
/// only some. A block written with that stem still configures the rest, as
/// well as the task the claimed one became.
#[test]
fn test_a_stem_block_still_reaches_the_siblings_a_command_left() {
    let tasks = merge_file_and_config_tasks(
        vec![file_task("hello.sh"), file_task("hello.js")],
        vec![
            Task {
                description: "stem metadata".to_string(),
                config_precedence: 0,
                ..inline_overlay("hello")
            },
            Task {
                config_precedence: 1,
                ..inline_task("hello.sh", "echo inline")
            },
        ],
    )
    .into_iter()
    .map(|task| (task.name.clone(), task))
    .collect::<BTreeMap<_, _>>();

    assert_eq!(tasks.keys().collect_vec(), vec!["hello.js", "hello.sh"]);
    assert_eq!(
        tasks["hello.sh"].description, "stem metadata",
        "the claimant should have the stem block's metadata"
    );
    assert_eq!(
        tasks["hello.js"].description, "stem metadata",
        "the sibling the command left should have it too"
    );
    assert_eq!(
        tasks["hello.js"].file,
        Some(PathBuf::from("mise-tasks/hello.js"))
    );
}

/// A command that loses the slot claims nothing. Letting it claim a script
/// the winner's name never reached would take that script away and leave
/// nothing running it, since the block itself is then dropped.
#[test]
fn test_a_command_that_loses_the_slot_leaves_sibling_scripts_alone() {
    let tasks = merge_file_and_config_tasks(
        vec![file_task("hello.sh"), file_task("hello.js")],
        vec![
            Task {
                config_precedence: 0,
                ..inline_task("hello.sh", "echo exact")
            },
            Task {
                config_precedence: 1,
                ..inline_task("hello", "echo stem")
            },
        ],
    );

    assert_eq!(
        tasks.iter().map(|t| t.name.as_str()).sorted().collect_vec(),
        vec!["hello.js", "hello.sh"],
        "the sibling the winning name never reached must survive"
    );
    let claimed = tasks.iter().find(|t| t.name == "hello.sh").unwrap();
    assert_eq!(
        claimed.run,
        vec![RunEntry::Script("echo exact".to_string())]
    );
    let sibling = tasks.iter().find(|t| t.name == "hello.js").unwrap();
    assert_eq!(sibling.file, Some(PathBuf::from("mise-tasks/hello.js")));
}

/// A command that cannot outrank the scripts its stem reaches decorates
/// them, exactly as one written with a script's full name does. Left as a
/// task of its own it would shadow them under `mise run <stem>`, which is
/// the takeover the precedence rule just refused.
#[test]
fn test_a_refused_stem_command_decorates_instead_of_shadowing() {
    let script = Task {
        config_precedence: 0,
        ..file_task("hello.sh")
    };
    let block = Task {
        config_precedence: 1,
        description: "from a lower config".to_string(),
        ..inline_task("hello", "echo inline")
    };

    let tasks = merge_file_and_config_tasks(vec![script], vec![block]);

    assert_eq!(tasks.len(), 1, "the command stood up a task of its own");
    assert_eq!(tasks[0].name, "hello.sh");
    assert_eq!(tasks[0].file, Some(PathBuf::from("mise-tasks/hello.sh")));
    assert_eq!(tasks[0].description, "from a lower config");
}

/// Two spellings of one script are one definition, so a second command
/// under the other spelling loses the slot rather than standing up a task
/// beside the one that claimed the script (#11103).
#[test]
fn test_a_second_command_under_the_other_spelling_loses_the_slot() {
    for (high, low) in [("hello", "hello.sh"), ("hello.sh", "hello")] {
        let tasks = merge_file_and_config_tasks(
            vec![file_task("hello.sh")],
            vec![
                Task {
                    config_precedence: 0,
                    ..inline_task(high, "echo high")
                },
                Task {
                    config_precedence: 1,
                    ..inline_task(low, "echo low")
                },
            ],
        );

        assert_eq!(tasks.len(), 1, "[tasks.{low}] stood up a task of its own");
        assert_eq!(
            tasks[0].run,
            vec![RunEntry::Script("echo high".to_string())],
            "[tasks.{high}] should have kept the slot"
        );
    }
}

/// The stem can name more than one script, and the command speaks for all
/// of them. The full name stays the narrower claim.
#[test]
fn test_a_command_under_the_stem_claims_every_script_sharing_it() {
    let scripts = || vec![file_task("hello.sh"), file_task("hello.js")];

    let under_stem =
        merge_file_and_config_tasks(scripts(), vec![inline_task("hello", "echo inline")]);
    assert_eq!(
        under_stem.iter().map(|t| t.name.as_str()).collect_vec(),
        vec!["hello"],
        "the stem claims both scripts"
    );

    let under_full_name =
        merge_file_and_config_tasks(scripts(), vec![inline_task("hello.sh", "echo inline")]);
    assert_eq!(
        under_full_name
            .iter()
            .map(|t| t.name.as_str())
            .sorted()
            .collect_vec(),
        vec!["hello.js", "hello.sh"],
        "the full name claims only the script it spells"
    );
}

/// On Windows a `.ps1` paired with a POSIX sibling is renamed to the bare
/// stem, so the block that replaces it is the one spelled with that stem.
#[test]
fn test_inline_command_replaces_a_renamed_windows_file_task() {
    let file_tasks = prefer_windows_file_task_siblings_inner(vec![
        file_task("hello.sh"),
        file_task("hello.ps1"),
    ]);

    let tasks = merge_file_and_config_tasks(file_tasks, vec![inline_task("hello", "echo inline")]);

    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].name, "hello");
    assert_eq!(
        tasks[0].run,
        vec![RunEntry::Script("echo inline".to_string())]
    );
}

#[test]
fn test_prefer_windows_file_task_siblings_keeps_exact_stem_for_matching() {
    use crate::task::GetMatchingExt;

    let file_tasks = vec![
        Task {
            name: "hello".to_string(),
            config_source: PathBuf::from("mise-tasks/hello"),
            ..Default::default()
        },
        Task {
            name: "hello.ps1".to_string(),
            config_source: PathBuf::from("mise-tasks/hello.ps1"),
            ..Default::default()
        },
        Task {
            name: "hello.sh".to_string(),
            config_source: PathBuf::from("mise-tasks/hello.sh"),
            ..Default::default()
        },
    ];
    let tasks = prefer_windows_file_task_siblings_inner(file_tasks)
        .into_iter()
        .map(|task| (task.name.clone(), task))
        .collect::<BTreeMap<_, _>>();

    let matches = tasks.get_matching("hello").unwrap();

    assert_eq!(matches.len(), 1);
    assert_eq!(
        matches[0].config_source,
        PathBuf::from("mise-tasks/hello.ps1")
    );
}

#[test]
fn test_prefer_windows_file_task_siblings_keeps_ambiguous_windows_siblings() {
    let file_tasks = vec![
        Task {
            name: "hello".to_string(),
            config_source: PathBuf::from("mise-tasks/hello"),
            ..Default::default()
        },
        Task {
            name: "hello.ps1".to_string(),
            config_source: PathBuf::from("mise-tasks/hello.ps1"),
            ..Default::default()
        },
        Task {
            name: "hello.cmd".to_string(),
            config_source: PathBuf::from("mise-tasks/hello.cmd"),
            ..Default::default()
        },
    ];

    let tasks = prefer_windows_file_task_siblings_inner(file_tasks);
    let task_names = tasks.iter().map(|task| task.name.as_str()).collect_vec();
    let task_sources = tasks
        .iter()
        .map(|task| task.config_source.as_path())
        .collect_vec();

    assert_eq!(task_names, vec!["hello", "hello.ps1", "hello.cmd"]);
    assert_eq!(
        task_sources,
        vec![
            Path::new("mise-tasks/hello"),
            Path::new("mise-tasks/hello.ps1"),
            Path::new("mise-tasks/hello.cmd"),
        ]
    );
}

#[test]
fn test_prefer_windows_file_task_siblings_scopes_to_source_family() {
    let file_tasks = vec![
        Task {
            name: "build".to_string(),
            config_source: PathBuf::from("included-tasks/build"),
            ..Default::default()
        },
        Task {
            name: "build.ps1".to_string(),
            config_source: PathBuf::from("mise-tasks/build.ps1"),
            ..Default::default()
        },
    ];

    let tasks = prefer_windows_file_task_siblings_inner(file_tasks);
    let task_names = tasks.iter().map(|task| task.name.as_str()).collect_vec();
    let task_sources = tasks
        .iter()
        .map(|task| task.config_source.as_path())
        .collect_vec();

    assert_eq!(task_names, vec!["build", "build.ps1"]);
    assert_eq!(
        task_sources,
        vec![
            Path::new("included-tasks/build"),
            Path::new("mise-tasks/build.ps1"),
        ]
    );
}

/// The case this function exists for.
///
/// `name_from_path` keeps the extension, so these arrive as `build.sh` and `build.ps1`; both
/// reduce to `build` once the extension is stripped, which is why they collide.
#[test]
fn test_prefer_windows_file_task_siblings_takes_over_a_posix_extension() {
    let file_tasks = vec![
        Task {
            name: "build.sh".to_string(),
            config_source: PathBuf::from("mise-tasks/build.sh"),
            ..Default::default()
        },
        Task {
            name: "build.ps1".to_string(),
            config_source: PathBuf::from("mise-tasks/build.ps1"),
            ..Default::default()
        },
    ];

    let tasks = prefer_windows_file_task_siblings_inner(file_tasks);

    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].name, "build");
    assert_eq!(
        tasks[0].config_source,
        PathBuf::from("mise-tasks/build.ps1")
    );
}

/// A dot inside the task name is not the extension.
///
/// `build.release.sh` is named `build.release.sh`, and `strip_task_extension` takes off only
/// the last extension — so the pair keys as `build.release` and the survivor is renamed to
/// `build.release`, not to `build`. Getting that wrong would leave `mise run build.release`
/// with nothing to resolve.
#[test]
fn test_prefer_windows_file_task_siblings_keeps_a_dotted_task_name() {
    let file_tasks = vec![
        Task {
            name: "build.release.sh".to_string(),
            config_source: PathBuf::from("mise-tasks/build.release.sh"),
            ..Default::default()
        },
        Task {
            name: "build.release.ps1".to_string(),
            config_source: PathBuf::from("mise-tasks/build.release.ps1"),
            ..Default::default()
        },
    ];

    let tasks = prefer_windows_file_task_siblings_inner(file_tasks);

    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].name, "build.release");
    assert_eq!(
        tasks[0].config_source,
        PathBuf::from("mise-tasks/build.release.ps1")
    );
}

/// A control for the test above: taking over requires something to take over *from*. A `.sh`
/// with no Windows sibling is the common shape on a project that never had a Windows script,
/// and it has to keep working — dropping it would break every such project on Windows.
#[test]
fn test_prefer_windows_file_task_siblings_keeps_a_lone_posix_extension() {
    let file_tasks = vec![Task {
        name: "build.sh".to_string(),
        config_source: PathBuf::from("mise-tasks/build.sh"),
        ..Default::default()
    }];

    let tasks = prefer_windows_file_task_siblings_inner(file_tasks);

    assert_eq!(tasks.len(), 1);
    // Name untouched as well as kept: renaming it to `build` here would invent a task the
    // POSIX-only project never had.
    assert_eq!(tasks[0].name, "build.sh");
    assert_eq!(tasks[0].config_source, PathBuf::from("mise-tasks/build.sh"));
}

/// The other control: two POSIX files are not a platform pair, so neither is Windows' to
/// prefer. Widening the POSIX side must not turn "same stem" alone into a reason to delete.
#[test]
fn test_prefer_windows_file_task_siblings_keeps_two_posix_files() {
    let file_tasks = vec![
        Task {
            name: "build".to_string(),
            config_source: PathBuf::from("mise-tasks/build"),
            ..Default::default()
        },
        Task {
            name: "build.sh".to_string(),
            config_source: PathBuf::from("mise-tasks/build.sh"),
            ..Default::default()
        },
    ];

    let tasks = prefer_windows_file_task_siblings_inner(file_tasks);

    assert_eq!(tasks.len(), 2);
}

/// Ambiguity is unchanged by the widening: with two Windows siblings there is no basis for
/// choosing, so the `.sh` survives alongside them rather than being deleted for nothing.
#[test]
fn test_prefer_windows_file_task_siblings_keeps_posix_when_windows_is_ambiguous() {
    let file_tasks = vec![
        Task {
            name: "build.sh".to_string(),
            config_source: PathBuf::from("mise-tasks/build.sh"),
            ..Default::default()
        },
        Task {
            name: "build.ps1".to_string(),
            config_source: PathBuf::from("mise-tasks/build.ps1"),
            ..Default::default()
        },
        Task {
            name: "build.cmd".to_string(),
            config_source: PathBuf::from("mise-tasks/build.cmd"),
            ..Default::default()
        },
    ];

    let tasks = prefer_windows_file_task_siblings_inner(file_tasks);

    assert_eq!(tasks.len(), 3);
    // Names untouched too: nothing was chosen, so nothing should have been renamed.
    assert_eq!(
        tasks.iter().map(|task| task.name.as_str()).collect_vec(),
        vec!["build.sh", "build.ps1", "build.cmd"]
    );
}

#[test]
fn test_env_config_patterns() {
    let patterns = |local| env_config_patterns_with_conf_d("linux", local, true);
    assert_eq!(
        patterns(false)
            .into_iter()
            .chain(patterns(true))
            .collect_vec(),
        vec![
            ".config/mise/conf.d/*.linux.toml",
            ".config/mise/conf.d/*/mise.linux.toml",
            ".config/mise/config.linux.toml",
            ".config/mise.linux.toml",
            "mise/conf.d/*.linux.toml",
            "mise/conf.d/*/mise.linux.toml",
            "mise/config.linux.toml",
            "mise.linux.toml",
            ".mise/conf.d/*.linux.toml",
            ".mise/conf.d/*/mise.linux.toml",
            ".mise/config.linux.toml",
            ".mise.linux.toml",
            ".config/mise/conf.d/*.linux.local.toml",
            ".config/mise/conf.d/*/mise.linux.local.toml",
            ".config/mise/config.linux.local.toml",
            ".config/mise.linux.local.toml",
            "mise/conf.d/*.linux.local.toml",
            "mise/conf.d/*/mise.linux.local.toml",
            "mise/config.linux.local.toml",
            "mise.linux.local.toml",
            ".mise/conf.d/*.linux.local.toml",
            ".mise/conf.d/*/mise.linux.local.toml",
            ".mise/config.linux.local.toml",
            ".mise.linux.local.toml",
        ]
    );
    // Folder fragments are new, so their environment files are never
    // subject to the env_conf_d migration.
    assert!(
        [false, true]
            .into_iter()
            .flat_map(|local| env_config_patterns_with_conf_d("linux", local, false))
            .collect_vec()
            .iter()
            .filter(|pattern| pattern.contains("conf.d"))
            .all(|pattern| pattern.contains("conf.d/*/mise."))
    );
}

#[test]
fn test_glob_skips_patterns_under_missing_directories() -> Result<()> {
    let missing = TempDir::new()?;
    assert!(glob(missing.path(), ".config/mise/conf.d/*.toml")?.is_empty());
    assert!(glob(missing.path(), ".mise/conf.d/*/mise.toml")?.is_empty());

    // glob caches by directory and pattern, so the matching case needs a
    // directory of its own.
    let tmp = TempDir::new()?;
    let confd = tmp.path().join(".mise/conf.d");
    fs::create_dir_all(confd.join("node"))?;
    fs::write(confd.join("tools.toml"), "")?;
    fs::write(confd.join("node/mise.toml"), "")?;
    assert_eq!(
        glob(tmp.path(), ".mise/conf.d/*.toml")?,
        vec![confd.join("tools.toml")]
    );
    assert_eq!(
        glob(tmp.path(), ".mise/conf.d/*/mise.toml")?,
        vec![confd.join("node/mise.toml")]
    );
    // A malformed pattern is an error even when its directory is missing.
    assert!(glob(missing.path(), "missing/[unclosed/*.toml").is_err());
    // A pattern with no wildcard names a file, not a directory to check.
    fs::write(tmp.path().join("mise.toml"), "")?;
    assert_eq!(
        glob(tmp.path(), "mise.toml")?,
        vec![tmp.path().join("mise.toml")]
    );
    Ok(())
}

/// `glob` starts at `dir` instead of handing `dir` to `glob::glob`, which looks
/// up every component of it again. What it finds, and in which order, matches
/// the glob crate.
#[cfg(unix)]
#[test]
fn test_glob_finds_what_the_glob_crate_finds() -> Result<()> {
    let tmp = TempDir::new()?;
    let confd = tmp.path().join(".mise/conf.d");
    fs::create_dir_all(confd.join("node"))?;
    fs::create_dir_all(confd.join(".hidden"))?;
    for file in [
        "b.toml",
        "a.toml",
        "a[1].toml",
        "a.txt",
        ".dot.toml",
        "node/mise.toml",
        ".hidden/mise.toml",
    ] {
        fs::write(confd.join(file), "")?;
    }
    std::os::unix::fs::symlink("missing", confd.join("c.toml"))?;
    std::os::unix::fs::symlink("node", confd.join("linked"))?;

    let escaped_dir = glob::Pattern::escape(&tmp.path().to_string_lossy());
    for pattern in [
        ".mise/conf.d/*",
        ".mise/conf.d/*.toml",
        ".mise/conf.d/*/mise.toml",
        ".mise/conf.d/?.toml",
        ".mise/conf.d/[ab].*",
        ".mise/conf.d/a[[]1].toml",
        ".mise/conf.d/a.toml/*",
        ".mise/conf.d/node/mise.toml",
        ".mise/conf.d/c.toml",
        ".mise/conf.d/missing.toml",
        ".mise/*/*/mise.toml",
        ".mise/conf.d/*/",
        "./.mise/conf.d/*.toml",
        ".mise/**/mise.toml",
    ] {
        let expected = glob::glob(&format!("{escaped_dir}/{pattern}"))?
            .flatten()
            .collect_vec();
        assert_eq!(glob(tmp.path(), pattern)?, expected, "{pattern}");
    }
    let names = [".dot.toml", "a.toml", "a[1].toml", "b.toml", "c.toml"];
    assert_eq!(
        glob(tmp.path(), ".mise/conf.d/*.toml")?,
        names.map(|name| confd.join(name))
    );
    Ok(())
}

/// `dir` is used as a path, not spelled into a pattern, so a directory whose
/// name is not UTF-8 is searched like any other.
// Linux file systems accept any bytes in a name; APFS refuses one that is not UTF-8.
#[cfg(target_os = "linux")]
#[test]
fn test_glob_searches_a_directory_whose_name_is_not_utf8() -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let tmp = TempDir::new()?;
    let dir = tmp.path().join(std::ffi::OsStr::from_bytes(b"caf\xe9"));
    let confd = dir.join(".mise/conf.d");
    fs::create_dir_all(&confd)?;
    fs::write(confd.join("tools.toml"), "")?;
    assert_eq!(
        glob(&dir, ".mise/conf.d/*.toml")?,
        vec![confd.join("tools.toml")]
    );
    Ok(())
}

#[test]
fn test_env_config_patterns_escape_glob_characters() -> Result<()> {
    let tmp = TempDir::new()?;
    let confd = tmp.path().join(".mise/conf.d");
    fs::create_dir_all(&confd)?;
    fs::write(confd.join("tools.qa*.toml"), "[env]\n")?;
    fs::write(confd.join("tools.qa1.toml"), "[env]\n")?;

    let pattern = env_config_patterns_with_conf_d("qa*", false, true)
        .into_iter()
        .find(|pattern| pattern.starts_with(".mise/conf.d/"))
        .unwrap();
    let matches = glob(tmp.path(), &pattern)?;
    assert_eq!(matches, vec![confd.join("tools.qa*.toml")]);

    Ok(())
}

#[test]
fn test_glob_treats_directory_as_literal() -> Result<()> {
    let tmp = TempDir::new()?;
    for dir in ["[ab]", "a", "**"] {
        let confd = tmp.path().join(dir).join(".mise/conf.d");
        fs::create_dir_all(&confd)?;
        fs::write(confd.join("tools.toml"), "")?;
    }
    // `[ab]` is the directory of that name, not a character class matching `a`.
    assert_eq!(
        glob(&tmp.path().join("[ab]"), ".mise/conf.d/*.toml")?,
        vec![tmp.path().join("[ab]/.mise/conf.d/tools.toml")]
    );
    // `**` is the directory of that name, not a recursive walk of `tmp`.
    assert_eq!(
        glob(&tmp.path().join("**"), ".mise/conf.d/*.toml")?,
        vec![tmp.path().join("**/.mise/conf.d/tools.toml")]
    );
    Ok(())
}

/// `MISE_OVERRIDE_TOOL_VERSIONS_FILENAMES=none` turns discovery off and names no file, so an
/// env file named `none` is not config that `mise trust` would trust the directory for.
#[test]
fn test_user_config_filenames_skip_the_disable_value() {
    let vars = |set: &'static [(&'static str, &'static str)]| {
        move |name: &str| {
            set.iter()
                .find(|(var, _)| *var == name)
                .map(|(_, value)| value.to_string())
        }
    };
    assert!(
        user_config_filenames_from(vars(&[("MISE_OVERRIDE_TOOL_VERSIONS_FILENAMES", "none")]))
            .is_empty()
    );
    assert_eq!(
        user_config_filenames_from(vars(&[
            ("MISE_OVERRIDE_TOOL_VERSIONS_FILENAMES", "none"),
            ("MISE_OVERRIDE_CONFIG_FILENAMES", "project.toml:none"),
            ("MISE_DEFAULT_CONFIG_FILENAME", ""),
        ])),
        ["project.toml", "none"],
        "`none` disables only `.tool-versions` discovery, as the whole value"
    );
    assert_eq!(
        user_config_filenames_from(vars(&[
            (
                "MISE_OVERRIDE_TOOL_VERSIONS_FILENAMES",
                "a.versions::b.versions"
            ),
            ("MISE_DEFAULT_TOOL_VERSIONS_FILENAME", "c.versions"),
            ("MISE_DEFAULT_CONFIG_FILENAME", "d.toml"),
        ])),
        ["a.versions", "b.versions", "c.versions", "d.toml"]
    );
}

/// A config file for an environment `MISE_ENV` does not select is config too: trusting its
/// root covers it, so `mise trust mise.staging.toml` with only `env_files` on trusts the
/// project rather than approving the file as an env file.
#[test]
fn test_has_own_config_filename_counts_every_environment() -> Result<()> {
    let tmp = TempDir::new()?;
    let dir = tmp.path().join("proj");
    let files = [
        "mise.staging.toml",
        ".mise.prod.local.toml",
        ".config/mise/config.dev.toml",
        "mise/conf.d/web/mise.qa.toml",
        ".mise/conf.d/base.staging.toml",
        "mise.toml",
        "project.toml",
        "none",
        ".env",
        "env.staging.toml",
    ];
    for file in files {
        let path = dir.join(file);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(&path, "")?;
    }
    let user_names = vec!["project.toml".to_string()];
    let is_config = |file: &str| has_own_config_filename_from(&dir.join(file), &dir, &user_names);
    for file in &files[..7] {
        assert!(is_config(file), "{file} is config");
    }
    for file in &files[7..] {
        assert!(!is_config(file), "{file} is not config");
    }
    // A name the operator set counts outside the directory searched from, mise's own do not.
    let child = |file: &str| has_own_config_filename_from(&dir.join(file), tmp.path(), &user_names);
    assert!(child("project.toml"));
    assert!(!child("mise.staging.toml"));
    Ok(())
}

/// A config that another config name links to is still one of mise's own: discovery keeps one
/// path per file and drops it.
#[cfg(unix)]
#[test]
fn test_has_own_config_filename_keeps_a_config_another_name_links_to() -> Result<()> {
    let tmp = TempDir::new()?;
    let app = tmp.path().canonicalize()?.join("app");
    fs::create_dir_all(&app)?;
    fs::write(app.join("mise.toml"), "")?;
    std::os::unix::fs::symlink("mise.toml", app.join(".mise.toml"))?;
    fs::write(app.join("config.toml"), "")?;
    assert!(has_own_config_filename(&app.join("mise.toml")));
    assert!(has_own_config_filename(&app.join(".mise.toml")));
    assert!(!has_own_config_filename(&app.join("config.toml")));
    Ok(())
}

/// The answer for a named file does not depend on the directory mise runs in: the search starts
/// beside the file, so a file below the working directory is matched against its own project.
#[test]
fn test_has_own_config_filename_ignores_the_working_directory() -> Result<()> {
    let tmp = TempDir::new()?;
    let app = tmp.path().canonicalize()?.join("app");
    let files = [
        ".mise/config.staging.toml",
        ".config/mise/config.dev.toml",
        "mise/conf.d/web/mise.qa.toml",
        "mise.toml",
    ];
    for file in files {
        let path = app.join(file);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(&path, "")?;
    }
    fs::write(app.join("env.staging.toml"), "")?;
    // The test runs in the crate's directory, which is neither `app` nor above it.
    assert!(!app.starts_with(env::current_dir()?));
    for file in files {
        assert!(has_own_config_filename(&app.join(file)), "{file} is config");
    }
    assert!(!has_own_config_filename(&app.join("env.staging.toml")));
    Ok(())
}

/// Override filenames come from a project `.miserc.toml` that loads without
/// trust, and are looked up in every ancestor directory: they are names, not
/// patterns.
#[test]
fn test_shared_config_filenames_escape_glob_characters() -> Result<()> {
    let tmp = TempDir::new()?;
    fs::write(tmp.path().join("**"), "[env]\n")?;
    fs::write(tmp.path().join("mise.toml"), "[env]\n")?;
    fs::write(tmp.path().join("tools.toml"), "[env]\n")?;

    let overrides: IndexSet<String> = ["**".to_string()].into();
    let filenames = shared_config_filenames(Some(&overrides), &overrides)
        .into_iter()
        .collect_vec();
    assert_eq!(filenames, vec!["[*][*]".to_string()]);
    assert_eq!(
        config_paths_in_dir_with_filenames(tmp.path(), &filenames),
        vec![tmp.path().join("**")]
    );

    Ok(())
}

#[test]
fn test_env_config_patterns_with_non_star_glob_characters() -> Result<()> {
    for env_name in ["qa?", "qa[1]", "qa]"] {
        let tmp = TempDir::new()?;
        let path = tmp.path().join(format!("mise.{env_name}.toml"));
        fs::write(&path, "[env]\n")?;

        let patterns = env_config_patterns(env_name, false);
        assert!(config_paths_in_dir_with_filenames(tmp.path(), &patterns).contains(&path));
        assert!(has_config_file_with_filenames(tmp.path(), &patterns));
    }

    Ok(())
}

#[test]
fn test_config_filenames_rank_local_above_environment() -> Result<()> {
    let tmp = TempDir::new()?;
    for name in [
        "mise.toml",
        "mise.test.toml",
        "mise.local.toml",
        "mise.test.local.toml",
        ".config/mise/config.toml",
        ".config/mise/config.test.toml",
        ".config/mise/config.local.toml",
        ".config/mise/config.test.local.toml",
    ] {
        let path = tmp.path().join(name);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(path, "")?;
    }
    // Unit tests override the default filenames, so pass the relevant ones.
    let filenames = layer_config_filenames(
        [".config/mise/config.toml", "mise.toml"],
        [".config/mise/config.local.toml", "mise.local.toml"],
        &["test".to_string()],
    );
    // Highest precedence first.
    assert_eq!(
        config_paths_in_dir_with_filenames(tmp.path(), &filenames)
            .iter()
            .map(|path| path.strip_prefix(tmp.path()).unwrap().to_string_lossy())
            .collect_vec(),
        vec![
            "mise.test.local.toml",
            ".config/mise/config.test.local.toml",
            "mise.local.toml",
            ".config/mise/config.local.toml",
            "mise.test.toml",
            ".config/mise/config.test.toml",
            "mise.toml",
            ".config/mise/config.toml",
        ]
    );
    Ok(())
}

#[test]
fn test_should_warn_auto_env() {
    let v = |s: &str| versions::Versioning::new(s).unwrap();
    // before the warning window: never warn
    assert!(!should_warn_auto_env(&v("2026.6.2"), None, false));
    // inside the warning window: warn only when the user hasn't decided
    assert!(should_warn_auto_env(&v("2026.12.0"), None, false));
    assert!(should_warn_auto_env(&v("2027.5.9"), None, false));
    assert!(!should_warn_auto_env(&v("2026.12.0"), Some(false), false));
    assert!(!should_warn_auto_env(&v("2026.12.0"), Some(true), true));
    // auto envs already active (e.g. opted in): nothing to warn about
    assert!(!should_warn_auto_env(&v("2026.12.0"), None, true));
    // default flipped on: warning is obsolete
    assert!(!should_warn_auto_env(&v("2027.6.0"), None, true));
    assert!(!should_warn_auto_env(&v("2027.6.0"), Some(false), false));
}

#[test]
fn test_monorepo_lockfile_rollout() {
    let v = |s: &str| versions::Versioning::new(s).unwrap();

    assert!(!monorepo_lockfile_enabled_for_version(
        &v("2026.6.15"),
        None
    ));
    assert!(monorepo_lockfile_enabled_for_version(
        &v("2026.6.15"),
        Some(true)
    ));
    assert!(!monorepo_lockfile_enabled_for_version(
        &v("2027.6.0"),
        Some(false)
    ));
    assert!(monorepo_lockfile_enabled_for_version(&v("2027.6.0"), None));

    assert!(!should_warn_monorepo_lockfile_default(
        &v("2026.11.9"),
        None,
        true,
        true
    ));
    assert!(should_warn_monorepo_lockfile_default(
        &v("2026.12.0"),
        None,
        true,
        true
    ));
    assert!(should_warn_monorepo_lockfile_default(
        &v("2027.5.9"),
        None,
        true,
        true
    ));
    assert!(!should_warn_monorepo_lockfile_default(
        &v("2026.12.0"),
        None,
        false,
        true
    ));
    assert!(!should_warn_monorepo_lockfile_default(
        &v("2026.12.0"),
        None,
        true,
        false
    ));
    assert!(!should_warn_monorepo_lockfile_default(
        &v("2026.12.0"),
        Some(true),
        true,
        true
    ));
    assert!(!should_warn_monorepo_lockfile_default(
        &v("2026.12.0"),
        Some(false),
        true,
        true
    ));
    assert!(!should_warn_monorepo_lockfile_default(
        &v("2027.6.0"),
        None,
        true,
        true
    ));
}

#[tokio::test]
async fn test_get_tool_opts_with_overrides_keeps_inline_opts_with_config_entry() -> Result<()> {
    crate::toolset::install_state::init().await?;

    let source = crate::toolset::ToolSource::MiseToml(PathBuf::from("mise.toml"));
    let resolved_ba = Arc::new(BackendArg::from("github:jdx/mise-test-fixtures"));
    let config_opts =
        crate::toolset::parse_tool_options("api_url=https://config.example/api/v3,foo=config");
    let mut trs = ToolRequestSet::new();
    trs.add_version(
        crate::toolset::ToolRequest::new_with_options(
            resolved_ba,
            "1.0.0",
            config_opts,
            source.clone(),
        )?,
        &source,
    );

    let mut repo_urls = HashMap::new();
    repo_urls.insert(
        "tiny".to_string(),
        "github:jdx/mise-test-fixtures".to_string(),
    );
    let config = Config {
        tera_ctx: BASE_CONTEXT.clone(),
        config_files: Default::default(),
        bootstrap_config_maps: vec![],
        bootstrap_dry_run_unresolved_vars: Default::default(),
        env: OnceCell::new(),
        env_with_sources: OnceCell::new(),
        shorthands: Default::default(),
        shorthands_settings: Settings::get(),
        hooks: OnceCell::new(),
        tasks_cache: Arc::new(DashMap::new()),
        workspace_project_graph_cache: Mutex::new(None),
        daemons: Default::default(),
        tool_request_set: OnceCell::new(),
        toolset: OnceCell::new(),
        dir_env_files: None,
        all_aliases: Default::default(),
        aliases: Default::default(),
        project_root: Default::default(),
        repo_urls,
        shell_aliases: Default::default(),
        tera_files: Default::default(),
        vars: Default::default(),
        vars_results: OnceCell::new(),
        lockfile_discovery: Default::default(),
        monorepo_lockfile_root: Default::default(),
    };
    config.tool_request_set.set(trs).ok();
    let config = Arc::new(config);
    let ba = Arc::new(BackendArg::new_raw(
        "tiny".to_string(),
        Some("github:jdx/mise-test-fixtures".to_string()),
        "jdx/mise-test-fixtures".to_string(),
        Some(crate::toolset::parse_tool_options(
            "api_url=https://inline.example/api/v3",
        )),
        crate::args::BackendResolution::new(true),
    ));

    let opts = config.get_tool_opts_with_overrides(&ba).await?;

    assert_eq!(opts.get("api_url"), Some("https://inline.example/api/v3"));
    assert_eq!(opts.get("foo"), Some("config"));
    Ok(())
}

#[tokio::test]
async fn test_get_tool_opts_with_overrides_keeps_inline_opts_without_config_entry() -> Result<()> {
    let config = Config::reset().await?;
    let ba = Arc::new(BackendArg::from(
        "tiny[api_url=https://inline.example/api/v3]",
    ));

    let opts = config.get_tool_opts_with_overrides(&ba).await?;

    assert_eq!(opts.get("api_url"), Some("https://inline.example/api/v3"));
    Ok(())
}

#[tokio::test]
async fn pipx_aliases_keep_their_tool_spelling() -> Result<()> {
    crate::backend::load_tools().await?;
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("mise.toml");
    fs::write(
        &path,
        r#"
[alias."pipx:black"]
versions = { stable = "24.10.0" }
[alias.formatter]
backend = "pipx:black"
"#,
    )?;
    let mut files: ConfigMap = Default::default();
    files.insert(
        path.clone(),
        Arc::new(config_file::mise_toml::MiseToml::from_file(&path)?),
    );
    let all_aliases = load_aliases(&files)?;
    assert_eq!(
        all_aliases["formatter"].backend.as_deref(),
        Some("pipx:black")
    );
    let config = Config {
        tera_ctx: BASE_CONTEXT.clone(),
        config_files: Default::default(),
        bootstrap_config_maps: vec![],
        bootstrap_dry_run_unresolved_vars: Default::default(),
        env: OnceCell::new(),
        env_with_sources: OnceCell::new(),
        shorthands: Default::default(),
        shorthands_settings: Settings::get(),
        hooks: OnceCell::new(),
        tasks_cache: Arc::new(DashMap::new()),
        workspace_project_graph_cache: Mutex::new(None),
        daemons: Default::default(),
        tool_request_set: OnceCell::new(),
        toolset: OnceCell::new(),
        dir_env_files: None,
        all_aliases,
        aliases: Default::default(),
        project_root: Default::default(),
        repo_urls: Default::default(),
        shell_aliases: Default::default(),
        tera_files: Default::default(),
        vars: Default::default(),
        vars_results: OnceCell::new(),
        lockfile_discovery: Default::default(),
        monorepo_lockfile_root: Default::default(),
    };
    let legacy = crate::backend::get(&BackendArg::from("pipx:black")).unwrap();
    let preferred = crate::backend::get(&BackendArg::from("pypi:black")).unwrap();
    assert_eq!(config.resolve_alias(&legacy, "stable").await?, "24.10.0");
    assert_eq!(config.resolve_alias(&preferred, "stable").await?, "stable");
    Ok(())
}

#[tokio::test]
async fn test_resolve_tool_opts_tracks_alias_config_and_inline_sources() -> Result<()> {
    crate::toolset::install_state::init().await?;

    let source = crate::toolset::ToolSource::MiseToml(PathBuf::from("mise.toml"));
    let config_ba = Arc::new(BackendArg::from("tiny"));
    let config_opts = crate::toolset::parse_tool_options("asset_pattern=config-pattern,bar=config");
    let mut trs = ToolRequestSet::new();
    trs.add_version(
        crate::toolset::ToolRequest::new_with_options(
            config_ba,
            "1.0.0",
            config_opts,
            source.clone(),
        )?,
        &source,
    );

    let mut all_aliases = AliasMap::default();
    all_aliases.insert(
        "tiny".to_string(),
        Alias {
            backend: Some(
                "github:jdx/mise-test-fixtures[api_url=https://alias.example/api/v3,asset_pattern=alias-pattern,foo=alias]"
                    .to_string(),
            ),
            versions: Default::default(),
        },
    );
    let config = Config {
        tera_ctx: BASE_CONTEXT.clone(),
        config_files: Default::default(),
        bootstrap_config_maps: vec![],
        bootstrap_dry_run_unresolved_vars: Default::default(),
        env: OnceCell::new(),
        env_with_sources: OnceCell::new(),
        shorthands: Default::default(),
        shorthands_settings: Settings::get(),
        hooks: OnceCell::new(),
        tasks_cache: Arc::new(DashMap::new()),
        workspace_project_graph_cache: Mutex::new(None),
        daemons: Default::default(),
        tool_request_set: OnceCell::new(),
        toolset: OnceCell::new(),
        dir_env_files: None,
        all_aliases,
        aliases: Default::default(),
        project_root: Default::default(),
        repo_urls: Default::default(),
        shell_aliases: Default::default(),
        tera_files: Default::default(),
        vars: Default::default(),
        vars_results: OnceCell::new(),
        lockfile_discovery: Default::default(),
        monorepo_lockfile_root: Default::default(),
    };
    config.tool_request_set.set(trs).ok();
    let config = Arc::new(config);
    let ba = Arc::new(BackendArg::from(
        "tiny[api_url=https://inline.example/api/v3]",
    ));

    let resolved = config.resolve_tool_opts_with_overrides(&ba).await?;
    let opts = resolved.effective();

    assert_eq!(opts.get("api_url"), Some("https://inline.example/api/v3"));
    assert_eq!(opts.get("asset_pattern"), Some("config-pattern"));
    assert_eq!(opts.get("foo"), Some("alias"));
    assert_eq!(opts.get("bar"), Some("config"));
    assert_eq!(
        resolved.source_for_key("api_url"),
        Some(crate::toolset::ToolOptionSource::InlineBackendArg)
    );
    assert_eq!(
        resolved.source_for_key("asset_pattern"),
        Some(crate::toolset::ToolOptionSource::Config)
    );
    assert_eq!(
        resolved.source_for_key("foo"),
        Some(crate::toolset::ToolOptionSource::BackendAlias)
    );
    Ok(())
}

#[tokio::test]
async fn test_resolve_tool_opts_prefers_config_over_install_manifest_opts() -> Result<()> {
    crate::toolset::install_state::init().await?;

    let source = crate::toolset::ToolSource::MiseToml(PathBuf::from("mise.toml"));
    let config_ba = Arc::new(BackendArg::from("http:manifest-opts"));
    let config_opts =
        crate::toolset::parse_tool_options("version_json_path=.current,config_only=true");
    let mut trs = ToolRequestSet::new();
    trs.add_version(
        crate::toolset::ToolRequest::new_with_options(
            config_ba,
            "1.0.0",
            config_opts,
            source.clone(),
        )?,
        &source,
    );

    let mut manifest_opts = BTreeMap::new();
    manifest_opts.insert(
        "version_json_path".to_string(),
        toml::Value::String(".manifest".to_string()),
    );
    manifest_opts.insert(
        "manifest_only".to_string(),
        toml::Value::String("true".to_string()),
    );
    let ba = Arc::new(BackendArg::from(
        crate::toolset::install_state::InstallStateTool {
            short: "http:manifest-opts".to_string(),
            full: Some("http:manifest-opts".to_string()),
            versions: vec!["1.0.0".to_string()],
            explicit_backend: true,
            opts: manifest_opts,
            installs_path: None,
        },
    ));

    let config = Config {
        tera_ctx: BASE_CONTEXT.clone(),
        config_files: Default::default(),
        bootstrap_config_maps: vec![],
        bootstrap_dry_run_unresolved_vars: Default::default(),
        env: OnceCell::new(),
        env_with_sources: OnceCell::new(),
        shorthands: Default::default(),
        shorthands_settings: Settings::get(),
        hooks: OnceCell::new(),
        tasks_cache: Arc::new(DashMap::new()),
        workspace_project_graph_cache: Mutex::new(None),
        daemons: Default::default(),
        tool_request_set: OnceCell::new(),
        toolset: OnceCell::new(),
        dir_env_files: None,
        all_aliases: Default::default(),
        aliases: Default::default(),
        project_root: Default::default(),
        repo_urls: Default::default(),
        shell_aliases: Default::default(),
        tera_files: Default::default(),
        vars: Default::default(),
        vars_results: OnceCell::new(),
        lockfile_discovery: Default::default(),
        monorepo_lockfile_root: Default::default(),
    };
    config.tool_request_set.set(trs).ok();
    let config = Arc::new(config);

    let resolved = config.resolve_tool_opts_with_overrides(&ba).await?;
    let opts = resolved.effective();

    assert_eq!(opts.get("version_json_path"), Some(".current"));
    assert_eq!(
        resolved.source_for_key("version_json_path"),
        Some(crate::toolset::ToolOptionSource::Config)
    );
    assert_eq!(opts.get("manifest_only"), Some("true"));
    assert_eq!(
        resolved.source_for_key("manifest_only"),
        Some(crate::toolset::ToolOptionSource::InstallManifest)
    );
    assert_eq!(opts.get("config_only"), Some("true"));
    assert_eq!(
        resolved.source_for_key("config_only"),
        Some(crate::toolset::ToolOptionSource::Config)
    );
    Ok(())
}

#[tokio::test]
async fn test_resolve_tool_opts_prefers_s3_listing_config_over_install_manifest_opts() -> Result<()>
{
    crate::toolset::install_state::init().await?;

    let source = crate::toolset::ToolSource::MiseToml(PathBuf::from("mise.toml"));
    let config_ba = Arc::new(BackendArg::from("s3:manifest-opts"));
    let config_opts =
        crate::toolset::parse_tool_options("version_prefix=current/,version_regex=current-(.*)");
    let mut trs = ToolRequestSet::new();
    trs.add_version(
        crate::toolset::ToolRequest::new_with_options(
            config_ba,
            "1.0.0",
            config_opts,
            source.clone(),
        )?,
        &source,
    );

    let mut manifest_opts = BTreeMap::new();
    manifest_opts.insert(
        "version_prefix".to_string(),
        toml::Value::String("manifest/".to_string()),
    );
    manifest_opts.insert(
        "version_regex".to_string(),
        toml::Value::String("manifest-(.*)".to_string()),
    );
    manifest_opts.insert(
        "endpoint".to_string(),
        toml::Value::String("https://manifest.example".to_string()),
    );
    let ba = Arc::new(BackendArg::from(
        crate::toolset::install_state::InstallStateTool {
            short: "s3:manifest-opts".to_string(),
            full: Some("s3:manifest-opts".to_string()),
            versions: vec!["1.0.0".to_string()],
            explicit_backend: true,
            opts: manifest_opts,
            installs_path: None,
        },
    ));

    let config = Config {
        tera_ctx: BASE_CONTEXT.clone(),
        config_files: Default::default(),
        bootstrap_config_maps: vec![],
        bootstrap_dry_run_unresolved_vars: Default::default(),
        env: OnceCell::new(),
        env_with_sources: OnceCell::new(),
        shorthands: Default::default(),
        shorthands_settings: Settings::get(),
        hooks: OnceCell::new(),
        tasks_cache: Arc::new(DashMap::new()),
        workspace_project_graph_cache: Mutex::new(None),
        daemons: Default::default(),
        tool_request_set: OnceCell::new(),
        toolset: OnceCell::new(),
        dir_env_files: None,
        all_aliases: Default::default(),
        aliases: Default::default(),
        project_root: Default::default(),
        repo_urls: Default::default(),
        shell_aliases: Default::default(),
        tera_files: Default::default(),
        vars: Default::default(),
        vars_results: OnceCell::new(),
        lockfile_discovery: Default::default(),
        monorepo_lockfile_root: Default::default(),
    };
    config.tool_request_set.set(trs).ok();
    let config = Arc::new(config);

    let resolved = config.resolve_tool_opts_with_overrides(&ba).await?;
    let opts = resolved.effective();

    assert_eq!(opts.get("version_prefix"), Some("current/"));
    assert_eq!(
        resolved.source_for_key("version_prefix"),
        Some(crate::toolset::ToolOptionSource::Config)
    );
    assert_eq!(opts.get("version_regex"), Some("current-(.*)"));
    assert_eq!(
        resolved.source_for_key("version_regex"),
        Some(crate::toolset::ToolOptionSource::Config)
    );
    assert_eq!(opts.get("endpoint"), Some("https://manifest.example"));
    assert_eq!(
        resolved.source_for_key("endpoint"),
        Some(crate::toolset::ToolOptionSource::InstallManifest)
    );
    Ok(())
}

#[tokio::test]
async fn test_resolve_tool_opts_prefers_env_backend_override_over_alias_opts() -> Result<()> {
    crate::env::set_var("MISE_BACKENDS_ENV_OPTS_TEST", "github:env/repo[foo=env]");

    let result = async {
        let mut all_aliases = AliasMap::default();
        all_aliases.insert(
            "env-opts-test".to_string(),
            Alias {
                backend: Some("github:alias/repo[foo=alias,bar=alias]".to_string()),
                versions: Default::default(),
            },
        );
        let config = Config {
            tera_ctx: BASE_CONTEXT.clone(),
            config_files: Default::default(),
            bootstrap_config_maps: vec![],
            bootstrap_dry_run_unresolved_vars: Default::default(),
            env: OnceCell::new(),
            env_with_sources: OnceCell::new(),
            shorthands: Default::default(),
            shorthands_settings: Settings::get(),
            hooks: OnceCell::new(),
            tasks_cache: Arc::new(DashMap::new()),
            workspace_project_graph_cache: Mutex::new(None),
            daemons: Default::default(),
            tool_request_set: OnceCell::new(),
            toolset: OnceCell::new(),
            dir_env_files: None,
            all_aliases,
            aliases: Default::default(),
            project_root: Default::default(),
            repo_urls: Default::default(),
            shell_aliases: Default::default(),
            tera_files: Default::default(),
            vars: Default::default(),
            vars_results: OnceCell::new(),
            lockfile_discovery: Default::default(),
            monorepo_lockfile_root: Default::default(),
        };
        config.tool_request_set.set(ToolRequestSet::new()).ok();
        let config = Arc::new(config);
        let ba = Arc::new(BackendArg::from("env-opts-test"));

        let resolved = config.resolve_tool_opts_with_overrides(&ba).await?;
        let opts = resolved.effective();

        assert_eq!(ba.full(), "github:env/repo[foo=env]");
        assert_eq!(opts.get("foo"), Some("env"));
        assert_eq!(opts.get("bar"), None);
        assert_eq!(
            resolved.source_for_key("foo"),
            Some(crate::toolset::ToolOptionSource::BackendAlias)
        );
        Ok(())
    }
    .await;

    crate::env::remove_var("MISE_BACKENDS_ENV_OPTS_TEST");

    result
}

#[tokio::test]
async fn test_monorepo_union_tool_request_set_preserves_matching_tools() -> Result<()> {
    let temp_dir = TempDir::new()?;
    let root = temp_dir.path();
    let api = root.join("apps/api");
    let web = root.join("apps/web");
    fs::create_dir_all(&api)?;
    fs::create_dir_all(&web)?;

    let root_config = root.join(".test.mise.toml");
    fs::write(
        &root_config,
        r#"
monorepo_root = true

[monorepo]
config_roots = ["apps/api", "apps/web"]
"#,
    )?;
    fs::write(
        api.join(".test.mise.toml"),
        r#"
[tools]
"github:jdx/mise-test-fixtures" = "1"
"#,
    )?;
    fs::write(
        web.join(".test.mise.toml"),
        r#"
[tools]
"github:jdx/mise-test-fixtures" = "2"
"#,
    )?;

    let mut config_files: ConfigMap = Default::default();
    config_files.insert(
        root_config.clone(),
        Arc::new(config_file::mise_toml::MiseToml::from_file(&root_config)?),
    );
    let config = Config {
        tera_ctx: BASE_CONTEXT.clone(),
        config_files,
        bootstrap_config_maps: vec![],
        bootstrap_dry_run_unresolved_vars: Default::default(),
        env: OnceCell::new(),
        env_with_sources: OnceCell::new(),
        shorthands: Default::default(),
        shorthands_settings: Settings::get(),
        hooks: OnceCell::new(),
        tasks_cache: Arc::new(DashMap::new()),
        workspace_project_graph_cache: Mutex::new(None),
        daemons: Default::default(),
        tool_request_set: OnceCell::new(),
        toolset: OnceCell::new(),
        dir_env_files: None,
        all_aliases: Default::default(),
        aliases: Default::default(),
        project_root: Default::default(),
        repo_urls: Default::default(),
        shell_aliases: Default::default(),
        tera_files: Default::default(),
        vars: Default::default(),
        vars_results: OnceCell::new(),
        lockfile_discovery: Default::default(),
        monorepo_lockfile_root: Default::default(),
    };
    let config = Arc::new(config);

    assert_eq!(
        config.monorepo_config_root_dirs_with_filenames(&DEFAULT_CONFIG_FILENAMES)?,
        vec![api, web]
    );
    let trs = config.monorepo_union_tool_request_set().await?;
    let fixture_versions = trs
        .iter()
        .find(|(ba, _, _)| ba.short.contains("mise-test-fixtures"))
        .map(|(_, requests, _)| {
            requests
                .iter()
                .map(|request| request.version().to_string())
                .collect_vec()
        })
        .unwrap_or_default();

    assert_eq!(fixture_versions, vec!["1", "2"]);
    Ok(())
}

#[tokio::test]
async fn test_load_all_config_files_skips_directories() -> Result<()> {
    let _config = Config::get().await?;
    let temp_dir = TempDir::new()?;
    let temp_path = temp_dir.path();

    let sub_dir = temp_path.join("subdir");
    fs::create_dir(&sub_dir)?;

    let file1_path = temp_path.join("config1.toml");
    let file2_path = temp_path.join("config2.toml");
    File::create(&file1_path)?;
    File::create(&file2_path)?;

    fs::write(&file1_path, "key1 = 'value1'")?;
    fs::write(&file2_path, "key2 = 'value2'")?;

    let config_filenames = vec![file1_path.clone(), file2_path.clone(), sub_dir.clone()];
    let idiomatic_filenames = BTreeMap::new();

    let result = load_all_config_files(&config_filenames, &idiomatic_filenames).await?;

    // the result should have only two entries for the files, the directory should not be present
    assert_eq!(result.len(), 2);

    // Check that the directory is not in the result
    assert!(result.contains_key(&file1_path));
    assert!(result.contains_key(&file2_path));
    assert!(!result.contains_key(&sub_dir));

    Ok(())
}

#[test]
fn test_matching_idiomatic_tools_uses_relative_paths() {
    let idiomatic_filenames = BTreeMap::from([
        (
            "subdir/tool.json".to_string(),
            vec!["nested-tool".to_string()],
        ),
        ("tool.json".to_string(), vec!["root-tool".to_string()]),
    ]);

    assert_eq!(
        matching_idiomatic_tools(
            Path::new("/tmp/project/subdir/tool.json"),
            &idiomatic_filenames
        ),
        vec!["nested-tool"]
    );
}

#[test]
fn test_idiomatic_version_file_disabled_is_tool_specific() {
    let disabled = BTreeSet::from([
        "aqua:owner/tool:tool.json".to_string(),
        "node:package.json".to_string(),
        "python:.python-version".to_string(),
    ]);

    assert!(idiomatic_version_file_disabled(
        &disabled,
        "aqua:owner/tool",
        "tool.json"
    ));
    assert!(idiomatic_version_file_disabled(
        &disabled,
        "node",
        "package.json"
    ));
    assert!(!idiomatic_version_file_disabled(
        &disabled,
        "pnpm",
        "package.json"
    ));
    assert!(!idiomatic_version_file_disabled(
        &disabled, "node", ".nvmrc"
    ));
}

#[tokio::test]
async fn test_get_repo_url_ssh() -> Result<()> {
    let config = Config::reset().await?;
    let urls = [
        "ssh://git@gitlab.dev/mobile/asdf-gitique.git",
        "git@github.com:user/repo.git",
        "git://example.com/repo.git",
        "http://example.com/repo.git",
        "https://example.com/repo.git",
    ];

    for url in urls {
        assert!(
            config.get_repo_url(url).is_some(),
            "URL should be considered valid: {url}"
        );
    }
    Ok(())
}

#[test]
fn test_get_repo_url_preserves_explicit_local_paths() {
    let temp = tempfile::tempdir().unwrap();
    let local_asdf = temp
        .path()
        .join("plugins/local-asdf")
        .to_string_lossy()
        .into_owned();
    let local_vfox = temp
        .path()
        .join("plugins/local-vfox")
        .to_string_lossy()
        .into_owned();
    let repo_urls = HashMap::from([
        ("local-asdf".to_string(), local_asdf.clone()),
        ("vfox:local-vfox".to_string(), local_vfox.clone()),
        ("remote-asdf".to_string(), "owner/asdf-plugin".to_string()),
        (
            "vfox:remote-vfox".to_string(),
            "owner/vfox-plugin".to_string(),
        ),
        (
            "asdf:explicit-asdf".to_string(),
            "owner/asdf-plugin".to_string(),
        ),
        (
            "vfox-backend:explicit-backend".to_string(),
            "owner/backend-plugin".to_string(),
        ),
    ]);
    let config = Config {
        tera_ctx: BASE_CONTEXT.clone(),
        config_files: Default::default(),
        bootstrap_config_maps: vec![],
        bootstrap_dry_run_unresolved_vars: Default::default(),
        env: OnceCell::new(),
        env_with_sources: OnceCell::new(),
        shorthands: Default::default(),
        shorthands_settings: Settings::get(),
        hooks: OnceCell::new(),
        tasks_cache: Arc::new(DashMap::new()),
        workspace_project_graph_cache: Mutex::new(None),
        daemons: Default::default(),
        tool_request_set: OnceCell::new(),
        toolset: OnceCell::new(),
        dir_env_files: None,
        all_aliases: Default::default(),
        aliases: Default::default(),
        project_root: Default::default(),
        repo_urls,
        shell_aliases: Default::default(),
        tera_files: Default::default(),
        vars: Default::default(),
        vars_results: OnceCell::new(),
        lockfile_discovery: Default::default(),
        monorepo_lockfile_root: Default::default(),
    };

    assert_eq!(
        config.get_repo_url("local-asdf").as_deref(),
        Some(local_asdf.as_str())
    );
    assert_eq!(
        config.get_repo_url("local-vfox").as_deref(),
        Some(local_vfox.as_str())
    );
    assert_eq!(
        config.get_repo_url("remote-asdf").as_deref(),
        Some("https://github.com/owner/asdf-plugin.git")
    );
    assert_eq!(
        config.get_repo_url("remote-vfox").as_deref(),
        Some("https://github.com/owner/vfox-plugin.git")
    );
    assert_eq!(
        config.get_configured_plugin_type("local-vfox"),
        Some(PluginType::Vfox)
    );
    assert_eq!(
        config.get_configured_plugin_type("explicit-asdf"),
        Some(PluginType::Asdf)
    );
    assert_eq!(
        config.get_configured_plugin_type("explicit-backend"),
        Some(PluginType::VfoxBackend)
    );
    assert_eq!(config.get_configured_plugin_type("local-asdf"), None);
}

#[tokio::test]
async fn test_load_task_file_supports_per_task_vars() -> Result<()> {
    let config = Config::reset().await?;
    let temp_dir = TempDir::new()?;
    let tasks_toml = temp_dir.path().join("tasks.toml");
    fs::write(
        &tasks_toml,
        r#"
[build]
description = "{{vars.target}}"
run = "echo build"
vars = { target = "linux" }
"#,
    )?;

    let tasks = load_task_file(
        &config,
        &tasks_toml,
        temp_dir.path(),
        &ResolvedTaskConfig::default(),
        &TaskDefinitions::default(),
        TaskFileLoad {
            monorepo_cf: None,
            rendered_file_tasks: None,
            global: false,
        },
    )
    .await?;
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].name, "build");
    assert_eq!(tasks[0].description, "linux");
    Ok(())
}

#[test]
fn tracked_projects_reach_the_configs_at_and_above_a_project() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("work");
    let paths = [
        root.join("mise.toml"),
        root.join("app/mise.toml"),
        root.join("app/.config/mise/config.toml"),
        root.join("app/.mise/conf.d/extra.toml"),
        root.join("app/web/mise.toml"),
        root.join("other/mise.toml"),
        root.join("other/.tool-versions"),
    ];
    let mut tracked: ConfigMap = Default::default();
    for path in &paths {
        fs::create_dir_all(path.parent().unwrap())?;
        if path.ends_with(".tool-versions") {
            fs::write(path, "")?;
            tracked.insert(
                path.clone(),
                Arc::new(config_file::tool_versions::ToolVersions::from_file(path)?),
            );
        } else {
            fs::write(path, "")?;
            tracked.insert(
                path.clone(),
                Arc::new(config_file::mise_toml::MiseToml::from_file(path)?),
            );
        }
    }
    let projects = TrackedProjects::new(&tracked);
    let around = |path: &Path| {
        projects
            .around(&tracked[path])
            .keys()
            .map(|p| p.strip_prefix(&root).unwrap().to_path_buf())
            .collect::<Vec<_>>()
    };
    let rel = |names: &[&str]| names.iter().map(PathBuf::from).collect::<Vec<_>>();
    assert_eq!(
        around(&root.join("app/mise.toml")),
        rel(&[
            "mise.toml",
            "app/mise.toml",
            "app/.config/mise/config.toml",
            "app/.mise/conf.d/extra.toml",
        ])
    );
    assert_eq!(
        around(&root.join("app/web/mise.toml")),
        rel(&[
            "mise.toml",
            "app/mise.toml",
            "app/.config/mise/config.toml",
            "app/.mise/conf.d/extra.toml",
            "app/web/mise.toml",
        ])
    );
    assert_eq!(
        around(&root.join("other/.tool-versions")),
        rel(&["mise.toml", "other/mise.toml", "other/.tool-versions"])
    );
    Ok(())
}
