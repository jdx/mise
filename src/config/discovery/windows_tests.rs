//! Safe mode skips a config file that leads to a network share, and does not follow it to find
//! out.
//!
//! The server these tests name does not exist, so following a path to it fails, and a path that
//! was followed would be dropped as missing without a record of it.

use super::*;
use crate::config::miserc::find_miserc_files;
use crate::config::settings::SettingsPartial;
use crate::config::{moved_to_share, safe_mode_skipped_source};
use crate::file::display_path;
use crate::hook_env::{HookEnvSession, WatchFilePattern, files_on_share, get_watch_files};
use crate::lockfile::{
    GraphRef, Lockfile, UvLock, lockfile_exists, retain_sources_inside_monorepo,
};
use crate::test::{SafeMode, SettingsGuard, load_settings};
use confique::Layer;
use std::fs;
use std::os::windows::fs::{symlink_dir, symlink_file};
use tempfile::TempDir;

const SHARE: &str = r"\\mise-test.invalid\share";

/// A project with a `mise.toml` and `.mise/conf.d/real.toml`, or `None` when this account may
/// not create symlinks.
fn project() -> Option<TempDir> {
    let tmp = TempDir::new().unwrap();
    symlink_file("target", tmp.path().join("probe")).ok()?;
    fs::write(tmp.path().join("mise.toml"), "").unwrap();
    fs::create_dir_all(tmp.path().join(".mise/conf.d")).unwrap();
    fs::write(tmp.path().join(".mise/conf.d/real.toml"), "").unwrap();
    Some(tmp)
}

/// The config files found in `root` by each way of looking for them, which must agree. The names
/// are spelled out, as unit tests run with other default names.
fn found(root: &Path) -> Vec<String> {
    let filenames = [
        ".tool-versions",
        ".config/mise/conf.d/*.toml",
        ".mise/conf.d/*.toml",
        ".mise/conf.d/*/mise.toml",
        ".mise/config.toml",
        "mise/conf.d/*.toml",
        "mise/config.toml",
        "mise.toml",
        ".mise.toml",
        "mise.local.toml",
        ".mise.staging.toml",
    ]
    .map(String::from);
    let names = |paths: Vec<PathBuf>| {
        paths
            .iter()
            .map(|path| {
                let path = path.strip_prefix(root).unwrap();
                path.to_string_lossy().replace('\\', "/")
            })
            .sorted()
            .collect_vec()
    };
    let paths = names(config_paths_in_dir_with_filenames(root, &filenames));
    let globbed = filenames.iter().flat_map(|name| config_glob(root, name));
    assert_eq!(names(globbed.collect()), paths);
    paths
}

