use super::settings::Settings;
use crate::args::ProjectTools;
use crate::config::config_file::ConfigFile;
use crate::config::config_file::mise_toml::{MiseToml, MonorepoConfig};
use crate::file::display_path;
use crate::task::Task;
use crate::toolset::{
    ResolveOptions, ToolRequest, ToolRequestSet, ToolRequestSetBuilder, ToolSource,
    reset_install_path_cache,
};
use crate::{backend, dirs, file, lockfile, version};
use eyre::{Result, bail, eyre};
use indexmap::{IndexMap, IndexSet};
use itertools::Itertools;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock as Lazy;
use std::sync::{Arc, Mutex};

use super::config_roots::{
    check_config_root_readable, config_root_of_skipped_file, escapes_config_root,
    expand_config_root_dirs, monorepo_config_root_dirs_for, skipped_task_include,
    sparse_checkout_skipped_files,
};
use super::discovery::{
    all_dirs_from, config_dir_is_ignored, config_path_is_ignored, config_paths_in_dir,
    config_paths_in_dir_with_filenames, is_conf_d_folder_file, load_config_paths_from,
};
use super::filenames::{
    DEFAULT_CONFIG_FILENAMES, idiomatic_filenames_for_root, load_idiomatic_filenames,
};
use super::global_config::{is_global_config, is_override_config};
use super::tasks::definitions::{
    ResolvedTaskInputs, SourcedTaskTemplate, apply_task_config_inputs,
};
use super::tasks::includes::default_task_includes;
use super::windows_share::skip_config_on_share;
use super::{
    _CONFIG, Config, ConfigMap, config_file, configs_at_root, load_aliases,
    load_config_files_from_paths, load_plugins, overlay_plugins,
};

mod backends;

pub use backends::{BackendPreference, SettleOptions, SharedPlace, warn_other_backend_used};

/// Has [`Config::get_`] return `config`, a project's from
/// [`Config::monorepo_project`], until it is dropped: a tool's short name stands
/// for the backend that its `[tool_alias]`, `[plugins]` and lockfile choose. As
/// with `settings::ActingSettings`, which goes first, every thread sees it, so
/// nothing else of this run may be under way.
pub(crate) struct ActingConfig(Option<(Option<Arc<Config>>, backend::LoadedTools)>);

impl ActingConfig {
    pub(crate) async fn new(config: &Arc<Config>) -> Result<Self> {
        // any other is this run's own, or was made from it
        if !config.is_dir_view() {
            return Ok(Self(None));
        }
        let previous = _CONFIG.write().unwrap().replace(config.clone());
        let tools = backend::swap_loaded_tools(Default::default());
        // from here on, dropping it puts both back
        let acting = Self(Some((previous, tools)));
        reset_install_path_cache();
        backend::load_tools().await?;
        config.remove_aliased_tools();
        Ok(acting)
    }
}

impl Drop for ActingConfig {
    fn drop(&mut self) {
        if let Some((config, tools)) = self.0.take() {
            *_CONFIG.write().unwrap() = config;
            backend::swap_loaded_tools(tools);
            // looked up by short name, which another project's backend may share
            reset_install_path_cache();
        }
    }
}

impl Config {
    pub(crate) fn is_monorepo(&self) -> bool {
        find_monorepo_root(&self.config_files).is_some()
    }

    pub fn monorepo_root(&self) -> Option<PathBuf> {
        find_monorepo_root(&self.config_files)
    }

    pub(super) fn monorepo_path_aliases(&self) -> Result<BTreeMap<String, String>> {
        let Some(config) = find_monorepo_config(&self.config_files) else {
            return Ok(BTreeMap::new());
        };
        if config.monorepo.path_aliases.is_empty() {
            return Ok(BTreeMap::new());
        }

        let roots = config.monorepo.config_roots.as_deref().ok_or_else(|| {
            eyre!("[monorepo].config_roots is required for [monorepo.path_aliases]")
        })?;
        let root_dirs = expand_config_root_dirs(&config.root, roots, None)?;
        let canonical_root = config.root.canonicalize()?;
        let mut aliases = BTreeMap::new();
        for (alias, target) in &config.monorepo.path_aliases {
            if alias.is_empty()
                || alias == "."
                || alias == ".."
                || alias.contains("...")
                || !alias
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
            {
                bail!("[monorepo.path_aliases]: {alias:?} must be a single path segment");
            }
            let target_path = Path::new(target);
            if target.contains('\\')
                || target_path.components().next().is_none()
                || !target_path
                    .components()
                    .all(|component| matches!(component, Component::Normal(_)))
            {
                bail!("[monorepo.path_aliases]: {target:?} must be a relative config root");
            }
            let target_dir = config.root.join(target_path);
            // It names no project then: safe mode leaves such a config root out too.
            if skip_config_on_share(&target_dir) {
                continue;
            }
            let target_dir = target_dir.canonicalize().map_err(|_| {
                eyre!("[monorepo.path_aliases]: {alias:?} points to missing config root {target:?}")
            })?;
            if !target_dir.starts_with(&canonical_root) {
                bail!("[monorepo.path_aliases]: {alias:?} points outside the monorepo root");
            }
            let relative = |root: &Path| {
                root.strip_prefix(&config.root).map(|path| {
                    path.components()
                        .filter(|component| !matches!(component, Component::CurDir))
                        .map(|component| component.as_os_str().to_string_lossy())
                        .join("/")
                })
            };
            let target = target_path
                .components()
                .map(|component| component.as_os_str().to_string_lossy())
                .join("/");
            let selected_root = root_dirs
                .iter()
                .find(|root| relative(root).is_ok_and(|path| path == target));
            let Some(selected_root) = selected_root else {
                bail!(
                    "[monorepo.path_aliases]: {alias:?} must point to a root in [monorepo].config_roots"
                );
            };
            if root_dirs.iter().any(|root| {
                relative(root)
                    .is_ok_and(|path| path == *alias || path.starts_with(&format!("{alias}/")))
            }) {
                bail!("[monorepo.path_aliases]: {alias:?} conflicts with a config root path");
            }
            aliases.insert(alias.clone(), relative(selected_root)?);
        }
        Ok(aliases)
    }

