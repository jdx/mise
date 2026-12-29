use crate::args::BackendArg;
use crate::config::config_file::{is_ignored, is_project_dir_trusted, project_dir_trust_hint};
use crate::config::env_directive::venv::{
    PythonVenvOptions, Venv, create_python_venv, load_venv, note_venv,
};
use crate::config::settings::SettingsExt;
use crate::config::{Config, Settings};
use crate::env_diff::EnvMap;
use crate::file::display_path;
use crate::toolset::Toolset;
use crate::{dirs, env, file};
use jdx_err::Result;
use std::path::{Path, PathBuf};
use std::sync::LazyLock as Lazy;
use std::{collections::HashMap, sync::Arc};
use tokio::sync::OnceCell;

// use a mutex to prevent deadlocks that occurs due to reentrantly initialization
// when resolving the venv path or env vars
static UV_VENV: Lazy<OnceCell<Option<Venv>>> = Lazy::new(Default::default);
const UV_PROJECT_ENVIRONMENT: &str = "UV_PROJECT_ENVIRONMENT";

pub(crate) async fn uv_venv(config: &Arc<Config>, ts: &Toolset) -> Result<&'static Option<Venv>> {
    UV_VENV
        .get_or_try_init(async || {
            let settings = Settings::get();
            let uv_auto = settings.python.uv_venv_auto;
            if !uv_auto.should_source() {
                return Ok(None);
            }
            let Some((uv_root, venv_path)) = uv_project(config) else {
                return Ok(None);
            };
            if !venv_path.exists() {
                if uv_auto.should_create() {
                    match create_python_venv(
                        config,
                        ts,
                        &venv_path,
                        EnvMap::new(),
                        PythonVenvOptions {
                            require_uv: true,
                            ..Default::default()
                        },
                    )
                    .await
                    {
                        Ok(true) => {} // venv created successfully, fall through to load it
                        Ok(false) => {
                            // uv not available, venv not created
                            note_venv(&venv_path, false);
                            return Ok(None);
                        }
                        Err(err) => {
                            note_venv(&venv_path, false);
                            warn_once!(
                                "uv venv creation failed at: {p}\n\n{err}",
                                p = display_path(&venv_path)
                            );
                            return Ok(None);
                        }
                    }
                } else {
                    note_venv(&venv_path, false);
                    if !deps_uv_enabled(config, &uv_root)? {
                        warn_once!(
                            "uv venv not found at: {p}\n\n\
                            To create it, run a `uv` command like `uv sync` or `uv venv`. \
                            Alternatively, enable `[deps.uv]` and run `mise deps`.",
                            p = display_path(&venv_path)
                        );
                    }
                    return Ok(None);
                }
            }

            note_venv(&venv_path, true);
            let mut extra_env = HashMap::new();
            // Set UV_PYTHON for legacy behavior
            if uv_auto.is_legacy_true()
                && let Some(python_tv) = ts.versions.get(&BackendArg::from("python"))
                && let Some(tv) = python_tv.versions.first()
            {
                extra_env.insert("UV_PYTHON".to_string(), tv.version.to_string());
            }
            Ok(Some(load_venv(&venv_path, extra_env)))
        })
        .await
}

/// The nearest directory with a `uv.lock`.
pub(crate) fn uv_root() -> Option<PathBuf> {
    file::find_up(dirs::CWD.as_ref()?, &["uv.lock"]).map(|p| p.parent().unwrap().to_path_buf())
}

/// The uv project around the current directory and the virtualenv `python.uv_venv_auto` may
/// activate or create for it.
///
/// The project is the nearest directory with a `uv.lock`, which any repository can ship. A
/// virtualenv inside it, or one mise would create (with `uv` run there), is used only when that
/// directory is trusted, because activating it puts the project's own files first on PATH.
/// A virtualenv elsewhere that already exists, such as an absolute `UV_PROJECT_ENVIRONMENT` the
/// user set, holds nothing the project wrote.
pub(crate) fn uv_project(config: &Config) -> Option<(PathBuf, PathBuf)> {
    let root = uv_root()?;
    let venv = uv_venv_path(config, &root);
    let exists = venv.exists();
    let needs_trust = venv.starts_with(&root) || !exists;
    if needs_trust && !is_project_dir_trusted(config, &root) {
        // One outside the project is activated without trust once it exists.
        note_venv(&venv, exists);
        if Settings::safe_mode() || is_ignored(&root) {
            debug!(
                "uv project {} not activated: it is not trusted",
                display_path(&root)
            );
        } else {
            warn_once!(
                "uv project {root} is not trusted, {hint} to activate its virtualenv",
                root = display_path(&root),
                hint = project_dir_trust_hint(&root),
            );
        }
        return None;
    }
    Some((root, venv))
}

pub(crate) fn uv_venv_path(config: &Config, uv_root: &Path) -> PathBuf {
    let project_environment = if let Some(env_results) = config.env_results_cached() {
        if let Some((value, _)) = env_results.env.get(UV_PROJECT_ENVIRONMENT) {
            Some(value.as_str())
        } else if env_results.env_remove.contains(UV_PROJECT_ENVIRONMENT) {
            None
        } else {
            env::PRISTINE_ENV
                .get(UV_PROJECT_ENVIRONMENT)
                .map(String::as_str)
        }
    } else {
        env::PRISTINE_ENV
            .get(UV_PROJECT_ENVIRONMENT)
            .map(String::as_str)
    };

    resolve_uv_venv_path(uv_root, project_environment)
}

fn resolve_uv_venv_path(uv_root: &Path, project_environment: Option<&str>) -> PathBuf {
    let path = project_environment
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(".venv"));
    if path.is_absolute() {
        path
    } else {
        uv_root.join(path)
    }
}

fn deps_uv_enabled(config: &Config, uv_root: &Path) -> Result<bool> {
    for cf in config.config_files.values() {
        if cf.config_root() != uv_root {
            continue;
        }
        if cf
            .deps_config()?
            .is_some_and(|deps| deps.providers.contains_key("uv"))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_resolve_uv_venv_path() {
        let root = std::env::current_dir().unwrap().join("project");
        let absolute = std::env::current_dir().unwrap().join("absolute-venv");

        assert_eq!(resolve_uv_venv_path(&root, None), root.join(".venv"));
        assert_eq!(
            resolve_uv_venv_path(&root, Some("custom-venv")),
            root.join("custom-venv")
        );
        assert_eq!(
            resolve_uv_venv_path(&root, Some(absolute.to_str().unwrap())),
            absolute
        );
        assert_eq!(resolve_uv_venv_path(&root, Some("")), root.join(".venv"));
    }
}
