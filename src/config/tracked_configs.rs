use super::settings::{Settings, SettingsExt};
use crate::args::{BackendArg, split_bracketed_opts};
use crate::config::config_file::ConfigFile;
use crate::config::config_file::mise_toml::Tasks;
use crate::config::tracking::Tracker;
use crate::file::display_path;
use crate::task::{Task, TaskToolValueExt};
use crate::toolset::ToolSource;
use crate::{backend, file};
use indexmap::IndexMap;
use itertools::Itertools;
use jdx_err::Result;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::LazyLock as Lazy;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::discovery::config_path_is_ignored;
use super::filenames::DEFAULT_CONFIG_FILENAMES;
use super::global_config::is_global_config;
use super::monorepo::{discover_workspace_project_graph, find_monorepo_config};
use super::tasks::definitions::{
    SourcedTaskTemplate, TaskDefinitions, WorkspaceTaskDefaults, apply_named_template,
    apply_workspace_task_default, workspace_task_defaults,
};
use super::tasks::include_glob::expand_bounded_task_include;
use super::tasks::includes::{
    collect_task_files_within, is_mise_config_file_in_task_include, is_remote_task_include,
    is_task_path_excluded, resolve_task_excludes, task_excludes_for_dir,
    task_includes_and_bounds_for_dir,
};
use super::tasks::trust::{
    note_remote_include_skipped, safe_mode_task_include_bounds, skip_task_file_outside,
};
use super::{Config, ConfigMap, config_file, remote_include, settings, tracked_warn, tracking};

impl Config {
    pub async fn get_tracked_config_files(&self) -> Result<ConfigMap> {
        Ok(self.get_tracked_config_files_and_unread().await?.files)
    }

    /// The tracked configs, and the ones this process could not read. See
    /// [`TrackedConfigFiles::unread`].
    pub async fn get_tracked_config_files_and_unread(&self) -> Result<TrackedConfigFiles> {
        config_file::with_global_ignored_config_paths(self.load_tracked_config_files(true)).await
    }

    /// Like [`Self::get_tracked_config_files_and_unread`], for a command that is not about
    /// other projects: problems in their configs are only logged at debug level. A later
    /// scan in this process that does report them still does.
    pub async fn get_tracked_config_files_quietly(&self) -> Result<TrackedConfigFiles> {
        let load = self.load_tracked_config_files(false);
        let (tracked, _) =
            with_quiet_tracked_config_errors(config_file::with_global_ignored_config_paths(load))
                .await;
        tracked
    }

