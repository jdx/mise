use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use console::style;
use itertools::Itertools;
use jdx_err::Result;
use serde::Serialize;

use crate::backend::{Backend, VersionInfo};
use crate::config::config_file::config_trust_root;
use crate::config::config_file::idiomatic_version::package_json;
use crate::config::{self, Config};
use crate::errors::Untrusted;
use crate::file::display_path;
use crate::semver::{is_npm_semver_range_query, npm_semver_range_filter};
use crate::toolset::{
    ResolveOptions, ToolRequest, ToolSource, ToolVersion, ToolsetBuilder, names_a_release,
    resolve_sub_base,
};
use crate::version::VERSION_PLAIN;
use mise_config::env::EnvDirective;

/// Summarize what mise sets up here
///
/// Prints the config files that apply, the tools they select and whether each
/// is installed, the tasks, the names of the environment variables `[env]`
/// declares, the lockfiles, and any config left unloaded because it is not
/// trusted. It is the first command to run in a project you have not seen,
/// and the one to point a coding agent at.
///
/// `mise status` only reads. An untrusted config is listed, never loaded, and
/// nothing asks to trust it, so the summary is safe to run in a checkout you
/// have not read. It runs as if `--offline` were given: versions resolve from
/// what is installed and cached, and a remote task include is skipped with a
/// warning. Environment variables are listed by name, with the files and
/// scripts that set more; `mise env` prints the values. A trusted config loads
/// as it does for any mise command, templates and `[env]` included.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example("mise status", help = "Summarize the project in the current directory"),
    example(
        "mise status --json",
        help = "The same summary as JSON, for scripts and agents"
    )
)]
pub(crate) struct Status {
    /// Output in JSON format
    #[usage(short = 'J', long)]
    json: bool,
}

#[derive(Debug, Serialize)]
struct Report {
    version: String,
    cwd: Option<PathBuf>,
    config_files: Vec<ConfigFileStatus>,
    tools: Vec<ToolStatus>,
    tasks: Vec<TaskStatus>,
    /// Set only when the tasks could not be listed
    #[serde(skip_serializing_if = "Option::is_none")]
    tasks_error: Option<String>,
    env: EnvStatus,
    lockfiles: Vec<PathBuf>,
}

#[derive(Debug, Serialize)]
struct ConfigFileStatus {
    path: PathBuf,
    global: bool,
    /// Whether mise loaded it. An untrusted config is skipped.
    loaded: bool,
    /// Why mise skipped it, and what would load it
    #[serde(skip_serializing_if = "Option::is_none")]
    untrusted: Option<String>,
}

#[derive(Debug, Serialize)]
struct ToolStatus {
    name: String,
    request: String,
    version: String,
    installed: bool,
    source: String,
    /// Whether the request comes from a global config file
    global: bool,
    /// False when nothing installed, locked or cached confirms a version for the request;
    /// `version` is then the request
    resolved: bool,
}

impl ToolStatus {
    fn new(request: &ToolRequest, version: Option<&String>) -> Self {
        Self {
            name: request.ba().short.clone(),
            request: request.version(),
            version: version.cloned().unwrap_or_else(|| request.version()),
            installed: false,
            source: request.source().to_string(),
            // A version from `MISE_NODE_VERSION` or the command line has no file; it overrides
            // the project, so it is shown with the project's tools.
            global: request
                .source()
                .path()
                .is_some_and(config::is_global_config),
            resolved: version.is_some(),
        }
    }
}

#[derive(Debug, Serialize)]
struct TaskStatus {
    name: String,
    description: String,
    source: PathBuf,
    global: bool,
}

#[derive(Debug, Default, Serialize)]
struct EnvStatus {
    /// Variables `[env]` sets, in the order mise applies them
    names: Vec<String>,
    /// Variables `[env]` requires something else to set
    required: Vec<String>,
    /// Dotenv files `_.file` loads
    files: Vec<String>,
    /// Scripts `_.source` runs
    scripts: Vec<String>,
    /// Entries `_.path` adds to `PATH`
    paths: Vec<String>,
    /// Virtualenvs `_.python.venv` activates
    venvs: Vec<String>,
    /// Env plugins a config loads
    modules: Vec<String>,
}

