use crate::semver::version_sort_key;
use comfy_table::{Attribute, Cell, Color};
use indexmap::IndexMap;
use itertools::Itertools;
use jdx_err::{Result, ensure};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::args::{BackendArg, TruncateOptions};
use crate::backend::Backend;
use crate::backend::backend_type::BackendType;
use crate::config;
use crate::config::Config;
use crate::config::project::{effective_requests, nearest_project_tool_requests, tool_request_set};
use crate::env;
use crate::file;
use crate::runtime_symlinks::is_runtime_symlink;
use crate::shims::LazyShimExclusions;
use crate::toolset::install_state::state_short;
use crate::toolset::{ToolRequestSet, ToolSource, ToolVersion, Toolset};
use crate::ui::table::MiseTable;

/// List installed and active tool versions
///
/// Lists the tools mise knows about: versions that are installed, and versions
/// requested by a config file (active) whether or not they are installed. Each row
/// shows the tool, the version (marked `(missing)` when it is not installed, or
/// `(lazy)` when it is a lazy tool that installs on first use), the config file
/// that requests it, and the request as written.
#[derive(Debug, usage_rs::Args)]
#[usage(
    after_long_help = AFTER_LONG_HELP,
    visible_alias = "list",
    verbatim_doc_comment,
    example(
        r###"mise ls"###,
        help = r###"Show installed versions and the requests from the loaded config files"###
    ),
    example(
        r###"mise ls --current"###,
        help = r###"Show only versions the loaded config files request"###
    ),
    example(
        r###"mise ls --missing"###,
        help = r###"Find requested versions that are not installed"###
    ),
    example(
        r###"mise ls --json"###,
        help = r###"Machine-readable output: an object keyed by tool name"###
    ),
    example(
        r###"mise ls node --json"###,
        help = r###"With a tool argument, JSON output is an array of its version records"###
    ),
    example(
        r###"mise ls --all-sources"###,
        help = r###"Include requests from every config file mise has seen"###
    ),
    example(
        r###"mise ls --backend go --backend cargo"###,
        help = r###"Show only tools from the go or cargo backends"###
    ),
    example(
        r###"mise ls --grouped"###,
        help = r###"List tools in a separate section for each backend"###
    )
)]
pub(crate) struct Ls {
    #[usage(flatten)]
    truncate: TruncateOptions,

    /// Only show these tools
    #[usage(conflicts = "tool_flag")]
    installed_tool: Option<Vec<BackendArg>>,

    /// Only show tools from this backend, such as aqua, cargo, core, or go
    ///
    /// Registry shorthands count as the backend they resolve to, so `jq` is listed
    /// under aqua. Repeat the flag to show several backends.
    #[usage(long, short, value_name = "BACKEND", verbatim_doc_comment)]
    backend: Vec<BackendType>,

    /// Only show versions the loaded config files request
    #[usage(long, short)]
    current: bool,

    /// Only show versions the global config requests
    #[usage(long, short, conflicts = ["local", "no_global", "project"])]
    global: bool,

    /// Only show installed versions
    ///
    /// Hides requested versions that are not installed.
    #[usage(long, short)]
    installed: bool,

    /// List tools in a separate section for each backend
    ///
    /// Cannot be combined with --json; use --backend to filter JSON output.
    #[usage(long, conflicts = "json", verbatim_doc_comment)]
    grouped: bool,

    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,

    /// Deprecated alias for --no-global
    ///
    /// Removed in mise 2027.7.0.
    #[usage(long, short, conflicts = ["global", "no_global", "project"])]
    local: bool,

    /// Only show versions that non-global config files request
    ///
    /// Includes config files in parent directories and skips the global config,
    /// system config, and `MISE_<TOOL>_VERSION` environment variables. See
    /// --project for the nearest project's config alone.
    #[usage(long, conflicts = ["global", "local", "project"])]
    no_global: bool,

    /// Only show versions the nearest project config requests
    ///
    /// The project is the nearest directory, starting at the current one and
    /// moving up, that has a mise config file. Every config file in that
    /// directory counts, such as `mise.toml`, `mise.local.toml`, `conf.d`
    /// fragments, `.tool-versions` and idiomatic version files. Configs in
    /// parent directories and global or system configs do not, nor do
    /// `MISE_<TOOL>_VERSION` environment variables. A version that a later file
    /// in that directory overrides is not listed, as with --no-global; `mise
    /// uninstall --project` still removes it.
    #[usage(long, conflicts = ["global", "local", "no_global", "monorepo", "prunable"])]
    project: bool,