    async fn load_tracked_config_files(&self, report: bool) -> Result<TrackedConfigFiles> {
        let mut config_files: ConfigMap = ConfigMap::default();
        let mut unread = IndexMap::new();
        let mut idiomatic_settings_by_root =
            BTreeMap::<PathBuf, settings::IdiomaticVersionFileSettings>::new();
        let require_trust_before_detection =
            Settings::get().paranoid.config() && !Settings::safe_mode();
        // A file that is gone needs nothing kept for it. One that cannot be looked up is
        // not known to be gone.
        let mut skip_unread = |path: &PathBuf, why: ReadProblem| {
            if path.exists() || tracking::is_unreadable(path) {
                unread.insert(path.clone(), why);
            }
        };
        for path in Tracker::list_all()?.into_iter() {
            if config_path_is_ignored(&path, false) {
                debug!("skipping ignored tracked config: {}", display_path(&path));
                continue;
            }
            // Paranoid mode must not inspect an untrusted owner's settings before
            // classification. Safe mode intentionally loads configs inertly without trust.
            if require_trust_before_detection
                && !is_global_config(&path)
                && !config_file::is_path_trusted(&path)
            {
                debug!("skipping untrusted tracked config: {}", display_path(&path));
                skip_unread(&path, ReadProblem::Untrusted);
                continue;
            }
            // A tracked file keeps its original type even when the current
            // command overrides the tool-versions filenames, so a plain
            // `.tool-versions` is never reported as unknown.
            let detected = config_file::detect_config_file_type_by_filename(&path).or_else(|| {
                (path.file_name().and_then(|f| f.to_str()) == Some(".tool-versions"))
                    .then_some(config_file::ConfigFileType::ToolVersions)
            });
            let detection = match detected {
                Some(config_type) => config_file::ConfigFileDetection::Recognized(config_type),
                None => {
                    let config_root = config_file::config_root::config_root(&path);
                    let idiomatic_settings = match idiomatic_settings_by_root.get(&config_root) {
                        Some(settings) => settings.clone(),
                        None => {
                            let settings =
                                settings::IdiomaticVersionFileSettings::resolve_from_foreign_root(
                                    &config_root,
                                    settings::SettingsLoadPolicy::TRUSTED_HIERARCHY,
                                )?;
                            idiomatic_settings_by_root.insert(config_root, settings.clone());
                            settings
                        }
                    };
                    config_file::detect_config_file_with_settings(&path, &idiomatic_settings).await
                }
            };
            // Pre-check trust for config files that require it so tracked
            // config loading (e.g., during `mise upgrade`) never prompts.
            // Plain .tool-versions and idiomatic version files are safe to
            // parse without trust and must still protect their tool versions.
            if config_file::detection_requires_trust(&path, &detection).await
                && !is_global_config(&path)
                && !config_file::is_path_trusted(&path)
            {
                debug!("skipping untrusted tracked config: {}", display_path(&path));
                skip_unread(&path, ReadProblem::Untrusted);
                continue;
            }
            if matches!(
                &detection,
                config_file::ConfigFileDetection::DisabledIdiomatic
            ) {
                debug!(
                    "skipping disabled idiomatic tracked config: {}",
                    display_path(&path)
                );
                continue;
            }
            // A file tracked when it counted as a config (an idiomatic file some
            // enabled tool once claimed) that nothing recognizes now is stale, not broken.
            if matches!(&detection, config_file::ConfigFileDetection::Unknown) {
                debug!(
                    "skipping unrecognized tracked config: {}",
                    display_path(&path)
                );
                continue;
            }
            // A command can read the tracked configs more than once (an upgrade, then
            // the reshim after it), and a file that has not changed parses the same,
            // as long as an idiomatic one is read for the same tools.
            let backends = match &detection {
                config_file::ConfigFileDetection::Recognized(
                    config_file::ConfigFileType::IdiomaticVersion(backends),
                ) => backends.iter().map(|b| b.id().to_string()).collect(),
                _ => vec![],
            };
            let stamp = std::fs::metadata(&path).ok().map(|m| TrackedStamp {
                modified: m.modified().ok(),
                len: m.len(),
                backends,
            });
            let cached = stamp.as_ref().and_then(|stamp| {
                let parsed = TRACKED_PARSES.lock().unwrap();
                parsed
                    .get(&path)
                    .filter(|(at, _)| at == stamp)
                    .map(|(_, parsed)| parsed.clone())
            });
            // The stamp covers the file alone, so a config that merged fragments (or
            // failed to) is read again next time: an edit to a fragment must not go unseen.
            let mut uncacheable = false;
            // Loading the current config has warned about its own files already.
            let report_unknown = report && !self.config_files.contains_key(&path);
            let mut parsed = match cached {
                Some(parsed) => parsed,
                None => match load_reporting(
                    report_unknown,
                    config_file::parse_detected(&path, detection),
                    &mut uncacheable,
                )
                .await
                {
                    // Its `include`d fragments are part of the config, as they are wherever
                    // else the config loads (see `parse_config_file`): a tool only a
                    // fragment declares is still needed.
                    Ok(cf) => match load_reporting(
                        report_unknown,
                        remote_include::apply(cf.clone(), None),
                        &mut uncacheable,
                    )
                    .await
                    {
                        Ok(merged) => {
                            uncacheable |= !merged.included_paths().is_empty();
                            Ok(merged)
                        }
                        // The deferred cleanup may not fetch a fragment, and must not
                        // remove a tool that only the fragment declares.
                        Err(err) if mise_util::network::is_suspended() => return Err(err),
                        // What the fragments declare is unknown, but the file's own tools
                        // are still needed, so it is kept without them.
                        Err(err) => {
                            uncacheable = true;
                            // The include is tried again on every read, the warning is not.
                            if report
                                && REPORTED_INCLUDE_FAILURES
                                    .lock()
                                    .unwrap()
                                    .insert(path.clone())
                            {
                                report_tracked_config_error(&path, &err);
                            } else {
                                debug!("{}", tracked_config_error_message(&path, &err));
                            }
                            skip_unread(&path, ReadProblem::Include);
                            Ok(cf)
                        }
                    },
                    Err(err) => Err(TrackedFailure {
                        message: tracked_config_error_message(&path, &err),
                        reported: false,
                    }),
                },
            };
            match &mut parsed {
                Ok(cf) => {
                    config_files.insert(path.clone(), cf.clone());
                }
                // Reported once per process, however often it is read: warned
                // about, or counted into a quiet scan's summary, which points at
                // `mise prune --dry-run` to name it.
                Err(failure) if failure.reported || !report => {
                    debug!("{}", failure.message);
                    skip_unread(&path, ReadProblem::of_failed_load(&path));
                }
                Err(failure) => {
                    report_tracked_cause("config failed to load", &failure.message);
                    failure.reported = true;
                    skip_unread(&path, ReadProblem::of_failed_load(&path));
                }
            }
            if let Some(stamp) = stamp.filter(|_| !uncacheable) {
                TRACKED_PARSES.lock().unwrap().insert(path, (stamp, parsed));
            }
        }
        // Listed after the configs are read, so one that stops being searchable meanwhile
        // is not missed by both scans. Only the setting applies here. The persisted ignore list
        // counts a path it cannot resolve as ignored, and whether `trusted_config_paths`
        // overrides a recorded ignore cannot be checked for one either.
        for path in Tracker::list_unreadable()? {
            if !config_file::is_config_ignored_via_setting(&path) && !unread.contains_key(&path) {
                unread.insert(path, ReadProblem::Inaccessible);
            }
        }
        Ok(TrackedConfigFiles {
            files: config_files,
            unread,
        })
    }
}

/// The tracked configs by the directories a lookup for a project can reach them from, so a
/// scan of every tracked project reads the few configs at and above each one rather than
/// comparing each project with every tracked config.
pub(crate) struct TrackedProjects<'a> {
    tracked: &'a ConfigMap,
    /// The root of each tracked config, by its position in `tracked`.
    roots: Vec<PathBuf>,
    /// Tracked global configs, which every project sees.
    globals: Vec<usize>,
    by_dir: HashMap<PathBuf, Vec<usize>>,
}

