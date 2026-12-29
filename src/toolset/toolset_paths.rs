use std::path::PathBuf;
use std::sync::Arc;

use dashmap::DashMap;
use jdx_err::{Result, WrapErr};
use std::sync::LazyLock as Lazy;

use crate::backend::retain_path_entries;
use crate::config::Config;
use crate::config::env_directive::EnvResults;
use crate::toolset::Toolset;
use crate::uv;
use itertools::Itertools;

// Cache Toolset::list_paths results across identical toolsets within a process.
// Keyed by project_root plus sorted list of backend@requested=version pairs currently installed.
// The number is how many of the paths go above the tools below the project's flake shell.
pub(super) static LIST_PATHS_CACHE: Lazy<DashMap<String, (Vec<PathBuf>, usize)>> =
    Lazy::new(DashMap::new);

impl Toolset {
    /// Enumerate install dependency paths without swallowing backend errors.
    ///
    /// This deliberately mirrors `list_paths` ordering while leaving that public,
    /// forgiving API unchanged for existing callers.
    pub(crate) async fn list_paths_strict(
        &self,
        config: &Arc<Config>,
        dependent: &crate::toolset::ToolRequest,
    ) -> Result<Vec<PathBuf>> {
        let mut installed = self.list_current_installed_versions(config);
        Self::sort_by_overrides(&mut installed)?;

        let mut paths = Vec::new();
        for (backend, dependency) in installed {
            let mut new_paths = backend
                .list_bin_paths(config, &dependency)
                .await
                .wrap_err_with(|| {
                    format!(
                        "failed to list bin paths for install dependency '{}' of '{}'",
                        dependency.request, dependent
                    )
                })?;
            retain_path_entries(&dependency, &mut new_paths);
            paths.extend(new_paths);
        }
        Ok(paths
            .into_iter()
            .filter(|path| path.parent().is_some())
            .collect())
    }

    pub async fn list_paths(&self, config: &Arc<Config>) -> Vec<PathBuf> {
        self.list_layered_paths(config).await.0
    }

    /// [Self::list_paths], and how many of them come before those of the tools
    /// below the project's flake shell.
    async fn list_layered_paths(&self, config: &Arc<Config>) -> (Vec<PathBuf>, usize) {
        // Build a stable cache key based on project_root and current installed versions
        let mut key_parts = vec![];
        if let Some(root) = &config.project_root {
            key_parts.push(root.to_string_lossy().to_string());
        }
        let mut installed = self.list_current_installed_versions(config);

        let installed_strs: Vec<String> = installed
            .iter()
            .map(|(p, tv)| {
                // runtime_path differs between a locked and a fuzzy tool version
                // (the latter follows a runtime symlink that may be stale)
                format!(
                    "{}@{}={}:{}",
                    p.id(),
                    tv.request.version(),
                    tv.version,
                    tv.runtime_path().display()
                )
            })
            .sorted()
            .collect();
        key_parts.extend(installed_strs);
        // A project's flake shell: its directories go below the project's tools and above
        // the others.
        let flake = self.project_flake().map(|flake| {
            let below = self.tools_below(config, flake);
            (flake.path(), below)
        });
        if let Some(flake) = &flake {
            key_parts.push(format!("flake {flake:?}"));
        }

        let cache_key = key_parts.join("|");
        if let Some(entry) = LIST_PATHS_CACHE.get(&cache_key) {
            trace!("toolset.list_paths hit cache");
            return entry.clone();
        }

        Self::sort_by_overrides(&mut installed).unwrap();

        let mut paths: Vec<PathBuf> = Vec::new();
        let mut below: Vec<PathBuf> = Vec::new();
        let mut had_error = false;
        for (p, tv) in installed {
            let start = std::time::Instant::now();
            let mut new_paths = p.list_bin_paths(config, &tv).await.unwrap_or_else(|e| {
                warn!("Error listing bin paths for {tv}: {e:#}");
                had_error = true;
                super::toolset_env::tool_env_failed();
                Vec::new()
            });
            retain_path_entries(&tv, &mut new_paths);
            trace!(
                "toolset.list_paths {}@{} list_bin_paths took {}ms",
                p.id(),
                tv.version,
                start.elapsed().as_millis()
            );
            match &flake {
                Some((_, ids)) if ids.contains(p.id()) => below.extend(new_paths),
                _ => paths.extend(new_paths),
            }
        }
        if let Some((ours, _)) = flake {
            paths.extend(ours);
        }
        paths.retain(|p| p.parent().is_some()); // TODO: why?
        let above = paths.len();
        paths.extend(below.into_iter().filter(|p| p.parent().is_some()));
        if !had_error {
            LIST_PATHS_CACHE.insert(cache_key, (paths.clone(), above));
        }
        (paths, above)
    }