    /// Only show requested versions that are not installed
    #[usage(long, short, conflicts = "installed")]
    missing: bool,

    /// Don't fetch information such as outdated versions
    #[usage(long, short, hide = true)]
    offline: bool,

    #[usage(long = "plugin", short = 'p', hide = true)]
    tool_flag: Option<BackendArg>,

    /// Show requests from every config file mise has seen, not only loaded ones
    ///
    /// mise tracks the config files it loads so `mise prune` keeps the versions
    /// they use.
    #[usage(long, conflicts = &["current", "global", "local", "no_global", "project", "prunable"])]
    all_sources: bool,

    /// Also list tools from every config root in `[monorepo].config_roots`
    ///
    /// Requires `monorepo_root = true` and an explicit `config_roots` list in the
    /// monorepo root's config. Uses the active MISE_ENV.
    #[usage(
        long,
        env = "MISE_MONOREPO",
        verbatim_doc_comment,
        conflicts = &["all_sources", "prunable"]
    )]
    monorepo: bool,

    /// Do not print the header row
    #[usage(long, alias = "no-headers", verbatim_doc_comment, conflicts = &["json"])]
    no_header: bool,

    /// Show whether each version is outdated
    #[usage(long)]
    outdated: bool,

    /// Only show versions starting with PREFIX (requires a tool argument)
    #[usage(long, requires = "installed_tool")]
    prefix: Option<String>,

    /// List only tools that can be pruned with `mise prune`
    #[usage(long)]
    prunable: bool,
}

impl Ls {
    pub(crate) async fn run(mut self) -> Result<()> {
        let config = Config::get().await?;
        self.installed_tool = self
            .installed_tool
            .or_else(|| self.tool_flag.clone().map(|p| vec![p]));
        self.verify_plugin()?;

        let (mut runtimes, sources_map) = if self.prunable {
            (self.get_prunable_runtime_list(&config).await?, None)
        } else if self.all_sources {
            let (runtimes, sources_map) = self.get_all_sources_runtime_list(&config).await?;
            (runtimes, Some(sources_map))
        } else {
            (self.get_runtime_list(&config).await?, None)
        };
        if self.local {
            deprecated_at!(
                "2027.1.0",
                "2027.7.0",
                "cli.ls.local",
                "`mise ls --local` is deprecated. Use `mise ls --no-global` instead."
            );
        }
        if self.current || self.global || self.local || self.no_global || self.project {
            // TODO: global is a little weird: it will show global versions as the active ones even if
            // they're overridden locally
            runtimes.retain(|(_, _, _, source)| !source.is_unknown());
        }
        if self.installed {
            let mut installed_runtimes = vec![];
            for (ls, p, tv, source) in runtimes {
                if p.is_version_installed(&config, &tv, true) {
                    installed_runtimes.push((ls, p, tv, source));
                }
            }
            runtimes = installed_runtimes;
        }
        if self.missing {
            let mut missing_runtimes = vec![];
            for (ls, p, tv, source) in runtimes {
                if !p.is_version_installed(&config, &tv, true) {
                    missing_runtimes.push((ls, p, tv, source));
                }
            }
            runtimes = missing_runtimes;
        }
        if let Some(prefix) = &self.prefix {
            runtimes.retain(|(_, _, tv, _)| tv.version.starts_with(prefix));
        }
        if !self.backend.is_empty() {
            runtimes.retain(|(_, p, _, _)| self.backend.contains(&listed_backend_type(p.as_ref())));
        }
        let scheduled_removals = match crate::tool_purgatory::scheduled_removals() {
            Ok(scheduled_removals) => scheduled_removals,
            Err(err) => {
                warn!("failed to read tool purgatory state: {err:#}");
                BTreeMap::new()
            }
        };
        if self.json {
            self.display_json(&config, runtimes, sources_map.as_ref(), &scheduled_removals)
                .await
        } else {
            self.display_user(&config, runtimes, sources_map.as_ref(), &scheduled_removals)
                .await
        }
    }