impl<'a> TrackedProjects<'a> {
    pub(crate) fn new(tracked: &'a ConfigMap) -> Self {
        let names = DEFAULT_CONFIG_FILENAMES
            .iter()
            .filter_map(|name| {
                let pattern = glob::Pattern::new(name).ok()?;
                Some((Path::new(name).components().count(), pattern))
            })
            .collect::<Vec<_>>();
        let options = glob::MatchOptions {
            require_literal_separator: true,
            ..Default::default()
        };
        let mut index = Self {
            tracked,
            roots: Vec::with_capacity(tracked.len()),
            globals: vec![],
            by_dir: HashMap::new(),
        };
        for (i, path) in tracked.keys().enumerate() {
            let root = config_file::config_root::config_root(path);
            index.roots.push(root.clone());
            if is_global_config(path) {
                index.globals.push(i);
                continue;
            }
            // A project's layers and cascaded task config come from the configs whose root is
            // its root or above, as given or with symlinks resolved.
            let mut dirs = vec![file::desymlink_path_cached(&root), root];
            // `configs_at_root` finds a config by the directory its file name is joined to.
            let components = path.components().collect::<Vec<_>>();
            for (count, pattern) in &names {
                let Some(split) = components.len().checked_sub(*count).filter(|s| *s > 0) else {
                    continue;
                };
                let name = components[split..].iter().collect::<PathBuf>();
                if pattern.matches_path_with(&name, options) {
                    dirs.push(components[..split].iter().collect());
                }
            }
            for dir in dirs.into_iter().unique() {
                index.by_dir.entry(dir).or_default().push(i);
            }
        }
        index
    }

    /// The tracked configs that the lookups for the project of `cf` can reach, in tracked
    /// order: the global ones, `cf`, and those at and above its root.
    pub(crate) fn around(&self, cf: &Arc<dyn ConfigFile>) -> ConfigMap {
        let dir = config_file::config_root::config_root(cf.get_path());
        let resolved = file::desymlink_path_cached(&dir);
        let mut found = self.globals.iter().copied().collect::<BTreeSet<_>>();
        found.extend(self.tracked.get_index_of(cf.get_path()));
        for ancestor in dir.ancestors().chain(resolved.ancestors()) {
            found.extend(self.by_dir.get(ancestor).into_iter().flatten());
        }
        // The cascade reads the configs at each root it found, which a root reached only with
        // symlinks resolved is not an ancestor of as given.
        let roots = found.iter().map(|&i| &self.roots[i]).collect::<Vec<_>>();
        let at_roots = roots
            .into_iter()
            .flat_map(|root| self.by_dir.get(root).into_iter().flatten())
            .copied()
            .collect::<Vec<_>>();
        found.extend(at_roots);
        found
            .into_iter()
            .filter_map(|i| self.tracked.get_index(i))
            .map(|(path, cf)| (path.clone(), Arc::clone(cf)))
            .collect()
    }
}

/// The configs a project's templates and aliases come from, nearest root last: the global
/// configs as one layer, then the tracked configs under the same roots and the directories above
/// `cf`, never those of the directory prune happens to run in.
fn project_config_layers<'a>(
    config: &'a Arc<Config>,
    tracked: &'a ConfigMap,
    cf: &'a Arc<dyn ConfigFile>,
) -> BTreeMap<(bool, usize), Vec<&'a Arc<dyn ConfigFile>>> {
    let dir = config_file::config_root::config_root(cf.get_path());
    let globals = config
        .config_files
        .values()
        .filter(|other| is_global_config(other.get_path()));
    let mut seen = std::collections::HashSet::new();
    let mut layers: BTreeMap<(bool, usize), Vec<&Arc<dyn ConfigFile>>> = BTreeMap::new();
    for other in globals
        .chain(tracked.values())
        .chain([cf])
        .filter(|other| seen.insert(other.get_path().to_path_buf()))
        .filter(|other| {
            other.get_path() == cf.get_path()
                || is_global_config(other.get_path())
                || dir.starts_with(config_file::config_root::config_root(other.get_path()))
        })
    {
        // Global configs form one layer: their depth says nothing about their precedence.
        let key = if is_global_config(other.get_path()) {
            (false, 0)
        } else {
            (
                true,
                config_file::config_root::config_root(other.get_path())
                    .components()
                    .count(),
            )
        };
        layers.entry(key).or_default().push(other);
    }
    layers
}

/// The backends each `[tool_alias]` of a project stands for, by alias name.
fn project_tool_aliases(
    config: &Arc<Config>,
    layers: &BTreeMap<(bool, usize), Vec<&Arc<dyn ConfigFile>>>,
) -> HashMap<String, Vec<String>> {
    // A task tool can name a `[tool_alias]` of its project, which the config of the directory
    // prune runs from does not have. The aliases come from the same layers as the templates,
    // the project's own config last, and only the backend an alias stands for matters here.
    // Configs that share a root have a precedence only a full load knows, so every backend one
    // of them gives an alias counts, and a nearer layer replaces the candidates of a farther one.
    // In safe mode a project cannot alias a tool that global config declares, as in
    // `load_aliases`.
    let global_tools: BTreeSet<String> = if Settings::safe_mode() {
        config
            .config_files
            .values()
            .filter(|other| is_global_config(other.get_path()))
            .flat_map(|other| other.tool_backends())
            .collect()
    } else {
        BTreeSet::new()
    };
    let mut tool_aliases: HashMap<String, Vec<String>> = HashMap::new();
    for layer in layers.values() {
        let mut named: HashMap<String, Vec<String>> = HashMap::new();
        for other in layer {
            let project = !global_tools.is_empty() && !is_global_config(other.get_path());
            for (name, backend) in other.backend_aliases() {
                if project && global_tools.contains(&name) {
                    continue;
                }
                let candidates = named.entry(name).or_default();
                if !candidates.contains(&backend) {
                    candidates.push(backend);
                }
            }
        }
        tool_aliases.extend(named);
    }
    tool_aliases
}

