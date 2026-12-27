//! Safe mode skips a config file that leads to a network share, and does not follow it to find
//! out.
//!
//! The server these tests name does not exist, so following a path to it fails, and a path that
//! was followed would be dropped as missing without a record of it.

use super::*;
use crate::config::miserc::find_miserc_files;
use crate::config::{moved_to_share, safe_mode_skipped_source};
use crate::file::display_path;
use crate::hook_env::{HookEnvSession, files_on_share};
use crate::lockfile::{
    GraphRef, Lockfile, UvLock, lockfile_exists, retain_sources_inside_monorepo,
};
use crate::test::{SafeMode, load_settings};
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
