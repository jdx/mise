//! Turning the bin paths a backend reports into PATH entries.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use crate::env;
use crate::file::display_path;
use crate::toolset::ToolVersion;

/// Drops the bin paths of `tv` that cannot be an entry of PATH, with a warning.
///
/// Backends discover bin paths from what is on disk in the install directory,
/// and a directory shipped in a tool's archive may have the PATH separator in
/// its name (`linux:x64/bin`). Such a path cannot go on PATH: joining it fails
/// for the whole list, and splitting it yields directories the tool never
/// listed, one of them relative.
pub(crate) fn retain_path_entries(tv: &ToolVersion, paths: &mut Vec<PathBuf>) {
    paths.retain(|path| match path_entry_error(path) {
        None => true,
        Some(err) => {
            warn!("ignoring bin path {} of {tv}: {err}", display_path(path));
            false
        }
    });
}

/// Why `path` cannot be one entry of PATH, if it cannot. Joining is not enough
/// on Windows: `join_paths` quotes an entry that holds `;` and accepts it, but
/// what adds the path to PATH later splits it unquoted. So the path must also
/// split back into exactly itself.
fn path_entry_error(path: &Path) -> Option<String> {
    if let Err(err) = std::env::join_paths([path]) {
        return Some(err.to_string());
    }
    let mut entries = std::env::split_paths(path.as_os_str());
    match (entries.next(), entries.next()) {
        (Some(only), None) if only == path => None,
        _ => Some("path contains the PATH separator".to_string()),
    }
}

/// Remaps a backend-discovered path from the concrete install dir to the
/// runtime path users put on PATH.
///
/// For fuzzy requests like `latest` or `1.46`, backends may discover bins under
/// the resolved version dir, but PATH-facing callers should use `runtime_path()`
/// for the same version. Remapping is limited to aliases in the same tool root;
/// paths outside the install dir or aliases in another install root are returned
/// unchanged.
pub(crate) fn runtime_path_for_install_path(tv: &ToolVersion, path: PathBuf) -> PathBuf {
    // install-into, system, and shared installs give the backend an explicit
    // destination. Remapping a path below it through a fuzzy runtime alias can
    // select an unrelated normal installation of the same requested version.
    if tv.install_path_is_exact || tv.install_path_is_explicit {
        return path;
    }
    let install_path = tv.install_path();
    let runtime_path = tv.runtime_path();
    // A re-resolved ToolVersion does not retain the transient destination flags
    // used by install-into/system/shared installs. Never cross from a discovered
    // shared/system install into a fuzzy alias in the primary user install root.
    // Under the identity layout the install is a hashed directory in the install
    // store and the runtime path is a link in the tool's own directory.
    let hashed_alias = crate::install_layout::resolver::is_primary_install(&install_path)
        && runtime_path.parent() == Some(tv.ba().installs_path());
    if install_path.parent() != runtime_path.parent() && !hashed_alias {
        return path;
    }
    if let Ok(relative_path) = path.strip_prefix(&install_path) {
        if relative_path.as_os_str().is_empty() {
            runtime_path
        } else {
            runtime_path.join(relative_path)
        }
    } else {
        path
    }
}

