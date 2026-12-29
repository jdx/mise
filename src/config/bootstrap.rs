use crate::config::config_file::ConfigFile;
use crate::config::env_directive::{EnvDirective, EnvResults};
use crate::file::display_path;
use crate::tera::{BASE_CONTEXT, DryRunRender, contains_template_syntax};
use crate::{dirs, env};
use eyre::{Result, bail};
use indexmap::{IndexMap, IndexSet};
use itertools::{Either, Itertools};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::config_roots::expand_bootstrap_config_roots;
use super::discovery::config_paths_in_dir_with_filenames;
use super::env_resolution::load_vars;
use super::filenames::DEFAULT_CONFIG_FILENAMES;
use super::global_config::{GLOBAL_BOOTSTRAP_ROOT_CONFIG_FILES, is_global_config};
use super::tasks::include_glob::is_glob_pattern;
use super::{Config, ConfigMap, config_file, load_config_files_from_paths};

impl Config {
    /// Build the config view used to preview hooks introduced by dotfiles.
    ///
    /// This deliberately avoids the normal config loader: resolving vars or env can execute
    /// templates, source scripts, or modules, which a dry-run must not do for config that is not
    /// on disk yet. Literal vars are folded with normal config precedence; dynamic vars that
    /// loading `self` already resolved, as every command does, are retained only when their
    /// declaring config file is unchanged.
    pub fn with_bootstrap_dry_run_config_files(
        &self,
        config_files: ConfigMap,
    ) -> Result<Arc<Self>> {
        let mut config = self.with_config_files(config_files);
        let bootstrap_roots = self
            .bootstrap_config_maps
            .iter()
            .filter_map(|map| map.config_root.as_deref())
            .collect_vec();
        let mut main_config_files = config.config_files.clone();
        main_config_files
            .retain(|path, _| !bootstrap_roots.iter().any(|root| path.starts_with(root)));
        let (vars, unresolved) = bootstrap_dry_run_vars(
            Some(&self.config_files),
            self.vars_results_cached(),
            &main_config_files,
            DryRunVars::default(),
            false,
        )?;
        let main_vars_changed = vars != self.vars;
        let config_mut = Arc::get_mut(&mut config).expect("new config Arc is uniquely owned");
        config_mut.vars = vars.clone();
        config_mut.tera_ctx.insert("vars", &vars);
        config_mut.bootstrap_dry_run_unresolved_vars = unresolved.clone();
        if let Some(results) = self.vars_results_cached() {
            // the step after the tools simulates on top of this config
            let mut results = results.clone();
            retain_dry_run_vars(&mut results, &vars);
            // config that is not on disk must not reach the env cache
            results.has_uncacheable = true;
            let _ = config_mut.vars_results.set(results);
        }
        for map in &mut config_mut.bootstrap_config_maps {
            let original_config_files = map.config_files.clone();
            for (path, simulated) in &config_mut.config_files {
                let belongs_to_map = match &map.config_root {
                    Some(root) => path.starts_with(root),
                    None => !bootstrap_roots.iter().any(|root| path.starts_with(root)),
                };
                if belongs_to_map {
                    insert_bootstrap_dry_run_config_file(
                        &mut map.config_files,
                        path.clone(),
                        simulated.clone(),
                    );
                }
            }
            if map.config_root.is_some() {
                let (map_vars, map_unresolved) = bootstrap_dry_run_vars(
                    Some(&original_config_files),
                    Some(&map.vars_results),
                    &map.config_files,
                    (vars.clone(), unresolved.clone()),
                    main_vars_changed,
                )?;
                map.tera_ctx.insert("vars", &map_vars);
                map.dry_run_unresolved_vars = map_unresolved;
                retain_dry_run_vars(&mut map.vars_results, &map_vars);
            } else {
                // The base map's context is the main config context. Re-folding its files
                // would lose cached dynamic vars that the normal loader already resolved.
                map.tera_ctx.insert("vars", &vars);
                map.dry_run_unresolved_vars = unresolved.clone();
            }
        }
        Ok(config)
    }