    fn verify_plugin(&self) -> Result<()> {
        if let Some(plugins) = &self.installed_tool {
            for ba in plugins {
                if let Some(plugin) = ba.backend()?.plugin() {
                    ensure!(plugin.is_installed(), "{ba} is not installed");
                }
            }
        }
        Ok(())
    }

    async fn display_json(
        &self,
        config: &Arc<Config>,
        runtimes: Vec<RuntimeRow<'_>>,
        sources_map: Option<&SourcesMap>,
        scheduled_removals: &BTreeMap<PathBuf, u64>,
    ) -> Result<()> {
        let lazy_exclusions = LazyShimExclusions::default();
        if let Some(plugins) = &self.installed_tool {
            // only runtimes for 1 plugin
            let runtimes: Vec<RuntimeRow<'_>> = runtimes
                .into_iter()
                .filter(|(_, p, _, _)| matches_requested_tool(plugins, p.ba()))
                .collect();
            let mut r = vec![];
            for row in runtimes {
                r.push(
                    json_tool_version_from(
                        config,
                        &lazy_exclusions,
                        row,
                        sources_map,
                        self.all_sources,
                        scheduled_removals,
                    )
                    .await,
                );
            }
            miseprintln!("{}", serde_json::to_string_pretty(&r)?);
            return Ok(());
        }

        let mut plugins = JSONOutput::new();
        for (plugin_name, runtimes) in &runtimes
            .into_iter()
            .chunk_by(|(_, p, _, _)| state_short(p.id()).into_owned())
        {
            let mut r = vec![];
            for (ls, p, tv, source) in runtimes {
                r.push(
                    json_tool_version_from(
                        config,
                        &lazy_exclusions,
                        (ls, p, tv, source),
                        sources_map,
                        self.all_sources,
                        scheduled_removals,
                    )
                    .await,
                );
            }
            // Two spellings of one tool that differ only in credentials share a key.
            plugins.entry(plugin_name).or_default().extend(r);
        }
        miseprintln!("{}", serde_json::to_string_pretty(&plugins)?);
        Ok(())
    }