impl Status {
    pub(crate) async fn run(self) -> Result<()> {
        // Reading is not consent: an untrusted config is reported, never loaded or prompted for.
        config::config_file::require_strict_trust();
        config::skip_untrusted_configs();
        // A remote include would be fetched; it is skipped with a warning naming it.
        config::skip_remote_task_includes();
        let config = Config::get().await?;
        let report = report(&config).await?;
        if self.json {
            miseprintln!("{}", serde_json::to_string_pretty(&report)?);
        } else {
            print_report(&report)?;
        }
        Ok(())
    }
}

async fn report(config: &Arc<Config>) -> Result<Report> {
    // Like `hook-env`: what is installed or cached decides, and nothing is fetched.
    let opts = ResolveOptions {
        offline: true,
        ..Default::default()
    };
    let ts = ToolsetBuilder::new()
        .with_resolve_options(opts.clone())
        .build(config)
        .await?;
    let mut tools = vec![];
    for (backend, tvl) in ts.list_versions_by_plugin() {
        // A tool's requests resolve in order and stop at the first that fails, keeping the
        // versions before it, so `versions[i]` is `requests[i]`. Each request after that is
        // resolved here on its own. One that still fails, such as dotnet `lts` offline with no
        // cache, is the project's all the same and is listed as requested.
        for (i, tr) in tvl.requests.iter().enumerate() {
            if !tr.is_os_supported() {
                continue;
            }
            let tv = match tvl.versions.get(i) {
                Some(tv) => Some(tv.clone()),
                None => tr.resolve(config, &opts).await.ok(),
            };
            let Some(tv) = tv else {
                tools.push(ToolStatus::new(tr, None));
                continue;
            };
            let installed = backend.is_version_installed(config, &tv, true);
            let confirmed = confirmed_version(config, &backend, &tv, installed).await;
            let status = ToolStatus::new(&tv.request, Some(&tv.version));
            tools.push(ToolStatus {
                installed,
                resolved: confirmed.is_some(),
                version: confirmed.unwrap_or_else(|| status.request.clone()),
                ..status
            });
        }
    }

    let (tasks, tasks_error) = match config.tasks().await {
        Ok(tasks) => (
            tasks
                .values()
                .filter(|t| !t.hide)
                .map(|t| TaskStatus {
                    name: if t.display_name.is_empty() {
                        t.name.clone()
                    } else {
                        t.display_name.clone()
                    },
                    description: t.description.clone(),
                    source: t.config_source.clone(),
                    global: t.global,
                })
                .collect(),
            None,
        ),
        Err(err) => (vec![], Some(format!("{err:#}"))),
    };

    // After loading tasks, which records the untrusted task files it skipped.
    let skipped = config::skipped_untrusted_configs_with_reasons();
    // Lowest precedence first, as `mise config ls` prints them.
    let mut config_files = config
        .config_files
        .keys()
        .rev()
        .map(|path| ConfigFileStatus {
            path: path.clone(),
            global: config::is_global_config(path),
            loaded: true,
            untrusted: None,
        })
        .collect_vec();
    config_files.extend(skipped.iter().map(|(path, why)| ConfigFileStatus {
        path: path.clone(),
        global: config::is_global_config(path),
        loaded: false,
        untrusted: Some(untrusted_note(path, why)),
    }));
    let load_order = config::config_paths_in_load_order().await;
    let config_files = sort_by_precedence(config_files, &load_order);

    let mut env = EnvStatus::default();
    for cf in config.config_files.values().rev() {
        for directive in cf.env_entries()? {
            env.add(directive);
        }
    }

    // The root lockfiles go to, which is none when the monorepo keeps them per project.
    let monorepo_root = config.monorepo_lockfile_root();
    // A skipped config's lockfile counts too: it is only a file that exists, and the project
    // still has it. A skipped task file is not a config and has no lockfile of its own.
    let lockfiles = config_files
        .iter()
        .filter(|cf| !cf.global && (cf.loaded || load_order.contains(&cf.path)))
        .map(|cf| crate::lockfile::lockfile_path_for_config(&cf.path, monorepo_root.as_deref()).0)
        .filter(|lockfile| crate::lockfile::lockfile_exists(lockfile) && lockfile.is_file())
        .unique()
        .collect();

    Ok(Report {
        version: VERSION_PLAIN.to_string(),
        cwd: crate::dirs::CWD.clone(),
        config_files,
        tools,
        tasks,
        tasks_error,
        env,
        lockfiles,
    })
}