    /// Returns the independent config hierarchies that contribute bootstrap resources.
    pub(crate) fn bootstrap_config_maps(&self) -> impl Iterator<Item = &ConfigMap> {
        if self.bootstrap_config_maps.is_empty() {
            Either::Left(std::iter::once(&self.config_files))
        } else {
            Either::Right(
                self.bootstrap_config_maps
                    .iter()
                    .map(|config| &config.config_files),
            )
        }
    }

    /// Returns the independently selected bootstrap roots with their active config files.
    pub fn selected_bootstrap_config_maps(&self) -> impl Iterator<Item = (&Path, &ConfigMap)> {
        self.bootstrap_config_maps.iter().filter_map(|config| {
            config
                .config_root
                .as_deref()
                .map(|root| (root, &config.config_files))
        })
    }

    /// Returns the root-scoped template context for a bootstrap resource declaration.
    pub(crate) fn bootstrap_tera_ctx(&self, config_path: &Path) -> &tera::Context {
        self.bootstrap_config_maps
            .iter()
            .find(|config| config.config_files.contains_key(config_path))
            .map(|config| &config.tera_ctx)
            .unwrap_or(&self.tera_ctx)
    }

    /// Returns the vars a bootstrap dry run could not resolve without running
    /// anything, for the hierarchy that declares `config_path`.
    pub(crate) fn bootstrap_dry_run_unresolved_vars(
        &self,
        config_path: &Path,
    ) -> &IndexSet<String> {
        self.bootstrap_config_maps
            .iter()
            .find(|config| config.config_files.contains_key(config_path))
            .map(|config| &config.dry_run_unresolved_vars)
            .unwrap_or(&self.bootstrap_dry_run_unresolved_vars)
    }
}

/// One independently composed bootstrap hierarchy and its scoped template context.
#[derive(Clone)]
pub(super) struct BootstrapConfigMap {
    pub(super) config_files: ConfigMap,
    tera_ctx: tera::Context,
    config_root: Option<PathBuf>,
    vars_results: EnvResults,
    dry_run_unresolved_vars: IndexSet<String>,
}

const BOOTSTRAP_CONFIG_ROOTS_WARN_AT: &str = "2026.9.3";

const BOOTSTRAP_CONFIG_ROOTS_REMOVE_AT: &str = "2027.3.3";

/// Insert a simulated config alongside configs from the same directory while preserving the
/// highest-precedence-first order produced by `config_paths_in_dir_with_filenames`.
fn insert_bootstrap_dry_run_config_file(
    config_files: &mut ConfigMap,
    path: PathBuf,
    config_file: Arc<dyn ConfigFile>,
) {
    if config_files.contains_key(&path) {
        config_files.insert(path, config_file);
        return;
    }

    let precedence = bootstrap_config_filename_precedence(&path);
    let sibling_indices = config_files
        .keys()
        .enumerate()
        .filter(|(_, existing)| existing.parent() == path.parent())
        .map(|(index, _)| index)
        .collect_vec();
    let index = sibling_indices
        .iter()
        .copied()
        .find(|index| {
            bootstrap_config_filename_precedence(
                config_files
                    .get_index(*index)
                    .expect("config index exists")
                    .0,
            ) < precedence
        })
        .or_else(|| sibling_indices.last().map(|index| index + 1))
        .unwrap_or(config_files.len());
    config_files.shift_insert(index, path, config_file);
}

fn bootstrap_config_filename_precedence(path: &Path) -> Option<usize> {
    DEFAULT_CONFIG_FILENAMES.iter().position(|candidate| {
        !is_glob_pattern(candidate) && Path::new(candidate).file_name() == path.file_name()
    })
}