    async fn display_user<'a>(
        &'a self,
        config: &Arc<Config>,
        runtimes: Vec<RuntimeRow<'a>>,
        sources_map: Option<&SourcesMap>,
        scheduled_removals: &BTreeMap<PathBuf, u64>,
    ) -> Result<()> {
        let mut rows = vec![];
        let lazy_exclusions = LazyShimExclusions::default();
        // Installations of one version that differ in install options show which
        // directory each one is.
        let mut copies: HashMap<(String, String), usize> = HashMap::new();
        for (_, p, tv, _) in &runtimes {
            *copies
                .entry((p.ba().short.clone(), tv.version.clone()))
                .or_default() += 1;
        }
        for (ls, p, tv, source) in runtimes {
            let variant = (copies[&(p.ba().short.clone(), tv.version.clone())] > 1)
                .then(|| crate::install_layout::resolver::dir_name_of(&tv.install_path()))
                .flatten();
            let sources = sources_map
                .and_then(|map| map.get(&source_key(&tv)).cloned())
                .unwrap_or_default();
            let has_sources = !sources.is_empty();
            rows.push(Row {
                tool: p.clone(),
                version: if self.all_sources {
                    version_status_from_sources(
                        config,
                        &lazy_exclusions,
                        (ls, p.as_ref(), &tv, has_sources),
                    )
                    .await
                } else {
                    version_status_from(config, &lazy_exclusions, (ls, p.as_ref(), &tv, &source))
                        .await
                },
                requested: if self.all_sources || source.is_unknown() {
                    None
                } else {
                    Some(tv.request.version())
                },
                source: if self.all_sources || source.is_unknown() {
                    None
                } else {
                    Some(source)
                },
                sources,
                remove_after: scheduled_removals.get(&tv.install_path()).copied(),
                variant,
            });
        }
        if !self.grouped {
            return self.print_table(rows);
        }
        let groups = rows
            .into_iter()
            .into_group_map_by(|r| listed_backend_type(r.tool.as_ref()).to_string())
            .into_iter()
            .sorted_by(|(a, _), (b, _)| a.cmp(b));
        for (idx, (backend, rows)) in groups.enumerate() {
            if idx > 0 {
                miseprintln!();
            }
            miseprintln!("{}", console::style(backend).bold());
            self.print_table(rows)?;
        }
        Ok(())
    }

    fn print_table(&self, rows: Vec<Row>) -> Result<()> {
        let mut table = MiseTable::new(self.no_header, &["Tool", "Version", "Source", "Requested"]);
        table.truncate(self.truncate.truncate);
        for r in rows {
            if self.all_sources && !r.sources.is_empty() {
                for (idx, source_entry) in r.sources.iter().enumerate() {
                    let row = vec![
                        if idx == 0 {
                            r.display_tool()
                        } else {
                            Cell::new("")
                        },
                        if idx == 0 {
                            r.display_version()
                        } else {
                            Cell::new("")
                        },
                        Cell::new(source_entry.source.to_string()),
                        Cell::new(source_entry.requested.clone()),
                    ];
                    table.add_row(row);
                }
            } else {
                let row = vec![
                    r.display_tool(),
                    r.display_version(),
                    r.display_source(),
                    r.display_requested(),
                ];
                table.add_row(row);
            }
        }
        table.print()
    }

    /// Deliberately does *not* widen the tool filter the way the other listings do.
    ///
    /// `--prunable` previews `mise prune`, and both share `toolset::prunable_tools`, which
    /// matches on `BackendArg` equality. Accepting a name from another backend here would
    /// either disagree with what `mise prune <name>` then deletes, or — if the widening
    /// were pushed down into `prunable_tools` — make a destructive command act on an
    /// install the user did not name. Agreeing with `prune` is the more useful of the two
    /// consistencies.
    async fn get_prunable_runtime_list(&self, config: &Arc<Config>) -> Result<Vec<RuntimeRow<'_>>> {
        let _preview = crate::config::tracked_needs::preview();
        let installed_tool = self.installed_tool.clone().unwrap_or_default();
        Ok(crate::toolset::prunable_tools(
            config,
            installed_tool.iter().collect(),
            crate::toolset::PruneScope::User,
        )
        .await?
        .into_iter()
        .map(|(p, tv)| (self, p, tv, ToolSource::Unknown))
        .collect())
    }
    async fn get_runtime_list(&self, config: &Arc<Config>) -> Result<Vec<RuntimeRow<'_>>> {
        let mut trs = if self.project {
            let (_, requests) = nearest_project_tool_requests(config)?;
            tool_request_set(effective_requests(requests))
        } else if self.monorepo {
            config.monorepo_union_tool_request_set().await?
        } else {
            config.get_tool_request_set().await?.clone()
        };
        if self.global {
            trs = trs
                .iter()
                .filter(|(.., ts)| match ts {
                    ToolSource::MiseToml(p) | ToolSource::MiseTomlDaemon(p) => {
                        config::is_global_config(p)
                    }
                    _ => false,
                })
                .map(|(fa, tv, ts)| (fa.clone(), tv.clone(), ts.clone()))
                .collect()
        } else if self.local || self.no_global {
            trs = trs
                .iter()
                .filter(|(.., ts)| {
                    matches!(
                        ts,
                        ToolSource::MiseToml(p) | ToolSource::MiseTomlDaemon(p)
                        | ToolSource::IdiomaticVersionFile(p)
                        | ToolSource::ToolVersions(p)
                        if !config::is_global_config(p)
                    )
                })
                .map(|(fa, tv, ts)| (fa.clone(), tv.clone(), ts.clone()))
                .collect()
        }

        let mut ts = Toolset::from(trs);
        ts.resolve(config).await?;

        let rvs: Vec<RuntimeRow<'_>> = ts
            .list_all_versions(config)
            .await?
            .into_iter()
            .map(|(b, tv)| ((b, tv.version.clone()), tv))
            .filter(|((b, _), _)| match &self.installed_tool {
                Some(p) => matches_requested_tool(p, b.ba()),
                None => true,
            })
            .sorted_by_cached_key(|((plugin_name, version), _)| {
                (
                    plugin_name.clone(),
                    version_sort_key(version),
                    version.clone(),
                )
            })
            .map(|(k, tv)| (self, k.0, tv.clone(), tv.request.source().clone()))
            // if it isn't installed and it's not specified, don't show it -- unless there is
            // something at its install path that simply does not resolve. A `mise link` whose
            // target went away is that case, and hiding it is how it became impossible to find:
            // no config names it, and `is_version_installed` resolves the link before answering.
            .filter(|(_ls, p, tv, source)| {
                !source.is_unknown()
                    || p.is_version_installed(config, tv, true)
                    || file::entry_exists(tv.install_path())
            })
            .filter(|(_ls, p, _, _)| match &self.installed_tool {
                Some(backend) => matches_requested_tool(backend, p.ba()),
                None => true,
            })
            .collect();

        Ok(rvs)
    }

    async fn get_all_sources_runtime_list(
        &self,
        config: &Arc<Config>,
    ) -> Result<(Vec<RuntimeRow<'_>>, SourcesMap)> {
        let mut trs = ToolRequestSet::new();
        for cf in config.get_tracked_config_files().await?.values() {
            let cf_trs = cf.to_tool_request_set()?;
            for (_ba, tool_requests, _source) in cf_trs.into_tools() {
                for tr in tool_requests {
                    trs.add_version(tr.clone(), tr.source());
                }
            }
        }

        let mut ts = Toolset::from(trs);
        ts.resolve(config).await?;
        let sources_map = collect_sources(&ts);

        let rvs: Vec<RuntimeRow<'_>> = ts
            .list_current_versions()
            .into_iter()
            .map(|(b, tv)| ((b, tv.version.clone()), tv))
            .filter(|((b, _), _)| match &self.installed_tool {
                Some(p) => matches_requested_tool(p, b.ba()),
                None => true,
            })
            .sorted_by_cached_key(|((plugin_name, version), _)| {
                (
                    plugin_name.clone(),
                    version_sort_key(version),
                    version.clone(),
                )
            })
            .unique_by(|((p, _), tv)| (p.ba().short.clone(), tv.tv_pathname()))
            .map(|(k, tv)| (self, k.0, tv.clone(), tv.request.source().clone()))
            // if it isn't installed and it's not specified, don't show it -- unless there is
            // something at its install path that simply does not resolve. A `mise link` whose
            // target went away is that case, and hiding it is how it became impossible to find:
            // no config names it, and `is_version_installed` resolves the link before answering.
            .filter(|(_ls, p, tv, source)| {
                !source.is_unknown()
                    || p.is_version_installed(config, tv, true)
                    || file::entry_exists(tv.install_path())
            })
            .filter(|(_ls, p, _, _)| match &self.installed_tool {
                Some(backend) => matches_requested_tool(backend, p.ba()),
                None => true,
            })
            .collect();

        Ok((rvs, sources_map))
    }
}