/// Puts each skipped config where it would have loaded, keeping the loaded ones in their order.
///
/// The skipped ones are not in `Config::config_files`, so their place comes from `load_order`,
/// every config path mise looks at, idiomatic version files included, from the highest
/// precedence down. A loaded file that list does not name keeps the place of the file before it.
fn sort_by_precedence(
    config_files: Vec<ConfigFileStatus>,
    load_order: &[PathBuf],
) -> Vec<ConfigFileStatus> {
    let order = load_order.iter().rev().collect_vec();
    let mut last = 0;
    let mut keyed = config_files
        .into_iter()
        .map(|cf| {
            let key = match order.iter().position(|p| **p == cf.path) {
                Some(i) => i,
                None if cf.loaded => last,
                None => usize::MAX,
            };
            if cf.loaded {
                last = key;
            }
            (key, cf)
        })
        .collect_vec();
    // stable, so files with the same place keep their order
    keyed.sort_by_key(|(key, _)| *key);
    keyed.into_iter().map(|(_, cf)| cf).collect()
}

/// An npm range picks the newest cached release it covers, as the resolver does online: only
/// for a request from `package.json`, the one source whose ranges mise reads (it warns about a
/// range anywhere else and matches nothing), and with the release-age cutoff applied to both
/// the listed and the published date.
async fn cached_range_match(
    config: &Arc<Config>,
    backend: &Arc<dyn Backend>,
    tv: &ToolVersion,
    range: &str,
) -> Option<String> {
    if !matches!(
        tv.request.source(),
        ToolSource::IdiomaticVersionFile(path) if package_json::is_package_json(path)
    ) {
        return None;
    }
    let mut matches = match tv.before_date {
        Some(before) => {
            let listed = backend
                .list_remote_versions_with_info_with_refresh(config, false)
                .await
                .ok()?;
            let versions = VersionInfo::filter_by_date(listed.clone(), before)
                .into_iter()
                .map(|v| v.version)
                .collect_vec();
            let mut matches = npm_semver_range_filter(&versions, range)?;
            backend
                .drop_matches_published_after_cutoff(config, &mut matches, &listed, before, range)
                .await;
            matches
        }
        None => {
            let versions = backend
                .list_remote_versions_with_refresh(config, false)
                .await
                .ok()?;
            npm_semver_range_filter(&versions, range)?
        }
    };
    matches.pop()
}