/// The tools that the tasks of one config file scope to themselves: concrete requests, plus the
/// tools whose version is a template. A template can only be rendered in the context of the
/// project, which a prune run from elsewhere does not have.
///
/// The tasks are the config's inline ones and those its project's task includes add (see
/// [`included_task_definitions`]). Each task is resolved the way `mise run` resolves it, with
/// `extends` templates merged in. A tool that fails to parse is skipped without hiding the
/// others. Without `with_includes`, only the inline tasks count.
pub(crate) fn task_tool_requests(
    config: &Arc<Config>,
    tracked: &ConfigMap,
    cf: &Arc<dyn ConfigFile>,
    workspace_graphs: &mut WorkspaceGraphCache,
    with_includes: bool,
) -> (Vec<crate::toolset::ToolRequest>, Vec<String>) {
    // Templates come from this project: the tracked configs under the same roots and the
    // directories above it, plus the global configs, never from the directory prune happens to
    // run in. A nearer root wins. Configs that share a root have a precedence that only a full
    // load knows, so every one of them counts and the versions of all candidates are kept.
    let dir = config_file::config_root::config_root(cf.get_path());
    let layers = project_config_layers(config, tracked, cf);
    let included = if with_includes {
        included_task_definitions(cf, &dir, tracked)
    } else {
        vec![]
    };
    let tasks = cf
        .tasks()
        .into_iter()
        .map(|task| (task.clone(), cf.get_path().to_path_buf()))
        .chain(included)
        .chain(created_task_tools(&layers))
        .collect::<Vec<_>>();
    // `[monorepo.task_defaults]` of a monorepo root above this project fill in what its tasks
    // leave unset, tools included.
    let workspace_defaults = TaskDefinitions {
        workspace_defaults: if tasks.is_empty() {
            None
        } else {
            let project_configs = layers
                .iter()
                .filter(|((local, _), _)| *local)
                .flat_map(|(_, layer)| layer.iter())
                .map(|other| (other.get_path().to_path_buf(), Arc::clone(other)))
                .collect::<ConfigMap>();
            project_workspace_task_defaults(&project_configs, &dir, workspace_graphs)
        },
        ..Default::default()
    };
    let mut requests = vec![];
    let mut templated = vec![];
    let tool_aliases = project_tool_aliases(config, &layers);
    for (mut task, source) in tasks {
        if task.config_root.is_none() {
            task.config_root = Some(dir.clone());
        }
        let mut candidates = vec![];
        match &task.extends {
            None => candidates.push(task.clone()),
            Some(name) => {
                let layer = layers
                    .values()
                    .rev()
                    .find(|layer| layer.iter().any(|f| f.task_templates().contains_key(name)));
                for other in layer.into_iter().flatten() {
                    let Some(template) = other.task_templates().get(name).cloned() else {
                        continue;
                    };
                    let mut definitions = TaskDefinitions::default();
                    definitions.templates.insert(
                        name.clone(),
                        SourcedTaskTemplate {
                            template,
                            source: other.get_path().to_path_buf(),
                        },
                    );
                    let mut task = task.clone();
                    if apply_named_template(&mut task, &definitions).is_ok() {
                        candidates.push(task);
                    }
                }
                if candidates.is_empty() {
                    tracked_warn!(
                        "task {} in {} extends template {name}, which was not found",
                        task.name,
                        display_path(&source)
                    );
                    candidates.push(task.clone());
                }
            }
        }
        for mut task in candidates {
            apply_workspace_task_default(&mut task, &workspace_defaults);
            for (tool, value) in &task.tools {
                if value.has_template() {
                    templated.push(tool.clone());
                    continue;
                }
                let request = value.to_tool_arg(tool).and_then(|arg| {
                    // The request keeps the name the task uses, which names its install
                    // directory, and takes the backend and options of the alias.
                    match tool_aliases.get(tool) {
                        Some(candidates) => candidates
                            .iter()
                            .map(|full| {
                                let version = arg
                                    .tvr
                                    .as_ref()
                                    .map_or_else(String::new, |tvr| tvr.version());
                                aliased_tool_request(
                                    tool,
                                    full,
                                    arg.ba.explicit_opts(),
                                    &version,
                                    ToolSource::Argument,
                                )
                            })
                            .collect::<Result<Vec<_>>>(),
                        None => Ok(arg.tvr.into_iter().collect()),
                    }
                });
                match request {
                    Ok(tvrs) => requests.extend(tvrs),
                    Err(err) => tracked_warn!(
                        "error loading tool {tool} of task {} in {}: {err:#}",
                        task.name,
                        display_path(&source)
                    ),
                }
            }
        }
    }
    (requests, templated)
}