/// Whether `ba` is one of the tools named on the command line.
///
/// A bare name also matches an entry from another backend that installs the same binary,
/// so `mise ls navi` shows `cargo:.../navi` next to the registry one rather than hiding
/// it — `mise ls` with no filter already lists both (discussion #4491).
///
/// Spelling a backend out keeps matching only itself: `mise ls github:jqlang/jq` passes the
/// whole string as the bin name, which cannot match a trailing segment.
fn matches_requested_tool(requested: &[BackendArg], ba: &BackendArg) -> bool {
    requested
        .iter()
        .any(|req| req == ba || ba.matches_bin_name(&req.short))
}

/// The backend `--backend` and `--grouped` file a tool under.
///
/// A `plugin:tool` entry from a vfox backend plugin reports the plugin's name as its type, which
/// is not a value `--backend` accepts; it is a vfox plugin all the same, so it counts as vfox.
fn listed_backend_type(backend: &dyn Backend) -> BackendType {
    match backend.get_type() {
        BackendType::VfoxBackend(_) => BackendType::Vfox,
        backend_type => backend_type,
    }
}

type JSONOutput = IndexMap<String, Vec<JSONToolVersion>>;
type SourcesMap = BTreeMap<(String, String), Vec<SourceEntry>>;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct SourceEntry {
    source: ToolSource,
    requested: String,
}

#[derive(Serialize)]
struct JSONToolSource {
    #[serde(flatten)]
    source: IndexMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    requested_version: Option<String>,
}

#[derive(Serialize)]
struct JSONToolVersion {
    version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    requested_version: Option<String>,
    install_path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<IndexMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sources: Option<Vec<JSONToolSource>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    symlinked_to: Option<PathBuf>,
    /// The link at `install_path` no longer resolves.
    ///
    /// Omitted when false, so output for everything else is unchanged. `installed` is false for
    /// these too — this says *why*, and distinguishes an entry that is still on disk and needs
    /// removing from a version that was simply never installed.
    #[serde(skip_serializing_if = "is_false")]
    broken: bool,
    #[serde(skip_serializing_if = "is_false")]
    scheduled_for_pruning: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    prune_after: Option<String>,
    installed: bool,
    active: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

type RuntimeRow<'a> = (&'a Ls, Arc<dyn Backend>, ToolVersion, ToolSource);