/// The version `tv` stands for, when something mise has confirms one.
///
/// An offline resolve that looked nothing up hands back what it was given (`latest`, a prefix
/// such as `20`, an uncached alias) and marks it unconfirmed; a lazy tool left for its first
/// run is deferred the same way. Anything else the resolver produced stands. For the two, only
/// the cached version list can still answer, read from the cache alone while offline: the
/// backend picks the version for the request from it, with the request's own options.
/// The request is expanded first: an alias once, a `sub-N:` subtracted from the cached latest or
/// base.
async fn confirmed_version(
    config: &Arc<Config>,
    backend: &Arc<dyn Backend>,
    tv: &ToolVersion,
    installed: bool,
) -> Option<String> {
    if installed || tv.resolved_from_lockfile() || !(tv.is_unconfirmed() || tv.is_deferred()) {
        return Some(tv.version.clone());
    }
    // The lookup starts from the request, expanded the way the resolver expands it, not from
    // what came back, which may already be expanded or stripped. An explicit `prefix:` takes no
    // alias; a `sub-N:` resolves its base's alias in `resolve_sub_base`.
    let expanded = match &tv.request {
        ToolRequest::Version { version, .. } => config
            .resolve_alias(backend, version)
            .await
            .unwrap_or_else(|_| version.clone()),
        ToolRequest::Prefix { prefix, .. } => format!("prefix:{prefix}"),
        request => request.version(),
    };
    // A `sub-N:` is subtracted from the cached latest or base first, leaving a prefix (`25`);
    // a `prefix:` is looked up without it. What names what it installs needs no lookup: a ref,
    // a path, or a plain version that names a release. The release rule is for plain versions
    // only, since `prefix:20.11.1` has the dots of one.
    let query = match expanded.split_once(':') {
        Some((part, base)) if part.starts_with("sub-") => {
            let sub = &part["sub-".len()..];
            resolve_sub_base(config, backend, sub, base, tv.before_date, false)
                .await
                .ok()?
        }
        Some(("prefix", prefix)) => prefix.to_string(),
        Some(("ref" | "tag" | "branch" | "rev" | "path", _)) => return Some(expanded),
        _ if is_npm_semver_range_query(&expanded) => {
            return cached_range_match(config, backend, tv, &expanded).await;
        }
        _ if expanded == "system" || names_a_release(backend, &expanded) => {
            return Some(expanded);
        }
        _ => expanded,
    };
    let query = (query != "latest").then_some(query);
    backend
        .latest_version_with_selection_options(
            config,
            query,
            &tv.request.options(),
            tv.before_date,
            false,
        )
        .await
        .ok()
        .flatten()
}

fn untrusted_note(path: &Path, why: &Untrusted) -> String {
    match why {
        Untrusted::NotTrusted => format!(
            "not trusted: read it, then run `mise trust {}`",
            // the real path: a quoted `~` would not expand
            shell_words::quote(&config_trust_root(path).to_string_lossy())
        ),
        // as the warning for a skipped file words it
        _ => format!("it {} {}", why.problem(), why.remedy(path)),
    }
}

impl EnvStatus {
    fn add(&mut self, directive: EnvDirective) {
        fn push(list: &mut Vec<String>, item: String) {
            if !list.contains(&item) {
                list.push(item);
            }
        }
        match directive {
            EnvDirective::Val(key, ..)
            | EnvDirective::Default(key, ..)
            | EnvDirective::Age { key, .. } => push(&mut self.names, key),
            EnvDirective::Required(key, _) => push(&mut self.required, key),
            // A later config can remove what an earlier one set.
            EnvDirective::Rm(key, _) => self.names.retain(|k| *k != key),
            EnvDirective::File(file, _) => push(&mut self.files, file),
            EnvDirective::FileGroup(files, _) => {
                for file in files {
                    push(&mut self.files, file);
                }
            }
            EnvDirective::Source(script, _) => push(&mut self.scripts, script),
            EnvDirective::Path(path, _) => push(&mut self.paths, path),
            EnvDirective::PythonVenv { path, .. } => push(&mut self.venvs, path),
            EnvDirective::Module(name, ..) => push(&mut self.modules, name),
        }
    }

    fn is_empty(&self) -> bool {
        self.names.is_empty()
            && self.required.is_empty()
            && self.files.is_empty()
            && self.scripts.is_empty()
            && self.paths.is_empty()
            && self.venvs.is_empty()
            && self.modules.is_empty()
    }
}

/// One line standing in for what global config adds, which is the same in every project.
fn global_summary(what: &str, count: usize) -> String {
    let s = if count == 1 { "" } else { "s" };
    format!("and {count} {what}{s} from global config")
}

fn heading(title: &str) -> Result<()> {
    miseprintln!("\n{}", style(title).bold());
    Ok(())
}

