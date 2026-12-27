use super::*;
#[cfg(unix)]
use crate::config::config_roots::has_config_file_with_filenames;
use std::fs;
use tempfile::TempDir;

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

#[test]
fn glob_off_shares_matches_like_glob_in_dir() -> Result<()> {
    let tmp = TempDir::new()?;
    let dir = tmp.path().join("we[ir]d dir");
    for sub in ["conf.d/b", "conf.d/a", "conf.d/.hidden"] {
        fs::create_dir_all(dir.join(".config/mise").join(sub))?;
        fs::write(dir.join(".config/mise").join(sub).join("mise.toml"), "")?;
    }
    fs::write(dir.join(".config/mise/conf.d/c.toml"), "")?;
    fs::write(dir.join(".mise.dev.toml"), "")?;
    std::os::unix::fs::symlink("missing", dir.join(".mise.toml"))?;
    for pattern in [
        ".config/mise/conf.d/*.toml",
        ".config/mise/conf.d/*/mise.toml",
        ".config/mise/conf.d/*/mise.*.toml",
        ".config/nothing/*.toml",
        ".config/mise/conf.d/*/",
        ".mise.*.toml",
        ".mise.toml",
        "./.mise[.]dev.toml",
        "mise.toml",
    ] {
        assert_eq!(
            glob_off_shares(&dir, pattern, skip_on_share)?,
            glob_in_dir(&dir, pattern)?,
            "{pattern}"
        );
    }
    Ok(())
}

/// Safe mode on Windows goes without `glob::glob`, and a folder that cannot be listed is an error
/// there too.
#[test]
fn config_roots_report_a_folder_that_cannot_be_listed() -> Result<()> {
    use crate::config::config_roots::glob_config_roots;
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new()?;
    let root = tmp.path();
    let locked = root.join("apps/locked");
    fs::create_dir_all(locked.join("web"))?;
    fs::create_dir_all(root.join("apps/open/web"))?;
    fs::write(root.join("apps/file"), "")?;
    let found = |pattern: &str, avoid_shares: bool| -> Result<_> {
        let (found, unlisted): (Vec<_>, Vec<_>) = glob_config_roots(root, pattern, avoid_shares)?
            .into_iter()
            .partition_result();
        Ok((found, unlisted.into_iter().map(|err| err.dir).collect_vec()))
    };
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000))?;
    // root can list any folder
    let unreadable = fs::read_dir(&locked).is_err();
    let patterns = ["apps/*/*", "*/*/w*", "absent/*/*"];
    let results = patterns.map(|pattern| (found(pattern, true), found(pattern, false)));
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755))?;
    if !unreadable {
        return Ok(());
    }
    for (pattern, (avoiding, plain)) in patterns.iter().zip(results) {
        let avoiding = avoiding?;
        assert_eq!(avoiding, plain?, "{pattern}");
        if !pattern.starts_with("absent") {
            assert_eq!(avoiding.0, [root.join("apps/open/web")], "{pattern}");
            assert_eq!(avoiding.1, std::slice::from_ref(&locked), "{pattern}");
        }
    }
    Ok(())
}