/// Loads each selected bootstrap root as an independent hierarchy with scoped variables.
pub(super) async fn load_bootstrap_config_maps(config: &Config) -> Result<Vec<BootstrapConfigMap>> {
    GLOBAL_BOOTSTRAP_ROOT_CONFIG_FILES.lock().unwrap().clear();
    let Some((declaring_config, patterns)) = config.config_files.iter().find_map(|(path, cf)| {
        cf.bootstrap_config()
            .and_then(|bootstrap| bootstrap.config_roots.map(|patterns| (path, patterns)))
    }) else {
        return Ok(vec![]);
    };
    deprecated_at!(
        BOOTSTRAP_CONFIG_ROOTS_WARN_AT,
        BOOTSTRAP_CONFIG_ROOTS_REMOVE_AT,
        "bootstrap.config_roots",
        "`[bootstrap].config_roots` in {} is deprecated. Move each selected root into a conf.d folder instead (or symlink it): bundles/git becomes mise/conf.d/git in the same project, or {} when config_roots is set in global config. A conf.d folder reads only mise.toml, mise.local.toml, mise.<env>.toml, and mise.<env>.local.toml (rename other config filenames) and is their config root, so relative paths and `{{{{ config_root }}}}` still resolve inside it. See https://mise.jdx.dev/configuration.html#conf-d-folders for details.",
        display_path(declaring_config),
        display_path(dirs::CONFIG.join("conf.d").join("git"))
    );
    if patterns.is_empty() {
        return Ok(vec![]);
    }

    let declaring_root = config
        .config_files
        .get(declaring_config)
        .expect("declaring bootstrap config is loaded")
        .config_root();
    let mut roots = expand_bootstrap_config_roots(&declaring_root, &patterns)?;
    roots.sort();
    roots.dedup();
    if roots.is_empty() {
        bail!("[bootstrap].config_roots did not match any config roots");
    }

    let mut base = config.config_files.clone();
    base.retain(|path, _| {
        is_global_config(path)
            || !path
                .canonicalize()
                .is_ok_and(|path| roots.iter().any(|root| path.starts_with(root)))
    });
    let mut maps = vec![BootstrapConfigMap {
        config_files: base,
        tera_ctx: config.tera_ctx.clone(),
        config_root: None,
        vars_results: config.vars_results_cached().cloned().unwrap_or_default(),
        dry_run_unresolved_vars: Default::default(),
    }];
    let idiomatic_filenames = BTreeMap::new();
    let declared_globally = is_global_config(declaring_config);
    for root in roots {
        let paths = config_paths_in_dir_with_filenames(&root, &DEFAULT_CONFIG_FILENAMES);
        if declared_globally {
            GLOBAL_BOOTSTRAP_ROOT_CONFIG_FILES
                .lock()
                .unwrap()
                .extend(paths.iter().cloned());
        }
        let config_files = load_config_files_from_paths(&paths, &idiomatic_filenames).await?;
        let vars_config = config.with_config_files(config_files.clone());
        let vars_results = load_vars(&vars_config).await?;
        let mut vars = config.vars.clone();
        vars.extend(
            vars_results
                .vars
                .iter()
                .map(|(key, (value, _))| (key.clone(), value.clone())),
        );
        let mut tera_ctx = config.tera_ctx.clone();
        tera_ctx.insert("vars", &vars);
        tera_ctx.insert("config_root", &root.to_string_lossy());
        maps.push(BootstrapConfigMap {
            config_files,
            tera_ctx,
            config_root: Some(root),
            vars_results,
            dry_run_unresolved_vars: Default::default(),
        });
    }
    Ok(maps)
}

/// Drops the values of an earlier load that a dry run did not keep, so that a
/// simulation on top of this one does not bring them back.
fn retain_dry_run_vars(results: &mut EnvResults, vars: &IndexMap<String, String>) {
    results
        .vars
        .retain(|key, (value, _)| vars.get(key) == Some(value));
}

/// The vars a bootstrap dry run resolved, and the names of those it left out
/// because resolving them needs something a dry run must not do.
type DryRunVars = (IndexMap<String, String>, IndexSet<String>);

