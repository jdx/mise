//! The unit-test fixture both test binaries start from: the library's
//! (`src/test.rs`) and the `mise` binary's (`src/main.rs`). Each calls [`init`]
//! from its own constructor, since `cfg(test)` does not reach across crates.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use indoc::indoc;

use crate::{env, file};

/// Set once the harness has written the fixture tree; see [`init`].
const FIXTURES_READY_ENV: &str = "__MISE_TEST_FIXTURES_READY";

/// Set for a child test process that checks the default global config directory: the fixture
/// otherwise replaces that directory with a single file through `MISE_GLOBAL_CONFIG_FILE`, and
/// discovery then reads no other file in it.
pub const DEFAULT_GLOBAL_CONFIG_ENV: &str = "__MISE_TEST_DEFAULT_GLOBAL_CONFIG";

/// The parts of `test/` that tests read through the home directory.
const FIXTURE_PATHS: &[&str] = &[
    "fixtures",
    "plugins",
    "data/plugins",
    "config/settings.toml",
];

/// The home directory of this test process: `test/home/<slot>`, which starts
/// as a copy of the fixtures checked in under `test/`, so tests never write
/// into the checked-in ones, and tests that nextest runs at the same time do
/// not share a tree. See [`mise_util::testing::slot_home`].
fn home_dir() -> PathBuf {
    // Not under `target/`: that can be a symlink, and tests compare paths
    // under the home directory with ones the OS has resolved.
    let homes = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("test")
        .join("home");
    mise_util::testing::slot_home(&homes)
}

/// Make `to` match `from`: copy the files whose content differs, restore the
/// permissions of the others, and remove what an earlier test left there that
/// `from` does not have.
fn sync_fixtures(from: &Path, to: &Path) -> jdx_err::Result<()> {
    let from_is_dir = from.is_dir();
    // An earlier test may have put a link, or a file where the fixture is a
    // directory (or the reverse). The fixtures themselves contain no links.
    let replaced = std::fs::symlink_metadata(to)
        .is_ok_and(|current| current.is_symlink() || current.is_dir() != from_is_dir);
    if replaced {
        file::remove_all(to)?;
    }
    if from_is_dir {
        std::fs::create_dir_all(to)?;
        let mut wanted = BTreeSet::new();
        for entry in std::fs::read_dir(from)? {
            let name = entry?.file_name();
            sync_fixtures(&from.join(&name), &to.join(&name))?;
            wanted.insert(name);
        }
        for entry in std::fs::read_dir(to)? {
            let entry = entry?;
            if !wanted.contains(&entry.file_name()) {
                file::remove_all(entry.path())?;
            }
        }
        return Ok(());
    }
    let wanted = std::fs::read(from)?;
    if !std::fs::read(to).is_ok_and(|current| current == wanted) {
        // copy() rather than write(): it copies the permissions too, and the
        // plugin scripts must stay executable.
        std::fs::copy(from, to)?;
        return Ok(());
    }
    // Same content, but a test can have changed the mode, for example by
    // writing the same script again without its executable bit.
    let permissions = std::fs::metadata(from)?.permissions();
    if std::fs::metadata(to)?.permissions() != permissions {
        std::fs::set_permissions(to, permissions)?;
    }
    Ok(())
}