    pub(crate) fn monorepo_lockfile_discovery_key(
        &self,
    ) -> Option<(PathBuf, Option<bool>, Vec<String>)> {
        let config = find_monorepo_config(&self.config_files)?;
        Some((
            config.monorepo_source.get_path().to_path_buf(),
            config.monorepo.lockfile,
            config.monorepo.config_roots.unwrap_or_default(),
        ))
    }

    /// Discovers the provider-neutral workspace project graph and applies the
    /// explicit overrides from the active monorepo root.
    pub fn workspace_project_graph(
        &self,
    ) -> Result<Arc<crate::task::workspace::WorkspaceProjectGraph>> {
        let graph = self.workspace_project_graph_for_task_loading()?;
        if let Some(error) = graph.provider_discovery_error() {
            bail!("failed to discover workspace providers: {error}");
        }
        Ok(graph)
    }

    /// `[monorepo].affected_ignore` of the active monorepo root: changed paths that
    /// select no project for `mise run --affected`.
    pub fn monorepo_affected_ignore(&self) -> Vec<String> {
        find_monorepo_config(&self.config_files)
            .and_then(|config| config.monorepo.affected_ignore)
            .unwrap_or_default()
    }

    /// Resolves workspace-global task inputs using the active monorepo root context.
    pub async fn monorepo_global_task_inputs(self: &Arc<Self>) -> Result<Vec<String>> {
        let monorepo_config = find_monorepo_config(&self.config_files)
            .ok_or_else(|| eyre!("no config file in scope sets monorepo_root = true"))?;
        let monorepo_root = monorepo_config.root;
        let configs = self
            .config_files
            .values()
            .filter(|cf| cf.config_root() == monorepo_root)
            .collect::<Vec<_>>();
        let task_inputs = ResolvedTaskInputs::from_configs(&configs);
        let mut task = Task {
            name: "affected".to_string(),
            cf: Some(monorepo_config.root_config),
            config_root: Some(monorepo_root),
            ..Default::default()
        };
        apply_task_config_inputs(&mut task, self, &task_inputs).await?;
        Ok(task.sources)
    }

    /// Each local file that a config `include`s, with the config files that include it.
    ///
    /// Covers the config files in scope and those in every `[monorepo].config_roots`
    /// directory. Remote includes are left out: their cached copies are not
    /// repository files. The flag is false when a config could not be scanned
    /// (no `config_roots`, or a config that fails to load), so the map may miss
    /// includers.
    pub async fn monorepo_config_includes(
        &self,
    ) -> Result<(BTreeMap<PathBuf, BTreeSet<PathBuf>>, bool)> {
        let filenames = DEFAULT_CONFIG_FILENAMES.as_slice();
        let mut complete = true;
        let roots = self
            .monorepo_config_root_dirs_with_filenames(filenames)
            .unwrap_or_else(|err| {
                debug!("not scanning sibling configs for includes: {err:#}");
                complete = false;
                vec![]
            });
        // Tasks also inherit the configs of the directories between a root and the
        // workspace root (`services/mise.toml` above `services/*`), so scan those too.
        let mut roots = roots;
        if let Some(workspace_root) = self.monorepo_root() {
            let mut seen: BTreeSet<PathBuf> = roots.iter().cloned().collect();
            for root in roots.clone() {
                for dir in root.ancestors().skip(1) {
                    if dir == workspace_root || !dir.starts_with(&workspace_root) {
                        break;
                    }
                    if seen.insert(dir.to_path_buf()) {
                        roots.push(dir.to_path_buf());
                    }
                }
            }
        }
        let paths = roots
            .iter()
            .filter(|root| !config_dir_is_ignored(root, false))
            .flat_map(|root| config_paths_in_dir_with_filenames(root, filenames))
            .filter(|path| !config_path_is_ignored(path, false))
            .filter(|path| !self.config_files.contains_key(path))
            .collect_vec();
        // One unreadable sibling config (a deleted include, an unreachable remote)
        // must not fail the whole run: its includes stay unattributed, so a change
        // to them keeps selecting every project.
        let mut loaded = ConfigMap::default();
        for path in &paths {
            match load_config_files_from_paths(std::slice::from_ref(path), &BTreeMap::new()).await {
                Ok(cfs) => loaded.extend(cfs),
                Err(err) => {
                    complete = false;
                    warn!(
                        "skipping config includes of {}: {err:#}",
                        display_path(path)
                    );
                }
            }
        }
        let mut includes = BTreeMap::<PathBuf, BTreeSet<PathBuf>>::new();
        for (path, cf) in self.config_files.iter().chain(&loaded) {
            for included in cf.included_paths() {
                if !included.starts_with(*dirs::CACHE) {
                    includes.entry(included).or_default().insert(path.clone());
                }
            }
        }
        Ok((includes, complete))
    }

    pub(super) fn workspace_project_graph_for_task_loading(
        &self,
    ) -> Result<Arc<crate::task::workspace::WorkspaceProjectGraph>> {
        if let Some(graph) = self.workspace_project_graph_cache.lock().unwrap().clone() {
            return Ok(graph);
        }
        let graph = Arc::new(self.discover_workspace_project_graph()?);
        *self.workspace_project_graph_cache.lock().unwrap() = Some(graph.clone());
        Ok(graph)
    }

    fn discover_workspace_project_graph(
        &self,
    ) -> Result<crate::task::workspace::WorkspaceProjectGraph> {
        discover_workspace_project_graph(&self.config_files)
    }

    /// Returns the root lockfile directory when unified monorepo lockfiles are active.
    ///
    /// Lockfile discovery is intentionally lenient: it only requires
    /// `[monorepo].config_roots` to match directories, because legacy lockfiles
    /// can exist in roots whose live config is idiomatic-only or was removed.
    pub fn monorepo_lockfile_root(&self) -> Option<PathBuf> {
        self.monorepo_lockfile_root
            .get_or_init(|| monorepo_lockfile_root_for(&self.config_files))
            .clone()
    }

    /// Returns true when lockfile creation is enabled by a TOML settings file.
    ///
    /// `MISE_LOCKFILE=1` predates automatic creation and continues to mean
    /// "read and maintain existing lockfiles" for backwards compatibility.
    pub fn lockfile_creation_enabled(&self) -> bool {
        self.lockfile_setting() == Some(true)
            && self.config_files.values().any(|cf| {
                cf.settings()
                    .is_some_and(|settings| settings.lockfile == Some(true))
            })
    }