fn print_report(report: &Report) -> Result<()> {
    let here = report
        .cwd
        .as_deref()
        .map(display_path)
        .unwrap_or_else(|| "?".into());
    miseprintln!("mise {} in {here}", report.version);

    let project_configs = report
        .config_files
        .iter()
        .filter(|c| !c.global && c.loaded)
        .count();
    heading("Config files (lowest precedence first; `mise config ls`)")?;
    if report.config_files.is_empty() {
        miseprintln!("  none");
    }
    for cf in &report.config_files {
        let note = match (&cf.untrusted, cf.global) {
            (Some(why), _) => format!("  skipped, {why}"),
            (None, true) => "  (global)".into(),
            (None, false) => String::new(),
        };
        miseprintln!("  {}{note}", display_path(&cf.path));
    }
    if project_configs == 0 && report.config_files.iter().all(|c| c.loaded) {
        miseprintln!("  No project config here. `mise use <tool>@<version>` creates mise.toml.");
    }

    heading("Tools (`mise ls --current`)")?;
    let (global_tools, tools): (Vec<_>, Vec<_>) = report.tools.iter().partition(|t| t.global);
    if tools.is_empty() {
        miseprintln!("  none from the project");
    }
    let width = tools.iter().map(|t| t.name.len()).max().unwrap_or(0);
    for tool in &tools {
        let request = if tool.request == tool.version {
            String::new()
        } else {
            format!(" (requested {})", tool.request)
        };
        let state = if !tool.resolved {
            format!(
                "  {}",
                style("not resolved offline; `mise install` resolves it").yellow()
            )
        } else if tool.installed {
            String::new()
        } else {
            format!("  {}", style("missing").yellow())
        };
        miseprintln!("  {:width$}  {}{request}{state}", tool.name, tool.version);
    }
    if !global_tools.is_empty() {
        miseprintln!("  {}", global_summary("tool", global_tools.len()));
    }

    heading("Tasks (`mise run <task>`; `mise tasks ls`)")?;
    if let Some(err) = &report.tasks_error {
        miseprintln!("  could not list tasks: {err}");
    }
    let (global_tasks, tasks): (Vec<_>, Vec<_>) = report.tasks.iter().partition(|t| t.global);
    if report.tasks_error.is_none() && tasks.is_empty() {
        miseprintln!("  none from the project");
    }
    let width = tasks.iter().map(|t| t.name.len()).max().unwrap_or(0);
    for task in &tasks {
        let description = task.description.lines().next().unwrap_or_default();
        let line = format!("  {:width$}  {description}", task.name);
        miseprintln!("{}", line.trim_end());
    }
    if !global_tasks.is_empty() {
        miseprintln!("  {}", global_summary("task", global_tasks.len()));
    }

    heading("Environment (names only; `mise env` prints values)")?;
    let env = &report.env;
    if env.is_empty() {
        miseprintln!("  none");
    }
    let rows: [(&str, &Vec<String>); 7] = [
        ("sets", &env.names),
        ("requires", &env.required),
        ("loads", &env.files),
        ("sources", &env.scripts),
        ("adds to PATH", &env.paths),
        ("venv", &env.venvs),
        ("plugins", &env.modules),
    ];
    for (label, items) in rows {
        if !items.is_empty() {
            miseprintln!("  {label}: {}", items.join(", "));
        }
    }

    if report.config_files.iter().any(|c| !c.global) {
        heading("Lockfile")?;
        if report.lockfiles.is_empty() {
            miseprintln!("  none (`mise lock` writes one)");
        }
        for lockfile in &report.lockfiles {
            miseprintln!("  {}", display_path(lockfile));
        }
    }

    let mut next = BTreeSet::new();
    if report.config_files.iter().any(|c| c.untrusted.is_some()) {
        next.insert("Untrusted config was skipped: read it before trusting it.");
    }
    if report.tools.iter().any(|t| !t.installed) {
        next.insert("`mise install` installs the missing tools.");
    }
    if !next.is_empty() {
        heading("Next")?;
        for line in next {
            miseprintln!("  {line}");
        }
    }
    Ok(())
}