/// The tools of the tasks that `create = true` in `[monorepo.task_defaults]` of a config in
/// `layers` can add to a config root. They count for that config and for every one below it: a
/// config root may have no config to track, and any config between the two can have the
/// `[tool_alias]` that names the backend.
fn created_task_tools(
    layers: &BTreeMap<(bool, usize), Vec<&Arc<dyn ConfigFile>>>,
) -> Vec<(Task, PathBuf)> {
    layers
        .iter()
        .filter(|((local, _), _)| *local)
        .flat_map(|(_, layer)| layer)
        .filter_map(|cf| Some((cf, cf.monorepo()?)))
        .flat_map(|(cf, monorepo)| {
            monorepo
                .task_defaults
                .iter()
                .filter(|(_, default)| default.creates_task())
                .map(|(name, default)| {
                    let task = Task {
                        name: name.clone(),
                        tools: default.template.tools.clone(),
                        ..Default::default()
                    };
                    (task, cf.get_path().to_path_buf())
                })
        })
        .collect()
}

/// The request for the tool `tool` at `version`, routed to the `full` backend that a
/// `[tool_alias]` gives it. The `written` options, those on the task or in `[tools]`, win over
/// those of the alias.
fn aliased_tool_request(
    tool: &str,
    full: &str,
    written: Option<&crate::toolset::ToolVersionOptions>,
    version: &str,
    source: ToolSource,
) -> Result<crate::toolset::ToolRequest> {
    let backend = aliased_backend(tool, full, written, version);
    crate::toolset::ToolRequest::new(Arc::new(backend), version, source)
}

/// A template with no usable snapshot has no version to resolve. Keep the
/// project's candidate backends, just as for concrete tracked requests.
pub(crate) fn templated_backends(
    config: &Arc<Config>,
    tracked: &ConfigMap,
    cf: &Arc<dyn ConfigFile>,
    short: &str,
) -> Vec<BackendArg> {
    let layers = project_config_layers(config, tracked, cf);
    let aliases = project_tool_aliases(config, &layers);
    match aliases.get(short) {
        Some(targets) => targets
            .iter()
            .map(|target| aliased_backend(short, target, None, ""))
            .collect(),
        None => vec![BackendArg::from(short)],
    }
}

fn aliased_backend(
    tool: &str,
    full: &str,
    written: Option<&crate::toolset::ToolVersionOptions>,
    version: &str,
) -> BackendArg {
    // A bare registry name (`llama.cpp`) stands for the backend the registry gives it.
    // It is looked up in the registry itself: `BackendArg::full` would first consult the aliases
    // of the directory prune runs from.
    let (name, inline) = split_bracketed_opts(full).map_or((full, None), |(n, o)| (n, Some(o)));
    let name = backend::unalias_backend(name);
    let target = if name.contains(':') {
        None
    } else {
        crate::registry::REGISTRY.get(name.as_ref()).and_then(|rt| {
            // The backend the registry serves this version with, as for any other request.
            let for_version = (!version.is_empty())
                .then(|| rt.backends_for_version(Some(version)))
                .and_then(|backends| backends.first().cloned());
            for_version.or_else(|| rt.backends_for_version(None).first().cloned())
        })
    };
    let mut backend = BackendArg::new(
        tool.to_string(),
        Some(target.map_or_else(|| name.to_string(), |t| t.to_string())),
    );
    backend.set_tracked_alias(&name);
    let mut options = backend.explicit_opts().cloned().unwrap_or_default();
    if let Some(inline) = inline {
        options.apply_overrides(&crate::toolset::parse_tool_options(inline));
    }
    if let Some(written) = written {
        options.apply_overrides(written);
    }
    if !options.is_empty() {
        backend.set_opts(Some(options));
    }
    backend
}

/// `requests`, the `[tools]` of the tracked config `cf`, with each tool its project names through
/// a `[tool_alias]` routed to the backend the alias stands for. The config of the directory prune
/// runs from does not have the project's aliases, so it could not resolve them. A request keeps
/// the name the project uses, which names its install directory. One that fails to route is
/// kept as it is.
pub(crate) fn route_project_tool_aliases(
    config: &Arc<Config>,
    tracked: &ConfigMap,
    cf: &Arc<dyn ConfigFile>,
    requests: crate::toolset::ToolRequestSet,
) -> crate::toolset::ToolRequestSet {
    let layers = project_config_layers(config, tracked, cf);
    let tool_aliases = project_tool_aliases(config, &layers);
    if tool_aliases.is_empty() {
        return requests;
    }
    let mut routed = crate::toolset::ToolRequestSet::new();
    for (ba, list) in &requests.tools {
        let source = requests
            .sources
            .get(ba)
            .cloned()
            .unwrap_or_else(|| cf.source());
        for tvr in list {
            let aliased = tool_aliases.get(&ba.short).map(|candidates| {
                candidates
                    .iter()
                    .map(|full| {
                        aliased_tool_request(
                            &ba.short,
                            full,
                            tvr.ba().explicit_opts(),
                            &tvr.version(),
                            tvr.source().clone(),
                        )
                    })
                    .collect::<Result<Vec<_>>>()
            });
            match aliased {
                Some(Ok(tvrs)) => {
                    for tvr in tvrs {
                        routed.add_version(tvr, &source);
                    }
                }
                Some(Err(err)) => {
                    tracked_warn!(
                        "error routing alias {} of {}: {err:#}",
                        ba.short,
                        display_path(cf.get_path())
                    );
                    routed.add_version(tvr.clone(), &source);
                }
                None => routed.add_version(tvr.clone(), &source),
            }
        }
    }
    routed.unknown_tools = requests.unknown_tools;
    routed
}

/// Workspace project graphs by monorepo root, discovered once per prune run and shared by the
/// tracked configs of each monorepo. `None` records a discovery that failed.
pub(crate) type WorkspaceGraphCache =
    HashMap<PathBuf, Option<Arc<crate::task::workspace::WorkspaceProjectGraph>>>;