    /// A part of the monorepo this checkout leaves out, so the tools it pins are
    /// unknown, phrased for a message: a directory listed in
    /// `[monorepo].config_roots` that is not there or, in a Git sparse checkout,
    /// config or task files of the monorepo root or of a matching project.
    /// `config_files` are those of every project that is checked out.
    pub async fn monorepo_part_not_checked_out(&self, config_files: &ConfigMap) -> Option<String> {
        let monorepo = find_monorepo_config(&self.config_files)?;
        let patterns = monorepo
            .monorepo
            .config_roots?
            .iter()
            .filter(|pattern| !escapes_config_root(pattern) && !pattern.contains("**"))
            .map(|pattern| {
                // `./apps/web/` names the same directory as `apps/web`.
                Path::new(pattern)
                    .components()
                    .filter(|component| !matches!(component, Component::CurDir))
                    .collect::<PathBuf>()
            })
            .collect_vec();
        // Only a listed directory is known to be missing without asking Git.
        if let Some(missing) = patterns.iter().find(|pattern| {
            let path = monorepo.root.join(pattern);
            // One that leads to a network share was skipped, which is recorded.
            !pattern.to_string_lossy().contains('*')
                && !skip_config_on_share(&path)
                && !path.is_dir()
        }) {
            return Some(format!("the monorepo config root {}", missing.display()));
        }
        let skipped = sparse_checkout_skipped_files(&monorepo.root);
        if skipped.is_empty() {
            return None;
        }
        let idiomatic_filenames = load_idiomatic_filenames().await;
        let filenames = DEFAULT_CONFIG_FILENAMES
            .iter()
            .chain(idiomatic_filenames.keys())
            .cloned()
            .chain(
                default_task_includes()
                    .into_iter()
                    .map(|dir| format!("{dir}/**/*")),
            )
            .collect_vec();
        if let Some(dir) = config_root_of_skipped_file(&patterns, &filenames, &skipped) {
            return Some(if dir.as_os_str().is_empty() {
                "a config or task file of the monorepo root".to_string()
            } else {
                format!("the monorepo config root {}", dir.display())
            });
        }
        let projects = std::iter::once(monorepo.root.clone())
            .chain(self.monorepo_config_root_dirs(None).unwrap_or_default())
            .collect_vec();
        // Projects inherit the configs of the directories between them and the
        // monorepo root, whether or not `config_roots` names those.
        let inherited = projects
            .iter()
            .flat_map(|project| {
                project
                    .ancestors()
                    .skip(1)
                    .take_while(|dir| *dir != monorepo.root && dir.starts_with(&monorepo.root))
            })
            .filter_map(|dir| dir.strip_prefix(&monorepo.root).ok())
            .map(|dir| PathBuf::from(glob::Pattern::escape(&dir.to_string_lossy())))
            .collect_vec();
        if let Some(dir) = config_root_of_skipped_file(&inherited, &filenames, &skipped) {
            return Some(format!("a config or task file in {}", dir.display()));
        }
        for project in &projects {
            // A project's settings can turn on version files that those of the
            // current directory do not.
            if let Ok(dir) = project.strip_prefix(&monorepo.root)
                && let Ok(names) = idiomatic_filenames_for_root(project, &idiomatic_filenames).await
                && let Some(file) = skipped.iter().find(|file| {
                    // Version files apply from the project's directory up.
                    dir.ancestors().any(|dir| {
                        file.strip_prefix(dir)
                            .ok()
                            .and_then(Path::to_str)
                            .is_some_and(|name| names.contains_key(name))
                    })
                })
            {
                return Some(format!("the version file {}", file.display()));
            }
        }
        // `task_config.includes` can keep task files anywhere.
        skipped_task_include(&monorepo.root, &projects, config_files, &skipped)
            .map(|include| format!("the task include {}", include.display()))
    }

    pub(crate) fn monorepo_config_root_dirs_for_lockfiles(&self) -> Result<Vec<PathBuf>> {
        self.monorepo_config_root_dirs(None)
    }

    fn monorepo_config_root_dirs_with_filenames(
        &self,
        filenames: &[String],
    ) -> Result<Vec<PathBuf>> {
        self.monorepo_config_root_dirs(Some(filenames))
    }

    /// Whether `[monorepo].config_roots` names anything, an error if part of
    /// what it names cannot be read. Discovery only warns about such a part and
    /// goes on without it, which is not enough where every project matters.
    pub(crate) fn readable_monorepo_config_roots(&self) -> Result<bool> {
        let Some(config) = find_monorepo_config(&self.config_files) else {
            return Ok(false);
        };
        let patterns = config.monorepo.config_roots.unwrap_or_default();
        for pattern in &patterns {
            check_config_root_readable(&config.root, pattern)?;
        }
        Ok(!patterns.is_empty())
    }

    /// Resolve `[monorepo].config_roots`.
    ///
    /// `None` matches any existing directory and is used for lockfile migration
    /// and routing. `Some(filenames)` requires a recognized config or idiomatic
    /// version file and is used for full monorepo union/task loading.
    pub(crate) fn monorepo_config_root_dirs(
        &self,
        filenames: Option<&[String]>,
    ) -> Result<Vec<PathBuf>> {
        monorepo_config_root_dirs_for(&self.config_files, filenames)
    }

    /// The config of the monorepo root and of each of `[monorepo].config_roots`,
    /// seen from there: its config files, vars, env, dotenv files and aliases.
    /// Unlike [`Self::monorepo_union`], a request stays with the directory
    /// that sees it. The result does not depend on which directory of the
    /// monorepo mise runs in.
    pub async fn monorepo_config_hierarchies(&self) -> Result<Vec<Arc<Self>>> {
        self.monorepo_hierarchies(false).await
    }

    /// During install use the same root view as monorepo_install_union.
    /// A child can supply a required variable missing from the root alone.
    /// Keep child views and all lock and edit operations strict.
    pub(crate) async fn monorepo_hierarchies(
        &self,
        best_effort_root: bool,
    ) -> Result<Vec<Arc<Self>>> {
        let idiomatic_filenames = load_idiomatic_filenames().await;
        // Every declared directory, whatever files it holds: which idiomatic
        // version files count is up to each directory's own settings.
        let roots = self.monorepo_config_root_dirs(None)?;
        let mut hierarchies = vec![];
        let root = self.monorepo_root();
        for dir in root.iter().cloned().chain(roots).unique() {
            let config_files = load_config_hierarchy(&dir, &idiomatic_filenames).await?;
            let best_effort = best_effort_root && root.as_ref() == Some(&dir);
            hierarchies.push(self.seen_from(&dir, config_files, best_effort).await?);
        }
        Ok(hierarchies)
    }