struct Row {
    tool: Arc<dyn Backend>,
    version: VersionStatus,
    source: Option<ToolSource>,
    requested: Option<String>,
    sources: Vec<SourceEntry>,
    remove_after: Option<u64>,
    /// The installation directory, when several installations share the version.
    variant: Option<String>,
}

impl Row {
    fn display_tool(&self) -> Cell {
        Cell::new(state_short(self.tool.id())).fg(Color::Blue)
    }
    fn display_version(&self) -> Cell {
        let annotate = |version: String| {
            let version = match &self.variant {
                Some(dir) => format!("{version} [{dir}]"),
                None => version,
            };
            match self.remove_after {
                Some(remove_after) => format!("{version} {}", pruning_label(remove_after)),
                None => version,
            }
        };
        match &self.version {
            VersionStatus::Active(version, outdated) => {
                if *outdated {
                    Cell::new(annotate(format!("{version} (outdated)")))
                        .fg(Color::Yellow)
                        .add_attribute(Attribute::Bold)
                } else {
                    Cell::new(annotate(version.clone())).fg(Color::Green)
                }
            }
            VersionStatus::Inactive(version) => {
                Cell::new(annotate(version.clone())).add_attribute(Attribute::Dim)
            }
            VersionStatus::Missing(version) => Cell::new(annotate(format!("{version} (missing)")))
                .fg(Color::Red)
                .add_attribute(Attribute::CrossedOut),
            // Not installed, but nothing is wrong: it installs the first time it runs.
            VersionStatus::Lazy(version) => {
                Cell::new(annotate(format!("{version} (lazy)"))).add_attribute(Attribute::Dim)
            }
            VersionStatus::Symlink(version, active) => {
                let mut cell = Cell::new(annotate(format!("{version} (symlink)")));
                if !*active {
                    cell = cell.add_attribute(Attribute::Dim);
                }
                cell
            }
            // Red like `Missing`, but not crossed out: the entry is still there, and the point of
            // showing it is that the user has something to act on.
            VersionStatus::BrokenSymlink(version) => {
                Cell::new(annotate(format!("{version} (broken symlink)"))).fg(Color::Red)
            }
            VersionStatus::Shared(version, active, label) => {
                let mut cell = Cell::new(annotate(format!("{version} ({label})")));
                if *active {
                    cell = cell.fg(Color::Cyan);
                } else {
                    cell = cell.fg(Color::Cyan).add_attribute(Attribute::Dim);
                }
                cell
            }
        }
    }
    fn display_source(&self) -> Cell {
        Cell::new(match &self.source {
            Some(source) => source.to_string(),
            None => String::new(),
        })
    }
    fn display_requested(&self) -> Cell {
        Cell::new(match &self.requested {
            Some(s) => s.clone(),
            None => String::new(),
        })
    }
}

fn source_key(tv: &ToolVersion) -> (String, String) {
    (tv.ba().short.to_string(), tv.tv_pathname())
}

fn collect_sources(ts: &Toolset) -> SourcesMap {
    let mut sources_map: SourcesMap = BTreeMap::new();
    for (ba, tvl) in ts.versions.iter() {
        for tv in &tvl.versions {
            let key = (ba.short.to_string(), tv.tv_pathname());
            let entry = SourceEntry {
                source: tv.request.source().clone(),
                requested: tv.request.version(),
            };
            let entries = sources_map.entry(key).or_default();
            if !entries.contains(&entry) {
                entries.push(entry);
            }
        }
    }
    for entries in sources_map.values_mut() {
        entries.sort();
    }
    sources_map
}