/// The task defaults of the monorepo `config_files` are in, for the project at `dir`. The
/// workspace providers only run when `config_roots` and the project overrides do not already
/// name `dir`: they read every manifest of the workspace, and most projects are named.
fn project_workspace_task_defaults(
    config_files: &ConfigMap,
    dir: &Path,
    workspace_graphs: &mut WorkspaceGraphCache,
) -> Option<WorkspaceTaskDefaults> {
    let defaults = workspace_task_defaults(config_files, None)?;
    if defaults.project_roots.contains(&file::desymlink_path(dir)) {
        return Some(defaults);
    }
    let root = find_monorepo_config(config_files)?.root;
    let graph = workspace_graphs
        .entry(root)
        .or_insert_with_key(
            |root| match discover_workspace_project_graph(config_files) {
                Ok(graph) => Some(Arc::new(graph)),
                Err(err) => {
                    tracked_warn!(
                        "error discovering the workspace projects of {}: {err:#}",
                        display_path(root)
                    );
                    None
                }
            },
        )
        .clone();
    match graph {
        Some(graph) => workspace_task_defaults(config_files, Some(&graph)),
        None => Some(defaults),
    }
}

/// The tasks that the task includes of `cf`'s project at `dir` define, each with the file it came
/// from: TOML task files and executable task scripts found through `task_config.includes`, or
/// through the default task directories when no config sets them. They are read unrendered,
/// since only their `tools` matter to the caller, and remote includes are not fetched. A file
/// that fails to read or parse is skipped with a warning.
///
/// The includes and excludes `dir` resolves to only see the configs of the current `MISE_ENV`,
/// so `cf`'s own `task_config.includes` are added to them, filtered by `cf`'s own excludes when
/// it sets any: a tracked `mise.prod.toml` still names its task files when prune runs without
/// `MISE_ENV=prod`.
fn included_task_definitions(
    cf: &Arc<dyn ConfigFile>,
    dir: &Path,
    config_files: &ConfigMap,
) -> Vec<(Task, PathBuf)> {
    let (includes, bounds) =
        task_includes_and_bounds_for_dir(dir, config_files).unwrap_or_else(|err| {
            tracked_warn!(
                "error loading task includes of {}: {err:#}",
                display_path(dir)
            );
            (vec![], None)
        });
    let excludes = task_excludes_for_dir(dir, config_files).unwrap_or_else(|err| {
        tracked_warn!(
            "error loading task excludes of {}: {err:#}",
            display_path(dir)
        );
        vec![]
    });
    let mut groups = vec![];
    match cf.task_config_includes() {
        Ok(Some(own)) => {
            let root = cf.config_root();
            let own_excludes = match cf.task_config_excludes() {
                Ok(Some(own_excludes)) => {
                    resolve_task_excludes(&root, &own_excludes, is_global_config(cf.get_path()))
                }
                Ok(None) => excludes.clone(),
                Err(err) => {
                    tracked_warn!(
                        "error loading task excludes of {}: {err:#}",
                        display_path(cf.get_path())
                    );
                    excludes.clone()
                }
            };
            let bounds =
                safe_mode_task_include_bounds(&root, is_global_config(cf.get_path()), config_files);
            let own = own
                .iter()
                .filter(|p| {
                    let remote = is_remote_task_include(p);
                    if remote {
                        note_remote_include_skipped(p, bounds.as_deref());
                    }
                    !remote
                })
                .flat_map(|p| {
                    expand_bounded_task_include(&root, p, &own_excludes, bounds.as_deref())
                })
                // An excluded include is dropped, and safe mode did not skip it.
                .filter(|p| {
                    !is_task_path_excluded(p, &own_excludes, bounds.as_deref())
                        && !skip_task_file_outside(p, bounds.as_deref())
                })
                .collect::<Vec<_>>();
            groups.push((own, own_excludes, bounds));
        }
        Ok(None) => {}
        Err(err) => tracked_warn!(
            "error loading task includes of {}: {err:#}",
            display_path(cf.get_path())
        ),
    }
    groups.insert(0, (includes, excludes, bounds));
    let is_toml = |p: &Path| p.extension().is_some_and(|e| e == "toml");
    // An include is walked again under different excludes, which can let through a file the
    // first walk skipped, so it is the task files that are read once. A script's task is named
    // after its path below the include, and task defaults match by name, so a script reached
    // through two includes is read for each.
    let mut walked = HashSet::new();
    let mut read = HashSet::new();
    let mut tasks = vec![];
    for (includes, excludes, bounds) in groups {
        let all_excludes = Settings::get()
            .task
            .disable_paths
            .iter()
            .chain(&excludes)
            .cloned()
            .collect::<Vec<_>>();
        for include in includes {
            if !walked.insert((include.clone(), excludes.clone()))
                || is_task_path_excluded(&include, &excludes, bounds.as_deref())
                || skip_task_file_outside(&include, bounds.as_deref())
            {
                continue;
            }
            let files = if include.is_dir() {
                match collect_task_files_within(&include, &all_excludes, bounds.as_deref()) {
                    Ok(files) => files
                        .into_iter()
                        // Before `is_executable`, which can read the file on Windows.
                        .filter(|p| !skip_task_file_outside(p, bounds.as_deref()))
                        .filter(|p| match is_toml(p) {
                            true => !is_mise_config_file_in_task_include(&include, p),
                            false => file::is_executable(p),
                        })
                        .collect(),
                    Err(err) => {
                        tracked_warn!(
                            "error reading task directory {}: {err:#}",
                            display_path(&include)
                        );
                        continue;
                    }
                }
            } else if is_toml(&include) {
                vec![include.clone()]
            } else {
                continue;
            };
            for path in files {
                let include_key = (!is_toml(&path)).then(|| include.clone());
                if !read.insert((path.clone(), include_key)) {
                    continue;
                }
                let loaded = if is_toml(&path) {
                    file::read_config_to_string(&path).and_then(|raw| {
                        Ok(toml::from_str::<Tasks>(&raw)
                            .map_err(|err| {
                                config_file::diagnostic::task_file_error(err, &raw, &path, dir)
                            })?
                            .0
                            .into_iter()
                            .map(|(name, mut task)| {
                                task.name = name;
                                task
                            })
                            .collect())
                    })
                } else {
                    Task::from_path_unrendered_with_cf(&path, &include, dir, None).map(|t| vec![t])
                };
                match loaded {
                    Ok(loaded) => tasks.extend(loaded.into_iter().map(|task| (task, path.clone()))),
                    Err(err) => {
                        tracked_warn!("error loading task file {}: {err:#}", display_path(&path))
                    }
                }
            }
        }
    }
    tasks
}