    /// The directories whose tools [`Self::monorepo_install_union`] installs: the
    /// monorepo root and each of `[monorepo].config_roots`, and the project mise
    /// runs in where that is another one.
    pub(crate) fn monorepo_project_dirs(&self) -> Result<Vec<PathBuf>> {
        let roots = self.monorepo_config_root_dirs(None)?;
        Ok(self
            .monorepo_root()
            .into_iter()
            .chain(roots)
            .chain(self.project_root.clone())
            .unique()
            .collect())
    }

    /// The config as mise run in `dir`, a project of the monorepo, sees it, but
    /// without the tools named on this command line, which are no project's
    /// choice. A var or env that does not resolve is left out. Which tools are
    /// left out goes by the current settings: see `settings::ActingSettings`. To
    /// look its tools up afterwards, have it [act](ActingConfig) again.
    pub(crate) async fn monorepo_project(&self, dir: &Path) -> Result<Arc<Self>> {
        backend::load_tools().await?;
        let idiomatic_filenames = load_idiomatic_filenames().await;
        let config_files = load_config_hierarchy(dir, &idiomatic_filenames).await?;
        let config = self.seen_from(dir, config_files, true).await?;
        let _acting = ActingConfig::new(&config).await?;
        let requests = ToolRequestSetBuilder::new()
            .without_runtime_args()
            .build(&config)
            .await?;
        // Kept, so that nothing asking this config builds them with the arguments.
        let _ = config.tool_request_set.set(requests);
        Ok(config)
    }

    /// The requests of [`Self::monorepo_union`], with the backends installing uses.
    pub async fn monorepo_union_tool_request_set(self: &Arc<Self>) -> Result<ToolRequestSet> {
        let mut union = self.monorepo_union_to_settle().await?;
        union
            .settle_backends(
                self,
                &SettleOptions {
                    resolve: ResolveOptions::without_lockfile_warnings(),
                    ..Default::default()
                },
                &mut [],
            )
            .await?;
        Ok(union.installs(self))
    }

    /// Loads the union plus the monorepo root directory's own effective
    /// requests, for lockfile maintenance of the shared root lockfile.
    ///
    /// `monorepo_union` merges the root's configs underneath each declared
    /// config root, so a sibling's request for a short shadows the monorepo
    /// root's own request for it. Treating the union as the set of live
    /// requests for the root lockfile would then drop the root's request:
    /// `mise lock --upgrade` migrated a v0 monorepo lockfile without binding
    /// the root's request and pruned its locked version.
    pub async fn monorepo_lockfile_union(self: &Arc<Self>) -> Result<MonorepoUnion> {
        self.monorepo_union_with_root_toolset(RootToolset::Invocation)
            .await
    }

    pub async fn monorepo_union(self: &Arc<Self>) -> Result<MonorepoUnion> {
        self.monorepo_union_with_root_toolset(RootToolset::Omit)
            .await
    }

    /// [`Self::monorepo_union`], for [`MonorepoUnion::settle_backends`] to give the same
    /// backends as those of [`Self::monorepo_install_union`].
    pub async fn monorepo_union_to_settle(self: &Arc<Self>) -> Result<MonorepoUnion> {
        self.monorepo_union_with_root_toolset(RootToolset::Beside)
            .await
    }

    /// Like [`Self::monorepo_union`], plus the monorepo root directory's own
    /// requests, so installing everything does not need `"."` in
    /// `config_roots`. A request a config root overrides is still included.
    pub async fn monorepo_install_union(self: &Arc<Self>) -> Result<MonorepoUnion> {
        self.monorepo_union_with_root_toolset(RootToolset::FromRoot)
            .await
    }

    async fn monorepo_union_with_root_toolset(
        self: &Arc<Self>,
        root_toolset: RootToolset,
    ) -> Result<MonorepoUnion> {
        let idiomatic_filenames = load_idiomatic_filenames().await;
        let config_filenames = idiomatic_filenames
            .keys()
            .chain(DEFAULT_CONFIG_FILENAMES.iter())
            .cloned()
            .collect_vec();
        let roots = self.monorepo_config_root_dirs_with_filenames(&config_filenames)?;
        let mut config_files = self.config_files.clone();
        let mut base_config_files = self.config_files.clone();
        base_config_files.retain(|path, _| {
            is_global_config(path) || !roots.iter().any(|root| path.starts_with(root))
        });

        let current_roots = roots
            .iter()
            .filter(|root| dirs::CWD.as_ref().is_some_and(|cwd| cwd.starts_with(root)))
            .cloned()
            .collect_vec();

        let mut union = ToolRequestSet::new();
        let mut root_requests = ToolRequestSet::new();
        let mut unique = match root_toolset {
            RootToolset::FromRoot | RootToolset::Beside => UniqueRequests::by_lockfile(self),
            RootToolset::Omit | RootToolset::Invocation => UniqueRequests::default(),
        };
        // The union is not ordered by precedence (declared roots are appended
        // after global config), so `[plugins]` is merged one hierarchy at a
        // time: what a root adds replaces what this config already has.
        let mut repo_urls = self.repo_urls.clone();
        let mut projects = vec![];
        for root in roots {
            let root_config_files = load_config_hierarchy(&root, &idiomatic_filenames).await?;
            let mut added = ConfigMap::default();
            for (path, cf) in root_config_files.clone() {
                if !config_files.contains_key(&path) {
                    added.insert(path.clone(), cf.clone());
                    config_files.insert(path, cf);
                }
            }
            overlay_plugins(&mut repo_urls, load_plugins(&added)?);

            let project = project_tools(self, root, &root_config_files)?;
            projects.push(Arc::clone(&project));
            let root_trs = ToolRequestSetBuilder::new()
                .with_config_files(root_config_files)
                .for_project(project)
                .without_runtime_args()
                .build(self)
                .await?;
            extend_monorepo_tool_request_set(&mut union, &root_trs, &mut unique);
        }

        if root_toolset != RootToolset::Omit {
            // Each declared root overlays base_config_files, so its request
            // for a short can shadow the monorepo root's own request. Lockfile
            // maintenance needs the root directory as an additional effective
            // hierarchy so its requests stay live. Load it from the root
            // itself so the result does not depend on where mise runs.
            let (root_cfg, root_config_files) = match (root_toolset, self.monorepo_root()) {
                (RootToolset::FromRoot | RootToolset::Beside, Some(root)) => {
                    let files = load_config_hierarchy(&root, &idiomatic_filenames).await?;
                    // Rendered with the root's own vars and env, not the
                    // current project's.
                    // Best effort: a root var or env that does not resolve here
                    // must not stop installing a tool that only a child uses.
                    let cfg = self.seen_from(&root, files.clone(), true).await?;
                    (cfg, files)
                }
                _ => (self.clone(), base_config_files),
            };
            let beside = root_toolset == RootToolset::Beside;
            for (path, cf) in root_config_files.iter().filter(|_| !beside) {
                config_files
                    .entry(path.clone())
                    .or_insert_with(|| cf.clone());
            }
            let project = project_tools(
                self,
                self.monorepo_root().unwrap_or_default(),
                &root_config_files,
            )?;
            projects.push(Arc::clone(&project));
            let root_trs = ToolRequestSetBuilder::new()
                .with_config_files(root_config_files)
                .for_project(project)
                .without_runtime_args()
                .build(&root_cfg)
                .await?;
            let into = if beside {
                &mut root_requests
            } else {
                &mut union
            };
            extend_monorepo_tool_request_set(into, &root_trs, &mut unique);
        }

        // No config root replaces an entry of a global override file, or of the
        // config root mise runs in.
        let closest: ConfigMap = self
            .config_files
            .iter()
            .filter(|(path, _)| {
                is_override_config(path) || current_roots.iter().any(|root| path.starts_with(root))
            })
            .map(|(path, cf)| (path.clone(), cf.clone()))
            .collect();
        overlay_plugins(&mut repo_urls, load_plugins(&closest)?);

        union.unknown_tools = union.unknown_tools.into_iter().unique().collect();
        Ok(MonorepoUnion {
            config_files,
            tool_request_set: union,
            repo_urls,
            projects,
            root_requests,
            unsettled: None,
            unsettled_tasks: vec![],
            settled: Default::default(),
        })
    }
}

