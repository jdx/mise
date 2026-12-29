use crate::config::config_file::ConfigFile;
use crate::config::env_directive::{EnvDirective, EnvResults};
use crate::file::display_path;
use crate::tera::{BASE_CONTEXT, DryRunRender, contains_template_syntax};
use crate::{dirs, env};
use indexmap::{IndexMap, IndexSet};
use itertools::{Either, Itertools};
use jdx_err::{Result, bail};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::config_roots::expand_bootstrap_config_roots;
use super::discovery::config_paths_in_dir_with_filenames;
use super::env_resolution::load_vars;
use super::filenames::DEFAULT_CONFIG_FILENAMES;
use super::global_config::{GLOBAL_BOOTSTRAP_ROOT_CONFIG_FILES, is_global_config};
use super::tasks::include_glob::is_glob_pattern;
use super::{Config, ConfigMap, config_file, load_config_files_from_paths};

/// What a bootstrap dry run does to config files, beyond the main config files it ends with.
#[derive(Default)]
pub struct DryRunChanges {
    /// The files it takes away. A bootstrap root has files that the main config never held, so
    /// what the main config lacks does not tell.
    pub removed: HashSet<PathBuf>,
    /// The files of bootstrap roots it writes that the main config has under another path.
    pub root_files: ConfigMap,
}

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
        changes: &DryRunChanges,
    ) -> Result<Arc<Self>> {
        let mut config = self.with_config_files(config_files);
        let bootstrap_roots = self
            .bootstrap_config_maps
            .iter()
            .filter_map(|map| map.config_root.as_deref())
            .collect_vec();
        let main_files_of = |files: &ConfigMap| -> ConfigMap {
            let mut files = files.clone();
            files.retain(|path, _| !bootstrap_roots.iter().any(|root| path.starts_with(root)));
            files
        };
        let main_config_files = main_files_of(&config.config_files);
        let vars = bootstrap_dry_run_vars(
            Some(&main_files_of(&self.config_files)),
            self.vars_results_cached(),
            &main_config_files,
            DryRunVars::default(),
            false,
        )?;
        let main_vars_changed =
            vars.values != self.vars || vars.unresolved != self.bootstrap_dry_run_unresolved_vars;
        let config_mut = Arc::get_mut(&mut config).expect("new config Arc is uniquely owned");
        config_mut.vars = vars.values.clone();
        config_mut.tera_ctx.insert("vars", &vars.values);
        config_mut.bootstrap_dry_run_unresolved_vars = vars.unresolved.clone();
        if let Some(results) = self.vars_results_cached() {
            // the step after the tools simulates on top of this config
            let mut results = results.clone();
            results.vars = vars.with_sources();
            // config that is not on disk must not reach the env cache
            results.has_uncacheable = true;
            let _ = config_mut.vars_results.set(results);
        }
        for map in &mut config_mut.bootstrap_config_maps {
            let original_config_files = map.config_files.clone();
            map.config_files
                .retain(|path, _| !changes.removed.contains(path));
            for (path, simulated) in config_mut.config_files.iter().chain(&changes.root_files) {
                let belongs_to_map = match &map.config_root {
                    Some(root) => path.starts_with(root),
                    None => {
                        !changes.root_files.contains_key(path)
                            && !bootstrap_roots.iter().any(|root| path.starts_with(root))
                    }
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
                let map_vars = bootstrap_dry_run_vars(
                    Some(&original_config_files),
                    Some(&map.vars_results),
                    &map.config_files,
                    vars.clone(),
                    main_vars_changed,
                )?;
                map.tera_ctx.insert("vars", &map_vars.values);
                map.vars_results.vars = map_vars.with_sources();
                map.dry_run_unresolved_vars = map_vars.unresolved;
            } else {
                // The base map's context is the main config context. Re-folding its files
                // would lose cached dynamic vars that the normal loader already resolved.
                map.tera_ctx.insert("vars", &vars.values);
                map.dry_run_unresolved_vars = vars.unresolved.clone();
            }
        }
        Ok(config)
    }

    /// Every path mise has for the config file that a dotfile entry calls `target`: first the one
    /// for the main config, then the others.
    ///
    /// An entry keeps the symlinked folders it is written with, and so does the main config,
    /// while a bootstrap root is found by its real path. `earlier` holds the paths that a
    /// simulation has already changed.
    pub fn bootstrap_config_paths<'a>(
        &'a self,
        target: &Path,
        earlier: impl Iterator<Item = &'a PathBuf>,
    ) -> IndexSet<PathBuf> {
        let same_file = |path: &&PathBuf| crate::lockfile::same_file_path(path, target);
        let mut paths: IndexSet<PathBuf> = self
            .config_files
            .keys()
            .filter(same_file)
            .cloned()
            .collect();
        // also a file that a root does not have yet
        if let (Some(parent), Some(name)) = (target.parent(), target.file_name())
            && let Ok(parent) = parent.canonicalize()
            && self
                .selected_bootstrap_config_maps()
                .any(|(root, _)| parent.starts_with(root))
        {
            paths.insert(parent.join(name));
        }
        let of_roots = self
            .selected_bootstrap_config_maps()
            .flat_map(|(_, config_files)| config_files.keys());
        paths.extend(of_roots.chain(earlier).filter(same_file).cloned());
        if paths.is_empty() {
            paths.insert(target.to_path_buf());
        }
        paths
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

/// The vars a bootstrap dry run resolved, and the names of those it left out
/// because resolving them needs something a dry run must not do.
#[derive(Clone, Default)]
struct DryRunVars {
    values: IndexMap<String, String>,
    /// the config file each of `values` comes from
    sources: IndexMap<String, PathBuf>,
    unresolved: IndexSet<String>,
}

impl DryRunVars {
    fn resolve(&mut self, key: String, value: String, source: &Path) {
        self.unresolved.shift_remove(&key);
        self.sources.insert(key.clone(), source.to_path_buf());
        self.values.insert(key, value);
    }

    fn leave_out(&mut self, key: String) {
        self.remove(&key);
        self.unresolved.insert(key);
    }

    fn remove(&mut self, key: &str) {
        self.values.shift_remove(key);
        self.sources.shift_remove(key);
        self.unresolved.shift_remove(key);
    }

    /// The values as [`EnvResults::vars`] holds them, for a simulation on top of this one.
    fn with_sources(&self) -> IndexMap<String, (String, PathBuf)> {
        self.sources
            .iter()
            .map(|(key, source)| (key.clone(), (self.values[key].clone(), source.clone())))
            .collect()
    }
}

fn bootstrap_dry_run_vars(
    original_config_files: Option<&ConfigMap>,
    existing_results: Option<&EnvResults>,
    config_files: &ConfigMap,
    mut vars: DryRunVars,
    preceding_layer_changed: bool,
) -> Result<DryRunVars> {
    // A computed value holds while its file and every layer below it are the ones it was
    // computed with, so compare them in order: that notices a removed layer as well.
    let mut originals = original_config_files
        .into_iter()
        .flat_map(|files| files.iter().rev());
    let mut unchanged = !preceding_layer_changed;
    for (source, config_file) in config_files.iter().rev() {
        unchanged &= originals
            .next()
            .is_some_and(|(path, original)| path == source && Arc::ptr_eq(original, config_file));
        for directive in config_file.vars_entries()? {
            if directive.options().tools {
                continue;
            }
            let existing = |key: &str| {
                unchanged
                    .then(|| existing_results?.vars.get(key))
                    .flatten()
                    .filter(|(_, existing_source)| existing_source == source)
                    .map(|(value, _)| value.clone())
            };
            match directive {
                EnvDirective::Val(key, value, _) => {
                    match bootstrap_dry_run_var(source, &value, &vars)
                        .or_existing(|| existing(&key))
                    {
                        DryRunVar::Resolved(value) => vars.resolve(key, value, source),
                        DryRunVar::NeedsRun => vars.leave_out(key),
                        DryRunVar::Broken => vars.remove(&key),
                    }
                }
                EnvDirective::Default(key, value, _) => {
                    if vars.unresolved.contains(&key)
                        || vars.values.get(&key).is_some_and(|value| !value.is_empty())
                    {
                        continue;
                    }
                    if let Some(value) = env::PRISTINE_ENV
                        .get(&key)
                        .filter(|value| !value.is_empty())
                    {
                        vars.resolve(key, value.clone(), source);
                        continue;
                    }
                    match bootstrap_dry_run_var(source, &value, &vars)
                        .or_existing(|| existing(&key))
                    {
                        DryRunVar::Resolved(value) => vars.resolve(key, value, source),
                        DryRunVar::NeedsRun => vars.leave_out(key),
                        DryRunVar::Broken => {}
                    }
                }
                EnvDirective::Rm(key, _) => vars.remove(&key),
                EnvDirective::Age { key, .. } => {
                    if let Some(value) = existing(&key) {
                        vars.resolve(key, value, source);
                    } else {
                        // decrypting is left to a real run
                        vars.leave_out(key);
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
    }
    Ok(vars)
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

fn bootstrap_dry_run_var(source: &Path, value: &str, vars: &DryRunVars) -> DryRunVar {
    if !contains_template_syntax(value) {
        return DryRunVar::Resolved(value.to_string());
    }
    let mut context = BASE_CONTEXT.clone();
    context.insert("vars", &vars.values);
    context.insert(
        "config_root",
        &config_file::config_root::config_root(source).to_string_lossy(),
    );
    context.insert(
        "config_source",
        &config_file::config_root::config_source(source),
    );
    match crate::tera::render_for_dry_run(source.parent(), value, &context, &vars.unresolved) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::config_file::mise_toml::MiseToml;

    fn layer(dir: &Path, name: &str, body: &str) -> (PathBuf, Arc<dyn ConfigFile>) {
        let path = dir.join(name);
        let file = MiseToml::from_str(body, &path).unwrap();
        (path, Arc::new(file))
    }

    fn fold(
        before: &ConfigMap,
        vars: IndexMap<String, (String, PathBuf)>,
        after: &ConfigMap,
    ) -> DryRunVars {
        let results = EnvResults {
            vars,
            ..Default::default()
        };
        bootstrap_dry_run_vars(
            Some(before),
            Some(&results),
            after,
            DryRunVars::default(),
            false,
        )
        .unwrap()
    }

    /// Reads `seed` from a layer below it, and needs `exec()`.
    const X: &str = "[vars]\nx = \"{{ exec(command='exit 1') }}{{ vars.seed }}\"\n";

    /// A var that another file set to the same value in between is not the one
    /// that loading the config computed.
    #[test]
    fn test_dry_run_vars_keep_their_source() {
        let dir = tempfile::tempdir().unwrap();
        let layer = |name, body| layer(dir.path(), name, body);
        let low = layer("low.toml", "[vars]\nseed = \"old\"\n");
        let mid = layer("mid.toml", X);
        let high = layer("high.toml", "[vars]\n");
        let loaded = ConfigMap::from_iter([high.clone(), mid.clone(), low]);
        let computed = IndexMap::from_iter([("x".into(), ("old".into(), mid.0.clone()))]);
        let same = fold(&loaded, computed.clone(), &loaded);
        assert_eq!(same.values["x"], "old");
        let again = fold(&loaded, same.with_sources(), &loaded);
        assert_eq!(again.values["x"], "old");

        let low = layer("low.toml", "[vars]\nseed = \"new\"\n");
        let high_sets_x = layer("high.toml", "[vars]\nx = \"old\"\n");
        let first = ConfigMap::from_iter([high_sets_x, mid.clone(), low.clone()]);
        let vars = fold(&loaded, computed, &first);
        assert_eq!(vars.values["x"], "old");
        let second = ConfigMap::from_iter([high, mid, low]);
        let vars = fold(&first, vars.with_sources(), &second);
        assert!(!vars.values.contains_key("x"));
        assert!(vars.unresolved.contains("x"));
    }

    /// Removing a file changes the vars of the ones above it, not of those below.
    #[test]
    fn test_dry_run_vars_after_a_removed_file() {
        let dir = tempfile::tempdir().unwrap();
        let layer = |name, body| layer(dir.path(), name, body);
        let low = layer("low.toml", "[vars]\nseed = \"fallback\"\n");
        let mid = layer("mid.toml", "[vars]\nseed = \"old\"\n");
        let high = layer("high.toml", X);
        let computed = IndexMap::from_iter([("x".into(), ("old".into(), high.0.clone()))]);

        let loaded = ConfigMap::from_iter([high.clone(), mid.clone(), low.clone()]);
        let removed = ConfigMap::from_iter([high.clone(), low.clone()]);
        let vars = fold(&loaded, computed.clone(), &removed);
        assert_eq!(vars.values["seed"], "fallback");
        assert!(vars.unresolved.contains("x"));

        let top = layer("top.toml", "[vars]\n");
        let loaded = ConfigMap::from_iter([top, high.clone(), mid.clone(), low.clone()]);
        let removed = ConfigMap::from_iter([high, mid, low]);
        let vars = fold(&loaded, computed, &removed);
        assert_eq!(vars.values["x"], "old");
    }

    /// A config of a bootstrap root that the simulation removes no longer sets
    /// the vars of that root, whether or not the main config held it.
    #[tokio::test]
    async fn test_dry_run_removes_a_config_from_its_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let shared = layer(&root, "mise.local.toml", "[vars]\nshared = \"1\"\n");
        let gone = layer(&root, ".mise.toml", "[vars]\ngone = \"1\"\n");
        let kept = layer(&root, "mise.toml", "[vars]\nkept = \"1\"\n");
        let changes = DryRunChanges {
            removed: HashSet::from_iter([shared.0.clone(), gone.0.clone()]),
            ..Default::default()
        };
        let mut config = Config::get()
            .await
            .unwrap()
            .with_config_files(ConfigMap::from_iter([shared.clone()]));
        Arc::get_mut(&mut config).unwrap().bootstrap_config_maps = vec![BootstrapConfigMap {
            config_files: ConfigMap::from_iter([shared, gone, kept.clone()]),
            tera_ctx: BASE_CONTEXT.clone(),
            config_root: Some(root),
            vars_results: Default::default(),
            dry_run_unresolved_vars: Default::default(),
        }];
        let config = config
            .with_bootstrap_dry_run_config_files(ConfigMap::new(), &changes)
            .unwrap();
        let map = &config.bootstrap_config_maps[0];
        assert_eq!(map.config_files.keys().collect_vec(), [&kept.0]);
        let vars = map.vars_results.vars.keys().collect_vec();
        assert_eq!(vars, ["kept"]);
    }

    /// However an entry spells a config file, all the paths mise has for it are found.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_bootstrap_config_paths_through_links() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().canonicalize().unwrap();
        let root = dir.join("root");
        std::fs::create_dir(&root).unwrap();
        for link in ["one", "two"] {
            std::os::unix::fs::symlink(&root, dir.join(link)).unwrap();
        }
        let own = layer(&root, "mise.toml", "[vars]\nx = \"old\"\n");
        // the main config has one of the root's files through a link
        let shared = layer(&root, "mise.local.toml", "[vars]\nshared = \"old\"\n");
        let linked = layer(
            &dir.join("one"),
            "mise.local.toml",
            "[vars]\nshared = \"old\"\n",
        );
        let mut config = Config::get()
            .await
            .unwrap()
            .with_config_files(ConfigMap::from_iter([linked.clone()]));
        Arc::get_mut(&mut config).unwrap().bootstrap_config_maps = vec![BootstrapConfigMap {
            config_files: ConfigMap::from_iter([shared.clone(), own.clone()]),
            tera_ctx: BASE_CONTEXT.clone(),
            config_root: Some(root.clone()),
            vars_results: Default::default(),
            dry_run_unresolved_vars: Default::default(),
        }];
        let paths = |target: &Path| {
            config
                .bootstrap_config_paths(target, std::iter::empty())
                .into_iter()
                .collect_vec()
        };
        for folder in ["root", "one", "two"] {
            let folder = dir.join(folder);
            assert_eq!(
                paths(&folder.join("mise.toml")),
                std::slice::from_ref(&own.0)
            );
            let both = [linked.0.clone(), shared.0.clone()];
            assert_eq!(paths(&folder.join("mise.local.toml")), both);
            let new = root.join(".mise.toml");
            assert_eq!(paths(&folder.join(".mise.toml")), [new]);
        }
        // outside a root, the spelling stays, and an earlier one counts too
        std::fs::create_dir(dir.join("other")).unwrap();
        std::os::unix::fs::symlink(dir.join("other"), dir.join("alias")).unwrap();
        let (first, second) = (dir.join("alias/mise.toml"), dir.join("other/mise.toml"));
        assert_eq!(paths(&first), std::slice::from_ref(&first));
        let again = config.bootstrap_config_paths(&second, std::iter::once(&first));
        assert_eq!(again.into_iter().collect_vec(), [first]);

        // a write reaches the root under its own path, and not the main config twice
        let written = layer(&root, "mise.local.toml", "[vars]\nshared = \"new\"\n");
        let changes = DryRunChanges {
            root_files: ConfigMap::from_iter([written]),
            ..Default::default()
        };
        let config = config
            .with_bootstrap_dry_run_config_files(config.config_files.clone(), &changes)
            .unwrap();
        assert_eq!(config.config_files.keys().collect_vec(), [&linked.0]);
        let map = &config.bootstrap_config_maps[0];
        assert_eq!(map.config_files.keys().collect_vec(), [&shared.0, &own.0]);
        assert_eq!(map.vars_results.vars["shared"].0, "new");
    }

    /// A root var that reads the main vars is computed again when one of them
    /// needs a command, even if none of their values changed.
    #[tokio::test]
    async fn test_dry_run_root_vars_after_an_unresolved_main_var() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let main = layer(dir.path(), "main.toml", "[vars]\nother = \"1\"\n");
        let own = layer(
            &root,
            "mise.toml",
            "[vars]\nx = \"{{ exec(command='exit 1') }}{{ vars.seed | default(value='') }}\"\n",
        );
        let mut config = Config::get()
            .await
            .unwrap()
            .with_config_files(ConfigMap::from_iter([main.clone()]));
        let config_mut = Arc::get_mut(&mut config).unwrap();
        config_mut.vars = IndexMap::from_iter([("other".into(), "1".into())]);
        config_mut.bootstrap_config_maps = vec![BootstrapConfigMap {
            config_files: ConfigMap::from_iter([own.clone()]),
            tera_ctx: BASE_CONTEXT.clone(),
            config_root: Some(root),
            vars_results: EnvResults {
                vars: IndexMap::from_iter([("x".into(), ("old".into(), own.0))]),
                ..Default::default()
            },
            dry_run_unresolved_vars: Default::default(),
        }];
        let simulate = |config_files| {
            let mut config = config
                .with_bootstrap_dry_run_config_files(config_files, &DryRunChanges::default())
                .unwrap();
            Arc::get_mut(&mut config)
                .unwrap()
                .bootstrap_config_maps
                .remove(0)
        };

        let map = simulate(config.config_files.clone());
        assert_eq!(map.vars_results.vars["x"].0, "old");

        let changed = layer(
            dir.path(),
            "main.toml",
            "[vars]\nother = \"1\"\nseed = \"{{ exec(command='exit 1') }}\"\n",
        );
        let map = simulate(ConfigMap::from_iter([changed]));
        assert!(!map.vars_results.vars.contains_key("x"));
        assert!(map.dry_run_unresolved_vars.contains("x"));
    }
}