/// Point mise at this process's copy of the `test/` fixture tree and write its
/// config files.
pub fn init() {
    // Invocations that only list tests (`--list`, which nextest runs twice per
    // binary, concurrently) must not reset a fixture tree: one process's
    // remove_all() unlinks the directory another just chdir'd into, and that
    // process then aborts on its next current_dir() call.
    if std::env::args_os().any(|a| a == "--list") {
        return;
    }
    let home = home_dir();
    mise_util::testing::enable(home.clone());
    crate::register_util_hooks();
    // Tests must start from the environment nextest gives their process, not
    // from an activation diff inherited from the process that launched it.
    // This has to happen before the first access to env::HOME initializes
    // PRISTINE_ENV.
    env::remove_var("__MISE_DIFF");
    if env::var("RUST_LOG").is_err() {
        env::set_var("RUST_LOG", "debug")
    }
    console::set_colors_enabled(false);
    console::set_colors_enabled_stderr(false);
    env::set_var("HOME", &home);
    // The embedded aube writes its adaptive concurrency state under
    // `$XDG_CACHE_HOME`, else `~/Library/Caches` on macOS, which would leave
    // file outside the home directory. Pin it to the Linux default, inside
    // the home directory and away from the developer's own cache when their
    // shell sets XDG_CACHE_HOME.
    env::set_var("XDG_CACHE_HOME", env::HOME.join(".cache"));
    env::remove_var("MISE_TRUSTED_CONFIG_PATHS");
    env::remove_var("MISE_DISABLE_TOOLS");
    env::set_var("NO_COLOR", "1");
    env::set_var("MISE_CACHE_PRUNE_AGE", "0");
    env::set_var("MISE_CACHE_DIR", env::HOME.join("data").join("cache"));
    env::set_var("MISE_CONFIG_DIR", env::HOME.join("config"));
    env::set_var("MISE_ENV", "");
    env::set_var("MISE_DATA_DIR", env::HOME.join("data"));
    if env::var_os(DEFAULT_GLOBAL_CONFIG_ENV).is_some() {
        env::remove_var("MISE_GLOBAL_CONFIG_FILE");
    } else {
        env::set_var("MISE_GLOBAL_CONFIG_FILE", "~/config/config.toml");
    }
    env::set_var("MISE_SYSTEM_CONFIG_FILE", "nonexistent");
    env::set_var(
        "MISE_OVERRIDE_CONFIG_FILENAMES",
        ".test.mise.toml:test.config.toml",
    );
    env::set_var(
        "MISE_OVERRIDE_TOOL_VERSIONS_FILENAMES",
        ".test-tool-versions",
    );
    env::set_var("MISE_STATE_DIR", env::HOME.join("state"));
    env::set_var("MISE_USE_TOML", "0");
    env::set_var("MISE_YES", "1");
    // Unit tests expect `installs/<tool>/<version>`. CI exports MISE_EXPERIMENTAL=1, which on
    // Windows would otherwise select the identity layout; e2e tests cover that layout.
    env::set_var("MISE_INSTALL_LAYOUT", "legacy");
    // A test that re-runs this binary as a child (to get fresh process-wide
    // statics) inherits this variable. The child must reuse the fixture tree
    // rather than reset it: remove_all() would unlink the directory the parent
    // is still in, and every later test that touches the cwd would fail. It
    // also keeps the cwd it inherited, which is the one the parent chose.
    if env::var_os(FIXTURES_READY_ENV).is_some() {
        return;
    }
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test");
    for path in FIXTURE_PATHS {
        let to = home.join(path);
        file::create_dir_all(to.parent().unwrap()).unwrap();
        sync_fixtures(&fixtures.join(path), &to).unwrap();
    }
    file::remove_all(&*env::HOME.join("cwd")).unwrap();
    file::create_dir_all(&*env::HOME.join("cwd").join(".mise").join("tasks")).unwrap();
    env::set_current_dir(env::HOME.join("cwd")).unwrap();
    file::write(
        env::HOME.join("config").join("config.toml"),
        indoc! {r#"
            [env]
            TEST_ENV_VAR = 'test-123'

            [alias.tiny.versions]
            "my/alias" = '3.0'

            [tasks.configtask]
            run = 'echo "configtask:"'
            [tasks.lint]
            run = 'echo "linting!"'
            [tasks.test]
            run = 'echo "testing!"'
            [settings]
            always_keep_download = true
            always_keep_install = true
            idiomatic_version_file = true
            jobs = 2
            "#},
    )
    .unwrap();
    file::write(
        env::HOME.join(".test-tool-versions"),
        indoc! {r#"
            tiny  2
            dummy ref:master
            "#},
    )
    .unwrap();
    file::write(
        env::current_dir().unwrap().join(".test-tool-versions"),
        indoc! {r#"
            tiny 3
            "#},
    )
    .unwrap();
    file::write(
        ".mise/tasks/filetask",
        indoc! {r#"#!/usr/bin/env bash
        #MISE alias="ft"
        #MISE description="This is a test build script"
        #MISE depends=["lint", "test"]
        #MISE sources=[".test-tool-versions"]
        #MISE outputs=["$MISE_PROJECT_ROOT/test/test-build-output.txt"]
        #MISE env={TEST_BUILDSCRIPT_ENV_VAR = "VALID", BOOLEAN_VAR = true}

        #USAGE flag "--user <user>" help="The user to run as"

        set -exo pipefail
        cd "$MISE_PROJECT_ROOT" || exit 1
        echo "running test-build script"
        echo "TEST_BUILDSCRIPT_ENV_VAR: $TEST_BUILDSCRIPT_ENV_VAR" > test-build-output.txt
        echo "user=$usage_user"
        "#},
    )
    .unwrap();
    file::make_executable(".mise/tasks/filetask").unwrap();
    env::set_var(FIXTURES_READY_ENV, "1");
}