/// Where a union takes the monorepo root directory's own requests from.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RootToolset {
    /// Not at all: only the declared config roots.
    Omit,
    /// The configs loaded for the current directory, which lockfile
    /// maintenance relies on.
    Invocation,
    /// The monorepo root's own hierarchy, independent of the current directory.
    FromRoot,
    /// As `FromRoot`, but in [`MonorepoUnion::root_requests`].
    Beside,
}

pub struct MonorepoUnion {
    pub config_files: ConfigMap,
    /// What the projects ask for. In a union for installing, projects that ask for the
    /// same thing each have a request here if they have different lockfiles to record it
    /// in; [`Self::installs`] has it once.
    pub tool_request_set: ToolRequestSet,
    pub repo_urls: HashMap<String, String>,
    /// The aliases and plugins of each project whose requests these are.
    projects: Vec<Arc<ProjectTools>>,
    /// The root directory's own requests, where `tool_request_set` leaves them out:
    /// installing everything includes them, so they take part in settling.
    root_requests: ToolRequestSet,
    /// The requests as the projects make them, once [`Self::settle_backends`] changed
    /// `tool_request_set`.
    unsettled: Option<ToolRequestSet>,
    /// The same for the tools of tasks.
    unsettled_tasks: Vec<ToolRequest>,
    settled: backends::Settled,
}

/// What the project in `root`, whose hierarchy is `config_files`, says its tool names are.
fn project_tools(
    config: &Config,
    root: PathBuf,
    config_files: &ConfigMap,
) -> Result<Arc<ProjectTools>> {
    let aliases = load_aliases(config_files)?.into_iter().collect();
    let plugins = load_plugins(config_files)?;
    let config = config.with_config_files(config_files.clone());
    Ok(Arc::new(ProjectTools::new(
        root,
        aliases,
        plugins,
        Arc::new(move |short, version| {
            lockfile::get_locked_backend_for_version(&config, short, version)
        }),
    )))
}

/// `dir`'s full hierarchy (ancestors up to the filesystem ceiling, then global
/// and system config), as if mise ran there. Siblings are never ancestors, so
/// their overrides cannot leak.
async fn load_config_hierarchy(
    dir: &Path,
    idiomatic_filenames: &BTreeMap<String, Vec<String>>,
) -> Result<ConfigMap> {
    let dir_idiomatic_filenames = idiomatic_filenames_for_root(dir, idiomatic_filenames).await?;
    let dir_config_filenames = dir_idiomatic_filenames
        .keys()
        .chain(DEFAULT_CONFIG_FILENAMES.iter())
        .cloned()
        .collect_vec();
    let paths = load_config_paths_from(dir, &dir_config_filenames, false);
    load_config_files_from_paths(&paths, &dir_idiomatic_filenames).await
}

fn extend_monorepo_tool_request_set(
    union: &mut ToolRequestSet,
    requests: &ToolRequestSet,
    unique: &mut UniqueRequests,
) {
    union
        .unknown_tools
        .extend(requests.unknown_tools.iter().cloned());
    for (_ba, tool_requests, source) in requests.iter() {
        for request in tool_requests {
            let existing = union.tools.get(request.ba());
            if unique.is_new(existing.map_or(&[], Vec::as_slice), request) {
                union.add_version(request.clone(), source);
            }
        }
    }
}

/// Tells which requests a set of them has already.
#[derive(Default)]
struct UniqueRequests<'a> {
    /// Set where requests for the same install are kept apart when they are recorded in
    /// different lockfiles.
    config: Option<&'a Config>,
    lockfiles: HashMap<ToolSource, Option<PathBuf>>,
}

impl<'a> UniqueRequests<'a> {
    fn by_lockfile(config: &'a Config) -> Self {
        Self {
            config: Some(config),
            ..Default::default()
        }
    }

    fn is_new(&mut self, existing: &[ToolRequest], request: &ToolRequest) -> bool {
        let lockfile = self.lockfile_of(request.source());
        !existing.iter().any(|other| {
            self.lockfile_of(other.source()) == lockfile && same_install(other, request)
        })
    }