/// Makes absolute the entries of `env`'s PATH that are one of `tool_paths`, the
/// bin directories mise put there for a toolset. With a relative `MISE_DATA_DIR`
/// those are relative to mise's working directory, and a command that starts
/// somewhere else, as a plugin hook does from the home directory in a directory
/// the user has not trusted, would not find them. Other relative entries came
/// from the user's PATH or config and keep the meaning they had. An entry whose
/// absolute form cannot go on PATH, because the working directory holds the PATH
/// separator, stays relative: a command in that directory still finds it.
pub(super) fn absolutize_path_entries(
    env: &mut BTreeMap<String, String>,
    tool_paths: &[PathBuf],
    absolute: impl Fn(PathBuf) -> std::io::Result<PathBuf>,
) -> jdx_err::Result<()> {
    let relative: HashSet<&Path> = tool_paths
        .iter()
        .map(PathBuf::as_path)
        .filter(|path| path.is_relative())
        .collect();
    let Some(path_val) = env.get(&*env::PATH_KEY).filter(|_| !relative.is_empty()) else {
        return Ok(());
    };
    let paths: Vec<PathBuf> = env::split_paths(path_val)
        .map(|path| {
            if !relative.contains(path.as_path()) {
                return path;
            }
            match absolute(path.clone()) {
                Ok(absolute) if env::join_paths([&absolute]).is_ok() => absolute,
                _ => {
                    debug!("keeping {} relative on PATH", path.display());
                    path
                }
            }
        })
        .collect();
    let joined = env::join_paths(&paths)?;
    env.insert(
        env::PATH_KEY.to_string(),
        joined.to_string_lossy().into_owned(),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::{BackendArg, BackendResolution};
    use crate::file;
    use crate::toolset::{ToolRequest, ToolSource};
    use jdx_err::Result;

    use std::fs;
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn only_the_toolset_paths_are_made_absolute() {
        let tool = PathBuf::from(".mise/installs/dummy/1.0.0/bin");
        let user = PathBuf::from("node_modules/.bin");
        let inherited = std::env::temp_dir();
        let path = env::join_paths([&tool, &user, &inherited]).unwrap();
        let mut env = BTreeMap::from([(
            env::PATH_KEY.to_string(),
            path.to_string_lossy().into_owned(),
        )]);
        absolutize_path_entries(
            &mut env,
            &[tool.clone(), inherited.clone()],
            std::path::absolute,
        )
        .unwrap();
        let paths: Vec<PathBuf> = env::split_paths(&env[&*env::PATH_KEY]).collect();
        assert_eq!(
            paths,
            vec![std::path::absolute(&tool).unwrap(), user, inherited]
        );
    }

    #[test]
    fn a_tool_path_that_cannot_go_on_path_absolute_stays_relative() {
        let tool = PathBuf::from(".mise/installs/dummy/1.0.0/bin");
        let mut env = BTreeMap::from([(
            env::PATH_KEY.to_string(),
            tool.to_string_lossy().into_owned(),
        )]);
        // a working directory that PATH cannot hold: Windows quotes an entry with
        // a `;` in it, so only a `"` is refused there
        let sep = if cfg!(windows) { "\"" } else { ":" };
        let cwd = std::env::temp_dir().join(format!("a{sep}b"));
        absolutize_path_entries(&mut env, std::slice::from_ref(&tool), |path| {
            Ok(cwd.join(path))
        })
        .unwrap();
        assert_eq!(env[&*env::PATH_KEY], tool.to_string_lossy());
    }

    #[cfg(unix)]
    #[test]
    fn test_retain_path_entries_drops_path_with_separator() {
        let backend = BackendArg::new_raw(
            "path-entries".into(),
            None,
            "path-entries".into(),
            None,
            BackendResolution::new(false),
        );
        let request = ToolRequest::new(Arc::new(backend), "1.0.0", ToolSource::Argument).unwrap();
        let tv = ToolVersion::new(request, "1.0.0".into());

        // `linux:x64` is one directory of the archive, not two PATH entries
        let with_separator = PathBuf::from("/installs/path-entries/1.0.0/linux:x64/bin");
        let plain = PathBuf::from("/installs/path-entries/1.0.0/extras/bin");
        // `;` is an ordinary character of a unix path
        let with_semicolon = PathBuf::from("/installs/path-entries/1.0.0/linux;x64/bin");
        let mut paths = vec![with_separator, plain.clone(), with_semicolon.clone()];
        retain_path_entries(&tv, &mut paths);
        assert_eq!(paths, vec![plain, with_semicolon]);
    }

    #[cfg(windows)]
    #[test]
    fn test_retain_path_entries_drops_path_with_separator() {
        let backend = BackendArg::new_raw(
            "path-entries".into(),
            None,
            "path-entries".into(),
            None,
            BackendResolution::new(false),
        );
        let request = ToolRequest::new(Arc::new(backend), "1.0.0", ToolSource::Argument).unwrap();
        let tv = ToolVersion::new(request, "1.0.0".into());

        // `join_paths` quotes and accepts this one, but splitting it gives
        // `C:\install\linux` and a relative `x64\bin`.
        let with_separator = PathBuf::from(r"C:\install\linux;x64\bin");
        let quoted = PathBuf::from(r#"C:\install\"linux"\bin"#);
        // `:` after the drive letter is not a separator on Windows
        let plain = PathBuf::from(r"C:\install\extras\bin");
        let mut paths = vec![with_separator, quoted, plain.clone()];
        retain_path_entries(&tv, &mut paths);
        assert_eq!(paths, vec![plain]);
    }

    #[test]
    fn test_runtime_path_for_install_path_remaps_install_subpath() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let short = format!(
            "runtime-remap-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let mut backend = BackendArg::new_raw(
            short.clone(),
            None,
            short.clone(),
            None,
            BackendResolution::new(false),
        );
        backend.set_installs_path(temp_dir.path().join("installs").join(&short));
        fs::create_dir_all(backend.installs_path())?;

        let install_path = backend.installs_path().join("1.0.1");
        fs::create_dir_all(install_path.join("bin"))?;
        file::make_symlink_or_file(
            Path::new("./1.0.1"),
            &backend.installs_path().join("latest"),
        )?;

        let request = ToolRequest::new(Arc::new(backend), "latest", ToolSource::Argument).unwrap();
        let tv = ToolVersion::new(request, "1.0.1".into());

        assert_eq!(
            runtime_path_for_install_path(&tv, install_path.join("bin")),
            tv.runtime_path().join("bin")
        );

        let external_path = temp_dir.path().join("external").join("bin");
        assert_eq!(
            runtime_path_for_install_path(&tv, external_path.clone()),
            external_path
        );

        Ok(())
    }

    #[test]
    fn test_runtime_path_for_install_path_falls_back_without_symlink() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let short = format!(
            "runtime-remap-missing-symlink-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let mut backend = BackendArg::new_raw(
            short.clone(),
            None,
            short.clone(),
            None,
            BackendResolution::new(false),
        );
        backend.set_installs_path(temp_dir.path().join("installs").join(&short));
        fs::create_dir_all(backend.installs_path())?;

        let install_path = backend.installs_path().join("1.0.1");
        fs::create_dir_all(install_path.join("bin"))?;

        let request = ToolRequest::new(Arc::new(backend), "latest", ToolSource::Argument).unwrap();
        let tv = ToolVersion::new(request, "1.0.1".into());

        assert_eq!(
            runtime_path_for_install_path(&tv, install_path.join("bin")),
            install_path.join("bin")
        );

        Ok(())
    }

    #[test]
    fn test_runtime_path_for_exact_install_path_skips_runtime_alias() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let short = format!(
            "runtime-remap-exact-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let mut backend = BackendArg::new_raw(
            short.clone(),
            None,
            short.clone(),
            None,
            BackendResolution::new(false),
        );
        backend.set_installs_path(temp_dir.path().join("installs").join(&short));
        fs::create_dir_all(backend.installs_path())?;

        let normal_install = backend.installs_path().join("1.0.1");
        fs::create_dir_all(normal_install.join("bin"))?;
        file::make_symlink_or_file(
            Path::new("./1.0.1"),
            &backend.installs_path().join("latest"),
        )?;

        let request = ToolRequest::new(Arc::new(backend), "latest", ToolSource::Argument).unwrap();
        let exact_install = temp_dir.path().join("install-into");
        let mut tv = ToolVersion::new(request, "1.0.1".into());
        tv.install_path = Some(exact_install.clone());
        tv.install_path_is_exact = true;

        assert_eq!(
            runtime_path_for_install_path(&tv, exact_install.join("bin")),
            exact_install.join("bin")
        );

        Ok(())
    }

    #[test]
    fn test_runtime_path_for_explicit_install_path_skips_primary_runtime_alias() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let short = format!(
            "runtime-remap-explicit-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let mut backend = BackendArg::new_raw(
            short.clone(),
            None,
            short.clone(),
            None,
            BackendResolution::new(false),
        );
        backend.set_installs_path(temp_dir.path().join("user/installs").join(&short));
        fs::create_dir_all(backend.installs_path())?;

        let normal_install = backend.installs_path().join("1.0.1");
        fs::create_dir_all(normal_install.join("bin"))?;
        file::make_symlink_or_file(
            Path::new("./1.0.1"),
            &backend.installs_path().join("latest"),
        )?;

        let request = ToolRequest::new(Arc::new(backend), "latest", ToolSource::Argument).unwrap();
        let explicit_install = temp_dir
            .path()
            .join("system/installs")
            .join(&short)
            .join("content-version");
        let mut tv = ToolVersion::new(request, "1.0.1".into());
        tv.install_path = Some(explicit_install.clone());
        tv.install_path_is_explicit = true;

        assert_eq!(
            runtime_path_for_install_path(&tv, explicit_install.join("bin")),
            explicit_install.join("bin")
        );

        Ok(())
    }

    #[test]
    fn test_runtime_path_for_reresolved_shared_install_skips_primary_runtime_alias() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let short = format!(
            "runtime-remap-reresolved-shared-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let mut backend = BackendArg::new_raw(
            short.clone(),
            None,
            short.clone(),
            None,
            BackendResolution::new(false),
        );
        backend.set_installs_path(temp_dir.path().join("user/installs").join(&short));
        fs::create_dir_all(backend.installs_path())?;

        let normal_install = backend.installs_path().join("1.0.0");
        fs::create_dir_all(normal_install.join("bin"))?;
        file::make_symlink_or_file(
            Path::new("./1.0.0"),
            &backend.installs_path().join("latest"),
        )?;

        let request = ToolRequest::new(Arc::new(backend), "latest", ToolSource::Argument).unwrap();
        let shared_install = temp_dir
            .path()
            .join("shared/installs")
            .join(&short)
            .join("1.0.1");
        fs::create_dir_all(shared_install.join("bin"))?;
        let mut tv = ToolVersion::new(request, "1.0.1".into());
        // Re-resolution preserves the discovered path, but not the transient
        // install_path_is_explicit flag from the original install command.
        tv.install_path = Some(shared_install.clone());

        assert_eq!(
            runtime_path_for_install_path(&tv, shared_install.join("bin")),
            shared_install.join("bin")
        );

        Ok(())
    }
}