/// The tracked configs this process has parsed, by path, with the state they were read in.
/// The tracked configs a command loaded.
pub struct TrackedConfigFiles {
    pub files: ConfigMap,
    /// Tracked configs that exist but that this process could not read: untrusted here (a
    /// project trusted only through `MISE_TRUSTED_CONFIG_PATHS` in another process, say) or
    /// failing to parse. What they declare is unknown, so a cleanup that removes whatever no
    /// config wants must leave things alone while any is listed.
    pub unread: IndexMap<PathBuf, ReadProblem>,
}

/// Why it is not known, or not certain, what a tracked config needs.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum ReadProblem {
    Untrusted,
    Inaccessible,
    Invalid,
    Include,
    Lockfile,
    Tools,
    /// A top-level field mise does not know. It could be a misspelled `[tools]`.
    UnknownField(String),
}

impl ReadProblem {
    fn of_failed_load(path: &Path) -> Self {
        match file::open_regular_file(path) {
            Ok(_) => Self::Invalid,
            Err(_) => Self::Inaccessible,
        }
    }
}

impl std::fmt::Display for ReadProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Untrusted => write!(f, "not trusted"),
            Self::Inaccessible => write!(f, "not accessible"),
            Self::Invalid => write!(f, "invalid"),
            Self::Include => write!(f, "an include fails to load"),
            Self::Lockfile => write!(f, "its lockfile fails to load"),
            Self::Tools => write!(f, "some of its tools or tasks fail to load"),
            Self::UnknownField(field) => write!(f, "unknown field `{field}`"),
        }
    }
}

type TrackedParse = (
    TrackedStamp,
    std::result::Result<Arc<dyn ConfigFile>, TrackedFailure>,
);

/// What a tracked config's parse depends on: the file, and for an idiomatic version
/// file the tools detection let read it.
#[derive(PartialEq)]
struct TrackedStamp {
    modified: Option<std::time::SystemTime>,
    len: u64,
    backends: Vec<String>,
}

/// A tracked config that failed to parse, and whether this process has reported it.
#[derive(Clone)]
struct TrackedFailure {
    message: String,
    reported: bool,
}

/// Tracked configs whose failed `include` this process has already reported.
static REPORTED_INCLUDE_FAILURES: Lazy<std::sync::Mutex<HashSet<PathBuf>>> =
    Lazy::new(Default::default);

/// Read every tracked config again, for a caller that must see it as it is now: a file can
/// stop being readable, or change, without its size or modification time changing.
pub(crate) fn forget_tracked_parses() {
    TRACKED_PARSES.lock().unwrap().clear();
}

static TRACKED_PARSES: Lazy<std::sync::Mutex<HashMap<PathBuf, TrackedParse>>> =
    Lazy::new(Default::default);

/// Runs `load`, a step of loading one tracked config. Without `report`, problems that do not
/// stop it from loading are only logged at debug level, and set `uncacheable`: a scan that
/// reports them has to load it again.
async fn load_reporting<T>(
    report: bool,
    load: impl std::future::Future<Output = T>,
    uncacheable: &mut bool,
) -> T {
    if report {
        return load.await;
    }
    let (loaded, problems) = with_quiet_tracked_config_errors(load).await;
    *uncacheable |= !problems.is_empty();
    loaded
}

/// Runs `future` with problems in tracked configs and stubs demoted to debug output.
/// Returns its result and problem counts by cause. A command uses it while it
/// scans every tracked config for something the user did not ask about directly
/// (which old versions an upgrade may remove, the deferred tool-purgatory cleanup).
pub async fn with_quiet_tracked_config_errors<T>(
    future: impl std::future::Future<Output = T>,
) -> (T, mise_util::quiet_problems::Summary) {
    mise_util::quiet_problems::scope(future).await
}

/// Reports a tracked config that could not be loaded.
pub(crate) fn report_tracked_config_error(path: &Path, err: &jdx_err::Report) {
    report_tracked_cause(
        "config failed to load",
        &tracked_config_error_message(path, err),
    );
}