    fn lockfile_of(&mut self, source: &ToolSource) -> Option<PathBuf> {
        let config = self.config?;
        if let Some(lockfile) = self.lockfiles.get(source) {
            return lockfile.clone();
        }
        let lockfile = lockfile_of(config, source);
        self.lockfiles.insert(source.clone(), lockfile.clone());
        lockfile
    }
}

/// The lockfile that the tools of `source` are written to, if one is in use.
fn lockfile_of(config: &Config, source: &ToolSource) -> Option<PathBuf> {
    if !Settings::get().lockfile_enabled() {
        return None;
    }
    let (path, _) = lockfile::lockfile_path_for_tool_source(config, source)?;
    (config.lockfile_creation_enabled() || lockfile::lockfile_exists(&path)).then_some(path)
}

/// Whether two projects ask for the same thing by the same tool name.
fn same_install(a: &ToolRequest, b: &ToolRequest) -> bool {
    same_tool(a, b) && (!other_project(a, b) || a.ba().os_limit() == b.ba().os_limit())
}

/// [`same_install`] for what is installed on this platform: how the OS limits of two
/// projects differ elsewhere does not matter.
fn same_install_here(a: &ToolRequest, b: &ToolRequest) -> bool {
    same_tool(a, b) && a.ba().is_os_supported() == b.ba().is_os_supported()
}

fn same_tool(a: &ToolRequest, b: &ToolRequest) -> bool {
    a.ba() == b.ba()
        && a.version() == b.version()
        && a.options() == b.options()
        && (!other_project(a, b) || a.ba().full() == b.ba().full())
}

fn other_project(a: &ToolRequest, b: &ToolRequest) -> bool {
    [a, b]
        .iter()
        .any(|request| request.ba().project().is_some())
}

const MONOREPO_LOCKFILE_WARN_AT: &str = "2026.12.0";

const MONOREPO_LOCKFILE_DEFAULT_AT: &str = "2027.6.0";

pub(super) fn find_monorepo_root(config_files: &ConfigMap) -> Option<PathBuf> {
    find_monorepo_config(config_files).map(|config| config.root)
}

#[derive(Clone)]
pub(super) struct ResolvedMonorepoConfig {
    pub(super) root: PathBuf,
    pub(super) root_config: Arc<dyn ConfigFile>,
    pub(super) monorepo_source: Arc<dyn ConfigFile>,
    pub(super) monorepo: MonorepoConfig,
    pub(super) task_defaults: IndexMap<String, SourcedTaskTemplate>,
}

/// Find the nearest directory whose effective layered config has `monorepo_root = true`.
///
/// `ConfigMap` is ordered nearest-first — [`load_config_paths`] builds it from
/// [`file::all_dirs`], which walks from the cwd upward. Within one directory,
/// `configs_at_root` returns config layers from highest to lowest precedence, so an
/// environment overlay can override `monorepo_root` without becoming a separate root.
/// This preserves nearest-root behavior for nested monorepos while resolving sibling
/// overlays as one logical root configuration.
fn monorepo_lockfile_root_for(config_files: &ConfigMap) -> Option<PathBuf> {
    let config = find_monorepo_config(config_files)?;
    let setting = config.monorepo.lockfile;
    if !monorepo_lockfile_enabled_for_version(&version::V, setting) {
        return None;
    }
    let monorepo_root = config.root;
    // An explicit opt-in always routes descendant configs to the root
    // lockfile, even when config_roots cannot be resolved. Avoid expanding
    // config_roots here because this method is called for every tool during
    // lockfile resolution, including on every shim invocation. Commands
    // that migrate legacy lockfiles validate config_roots separately.
    if setting == Some(true) {
        return Some(monorepo_root);
    }

    match monorepo_config_root_dirs_for(config_files, None) {
        Ok(config_roots) if !config_roots.is_empty() => Some(monorepo_root),
        Ok(_) | Err(_) => None,
    }
}

pub(super) static MONOREPO_LOCKFILE_DIRS: Lazy<Mutex<HashMap<PathBuf, PathBuf>>> =
    Lazy::new(Default::default);

/// The directory holding the shared lockfile of the monorepo rooted at `root`:
/// the `.config/` directory when the root's own base config lives in
/// `.config/mise.toml`, otherwise the root itself. It depends only on the files in `root`,
/// not on which config views are loaded, so every lookup agrees.
pub fn monorepo_lockfile_dir(root: &Path) -> PathBuf {
    if let Some(dir) = MONOREPO_LOCKFILE_DIRS.lock().unwrap().get(root) {
        return dir.clone();
    }
    let base_configs = config_paths_in_dir(root)
        .into_iter()
        .filter(|path| {
            path.extension().is_some_and(|ext| ext == "toml")
                && !lockfile::is_local_config(path)
                && lockfile::extract_env_from_config_path(path).is_none()
                && !is_conf_d_folder_file(path)
                // A config discovery ignores never loads, so it does not place the lockfile.
                && !config_path_is_ignored(path, false)
        })
        .collect_vec();
    // Prefer the base config that declares the root (read statically, nothing
    // evaluated); otherwise the first base config.
    let declares_root = |path: &PathBuf| {
        file::read_config_to_string(path)
            .ok()
            .and_then(|body| MiseToml::for_monorepo_inspection(&body, path).ok())
            .is_some_and(|cf| cf.monorepo_root() == Some(true))
    };
    let dir = base_configs
        .iter()
        .find(|path| declares_root(path))
        .or(base_configs.first())
        // Only `.config/` moves the shared lockfile; `mise/` and `.mise/` roots
        // keep it at the root as before.
        .filter(|path| path.parent().is_some_and(|dir| dir.ends_with(".config")))
        .and_then(|path| {
            let (lockfile, _) = lockfile::lockfile_path_for_config(path, None);
            lockfile.parent().map(Path::to_path_buf)
        })
        .unwrap_or_else(|| root.to_path_buf());
    MONOREPO_LOCKFILE_DIRS
        .lock()
        .unwrap()
        .insert(root.to_path_buf(), dir.clone());
    dir
}

static MONOREPO_LOCKFILE_ROOT_FROM_DIR: Lazy<Mutex<HashMap<PathBuf, Option<PathBuf>>>> =
    Lazy::new(Default::default);

