use super::*;
use crate::config::config_roots::has_config_file_with_filenames;
use crate::config::discovery::{config_paths_in_dir_with_filenames, glob};
use std::collections::BTreeSet;
use std::fs;
use tempfile::TempDir;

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