    /// [Self::list_paths] with the directories that the tools below the
    /// project's flake shell added: after the shell's, before those tools' own.
    pub(super) async fn list_paths_with(
        &self,
        config: &Arc<Config>,
        below: &[PathBuf],
    ) -> Vec<PathBuf> {
        let (mut paths, above) = self.list_layered_paths(config).await;
        paths.splice(above..above, below.iter().cloned());
        paths
    }

    /// same as list_paths but includes config.list_paths, venv paths, and MISE_ADD_PATHs from self.env()
    pub async fn list_final_paths(
        &self,
        config: &Arc<Config>,
        env_results: EnvResults,
    ) -> Result<Vec<PathBuf>> {
        let mut paths = Vec::new();

        // Match the tera_env PATH ordering from final_env():
        // 1. Original system PATH is handled by PathEnv::from_iter() in env_with_path()

        // 2. Config path dirs
        paths.extend(config.path_dirs().await?.clone());

        // 3. UV venv path (if any) - ensure project venv takes precedence over tool and tool_add_paths
        if let Some(venv) = uv::uv_venv(config, self).await? {
            paths.push(venv.venv_path.clone());
        }

        // 4. tool_add_paths (MISE_ADD_PATH from tools)
        paths.extend(env_results.tool_add_paths);

        // 5. Tool paths
        let below = &env_results.tool_add_paths_below;
        paths.extend(self.list_paths_with(config, below).await);

        // 6. `_.path` entries with `position = "append"` go after the tool paths
        paths.extend(env_results.env_paths_append);
        paths.extend(config.path_dirs_append().await?.clone());

        // 7. env_results.env_paths (from load_post_env like _.path directives) - these go at the front
        let mut paths = env_results.env_paths.into_iter().chain(paths).collect();
        self.apply_command_wrapper_paths(config, &mut paths)?;
        self.put_flake_paths_first(&mut paths);
        Ok(paths)
    }

    /// Returns paths separated by their source: (user_configured_paths, tool_paths)
    /// User-configured paths should never be filtered, while tool paths should be filtered
    /// if they duplicate entries in the original PATH.
    pub(crate) async fn list_final_paths_split(
        &self,
        config: &Arc<Config>,
        env_results: EnvResults,
    ) -> Result<(Vec<PathBuf>, Vec<PathBuf>)> {
        // User-configured paths from env._.path directives
        // IMPORTANT: There are TWO sources of env paths:
        // 1. config.path_dirs() - from config.env_results() (cached, no tera context)
        // 2. env_results.env_paths - from ts.final_env() (fresh, with tera context applied)
        // env_results.env_paths must come FIRST for highest precedence
        let mut user_paths = env_results.env_paths;
        user_paths.extend(config.path_dirs().await?.clone());
        self.apply_command_wrapper_paths(config, &mut user_paths)?;
        // An explicit flake shell's entries come first, never filtered.
        self.put_flake_paths_first(&mut user_paths);

        // Tool paths start empty
        let mut tool_paths = Vec::new();

        // UV venv path (if any) - these are tool-managed paths
        if let Some(venv) = uv::uv_venv(config, self).await? {
            tool_paths.push(venv.venv_path.clone());
        }

        // tool_add_paths (MISE_ADD_PATH from tools)
        tool_paths.extend(env_results.tool_add_paths);

        // Tool installation paths
        let below = &env_results.tool_add_paths_below;
        tool_paths.extend(self.list_paths_with(config, below).await);

        // `_.path` entries with `position = "append"` follow the tool paths. They are filtered
        // against the original PATH like tool paths, so one the shell already has stays where
        // the shell put it.
        tool_paths.extend(env_results.env_paths_append);
        tool_paths.extend(config.path_dirs_append().await?.clone());

        Ok((user_paths, tool_paths))
    }
    /// An explicit flake shell is the top layer: its `PATH` entries go ahead
    /// of every other directory mise adds.
    fn put_flake_paths_first(&self, paths: &mut Vec<PathBuf>) {
        if let Some(layer) = self.explicit_flake() {
            let ours = layer.path();
            paths.retain(|path| !ours.contains(path));
            paths.splice(0..0, ours);
        }
    }

    /// Select wrappers after tool templates and runtime options have been resolved.
    fn apply_command_wrapper_paths(&self, config: &Config, paths: &mut Vec<PathBuf>) -> Result<()> {
        paths.retain(|path| path != &*crate::dirs::COMMAND_WRAPPERS);
        let wrappers = crate::config::load_command_wrappers(
            &config.config_files,
            self.versions
                .values()
                .flat_map(|versions| &versions.requests),
        )?;
        if !wrappers.is_empty() {
            paths.insert(0, crate::dirs::COMMAND_WRAPPERS.clone());
        }
        Ok(())
    }
}