/// The monorepo lockfile root that applies to `dir`, from the project configs
/// in it and its ancestors rather than from the current directory's config.
/// A tool stub uses this so its lockfile does not depend on where it is run.
pub(crate) fn monorepo_lockfile_root_from_dir(dir: &Path) -> Option<PathBuf> {
    if let Some(root) = MONOREPO_LOCKFILE_ROOT_FROM_DIR.lock().unwrap().get(dir) {
        return root.clone();
    }
    let root = monorepo_lockfile_root_for(&declaring_configs_from_dir(dir));
    MONOREPO_LOCKFILE_ROOT_FROM_DIR
        .lock()
        .unwrap()
        .insert(dir.to_path_buf(), root.clone());
    root
}

/// The directories whose configs share the monorepo lockfile that applies to
/// `dir`: the root and each of `[monorepo].config_roots`. None outside one.
pub(crate) fn monorepo_lockfile_sharing_dirs(dir: &Path) -> Vec<PathBuf> {
    let config_files = declaring_configs_from_dir(dir);
    let Some(root) = monorepo_lockfile_root_for(&config_files) else {
        return vec![];
    };
    std::iter::once(root)
        .chain(monorepo_config_root_dirs_for(&config_files, None).unwrap_or_default())
        .collect()
}

/// The project configs in `dir` and its ancestors that can declare a monorepo
/// root, read without evaluating anything.
fn declaring_configs_from_dir(dir: &Path) -> ConfigMap {
    let paranoid = Settings::try_get().is_ok_and(|settings| settings.paranoid.config());
    let mut config_files = ConfigMap::new();
    for ancestor in all_dirs_from(dir).unwrap_or_default() {
        for path in config_paths_in_dir(&ancestor) {
            // The same committed layers the stub's lockfile is chosen from. A config that
            // discovery ignores (`ignored_config_paths`, or `mise trust --ignore` unless
            // `trusted_config_paths` names it) never loads, so it declares no root either.
            if path.extension().is_none_or(|ext| ext != "toml")
                || lockfile::is_local_config(&path)
                || lockfile::extract_env_from_config_path(&path).is_some()
                || is_global_config(&path)
                || config_path_is_ignored(&path, false)
                || (paranoid && !config_file::is_path_trusted(&path))
            {
                continue;
            }
            // Only the static monorepo declarations are read, so the config
            // is decoded without a trust check: nothing in it is evaluated,
            // and a stub run must not prompt for or record trust. An
            // unreadable config just cannot declare a root.
            let Ok(body) = file::read_config_to_string(&path) else {
                continue;
            };
            if let Ok(cf) = MiseToml::for_monorepo_inspection(&body, &path) {
                config_files.insert(path, Arc::new(cf));
            }
        }
    }
    config_files
}

/// The workspace projects of the monorepo `config_files` are in, as the workspace providers
/// discover them, with the root config's project overrides applied.
pub(super) fn discover_workspace_project_graph(
    config_files: &ConfigMap,
) -> Result<crate::task::workspace::WorkspaceProjectGraph> {
    let monorepo_config = find_monorepo_config(config_files)
        .ok_or_else(|| eyre!("no config file in scope sets monorepo_root = true"))?;
    let monorepo_root = monorepo_config.root;
    let overrides = monorepo_config.monorepo.projects;
    let cargo = crate::task::workspace::cargo::CargoWorkspaceProvider;
    let go = crate::task::workspace::go::GoWorkspaceProvider;
    let gradle = crate::task::workspace::gradle::GradleWorkspaceProvider;
    let node = if Settings::get().task.auto_infer.contains("node") {
        // A repository can want its package scripts as tasks without declaring a
        // Node workspace, so its config roots stand in for the member list.
        let dirs = match &monorepo_config.monorepo.config_roots {
            Some(patterns) => expand_config_root_dirs(&monorepo_root, patterns, None)?
                .iter()
                .filter_map(|dir| dir.strip_prefix(&monorepo_root).ok())
                .map(Path::to_path_buf)
                .collect(),
            None => Vec::new(),
        };
        crate::task::workspace::node::NodeWorkspaceProvider::with_standalone_packages(dirs)
    } else {
        crate::task::workspace::node::NodeWorkspaceProvider::default()
    };
    let uv = crate::task::workspace::uv::UvWorkspaceProvider;

    crate::task::workspace::WorkspaceProjectGraph::discover_all_with_overrides_lenient(
        &[&cargo, &go, &gradle, &node, &uv],
        &monorepo_root,
        &overrides,
    )
}

pub(super) fn find_monorepo_config(config_files: &ConfigMap) -> Option<ResolvedMonorepoConfig> {
    config_files
        .values()
        .filter_map(|cf| cf.project_root())
        .unique()
        .find_map(|root| resolve_monorepo_config_at_root(&root, config_files))
}

pub(super) fn expand_monorepo_path_alias(path: &str, aliases: &BTreeMap<String, String>) -> String {
    let (first, rest) = path.split_once('/').unwrap_or((path, ""));
    match aliases.get(first) {
        Some(target) if rest.is_empty() => target.clone(),
        Some(target) => format!("{target}/{rest}"),
        None => path.to_string(),
    }
}

pub(super) fn resolve_monorepo_config_at_root(
    root: &Path,
    config_files: &ConfigMap,
) -> Option<ResolvedMonorepoConfig> {
    let configs = configs_at_root(root, config_files);
    let (root_config, enabled) = configs
        .iter()
        .find_map(|cf| cf.monorepo_root().map(|enabled| ((*cf).clone(), enabled)))?;
    if !enabled {
        return None;
    }

    let mut monorepo = MonorepoConfig::default();
    let mut monorepo_source = root_config.clone();
    let mut task_defaults = IndexMap::new();
    for cf in configs.into_iter().rev() {
        let Some(layer) = cf.monorepo() else {
            continue;
        };
        monorepo_source = cf.clone();
        if layer.config_roots.is_some() {
            monorepo.config_roots.clone_from(&layer.config_roots);
        }
        monorepo.path_aliases.extend(layer.path_aliases.clone());
        if layer.lockfile.is_some() {
            monorepo.lockfile = layer.lockfile;
        }
        if layer.affected_ignore.is_some() {
            monorepo.affected_ignore.clone_from(&layer.affected_ignore);
        }
        monorepo.projects.extend(layer.projects.clone());
        monorepo.task_defaults.extend(layer.task_defaults.clone());
        task_defaults.extend(layer.task_defaults.iter().map(|(name, template)| {
            (
                name.clone(),
                SourcedTaskTemplate {
                    template: template.clone(),
                    source: cf.get_path().to_path_buf(),
                },
            )
        }));
    }

    Some(ResolvedMonorepoConfig {
        root: root.to_path_buf(),
        root_config,
        monorepo_source,
        monorepo,
        task_defaults,
    })
}