async fn json_tool_version_from(
    config: &Arc<Config>,
    lazy_exclusions: &LazyShimExclusions,
    row: RuntimeRow<'_>,
    sources_map: Option<&SourcesMap>,
    all_sources: bool,
    scheduled_removals: &BTreeMap<PathBuf, u64>,
) -> JSONToolVersion {
    let (ls, p, tv, source) = row;
    let sources = sources_map
        .and_then(|map| map.get(&source_key(&tv)))
        .filter(|entries| !entries.is_empty());
    let vs: VersionStatus = if all_sources {
        version_status_from_sources(
            config,
            lazy_exclusions,
            (ls, p.as_ref(), &tv, sources.is_some()),
        )
        .await
    } else {
        version_status_from(config, lazy_exclusions, (ls, p.as_ref(), &tv, &source)).await
    };
    let install_path = tv.install_path();
    let prune_after = scheduled_removals
        .get(&install_path)
        .copied()
        .map(format_timestamp);
    let sources = sources
        .map(|entries| {
            entries
                .iter()
                .filter(|entry| !entry.source.is_unknown())
                .map(|entry| JSONToolSource {
                    source: entry.source.as_json(),
                    requested_version: Some(entry.requested.clone()),
                })
                .collect::<Vec<_>>()
        })
        .filter(|entries| !entries.is_empty());
    JSONToolVersion {
        // Check for symlinks directly (separate from upgrade-skip logic in symlink_path)
        symlinked_to: if install_path.is_symlink() && !is_runtime_symlink(&install_path) {
            Some(install_path.clone())
        } else {
            None
        },
        install_path,
        version: tv.display_version().to_string(),
        requested_version: if all_sources || source.is_unknown() {
            None
        } else {
            Some(tv.request.version())
        },
        source: if all_sources || source.is_unknown() {
            None
        } else {
            Some(source.as_json())
        },
        sources: if all_sources { sources } else { None },
        broken: matches!(vs, VersionStatus::BrokenSymlink(_)),
        scheduled_for_pruning: prune_after.is_some(),
        prune_after,
        // A link that leads nowhere is not an install, the same call `mise link` already makes by
        // keeping the `incomplete` marker for one.
        installed: !matches!(
            vs,
            VersionStatus::Missing(_) | VersionStatus::Lazy(_) | VersionStatus::BrokenSymlink(_)
        ),
        active: match &vs {
            VersionStatus::Active(_, _) => true,
            VersionStatus::Symlink(_, active) => *active,
            VersionStatus::Shared(_, active, _) => *active,
            _ => false,
        },
    }
}

fn format_timestamp(timestamp: u64) -> String {
    i64::try_from(timestamp)
        .ok()
        .and_then(|timestamp| jiff::Timestamp::from_second(timestamp).ok())
        .map(|timestamp| format!("{timestamp:.0}"))
        .unwrap_or_else(|| "unknown".to_string())
}

fn pruning_label(remove_after: u64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let remaining = remove_after.saturating_sub(now);
    if remaining == 0 {
        return "(pruning pending)".to_string();
    }
    let (amount, unit) = if remaining >= 86_400 {
        (remaining.div_ceil(86_400), "d")
    } else if remaining >= 3_600 {
        (remaining.div_ceil(3_600), "h")
    } else if remaining >= 60 {
        (remaining.div_ceil(60), "m")
    } else {
        (remaining, "s")
    };
    format!("(pruned in {amount}{unit})")
}