fn bootstrap_dry_run_vars(
    original_config_files: Option<&ConfigMap>,
    existing_results: Option<&EnvResults>,
    config_files: &ConfigMap,
    (mut vars, mut unresolved): DryRunVars,
    mut preceding_layer_changed: bool,
) -> Result<DryRunVars> {
    for (source, config_file) in config_files.iter().rev() {
        let unchanged = original_config_files
            .and_then(|files| files.get(source))
            .is_some_and(|original| Arc::ptr_eq(original, config_file));
        for directive in config_file.vars_entries()? {
            if directive.options().tools {
                continue;
            }
            let existing = |key: &str| {
                (unchanged && !preceding_layer_changed)
                    .then(|| existing_results?.vars.get(key))
                    .flatten()
                    .filter(|(_, existing_source)| existing_source == source)
                    .map(|(value, _)| value.clone())
            };
            match directive {
                EnvDirective::Val(key, value, _) => {
                    match bootstrap_dry_run_var(source, &value, &vars, &unresolved)
                        .or_existing(|| existing(&key))
                    {
                        DryRunVar::Resolved(value) => {
                            unresolved.shift_remove(&key);
                            vars.insert(key, value);
                        }
                        DryRunVar::NeedsRun => {
                            vars.shift_remove(&key);
                            unresolved.insert(key);
                        }
                        DryRunVar::Broken => {
                            vars.shift_remove(&key);
                            unresolved.shift_remove(&key);
                        }
                    }
                }
                EnvDirective::Default(key, value, _) => {
                    if unresolved.contains(&key)
                        || vars.get(&key).is_some_and(|value| !value.is_empty())
                    {
                        continue;
                    }
                    if let Some(value) = env::PRISTINE_ENV
                        .get(&key)
                        .filter(|value| !value.is_empty())
                    {
                        vars.insert(key, value.clone());
                        continue;
                    }
                    match bootstrap_dry_run_var(source, &value, &vars, &unresolved)
                        .or_existing(|| existing(&key))
                    {
                        DryRunVar::Resolved(value) => {
                            vars.insert(key, value);
                        }
                        DryRunVar::NeedsRun => {
                            vars.shift_remove(&key);
                            unresolved.insert(key);
                        }
                        DryRunVar::Broken => {}
                    }
                }
                EnvDirective::Rm(key, _) => {
                    vars.shift_remove(&key);
                    unresolved.shift_remove(&key);
                }
                EnvDirective::Age { key, .. } => {
                    if let Some(value) = existing(&key) {
                        unresolved.shift_remove(&key);
                        vars.insert(key, value);
                    } else {
                        // decrypting is left to a real run
                        vars.shift_remove(&key);
                        unresolved.insert(key);
                    }
                }
                EnvDirective::Required(..)
                | EnvDirective::File(..)
                | EnvDirective::FileGroup(..)
                | EnvDirective::Path(..)
                | EnvDirective::Source(..)
                | EnvDirective::PythonVenv { .. }
                | EnvDirective::Module(..) => {}
            }
        }
        preceding_layer_changed |= !unchanged;
    }
    Ok((vars, unresolved))
}

/// How a bootstrap dry run resolves a var. See [`crate::tera::render_for_dry_run`].
enum DryRunVar {
    Resolved(String),
    /// The template failed after calling `exec()` or while other vars were
    /// unresolved, so it is left undefined for a real run to resolve.
    NeedsRun,
    /// The template failed with nothing unresolved and no `exec()` call.
    Broken,
}

impl DryRunVar {
    /// Falls back to the value an earlier full load resolved, when there is one.
    fn or_existing(self, existing: impl FnOnce() -> Option<String>) -> Self {
        match self {
            Self::Resolved(_) => self,
            _ => existing().map_or(self, Self::Resolved),
        }
    }
}

fn bootstrap_dry_run_var(
    source: &Path,
    value: &str,
    vars: &IndexMap<String, String>,
    unresolved: &IndexSet<String>,
) -> DryRunVar {
    if !contains_template_syntax(value) {
        return DryRunVar::Resolved(value.to_string());
    }
    let mut context = BASE_CONTEXT.clone();
    context.insert("vars", vars);
    context.insert(
        "config_root",
        &config_file::config_root::config_root(source).to_string_lossy(),
    );
    context.insert(
        "config_source",
        &config_file::config_root::config_source(source),
    );
    match crate::tera::render_for_dry_run(source.parent(), value, &context, unresolved) {
        DryRunRender::Rendered(value) => DryRunVar::Resolved(value),
        DryRunRender::Unrendered(err) => {
            debug!(
                "bootstrap: var template from {} needs a real run; omitted from dry-run context: {}",
                source.display(),
                crate::tera::error_chain(&err)
            );
            DryRunVar::NeedsRun
        }
        DryRunRender::Failed(err) => {
            debug!(
                "bootstrap: var template from {} omitted from dry-run context: {}",
                source.display(),
                crate::tera::error_chain(&err)
            );
            DryRunVar::Broken
        }
    }
}