/// Default for monorepo lockfile routing when `[monorepo].lockfile` is unset.
/// Keep legacy colocated lockfiles until the scheduled default flip.
fn monorepo_lockfile_default_for_version(version: &versions::Versioning) -> bool {
    *version >= versions::Versioning::new(MONOREPO_LOCKFILE_DEFAULT_AT).unwrap()
}

fn monorepo_lockfile_enabled_for_version(
    version: &versions::Versioning,
    setting: Option<bool>,
) -> bool {
    setting.unwrap_or_else(|| monorepo_lockfile_default_for_version(version))
}

/// Whether to emit the phase-2 monorepo lockfile rollout warning. Pure for unit testing.
/// Warns only when the user has not explicitly chosen `lockfile = true` or `false`
/// and the mise version is in the warning window before the default flip.
fn should_warn_monorepo_lockfile_default(
    version: &versions::Versioning,
    setting: Option<bool>,
    lockfile_enabled: bool,
    monorepo_lockfiles_exist: bool,
) -> bool {
    setting.is_none()
        && lockfile_enabled
        && monorepo_lockfiles_exist
        && *version >= versions::Versioning::new(MONOREPO_LOCKFILE_WARN_AT).unwrap()
        && !monorepo_lockfile_default_for_version(version)
}

pub(super) fn warn_if_monorepo_lockfile_default_changes(config: &Config) {
    // Dead code once the default flips on: unset configs use the new behavior,
    // so this warning path should be removed when the rollout completes.
    debug_assert!(
        !monorepo_lockfile_default_for_version(&version::V),
        "monorepo lockfiles are now default-on; remove warn_if_monorepo_lockfile_default_changes() and should_warn_monorepo_lockfile_default()"
    );
    let Some(monorepo_config) = find_monorepo_config(&config.config_files) else {
        return;
    };
    let setting = monorepo_config.monorepo.lockfile;
    if !should_warn_monorepo_lockfile_default(
        &version::V,
        setting,
        Settings::get().lockfile_enabled(),
        monorepo_lockfiles_exist(config, &monorepo_config),
    ) {
        return;
    }

    warn_once!(
        "Monorepo lockfiles will default to a single root lockfile starting in mise {MONOREPO_LOCKFILE_DEFAULT_AT}. \
        Set `[monorepo] lockfile = true` in {} to opt in now, or `lockfile = false` to keep per-subproject lockfiles and silence this warning.",
        display_path(monorepo_config.monorepo_source.get_path())
    );
}

fn monorepo_lockfiles_exist(config: &Config, monorepo_config: &ResolvedMonorepoConfig) -> bool {
    let monorepo_root = &monorepo_config.root;
    let mut lockfile_paths = IndexSet::new();

    for (config_path, cf) in &config.config_files {
        if !config_path.starts_with(monorepo_root) || !cf.source().is_mise_toml() {
            continue;
        }
        lockfile_paths.insert(lockfile::lockfile_path_for_config(config_path, None).0);
        lockfile_paths.insert(
            lockfile::lockfile_path_for_config(config_path, Some(monorepo_root.as_path())).0,
        );
    }

    if let Some(patterns) = &monorepo_config.monorepo.config_roots
        && let Ok(config_roots) = expand_config_root_dirs(monorepo_root, patterns, None)
    {
        for config_root in config_roots {
            for lockfile_path in lockfile::lockfile_variant_paths_in_dir(&config_root) {
                lockfile_paths.insert(lockfile_path);
            }
            for config_path in config_paths_in_dir(&config_root) {
                lockfile_paths.insert(lockfile::lockfile_path_for_config(&config_path, None).0);
                lockfile_paths.insert(
                    lockfile::lockfile_path_for_config(&config_path, Some(monorepo_root.as_path()))
                        .0,
                );
            }
        }
    }

    lockfile_paths
        .iter()
        .any(|path| lockfile::lockfile_exists(path))
}

/// Monorepo roots that enclose the selected one.
///
/// This happens when a git worktree is checked out inside the main checkout
/// (`<repo>/.worktrees/<name>`) and both configs set `monorepo_root = true`:
/// [`find_monorepo_config`] selects the nested root, but the enclosing one is still
/// an ancestor config.
pub(super) fn enclosing_monorepo_roots(
    config_files: &ConfigMap,
    selected_root: &Path,
) -> Vec<PathBuf> {
    config_files
        .values()
        .filter_map(|cf| cf.project_root())
        .unique()
        .filter_map(|root| resolve_monorepo_config_at_root(&root, config_files).map(|c| c.root))
        .filter(|root| {
            !file::same_file(root, selected_root)
                && file::path_starts_with_resolved(selected_root, root)
        })
        .collect()
}

/// Whether a directory's tasks belong to an enclosing monorepo rather than the
/// selected one.
///
/// Such tasks are a *different* monorepo's task set, not a parent namespace of the
/// selected root, so loading them would put them outside the selected root's `//`
/// namespace — e.g. `build` next to `//:build` from another checkout of the same repo.
/// Directories above the enclosing root (`$HOME`, global config) are unaffected and
/// keep inheriting normally.
///
/// Prefix checks go through [`file::path_starts_with_resolved`] because `dir` comes from the
/// cwd walk while the roots come from a config's `project_root`, and those can be
/// different symlink spellings of the same path (e.g. Fedora Atomic's `/home` ->
/// `/var/home`) when a task's config hierarchy was loaded from another directory.
/// The empty-`enclosing_roots` early return keeps the non-nested case — every monorepo
/// that isn't checked out inside another one — free of the resolved fallback's syscalls.
pub(super) fn dir_is_in_enclosing_monorepo(
    dir: &Path,
    selected_root: &Path,
    enclosing_roots: &[PathBuf],
) -> bool {
    if enclosing_roots.is_empty() {
        return false;
    }
    enclosing_roots
        .iter()
        .any(|enclosing| file::path_starts_with_resolved(dir, enclosing))
        && !file::path_starts_with_resolved(dir, selected_root)
}

#[cfg(all(test, unix))]
mod tests;