#[derive(Debug)]
enum VersionStatus {
    Active(String, bool),
    Inactive(String),
    Missing(String),
    /// A lazy tool's version that is not installed yet. Unlike `Missing`, that is
    /// expected: it installs the first time one of its commands runs, through the
    /// shims its declaration provides.
    Lazy(String),
    Symlink(String, bool),
    /// A link that is still on disk but no longer resolves — a `mise link` whose target moved or
    /// was deleted. Distinct from `Missing`, which is a version that was never there: this one
    /// occupies its name and has to be removed before that name is free again.
    BrokenSymlink(String),
    /// Version from a shared or system install directory
    Shared(String, bool, &'static str),
}

async fn version_status_from(
    config: &Arc<Config>,
    lazy_exclusions: &LazyShimExclusions,
    (ls, p, tv, source): (&Ls, &dyn Backend, &ToolVersion, &ToolSource),
) -> VersionStatus {
    resolve_version_status(config, lazy_exclusions, ls, p, tv, !source.is_unknown()).await
}

async fn version_status_from_sources(
    config: &Arc<Config>,
    lazy_exclusions: &LazyShimExclusions,
    (ls, p, tv, has_sources): (&Ls, &dyn Backend, &ToolVersion, bool),
) -> VersionStatus {
    resolve_version_status(config, lazy_exclusions, ls, p, tv, has_sources).await
}

async fn resolve_version_status(
    config: &Arc<Config>,
    lazy_exclusions: &LazyShimExclusions,
    ls: &Ls,
    p: &dyn Backend,
    tv: &ToolVersion,
    active: bool,
) -> VersionStatus {
    let install_path = tv.install_path();
    let symlink = install_path.is_symlink() && !is_runtime_symlink(&install_path);
    if symlink && !install_path.exists() {
        VersionStatus::BrokenSymlink(tv.display_version().to_string())
    } else if !p.is_version_installed(config, tv, true) {
        // A lazy declaration safe mode refuses, or with no command left to shim,
        // does not install on first use, so it is just missing.
        if tv
            .request
            .installs_on_first_use(config, lazy_exclusions)
            .await
        {
            VersionStatus::Lazy(tv.display_version().to_string())
        } else {
            VersionStatus::Missing(tv.display_version().to_string())
        }
    } else if symlink {
        VersionStatus::Symlink(tv.display_version().to_string(), active)
    } else {
        let category = env::install_path_category(&install_path);
        if category != env::InstallPathCategory::Local {
            let label = match category {
                env::InstallPathCategory::System => "system",
                env::InstallPathCategory::Shared => "shared",
                _ => unreachable!(),
            };
            return VersionStatus::Shared(tv.display_version().to_string(), active, label);
        }
        if active {
            let outdated = if ls.outdated {
                p.is_version_outdated(config, tv).await
            } else {
                false
            };
            VersionStatus::Active(tv.display_version().to_string(), outdated)
        } else {
            VersionStatus::Inactive(tv.display_version().to_string())
        }
    }
}

static AFTER_LONG_HELP: &str = color_print::cstr!(
    r###"<bold><underline>Deprecation:</underline></bold>

The `-l` and `--local` flags are deprecated in favor of `--no-global`. mise warns about
them from 2027.1.0 and removes them in 2027.7.0."###
);

#[cfg(test)]
mod tests {
    use super::*;

    fn ba(short: &str) -> BackendArg {
        BackendArg::from(short.to_string())
    }

    /// The case from discussion #4491: the same tool installed twice, once from the
    /// registry and once straight from a backend, should both answer to its name.
    #[test]
    fn bare_name_matches_another_backend() {
        let requested = vec![ba("navi")];
        assert!(matches_requested_tool(
            &requested,
            &ba("cargo:https://github.com/denisidoro/navi")
        ));
        assert!(matches_requested_tool(&requested, &ba("navi")));
        assert!(matches_requested_tool(
            &requested,
            &ba("github:denisidoro/navi")
        ));
    }

    /// Naming a backend is a narrowing request, so it must not pull in the others.
    #[test]
    fn explicit_backend_matches_only_itself() {
        let requested = vec![ba("github:jqlang/jq")];
        assert!(matches_requested_tool(&requested, &ba("github:jqlang/jq")));
        assert!(!matches_requested_tool(&requested, &ba("jq")));
    }

    /// Matching is on the whole trailing segment, not a prefix, so neighbouring tool
    /// names stay separate.
    #[test]
    fn unrelated_tool_does_not_match() {
        let requested = vec![ba("node")];
        assert!(!matches_requested_tool(&requested, &ba("npm:node-gyp")));
        assert!(!matches_requested_tool(&requested, &ba("nodemon")));
    }

    /// A registry alias resolves before any of this, so the two spellings are already the
    /// same `BackendArg` and match on plain equality rather than by name.
    #[test]
    fn registry_aliases_still_match() {
        assert!(matches_requested_tool(&[ba("node")], &ba("nodejs")));
        assert!(matches_requested_tool(&[ba("nodejs")], &ba("node")));
    }

    #[test]
    fn no_filter_entries_match_nothing() {
        assert!(!matches_requested_tool(&[], &ba("node")));
    }

    /// `--grouped` heads the pipx section `pypi`, so `--backend` has to take that name back.
    #[test]
    fn backend_flag_accepts_the_grouped_heading() {
        for name in ["pypi", "pipx"] {
            assert_eq!(name.parse::<BackendType>().unwrap(), BackendType::Pipx);
        }
        assert_eq!(BackendType::Pipx.to_string(), "pypi");
    }
}