fn tracked_config_error_message(path: &Path, err: &jdx_err::Report) -> String {
    format!(
        "error loading tracked config file {}: {err:#}",
        display_path(path)
    )
}

/// Whether problems with tracked configs are being counted rather than shown, see
/// [`with_quiet_tracked_config_errors`]. Counts the problem when they are.
pub(crate) fn count_quiet_tracked_problem(cause: &'static str) -> bool {
    mise_util::quiet_problems::count(cause)
}

static REPORTED_PROBLEMS: AtomicUsize = AtomicUsize::new(0);

/// How many problems with tracked configs this process has come across, shown or not. A
/// scan compares it to tell whether something of a config was left out.
pub(crate) fn tracked_problems_reported() -> usize {
    REPORTED_PROBLEMS.load(Ordering::Relaxed)
}

/// Warns about a problem with a tracked config or stub, or counts it and logs it at
/// debug level inside [`with_quiet_tracked_config_errors`].
pub(crate) fn report_tracked_problem(message: &str) {
    report_tracked_cause("config or stub warning", message);
}

/// Configs are parsed several times in one run, so each message is shown once.
pub(crate) fn report_tracked_cause(cause: &'static str, message: &str) {
    REPORTED_PROBLEMS.fetch_add(1, Ordering::Relaxed);
    if count_quiet_tracked_problem(cause) {
        debug!("{message}");
    } else {
        warn_once!("{message}");
    }
}

/// The warning for the problems [`with_quiet_tracked_config_errors`] counted while doing
/// `what`.
pub fn warn_quiet_tracked_problems(problems: mise_util::quiet_problems::Summary, what: &str) {
    if !problems.is_empty() {
        let causes = problems
            .iter()
            .map(|(cause, count)| format!("{cause} ({count})"))
            .join(", ");
        warn!(
            "{what} ignored tracked config problems: {causes}. Run `mise prune --dry-run` for details"
        );
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;

    use super::*;

    /// A quiet read must leave problems to a later scan in this process that reports them.
    #[tokio::test]
    async fn a_quiet_read_does_not_count_as_reported() -> Result<()> {
        let config = Config::get().await?;
        let temp = tempfile::tempdir()?;
        let broken = temp.path().join("broken/mise.toml");
        let unknown = temp.path().join("unknown/mise.toml");
        for (path, body) in [(&broken, "[tools"), (&unknown, "[brand_new]\nx = 1\n")] {
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(path, body)?;
            config_file::trust(path)?;
            Tracker::track(path)?;
        }
        // `Some(true)` once a problem that stops the file from loading was reported.
        let cached = |path: &PathBuf| {
            let parses = TRACKED_PARSES.lock().unwrap();
            parses
                .get(path)
                .map(|(_, parsed)| matches!(parsed, Err(failure) if failure.reported))
        };

        let read = config.get_tracked_config_files_quietly().await?;
        assert!(read.unread.contains_key(&broken) && read.files.contains_key(&unknown));
        assert_eq!(cached(&broken), Some(false));
        // Only parsing it again finds the unknown field again.
        assert_eq!(cached(&unknown), None);

        let (read, problems) =
            with_quiet_tracked_config_errors(config.get_tracked_config_files()).await;
        read?;
        assert!(problems.values().sum::<usize>() >= 2, "{problems:?}");
        assert_eq!(cached(&broken), Some(true));
        assert_eq!(cached(&unknown), Some(false));
        Ok(())
    }

    #[test]
    fn tracked_projects_reach_the_configs_at_and_above_a_project() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("work");
        let paths = [
            root.join("mise.toml"),
            root.join("app/mise.toml"),
            root.join("app/.config/mise/config.toml"),
            root.join("app/.mise/conf.d/extra.toml"),
            root.join("app/web/mise.toml"),
            root.join("other/mise.toml"),
            root.join("other/.tool-versions"),
        ];
        let mut tracked: ConfigMap = Default::default();
        for path in &paths {
            fs::create_dir_all(path.parent().unwrap())?;
            if path.ends_with(".tool-versions") {
                fs::write(path, "")?;
                tracked.insert(
                    path.clone(),
                    Arc::new(config_file::tool_versions::ToolVersions::from_file(path)?),
                );
            } else {
                fs::write(path, "")?;
                tracked.insert(
                    path.clone(),
                    Arc::new(config_file::mise_toml::MiseToml::from_file(path)?),
                );
            }
        }
        let projects = TrackedProjects::new(&tracked);
        let around = |path: &Path| {
            projects
                .around(&tracked[path])
                .keys()
                .map(|p| p.strip_prefix(&root).unwrap().to_path_buf())
                .collect::<Vec<_>>()
        };
        let rel = |names: &[&str]| names.iter().map(PathBuf::from).collect::<Vec<_>>();
        assert_eq!(
            around(&root.join("app/mise.toml")),
            rel(&[
                "mise.toml",
                "app/mise.toml",
                "app/.config/mise/config.toml",
                "app/.mise/conf.d/extra.toml",
            ])
        );
        assert_eq!(
            around(&root.join("app/web/mise.toml")),
            rel(&[
                "mise.toml",
                "app/mise.toml",
                "app/.config/mise/config.toml",
                "app/.mise/conf.d/extra.toml",
                "app/web/mise.toml",
            ])
        );
        assert_eq!(
            around(&root.join("other/.tool-versions")),
            rel(&["mise.toml", "other/mise.toml", "other/.tool-versions"])
        );
        Ok(())
    }
}