/// `path` through the administrative share of its drive, which is on this machine.
fn admin_share(path: &Path) -> PathBuf {
    let path = path
        .to_string_lossy()
        .replacen(':', "$", 1)
        .replace('/', r"\");
    PathBuf::from(format!(r"\\localhost\{path}"))
}

/// [`SafeMode::on`] cleared the record, so it comes from this test.
fn assert_skip_recorded_in(root: &Path) {
    let skipped = safe_mode_skipped_source().unwrap();
    assert!(skipped.contains(&display_path(root)), "{skipped}");
    assert!(
        skipped.ends_with(", which leads to a network share"),
        "{skipped}"
    );
}

#[test]
fn a_config_file_linked_to_a_share_is_skipped() {
    let Some(tmp) = project() else { return };
    let _safe = SafeMode::on();
    let root = tmp.path();
    assert_eq!(found(root), [".mise/conf.d/real.toml", "mise.toml"]);
    clear_config_glob_cache();

    for name in [
        ".mise.toml",
        ".tool-versions",
        "mise.local.toml",
        ".mise.staging.toml",
        ".mise/config.toml",
        ".mise/conf.d/linked.toml",
    ] {
        symlink_file(format!(r"{SHARE}\x"), root.join(name)).unwrap();
    }
    assert_eq!(found(root), [".mise/conf.d/real.toml", "mise.toml"]);
    assert_skip_recorded_in(root);
}

#[test]
fn a_conf_d_linked_to_a_share_is_skipped() {
    let Some(tmp) = project() else { return };
    let _safe = SafeMode::on();
    let root = tmp.path();
    fs::create_dir_all(root.join(".config/mise")).unwrap();
    symlink_dir(SHARE, root.join(".config/mise/conf.d")).unwrap();
    // a folder fragment, and the whole config folder
    symlink_dir(SHARE, root.join(".mise/conf.d/folder")).unwrap();
    symlink_dir(SHARE, root.join("mise")).unwrap();
    assert_eq!(found(root), [".mise/conf.d/real.toml", "mise.toml"]);
    assert_skip_recorded_in(root);
}

#[test]
fn a_cached_match_that_became_a_link_to_a_share_is_skipped() {
    let Some(tmp) = project() else { return };
    let _safe = SafeMode::on();
    let root = tmp.path();
    let fragments = || project_glob(root, ".mise/conf.d/*.toml").unwrap();
    let real = root.join(".mise/conf.d/real.toml");
    assert_eq!(fragments(), std::slice::from_ref(&real));
    fs::remove_file(&real).unwrap();
    symlink_file(format!(r"{SHARE}\x"), &real).unwrap();
    assert!(fragments().is_empty());
    assert_skip_recorded_in(root);
}

#[test]
fn a_miserc_linked_to_a_share_is_skipped() {
    let Some(tmp) = project() else { return };
    let _safe = SafeMode::on();
    let root = tmp.path();
    fs::write(root.join(".miserc.local.toml"), "").unwrap();
    symlink_file(format!(r"{SHARE}\x"), root.join(".miserc.toml")).unwrap();
    let files = find_miserc_files(Some(root));
    assert!(files.contains(&root.join(".miserc.local.toml")));
    assert!(!files.contains(&root.join(".miserc.toml")));
    assert_skip_recorded_in(root);
}

#[test]
fn a_version_file_linked_to_a_share_is_skipped() {
    let Some(tmp) = project() else { return };
    let _safe = SafeMode::on();
    let root = tmp.path();
    symlink_file(format!(r"{SHARE}\x"), root.join(".nvmrc")).unwrap();
    fs::write(root.join(".node-version"), "24").unwrap();
    let names = [".nvmrc", ".node-version"].map(String::from);
    assert_eq!(
        config_paths_in_dir_with_filenames(root, &names),
        [root.join(".node-version")]
    );
    assert_skip_recorded_in(root);
}

#[test]
fn a_lockfile_linked_to_a_share_is_neither_read_nor_written() {
    let Some(tmp) = project() else { return };
    let _safe = SafeMode::on();
    let lockfile = tmp.path().join("mise.lock");
    symlink_file(format!(r"{SHARE}\x"), &lockfile).unwrap();
    assert!(!lockfile_exists(&lockfile));
    // Following the link would be an error, as the server is not there.
    Lockfile::read(&lockfile).unwrap();
    let err = Lockfile::default().write(&lockfile).unwrap_err();
    assert!(err.to_string().contains("network share"), "{err}");
    assert!(lockfile.is_symlink());
}

#[test]
fn a_legacy_monorepo_lockfile_on_a_share_is_not_resolved() {
    let Some(tmp) = project() else { return };
    let _safe = SafeMode::on();
    let root = tmp.path();
    let local = root.join("mise.lock");
    fs::write(&local, "").unwrap();
    let linked = root.join("app/mise.lock");
    fs::create_dir(root.join("app")).unwrap();
    symlink_file(format!(r"{SHARE}\x"), &linked).unwrap();
    let mut sources = [local.clone(), linked].into_iter().collect();
    retain_sources_inside_monorepo(&mut sources, root);
    assert_eq!(sources.into_iter().collect::<Vec<_>>(), [local]);
    // Resolving it would have dropped it too, but without this record.
    assert_skip_recorded_in(root);
}

#[test]
fn a_link_inside_the_project_still_loads() {
    let Some(tmp) = project() else { return };
    let _safe = SafeMode::on();
    let root = tmp.path();
    fs::create_dir(root.join("shared")).unwrap();
    fs::write(root.join("shared/a.toml"), "").unwrap();
    symlink_file(r"shared\a.toml", root.join(".mise.toml")).unwrap();
    fs::create_dir(root.join("mise")).unwrap();
    symlink_dir(root.join("shared"), root.join("mise/conf.d")).unwrap();
    assert_eq!(
        found(root),
        [
            ".mise.toml",
            ".mise/conf.d/real.toml",
            "mise.toml",
            "mise/conf.d/a.toml"
        ]
    );
}

#[test]
fn global_config_and_other_modes_are_left_alone() {
    let Some(tmp) = project() else { return };
    let linked = tmp.path().join(".mise.toml");
    symlink_file(format!(r"{SHARE}\x"), &linked).unwrap();
    let safe = SafeMode::on();
    assert!(skip_config_on_share(&linked));
    // Judged by its spelling, before anything is looked at.
    assert!(!skip_config_on_share(&dirs::CONFIG.join("config.toml")));
    // Not when `..` leads out of there again.
    let global = dirs::CONFIG.to_string_lossy();
    let up = r"..\".repeat(dirs::CONFIG.components().count());
    let project = tmp.path().components().skip(2).collect::<PathBuf>();
    let same_drive = dirs::CONFIG.components().next() == tmp.path().components().next();
    for start in [r"conf.d\..", ".."].iter().filter(|_| same_drive) {
        let around = format!(r"{global}\{start}\{up}{}\.mise.toml", project.display());
        assert!(skip_config_on_share(Path::new(&around)), "{around}");
    }

    load_settings(None);
    assert!(!skip_config_on_share(&linked));
    drop(safe);
}

#[test]
fn a_loaded_file_that_became_a_link_to_a_share_counts_as_changed() {
    let Some(tmp) = project() else { return };
    let safe = SafeMode::on();
    let config = tmp.path().join("mise.toml");
    let mut session = HookEnvSession::default();
    session.loaded_configs.insert(config.clone());
    assert!(!session.moved_to_share(&config));

    fs::remove_file(&config).unwrap();
    symlink_file(format!(r"{SHARE}\x"), &config).unwrap();
    assert!(session.moved_to_share(&config));
    // One that was on a share when the session was written has not moved.
    session.on_share.push(config.clone());
    assert!(!session.moved_to_share(&config));

    session.on_share.clear();
    load_settings(None);
    assert!(!session.moved_to_share(&config));
    drop(safe);
}

#[test]
fn only_a_file_that_moved_to_a_share_is_left_out_of_the_session() {
    let Some(tmp) = project() else { return };
    let _safe = SafeMode::on();
    let root = tmp.path();
    let names = ["mise.toml", ".mise.toml", ".tool-versions", "mise.lock"];
    let files = names.map(|name| root.join(name));
    for file in &files {
        fs::write(file, "").unwrap();
    }
    // Looked for by a wildcard, by name, and as a lockfile.
    assert_eq!(
        project_glob_in_dir(root, "mise.tom?").unwrap(),
        [files[0].clone()]
    );
    let found = [".mise.toml", ".tool-versions"].map(String::from);
    assert_eq!(config_paths_in_dir_with_filenames(root, &found).len(), 2);
    assert!(lockfile_exists(&files[3]));
    assert!(files_on_share(files.iter()).is_empty());

    // mise never looked for this one as config, such as a template or a cached include.
    let named_by_user = root.join("template");
    for link in files.iter().chain([&named_by_user]) {
        let _ = fs::remove_file(link);
        symlink_file(format!(r"{SHARE}\x"), link).unwrap();
    }
    assert!(files.iter().all(|file| moved_to_share(file)));
    // Config that was on the share when it loaded, before the global `safe` setting was read.
    let loaded_from_share = root.join("mise.local.toml");
    symlink_file(format!(r"{SHARE}\x"), &loaded_from_share).unwrap();
    assert!(skip_config_on_share(&loaded_from_share));
    let on_share = [named_by_user, loaded_from_share];
    assert_eq!(files_on_share(files.iter().chain(&on_share)), on_share);
}

#[test]
fn a_graph_folder_linked_to_a_share_is_not_looked_at() {
    let Some(tmp) = project() else { return };
    let _safe = SafeMode::on();
    let graph = |base: &Path| GraphRef::<UvLock>::Sidecar {
        dir: base.join("locks/a"),
        base: base.to_path_buf(),
        digest: String::new(),
        cell: Default::default(),
    };
    let base = tmp.path();
    symlink_dir(SHARE, base.join("locks")).unwrap();
    assert!(graph(base).skip_on_share(&base.join("locks/a/uv.lock")));
    fs::remove_dir(base.join("locks")).unwrap();
    // a link that stays in the project, first without and then with one to a share behind it
    fs::create_dir(base.join("real")).unwrap();
    symlink_dir("real", base.join("locks")).unwrap();
    assert!(!graph(base).skip_on_share(&base.join("locks/a/uv.lock")));
    symlink_dir(SHARE, base.join("real/a")).unwrap();
    assert!(graph(base).skip_on_share(&base.join("locks/a/uv.lock")));
}

#[test]
fn a_file_on_a_share_in_the_main_checkout_stands_for_none_in_a_worktree() {
    use mise_util::git::main_checkout_equivalent;
    let Some(tmp) = project() else { return };
    let base = tmp.path().canonicalize().unwrap();
    let (main, worktree) = (base.join("main"), base.join("wt"));
    let private = main.join(".git/worktrees/wt");
    for dir in [&private, &worktree] {
        fs::create_dir_all(dir).unwrap();
    }
    fs::write(main.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(private.join("commondir"), "../..\n").unwrap();
    fs::write(private.join("HEAD"), "ref: refs/heads/wt\n").unwrap();
    let dotgit = worktree.join(".git");
    fs::write(private.join("gitdir"), format!("{}\n", dotgit.display())).unwrap();
    fs::write(&dotgit, format!("gitdir: {}\n", private.display())).unwrap();
    symlink_dir(SHARE, main.join("sub")).unwrap();

    let _safe = SafeMode::on();
    let equivalent = |path: &str| main_checkout_equivalent(&worktree.join(path));
    assert_eq!(
        equivalent("other/mise.toml"),
        Some(main.join("other/mise.toml"))
    );
    // The share does not exist, so one that was looked for there would be taken for missing.
    assert_eq!(equivalent("sub/mise.toml"), None);
}

#[test]
fn a_git_link_to_a_share_is_a_repository_of_its_own() {
    use mise_util::git::{
        checkout_of, has_dot_git, in_linked_worktree, linked_worktrees, main_checkout_equivalent,
        repository_is_off_limits,
    };
    let Some(tmp) = project() else { return };
    let safe = SafeMode::on();
    let root = tmp.path();
    let sub = root.join("sub");
    fs::create_dir(&sub).unwrap();
    assert!(!has_dot_git(root));
    assert!(!repository_is_off_limits(&sub));
    symlink_dir(SHARE, root.join(".git")).unwrap();
    // The share does not exist, so a link that was followed would not count.
    assert!(has_dot_git(root));
    assert_eq!(checkout_of(&sub).repository.as_deref(), Some(root));
    assert!(!in_linked_worktree(&sub));
    assert_eq!(main_checkout_equivalent(&sub), None);
    assert!(linked_worktrees(root).is_empty());
    assert!(repository_is_off_limits(&sub));

    // Git is not run, and what it would have said was left out is unknown.
    assert!(crate::config::sparse_checkout_skipped_files(root).is_empty());
    assert!(safe_mode_skipped_source().is_some());

    load_settings(None);
    assert!(!has_dot_git(root));
    assert!(!repository_is_off_limits(&sub));
    drop(safe);
}

#[test]
fn a_git_file_that_names_a_share_is_not_followed() {
    use mise_util::git::{checkout_of, in_linked_worktree, repository_is_off_limits};
    let Some(tmp) = project() else { return };
    let _safe = SafeMode::on();
    let root = tmp.path();
    let git = root.join(".git");
    for gitdir in [
        r"\\mise-test.invalid\share\worktrees\wt",
        "linked/worktrees/wt",
    ] {
        let _ = symlink_dir(SHARE, root.join("linked"));
        fs::write(&git, format!("gitdir: {gitdir}\n")).unwrap();
        assert!(repository_is_off_limits(root), "{gitdir}");
        assert!(!in_linked_worktree(root));
        assert_eq!(checkout_of(root).repository.as_deref(), Some(root));
    }

    // a git directory in the project whose `commondir` names a share
    let private = root.join("worktrees/wt");
    fs::create_dir_all(&private).unwrap();
    fs::write(&git, "gitdir: worktrees/wt\n").unwrap();
    assert!(!repository_is_off_limits(root));
    fs::write(private.join("commondir"), SHARE).unwrap();
    assert!(repository_is_off_limits(root));
    assert!(!in_linked_worktree(root));

    // Git reads a file that is too long for mise to, and then follows it.
    let padding = "\n".repeat(20 * 1024);
    fs::write(private.join("commondir"), format!("..{padding}")).unwrap();
    assert!(repository_is_off_limits(root));
    fs::remove_file(private.join("commondir")).unwrap();
    assert!(!repository_is_off_limits(root));
    fs::write(&git, format!("gitdir: {SHARE}{padding}")).unwrap();
    assert!(repository_is_off_limits(root));

    // Git goes on to the folder above a `.git` that is no repository.
    fs::write(&git, format!("gitdir: {SHARE}\n")).unwrap();
    fs::create_dir_all(root.join("sub/.git")).unwrap();
    assert!(repository_is_off_limits(&root.join("sub")));
}

#[test]
fn watched_files_on_a_share_are_left_out() {
    let Some(tmp) = project() else { return };
    let safe = SafeMode::on();
    let root = tmp.path();
    fs::create_dir_all(root.join("src/deep")).unwrap();
    for file in ["src/a.rs", "src/b.txt", "src/deep/c.rs"] {
        fs::write(root.join(file), "").unwrap();
    }
    let watched = |pattern: &str| {
        let watch = WatchFilePattern {
            root: Some(root.to_path_buf()),
            patterns: vec![pattern.to_string()],
        };
        get_watch_files([watch])
            .unwrap()
            .iter()
            .filter_map(|path| path.strip_prefix(root).ok())
            .map(|path| path.to_string_lossy().replace('\\', "/"))
            .collect_vec()
    };
    let local = |pattern: &str| match pattern {
        "src/*.rs" => vec!["src/a.rs"],
        "src/a.rs" => vec!["src/a.rs"],
        "src/**/*.rs" => vec!["src/a.rs", "src/deep/c.rs"],
        _ => vec![],
    };
    for pattern in ["src/*.rs", "src/a.rs", "src/**/*.rs", "src/none"] {
        assert_eq!(watched(pattern), local(pattern), "{pattern}");
    }

    symlink_file(format!(r"{SHARE}\x"), root.join("src/linked.rs")).unwrap();
    symlink_dir(SHARE, root.join("dir")).unwrap();
    for pattern in ["src/*.rs", "src/a.rs"] {
        assert_eq!(watched(pattern), local(pattern), "{pattern}");
    }
    for pattern in [
        "src/linked.rs",
        "dir",
        "dir/*",
        "dir/x.rs",
        "*/x.rs",
        // `**` would look at the links on its way, so the whole pattern is left out
        "**/*.rs",
        r"\\mise-test.invalid\share\*.rs",
        r"\\mise-test.invalid\share\**\*.rs",
        "//mise-test.invalid/share/a.rs",
    ] {
        assert!(watched(pattern).is_empty(), "{pattern}");
    }

    // Files that were watched and then became links to the share, as while `hook-env` runs.
    for (name, was_watched) in [("a.rs", true), ("deep/c.rs", true), ("b.txt", false)] {
        let file = root.join("src").join(name);
        fs::remove_file(&file).unwrap();
        symlink_file(format!(r"{SHARE}\x"), &file).unwrap();
        assert_eq!(moved_to_share(&file), was_watched, "{name}");
    }

    load_settings(None);
    // Outside safe mode a link is watched like any other file.
    assert!(watched("src/linked.rs") == ["src/linked.rs"]);
    drop(safe);
}

#[test]
fn a_config_root_on_a_share_is_skipped() {
    let Some(tmp) = project() else { return };
    let _safe = SafeMode::on();
    let root = tmp.path();
    fs::create_dir_all(root.join("apps/web")).unwrap();
    for link in [".git", "linked", "apps/linked"] {
        symlink_dir(SHARE, root.join(link)).unwrap();
    }
    let roots = |pattern: &str| {
        let patterns = [pattern.to_string()];
        crate::config::config_roots::expand_config_root_dirs(root, &patterns, None).unwrap()
    };
    assert_eq!(roots("apps/*"), [root.join("apps/web")]);
    assert!(safe_mode_skipped_source().is_some());
    assert_eq!(roots("*"), [root.join(".mise"), root.join("apps")]);
    assert_eq!(roots("*/web"), [root.join("apps/web")]);
    assert!(roots("linked").is_empty());
}

#[test]
fn a_config_root_is_not_told_by_what_leads_to_a_share() {
    let Some(tmp) = project() else { return };
    let _safe = SafeMode::on();
    let root = tmp.path();
    for dir in ["config", "tasks", "both"] {
        fs::create_dir_all(root.join("apps").join(dir)).unwrap();
    }
    // Links whose targets are there, as one to a missing server is dropped either way.
    fs::create_dir(root.join("real")).unwrap();
    fs::write(root.join("real/mise.toml"), "").unwrap();
    if !admin_share(&root.join("real/mise.toml")).is_file() {
        return; // no administrative shares, or this account may not use them
    }
    let [config, tasks] = ["real/mise.toml", "real"].map(|path| admin_share(&root.join(path)));
    symlink_file(&config, root.join("apps/config/mise.toml")).unwrap();
    symlink_dir(&tasks, root.join("apps/tasks/mise-tasks")).unwrap();
    symlink_file(&config, root.join("apps/both/mise.toml")).unwrap();
    fs::create_dir(root.join("apps/both/mise-tasks")).unwrap();
    let filenames = ["mise.toml".to_string()];
    let is_root = |dir: &str| {
        crate::config::config_roots::has_mise_config_with_filenames(
            &root.join("apps").join(dir),
            &filenames,
        )
    };
    assert!(!is_root("config"));
    assert_skip_recorded_in(root);
    assert!(!is_root("tasks"));
    assert!(is_root("both"));
}

#[test]
fn an_env_file_linked_to_a_share_is_looked_up_only_by_its_full_path() {
    let Some(tmp) = project() else { return };
    let _guard = SettingsGuard::lock();
    let root = tmp.path();
    fs::create_dir(root.join("real")).unwrap();
    fs::write(root.join("real/env"), "A=1").unwrap();
    // Links whose targets are there, as one to a missing server is dropped either way.
    if !admin_share(&root.join("real/env")).is_file() {
        return; // no administrative shares, or this account may not use them
    }
    let env = root.join(".env");
    symlink_file(admin_share(&root.join("real/env")), &env).unwrap();
    fs::write(root.join(".env.local"), "B=1").unwrap();
    let files = |safe: bool, names: &[&Path]| {
        let mut partial = SettingsPartial::empty();
        partial.safe = Some(safe);
        partial.env_file = Some(names.iter().map(|name| name.to_path_buf()).collect());
        load_settings(Some(partial));
        Settings::get().env_files_from(root)
    };
    let names = [Path::new(".env"), Path::new(".env.local")];
    assert_eq!(files(true, &names), [root.join(".env.local")]);
    assert!(files(false, &names).contains(&env));
    assert_eq!(files(true, &[&env]), vec![root.join(".env")]);
    load_settings(None);
}

/// The projects that automatic discovery finds in `root`.
fn discovered(root: &Path) -> Vec<String> {
    crate::config::config_roots::discover_monorepo_subdirs(root, None, None)
        .unwrap()
        .iter()
        .map(|dir| dir.strip_prefix(root).unwrap().display().to_string())
        .sorted()
        .collect()
}

#[test]
fn automatic_discovery_reads_no_ignore_file_on_a_share() {
    let Some(tmp) = project() else { return };
    let _safe = SafeMode::on();
    let root = tmp.path();
    for dir in ["a", "ignored", "b/.git/info", "excluded"] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    for project in ["a", "b", "ignored", "excluded"] {
        fs::create_dir(root.join(project).join("mise-tasks")).unwrap();
    }
    fs::write(root.join(".gitignore"), "/ignored\n").unwrap();
    fs::create_dir_all(root.join(".git/info")).unwrap();
    fs::write(root.join(".git/info/exclude"), "/excluded\n").unwrap();
    assert_eq!(discovered(root), ["a", "b"]);

    // The files of one kind are left out, as `ignore` would read this one too.
    let link = root.join("b/.git/info/exclude");
    symlink_file(format!(r"{SHARE}\x"), &link).unwrap();
    assert_eq!(discovered(root), ["a", "b", "excluded"]);
    assert!(safe_mode_skipped_source().is_some());
    fs::remove_file(link).unwrap();

    for link in ["a/.gitignore", "ignored/.ignore"] {
        symlink_file(format!(r"{SHARE}\x"), root.join(link)).unwrap();
        assert_eq!(
            discovered(root),
            ["a", "b", "excluded", "ignored"],
            "{link}"
        );
        fs::remove_file(root.join(link)).unwrap();
    }
    assert_eq!(discovered(root), ["a", "b"]);
}

#[test]
fn automatic_discovery_skips_config_and_tasks_on_a_share() {
    let Some(tmp) = project() else { return };
    let _safe = SafeMode::on();
    let root = tmp.path();
    for dir in ["a", "b", "c/mise-tasks"] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    // Unit tests run with other default names.
    let config = DEFAULT_CONFIG_FILENAMES
        .iter()
        .find(|name| !name.contains(['*', '/']))
        .unwrap();
    symlink_file(format!(r"{SHARE}\x"), root.join("a").join(config)).unwrap();
    symlink_dir(SHARE, root.join("b/mise-tasks")).unwrap();
    assert_eq!(discovered(root), ["c"]);
    assert!(safe_mode_skipped_source().is_some());
}

/// The names of the workspace projects `root` holds, and whether a provider failed.
fn workspace_projects(root: &Path) -> (Vec<String>, bool) {
    use crate::task::workspace::{
        WorkspaceProjectGraph, WorkspaceProvider, cargo, go, gradle, node, uv,
    };
    let node = node::NodeWorkspaceProvider::default();
    let providers: [&dyn WorkspaceProvider; 5] = [
        &cargo::CargoWorkspaceProvider,
        &go::GoWorkspaceProvider,
        &gradle::GradleWorkspaceProvider,
        &node,
        &uv::UvWorkspaceProvider,
    ];
    let graph = WorkspaceProjectGraph::discover_all_with_overrides_lenient(
        &providers,
        root,
        &Default::default(),
    )
    .unwrap();
    (
        graph.projects().map(|p| p.id.to_string()).collect(),
        graph.provider_discovery_error().is_some(),
    )
}

#[test]
fn a_workspace_file_linked_to_a_share_is_not_read() {
    let Some(tmp) = project() else { return };
    let _safe = SafeMode::on();
    let root = tmp.path();
    for (name, text) in [
        ("Cargo.toml", "[workspace]\nmembers = ['crates/*']"),
        ("crates/a/Cargo.toml", "[package]\nname = 'a'"),
        ("go.work", "use ./m"),
        ("m/go.mod", "module example.com/m"),
        ("settings.gradle", "include(':g')"),
        ("g/build.gradle", ""),
        ("package.json", r#"{"workspaces": ["packages/*"]}"#),
        ("packages/n/package.json", r#"{"name": "n"}"#),
        ("pyproject.toml", "[tool.uv.workspace]\nmembers = ['py/*']"),
        ("py/u/pyproject.toml", "[project]\nname = 'u'"),
    ] {
        fs::create_dir_all(root.join(name).parent().unwrap()).unwrap();
        fs::write(root.join(name), text).unwrap();
    }
    let all = ["cargo:a", "go:example.com/m", "gradle::g", "node:n", "uv:u"];
    let without = |gone: &str| {
        let kept = all.iter().filter(|id| !id.starts_with(gone));
        kept.map(|id| id.to_string()).collect_vec()
    };
    assert_eq!(workspace_projects(root), (without("none"), false));

    for (file, provider) in [
        ("Cargo.toml", "cargo:"),
        ("go.work", "go:"),
        ("settings.gradle", "gradle:"),
        ("package.json", "node:"),
        ("pyproject.toml", "uv:"),
    ] {
        let (path, kept) = (root.join(file), root.join("kept"));
        fs::rename(&path, &kept).unwrap();
        symlink_file(format!(r"{SHARE}\x"), &path).unwrap();
        assert_eq!(
            workspace_projects(root),
            (without(provider), false),
            "{file}"
        );
        fs::remove_file(&path).unwrap();
        fs::rename(&kept, &path).unwrap();
    }
    assert!(safe_mode_skipped_source().is_some());

    // A member, or its manifest, on a share.
    for (link, provider) in [
        ("crates/linked", "cargo:"),
        ("packages/linked", "node:"),
        ("py/linked", "uv:"),
    ] {
        symlink_dir(SHARE, root.join(link)).unwrap();
        assert_eq!(
            workspace_projects(root),
            (without(provider), false),
            "{link}"
        );
        fs::remove_dir(root.join(link)).unwrap();
    }
    fs::create_dir(root.join("packages/x")).unwrap();
    symlink_file(format!(r"{SHARE}\x"), root.join("packages/x/package.json")).unwrap();
    assert_eq!(workspace_projects(root), (without("node:"), false));
    fs::remove_dir_all(root.join("packages/x")).unwrap();
    assert_eq!(workspace_projects(root), (without("none"), false));

    load_settings(None);
    symlink_dir(SHARE, root.join("packages/linked")).unwrap();
    // Outside safe mode the link is followed, and leads nowhere here.
    assert_eq!(workspace_projects(root), (without("none"), false));
}

#[test]
fn a_node_workspace_with_a_way_to_a_share_is_left_out() {
    let Some(tmp) = project() else { return };
    let _safe = SafeMode::on();
    let root = tmp.path();
    fs::create_dir_all(root.join("packages/n")).unwrap();
    fs::write(root.join("packages/n/package.json"), r#"{"name": "n"}"#).unwrap();
    fs::create_dir(root.join("other")).unwrap();
    symlink_dir(SHARE, root.join("other/linked")).unwrap();
    let found = |packages: &str| {
        // aube remembers the file of each folder it reads
        fs::write(
            root.join("package.json"),
            format!(r#"{{"workspaces": {packages}}}"#),
        )
        .unwrap();
        workspace_projects(root).0
    };
    assert_eq!(found(r#"["packages/*"]"#), ["node:n"]);
    assert_eq!(found(r#"["packages/n", "!other/*"]"#), ["node:n"]);
    for packages in [
        r#"["packages/*", "other/*"]"#,
        r#"["{packages,other}/*"]"#,
        r#"["other/linked"]"#,
        r#"["packages/n", "**"]"#,
    ] {
        assert!(found(packages).is_empty(), "{packages}");
    }
}

#[test]
fn a_project_root_on_a_share_is_kept_as_written() {
    use crate::config::desymlink_project_root;
    let Some(tmp) = project() else { return };
    let _safe = SafeMode::on();
    let root = tmp.path().canonicalize().unwrap();
    fs::create_dir(root.join("real")).unwrap();
    symlink_dir("real", root.join("near")).unwrap();
    symlink_dir(SHARE, root.join("far")).unwrap();
    assert_eq!(
        desymlink_project_root(&root.join("near")),
        crate::file::desymlink_path(&root.join("real"))
    );
    assert_eq!(desymlink_project_root(&root.join("far")), root.join("far"));
    // It was not looked at.
    assert!(safe_mode_skipped_source().is_some());
}

#[test]
fn a_tool_stub_on_a_share_is_kept_and_not_looked_at() {
    let Some(tmp) = project() else { return };
    let _safe = SafeMode::on();
    let root = tmp.path();
    symlink_dir(SHARE, root.join("far")).unwrap();
    let path = root.join("mise.lock");
    fs::write(&path, "tool-stubs = ['bin/gone', 'far/x']\n").unwrap();
    let mut lockfile = Lockfile::read(&path).unwrap();
    assert!(lockfile.retain_live_tool_stubs(&path));
    assert_eq!(lockfile.tool_stubs().iter().collect_vec(), ["far/x"]);
    assert!(safe_mode_skipped_source().is_some());
}

#[test]
fn git_is_not_run_for_a_checkout_that_may_be_sparse() {
    let Some(tmp) = project() else { return };
    let _safe = SafeMode::on();
    let root = tmp.path();
    fs::create_dir(root.join(".git")).unwrap();
    let may_be_sparse = |config: &str| {
        fs::write(root.join(".git/config"), config).unwrap();
        assert!(crate::config::sparse_checkout_skipped_files(root).is_empty());
        mise_util::git::may_be_sparse_checkout(root)
    };
    assert!(!may_be_sparse("[core]\n\tbare = false\n"));
    assert!(may_be_sparse(
        "[include]\n\tpath = //mise-test.invalid/share/config\n"
    ));
    // What it leaves out is unknown.
    assert!(safe_mode_skipped_source().is_some());
}

#[test]
fn automatic_discovery_does_not_go_through_a_junction() {
    let Some(tmp) = project() else { return };
    let _safe = SafeMode::on();
    let root = tmp.path();
    let outside = TempDir::new().unwrap();
    fs::create_dir_all(outside.path().join("sub/mise-tasks")).unwrap();
    symlink_file(format!(r"{SHARE}\x"), outside.path().join("sub/.gitignore")).unwrap();
    let junction = root.join("junction");
    let status = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .args([&junction, &outside.path().to_path_buf()])
        .status()
        .unwrap();
    assert!(status.success(), "mklink /J failed");
    fs::create_dir_all(root.join("ignored/mise-tasks")).unwrap();
    fs::write(root.join(".gitignore"), "/ignored\n").unwrap();
    // With the linked file found, the ignore files would not be respected.
    assert!(discovered(root).is_empty());
}

#[test]
fn a_git_head_linked_to_a_share_is_not_looked_at() {
    use mise_util::git::in_linked_worktree;
    let Some(tmp) = project() else { return };
    let _safe = SafeMode::on();
    let root = tmp.path();
    let private = root.join("store/worktrees/wt");
    fs::create_dir_all(&private).unwrap();
    fs::write(root.join(".git"), "gitdir: store/worktrees/wt\n").unwrap();
    fs::write(private.join("commondir"), "../..\n").unwrap();
    let head = root.join("store/HEAD");
    // Following the link would take seconds, as the server is not there.
    symlink_file(format!(r"{SHARE}\x"), &head).unwrap();
    assert!(!in_linked_worktree(root));
    fs::remove_file(&head).unwrap();
    fs::write(&head, "ref: refs/heads/main\n").unwrap();
    assert!(in_linked_worktree(root));
}
