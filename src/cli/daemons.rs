use crate::config::{Config, Settings, SettingsExt};
use crate::daemons::glue::DaemonSetExt;
use crate::daemons::{
    self,
    runtime::{self},
};
use crate::file::display_path;
use crate::ui::prompt::{self, Confirmation};
use itertools::Itertools;
use jdx_err::{Result, bail};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use usage_rs::complete::Candidate;

/// [experimental] Manage project daemons with pitchfork
///
/// Declare long-running processes in `[daemons]`, either as commands or as
/// service presets such as `postgres` and `redis`, and mise runs them under
/// pitchfork with the project's tools and environment. Requires
/// `experimental = true`.
///
/// With no subcommand, lists the project's daemons like `mise daemons ls`.
///
/// See https://mise.jdx.dev/daemons.html
#[derive(Debug, usage_rs::Args)]
#[usage(
    visible_alias = "daemon",
    args_conflicts_with_subcommands = true,
    example(
        "mise daemons start",
        help = "Start the default group, or every project daemon"
    ),
    example(
        "mise daemons logs api -n 50",
        help = "Show the last 50 lines of api's output"
    ),
    example("mise daemons stop", help = "Stop every registered project daemon")
)]
pub(crate) struct Daemons {
    #[usage(subcommand)]
    command: Option<Commands>,
    #[usage(flatten)]
    list: List,
}

#[derive(Debug, usage_rs::Subcommands)]
enum Commands {
    /// [experimental] Manage shared servers from global `[daemon_providers]`
    ///
    /// A shared server is one PostgreSQL, CockroachDB, or NATS server declared in
    /// your global config, with a separate database or account for each
    /// checkout that uses it. Not supported on Windows. See
    /// https://mise.jdx.dev/daemons/sharing.html#shared-server-providers
    #[usage(
        example("mise daemons providers ls", help = "List shared servers"),
        example(
            "mise daemons providers start local-postgres",
            help = "Start the shared server named local-postgres"
        )
    )]
    Providers(daemons::provider_commands::Providers),
    #[usage(name = "__provider-exec", hide = true)]
    ProviderExec(daemons::provider_commands::Exec),
    #[usage(name = "__resource", hide = true)]
    Resource(daemons::provider_commands::Resource),
    /// [experimental] Start project daemons and the daemons they depend on
    ///
    /// Installs missing tools and registers the project's daemons with pitchfork,
    /// then starts the selected daemons and waits until they are ready. With no
    /// names, starts the `default` group from `[daemon_groups]` when the project
    /// declares one, otherwise every project daemon.
    ///
    /// Select daemons by name (`api` or a qualified ID such as `shop/api`), by
    /// group with `--group NAME`, or all of them with `--all`. `--all` covers
    /// every daemon in this project, including those the `default` group leaves
    /// out; unlike pitchfork's own `--all`, it never reaches other projects, and
    /// it cannot be combined with names or `--group`. Other flags pass through
    /// to `pitchfork start`.
    #[usage(
        example(
            "mise daemons start",
            help = "Start the default group, or every daemon"
        ),
        example(
            "mise daemons start api",
            help = "Start api and the daemons it depends on"
        ),
        example(
            "mise daemons start --group backend",
            help = "Start a group declared in [daemon_groups]"
        )
    )]
    Start(Args),
    Register(Register),
    /// [experimental] Stop project daemons
    ///
    /// With no names, stops every daemon the project has registered, including
    /// daemons a removed group started. Data is kept. Select daemons
    /// as `mise daemons start` does: by name, with `--group NAME`, or with
    /// `--all`. Other flags pass through to `pitchfork stop`.
    #[usage(example("mise daemons stop postgres", help = "Stop one daemon"))]
    Stop(Args),
    /// [experimental] Restart project daemons
    ///
    /// Installs missing tools first and selects daemons as `mise daemons start`
    /// does: with no names, the `default` group when the project declares one,
    /// otherwise every project daemon. A changed daemon declaration takes effect
    /// on restart. Other flags pass through to `pitchfork restart`.
    #[usage(example(
        "mise daemons restart api",
        help = "Restart api with its current declaration"
    ))]
    Restart(Args),
    #[usage(visible_alias = "list")]
    Ls(List),
    Urls(UrlsArgs),
    /// [experimental] Show the output of project daemons
    ///
    /// Requires a running pitchfork supervisor. With no names, shows every
    /// daemon the project has registered. Flags such as `-n`, `--since`, and
    /// `--grep` pass through to `pitchfork logs`.
    #[usage(
        example(
            "mise daemons logs api -n 50",
            help = "Show the last 50 lines of api's output"
        ),
        example(
            "mise daemons logs --since 5min",
            help = "Show the last five minutes of output"
        )
    )]
    Logs(Args),
    /// [experimental] Show the status of project daemons
    ///
    /// Prints pitchfork's status for each selected daemon. With no names, covers
    /// every daemon the project has registered.
    #[usage(example("mise daemons status api", help = "Show the status of api"))]
    Status(Args),
    Tui(TuiArgs),
    Prune(Prune),
    #[usage(name = "__init", hide = true)]
    Init(Init),
    #[usage(name = "__container", hide = true)]
    Container(Container),
}

/// [experimental] Register project daemons for on-demand startup
///
/// Installs missing tools, validates daemon definitions and dependencies, and
/// registers the generated configuration with pitchfork without starting
/// anything. Covers every project daemon, including imported dependencies and
/// daemons outside the `default` group. Daemons that are already running keep
/// running.
///
/// A running pitchfork supervisor with its proxy enabled can then start a
/// registered HTTP daemon when a request reaches its hostname. See
/// https://mise.jdx.dev/daemons/worktrees.html#register-for-on-demand-startup
#[derive(Debug, usage_rs::Args)]
#[usage(example("mise daemons register", help = "Register every project daemon"))]
struct Register {}

#[derive(Debug, usage_rs::Args)]
#[usage(unknown_flags = "value")]
struct Args {
    /// Daemon names (short, such as `api`, or qualified, such as `shop/api`),
    /// `--group NAME`, and flags passed to pitchfork
    #[usage(
        allow_hyphen_values = true,
        trailing_var_arg = true,
        complete = complete_selectors
    )]
    args: Vec<String>,
}

/// [experimental] Open the pitchfork dashboard
///
/// Requires a running pitchfork supervisor. Takes `pitchfork tui` flags, not
/// daemon names.
#[derive(Debug, usage_rs::Args)]
#[usage(unknown_flags = "value")]
struct TuiArgs {
    /// Flags passed to `pitchfork tui`
    #[usage(allow_hyphen_values = true, trailing_var_arg = true)]
    args: Vec<String>,
}

/// [experimental] List project daemons
///
/// Shows each daemon's ID, status, and source without starting a supervisor or
/// registering configuration.
#[derive(Debug, Default, usage_rs::Args)]
#[usage(example(
    "mise daemons ls --json",
    help = "Include ports, URLs, and data directories"
))]
struct List {
    /// Output in JSON format, including ports, URLs, and data directories
    #[usage(long)]
    json: bool,

    /// Print the daemon and group names other subcommands accept, for shell completions
    #[usage(long, hide = true)]
    complete: bool,
}

/// [experimental] Remove daemon state left by deleted projects
///
/// Scans `$MISE_STATE_DIR/daemons/` for state that belongs to deleted projects,
/// including removed Git worktrees. For each one, stops its daemons, unregisters
/// its configuration, and deletes its state and data. Existing projects are not
/// touched.
///
/// A database that mise created for the deleted project on a shared PostgreSQL
/// or CockroachDB provider is dropped too, unless the project set `resource` to
/// share it. mise records these databases when it prepares a project's daemons,
/// so one created by an older mise for a project deleted before upgrading is
/// not found. The provider must be running; otherwise the project's state is
/// kept until a later prune can drop the database.
///
/// Use `--dry-run` to preview the paths and sizes. Removal cannot be undone and
/// asks for confirmation. Pass the global `--yes` flag to prune without a
/// prompt; entries that may belong to an unmounted volume or a deleted symlink
/// are then skipped and need a separate interactive confirmation.
///
/// pitchfork must be available. State is kept when mise cannot confirm that the
/// daemons have stopped or cannot unregister their configuration.
#[derive(Debug, usage_rs::Args)]
#[usage(
    example("mise daemons prune --dry-run", help = "Preview what would be removed"),
    example("mise daemons prune", help = "Review the list and confirm removal")
)]
struct Prune {
    /// Show what would be removed without deleting anything
    #[usage(long, short = 'n')]
    dry_run: bool,
}

/// [experimental] Show each daemon's URL and port
///
/// Lists every project daemon with its proxy hostname URL, the port it binds,
/// its proxy mode, and its status. A daemon's hostname does not change when
/// its port does, so an HTTP service can be addressed by URL while concurrent
/// checkouts keep separate ports. A daemon with no `port`, or with
/// `proxy = false`, gets no hostname and is listed without a URL. Each
/// project's table is followed by its project page URL and, in a linked Git
/// worktree, its stack page URL.
///
/// See https://mise.jdx.dev/daemons/worktrees.html#stable-urls-per-worktree
#[derive(Debug, Default, usage_rs::Args)]
#[usage(example("mise daemons urls", help = "Show the URLs for this checkout"))]
struct UrlsArgs {
    /// Output in JSON format, including ports, URLs, and data directories
    #[usage(long)]
    json: bool,
}

#[derive(Debug, usage_rs::Args)]
struct Init {
    preset: String,
    data: PathBuf,
    /// Database name, as configurations generated before `--context` passed it.
    legacy_database: Option<String>,
    /// Resolved preset ports and options as a JSON object.
    #[usage(long)]
    context: Option<String>,
}

/// Runs a container daemon on Windows, where its `run` cannot be a shell script.
#[derive(Debug, usage_rs::Args)]
struct Container {
    /// The container to run, as JSON.
    #[usage(long)]
    context: String,
}

impl Daemons {
    pub(crate) fn starts(&self) -> bool {
        matches!(
            self.command,
            Some(Commands::Start(_) | Commands::Restart(_) | Commands::Register(_))
        )
    }

    /// Whether this is the query completion starts, which nobody typed.
    pub(crate) fn is_completion_query(&self) -> bool {
        match &self.command {
            Some(Commands::Ls(list)) => list.complete,
            None => self.list.complete,
            _ => false,
        }
    }

    /// The action and arguments of a subcommand that selects daemons.
    fn selecting(&self) -> Option<(&'static str, &[String])> {
        match self.command.as_ref()? {
            Commands::Start(args) => Some(("start", &args.args)),
            Commands::Stop(args) => Some(("stop", &args.args)),
            Commands::Restart(args) => Some(("restart", &args.args)),
            Commands::Logs(args) => Some(("logs", &args.args)),
            Commands::Status(args) => Some(("status", &args.args)),
            _ => None,
        }
    }

    pub(crate) async fn run(self) -> Result<()> {
        Settings::get().ensure_experimental(mise_config::experimental::DAEMONS.what)?;
        Settings::ensure_not_safe("managing daemons")?;
        let complete = self.is_completion_query();
        let (action, args, json) = match self.command {
            Some(Commands::Init(args)) => {
                // A pitchfork configuration generated before this command took
                // `--context` still passes the database positionally. Whether that
                // value means anything depends on the preset, so hand both along.
                return daemons::presets::initialize(
                    &args.preset,
                    &args.data,
                    args.context.as_deref(),
                    args.legacy_database.as_deref(),
                );
            }
            Some(Commands::Container(args)) => {
                return match daemons::container::supervise(&args.context).await? {
                    0 => Ok(()),
                    code => Err(crate::request_exit(code)),
                };
            }
            Some(Commands::Providers(args)) => return args.run().await,
            Some(Commands::ProviderExec(args)) => return args.run(),
            Some(Commands::Resource(args)) => return args.run().await,
            Some(Commands::Prune(args)) => return args.run().await,
            Some(Commands::Start(args)) => ("start", args.args, false),
            Some(Commands::Register(_)) => ("register", vec![], false),
            Some(Commands::Stop(args)) => ("stop", args.args, false),
            Some(Commands::Restart(args)) => ("restart", args.args, false),
            Some(Commands::Logs(args)) => ("logs", args.args, false),
            Some(Commands::Status(args)) => ("status", args.args, false),
            Some(Commands::Tui(args)) => ("tui", args.args, false),
            Some(Commands::Ls(list)) => ("ls", vec![], list.json),
            Some(Commands::Urls(list)) => ("urls", vec![], list.json),
            None => ("ls", vec![], self.list.json),
        };
        let config = Config::get().await?;
        let root = config
            .project_root
            .as_deref()
            .ok_or_else(|| jdx_err::err!("mise daemons requires a project configuration"))?;
        if complete {
            for line in completion_lines(config.daemons()?, root) {
                miseprintln!("{line}");
            }
            return Ok(());
        }
        // The dashboard is global to the supervisor, not one invocation per daemon root.
        if action == "tui" {
            if args.first().is_some_and(|arg| !arg.starts_with('-')) {
                bail!("mise daemons tui opens the dashboard; pass TUI flags, not daemon names");
            }
            let previous = runtime::read_state(root)?;
            let (config, ts) = crate::daemons::glue::toolset(&config, None).await?;
            let runtime =
                crate::daemons::glue::runtime_from_toolset(&config, &ts, Some(&previous.bin))
                    .await?;
            if !runtime.supervisor_up(root).await? {
                bail!("pitchfork supervisor is not running; run mise daemons start");
            }
            return runtime
                .exec(root, [vec!["tui".into()], args].concat())
                .await;
        }
        if action == "start" {
            hint_prunable_state();
        }
        let loaded = config.daemons()?;
        // The loop below shadows `root` with each project root it prepares.
        let project_root = root.to_path_buf();
        let mut roots = loaded.roots();
        // A main checkout whose daemons this worktree left out is not its to
        // register: that would rewrite the checkout's generated configuration.
        let left_out = loaded.skipped.iter().any(|(skipped, _)| skipped == root);
        if !left_out && !roots.iter().any(|r| r == root) {
            roots.push(root.to_path_buf());
        }
        let (requested_names, groups, mut flags) = split_args(action, &args)?;
        let all = take_all_flag(action, &requested_names, &groups, &mut flags)?;
        // `-q` and `--silent` are mise's own flags and never reach pitchfork, so
        // carry them over: the supervisor's startup log lines are output too.
        // The trailing flags may also hold them unconsumed, and pitchfork has no
        // `--silent`, so rewrite that one rather than forward it.
        if action == "start" {
            let settings = Settings::get();
            let given = flags.iter().any(|f| f == "--silent");
            flags.retain(|f| f != "--silent");
            if (settings.quiet || settings.silent || given)
                && !flags.iter().any(|f| f == "-q" || f == "--quiet")
            {
                flags.push("--quiet".into());
            }
        }
        // An import that could not be resolved is fatal only when this command
        // names it. Someone whose sibling checkout is missing can still list and
        // stop their own daemons; they are told what is unavailable and why.
        // Fatal only when this command names it, and only when the name means
        // that failure to this project: a group or a working import declared
        // nearer answers for the word instead. A qualified request is literal,
        // and an unresolved import never got an ID to be qualified with.
        if let Some((name, err)) = requested_names.iter().find_map(|requested| {
            match loaded.resolve_bare(&project_root, requested) {
                Some(daemons::BareName::Unresolved(err)) if !requested.contains('/') => {
                    Some((requested, err))
                }
                _ => None,
            }
        }) {
            bail!("cannot resolve [daemons.{name}]: {err}");
        }
        for ((_, name), err) in &loaded.import_errors {
            warn!("[daemons.{name}] is unavailable: {err}");
        }
        let install = matches!(action, "start" | "restart" | "register");
        let proxy = daemons::urls::proxy_settings();
        let selectors: Vec<Selector> = requested_names
            .iter()
            .map(|name| {
                let resolved = loaded.resolve_alias(name);
                if name.contains('/') {
                    return Ok(Selector::Name(resolved));
                }
                if let Some(selector) = bare_selector(loaded, &project_root, name) {
                    return Ok(selector);
                }
                let owner = loaded
                    .daemons
                    .values()
                    .find(|daemon| {
                        loaded.namespace_for(&daemon.root).is_some_and(|namespace| {
                            resolved == format!("{namespace}/{}", daemon.name)
                        })
                    })
                    .map(|daemon| daemon.root.as_path())
                    .unwrap_or(root);
                let previous = runtime::read_state(owner)?;
                // Bare names still address registered daemons after a namespace
                // edit, so users can stop them before the next start migrates.
                // Explicit qualified IDs always retain their literal meaning.
                let namespace = if !install && !previous.namespace.is_empty() {
                    previous.namespace
                } else {
                    match loaded.namespace_for(owner) {
                        Some(namespace) => namespace.to_owned(),
                        None => runtime::namespace(owner)?,
                    }
                };
                let daemon_name = resolved.rsplit('/').next().unwrap_or(&resolved);
                Ok(Selector::Name(format!("{namespace}/{daemon_name}")))
            })
            .chain(groups.iter().cloned().map(|g| Ok(Selector::Group(g))))
            .collect::<Result<_>>()?;
        let mut root_ids = Vec::new();
        let mut root_sets = Vec::new();
        for root in &roots {
            let previous = runtime::read_state(root)?;
            let namespace = match loaded.namespace_for(root) {
                Some(namespace) => namespace.to_string(),
                None if previous.namespace.is_empty() => runtime::namespace(root)?,
                None => previous.namespace.clone(),
            };
            let set = loaded.for_root(root);
            let mut ids = if install { Vec::new() } else { previous.ids };
            // An imported daemon is keyed by qualified ID, so take the name
            // from the daemon rather than the map key.
            ids.extend(
                set.daemons
                    .values()
                    .map(|daemon| format!("{namespace}/{}", daemon.name)),
            );
            root_ids.push(ids);
            root_sets.push(set);
        }
        // A pitchfork group can name daemons outside the project, so only groups
        // declared in [daemon_groups] are accepted here.
        for group in &groups {
            if !root_sets.iter().any(|set| set.group(group).is_some()) {
                // A group is an alias in the configuration, not persisted state, so a
                // removed one cannot be expanded. Daemons it started are still tracked
                // by name, which is the way back to them.
                let hint = if install {
                    "declare the group in [daemon_groups] or use pitchfork directly for its own groups"
                } else {
                    "declare the group in [daemon_groups], or run `mise daemons ls` to name daemons a removed group started"
                };
                bail!("no [daemon_groups] entry named {group:?}; {hint}");
            }
        }
        // Validate the entire request before any root installs tools or changes state.
        for selector in &selectors {
            if !root_ids
                .iter()
                .zip(&root_sets)
                .any(|(ids, set)| ids.iter().any(|id| selects(set, id, selector)))
            {
                bail!("no matching project daemons for {:?}", selector.name());
            }
        }
        // Resolve dependencies against each owner's complete declarations, so
        // imported daemons can bring their own local dependencies with them.
        let mut owner_configs = std::collections::HashMap::new();
        let starting = if install {
            let mut candidates = daemons::DaemonSet::default();
            let mut index = 0;
            while index < roots.len() {
                let root = roots[index].clone();
                index += 1;
                let scoped = crate::daemons::glue::config_for_root(&config, &root).await?;
                if project_root.starts_with(&root) && !loaded.runs_shared(&root) {
                    scoped.seed_daemons(loaded.for_root(&root));
                }
                let declarations = scoped.daemons()?;
                for dependency_root in declarations.roots() {
                    if !roots.contains(&dependency_root) {
                        // Every root travels with its ids and its set; the three
                        // are zipped below and a short list drops the tail.
                        root_sets.push(declarations.for_root(&dependency_root));
                        roots.push(dependency_root);
                        root_ids.push(Vec::new());
                    }
                }
                let set = declarations.for_root(&root);
                for daemon in set.daemons.values() {
                    let namespace = set.namespace_for(&root).unwrap_or_default();
                    let id = format!("{namespace}/{}", daemon.name);
                    if let Some(other) = candidates.daemons.insert(id.clone(), daemon.clone())
                        && other.root != daemon.root
                    {
                        bail!(
                            "daemon {id} is declared in both {} and {}; give the projects distinct namespaces",
                            other.root.display(),
                            daemon.root.display()
                        );
                    }
                }
                candidates.namespaces.extend(set.namespaces);
                owner_configs.insert(root.clone(), scoped);
            }
            // Expanded the same way selection expands them, so starting a
            // group gathers the daemons it names rather than nothing.
            let requested = root_ids
                .iter()
                .zip(&root_sets)
                .flat_map(|(ids, set)| {
                    let root_selectors = effective_selectors(&selectors, set, action, all);
                    ids.iter()
                        .filter(move |id| {
                            root_selectors.is_empty()
                                || root_selectors.iter().any(|s| selects(set, id, s))
                        })
                        .cloned()
                })
                .collect::<Vec<_>>();
            let starting = candidates.with_dependencies(&requested);
            // Dropping a dependency on an unresolved import keeps the generated
            // config valid, but starting the daemon anyway would run it without
            // something it declared it needs. Say which import is missing.
            daemons::ensure_not_blocked(loaded, &starting, None)?;
            if action != "register" {
                daemons::presets::ensure_set_runnable_as_user(&starting)?;
            }
            starting
        } else {
            daemons::DaemonSet::default()
        };
        let mut pending = Vec::new();
        let mut rows = Vec::new();
        // The hostname components each listed root contributes, for the stack
        // and project pages `mise daemons urls` prints alongside the daemons.
        let mut listed_roots: Vec<(PathBuf, Option<daemons::urls::RootLabels>)> = Vec::new();
        let mut matched = false;
        // Whether mise has ever registered daemons for any of these roots.
        let mut registered = false;
        let mut root_entries: Vec<_> = roots
            .into_iter()
            .zip(root_ids)
            .zip(root_sets)
            .map(|((root, ids), root_set)| (root, ids, root_set))
            .collect();
        if install {
            // Startup holds project locks until execution. Acquire them in a
            // consistent order even when callers import the projects differently.
            root_entries.sort_by(|a, b| a.0.cmp(&b.0));
        }
        for (root, ids, root_set) in root_entries {
            // What this root contributes to the run: for a start that is the
            // dependency closure, which already accounts for daemons in other
            // projects that nothing named directly.
            let in_closure = install && !starting.for_root(&root).daemons.is_empty();
            if install && !in_closure && (!requested_names.is_empty() || root != project_root) {
                continue;
            }
            // Each root resolves the request against its own groups, so a `default`
            // group in one project never suppresses another project's daemons. This
            // is the one place selectors are resolved, from the set the request was
            // validated against rather than the per-root reload used for tools and
            // the generated configuration.
            let root_selectors = effective_selectors(&selectors, &root_set, action, all);
            if !in_closure
                && !root_selectors.is_empty()
                && !ids
                    .iter()
                    .any(|id| root_selectors.iter().any(|s| selects(&root_set, id, s)))
            {
                continue;
            }
            // The per-root configuration supplies this project's tools and env.
            let scoped = match owner_configs.remove(&root) {
                Some(scoped) => scoped,
                None => crate::daemons::glue::config_for_root(&config, &root).await?,
            };
            // What this invocation may act on, which for another project's root
            // is only what it imported.
            let requested = loaded.for_root(&root);
            // Another project's root, reached only because a daemon was imported
            // from it. An ancestor of this project is not that: its daemons are
            // declared in this project's own hierarchy, and the merged view is
            // what decides which of them a nearer config has taken over.
            // So is a main checkout running a shared daemon, even one this
            // project is nested in and so partly inherits.
            let foreign = loaded.runs_shared(&root)
                || (!requested.daemons.is_empty()
                    && requested.daemons.values().all(|daemon| daemon.imported));
            // Which daemons a root owns comes from the merged view, the same way
            // the auto lifecycle and task-required daemons resolve them, so a
            // name a nearer project redefines is registered and started once.
            //
            // Another project's root is the exception. This project knows only
            // the daemon it imported, and the generated configuration is
            // rewritten whole, so registering that alone would delete the
            // siblings sharing that file. Its own hierarchy is the complete set.
            let set = if foreign {
                scoped.daemons()?.for_root(&root)
            } else {
                // Seeded before the toolset is built, so this project installs
                // tools for the daemons it registers and not for a name a nearer
                // project took over.
                scoped.seed_daemons(root_set.clone());
                root_set.clone()
            };
            // What this invocation may act on or display. Registration still
            // uses the complete set above; only visibility narrows here.
            let visible = if foreign {
                set.restricted_to(&requested)
            } else {
                set.clone()
            };
            let mut previous = runtime::read_state(&root)?;
            registered |= !previous.namespace.is_empty();
            if set.daemons.is_empty() && previous.ids.is_empty() {
                continue;
            }
            // What this invocation will start here, plus whatever those daemons
            // depend on, since pitchfork starts dependencies with them. Their
            // tools are the ones installed and validated below.
            let here = set.restricted_to(&starting);
            let (scoped, ts) =
                crate::daemons::glue::toolset(&scoped, install.then_some(&here)).await?;
            let runtime =
                crate::daemons::glue::runtime_from_toolset(&scoped, &ts, Some(&previous.bin)).await;
            // A start or registration drops these from the state itself. Logs
            // are left alone, since they can outlive the daemon.
            if matches!(action, "ls" | "urls" | "status" | "stop")
                && let Ok(runtime) = &runtime
            {
                runtime.drop_forgotten(&root, &set, &mut previous).await;
            }
            if matches!(action, "ls" | "urls") {
                // Every listed root, labels or not. A root kept only by its
                // recorded ids declares nothing now and so contributes no
                // labels, and skipping it here would drop its daemons from the
                // listing entirely rather than showing them without URLs.
                listed_roots.push((root.clone(), set.labels.get(&root).cloned()));
                // Reported per root so a developer can see what a worktree costs
                // before deleting it (or before running `mise daemons prune`).
                let state_dir = daemons::state_dir(&root);
                let data_size = daemons::prune::dir_size(&state_dir.join("data"));
                let desired = set
                    .namespace_for(&root)
                    .unwrap_or(previous.namespace.as_str());
                // Keep active daemons visible under their registered IDs until
                // they can be stopped. Otherwise show only the new namespace.
                let active = if !previous.namespace.is_empty() && desired != previous.namespace {
                    match &runtime {
                        Ok(runtime) => runtime.active(&root, &previous).await?,
                        Err(_) => false,
                    }
                } else {
                    false
                };
                let listed = if active { &previous.namespace } else { desired };
                let mut ids: Vec<String> = previous
                    .ids
                    .iter()
                    .filter(|id| {
                        id.rsplit_once('/')
                            .is_some_and(|(namespace, _)| namespace == listed)
                            && (!foreign
                                || visible.find(id.rsplit('/').next().unwrap_or(id)).is_some())
                    })
                    .cloned()
                    .collect();
                for name in visible.daemons.values().map(|d| &d.name) {
                    // An existing registration already represents this daemon.
                    // New declarations always use the configured namespace,
                    // even while other daemons still run under the old one.
                    if ids.iter().any(|id| id.rsplit('/').next() == Some(name)) {
                        continue;
                    }
                    let id = if desired.is_empty() {
                        name.clone()
                    } else {
                        format!("{desired}/{name}")
                    };
                    ids.push(id);
                }
                for id in ids {
                    let name = id.rsplit('/').next().unwrap_or(&id);
                    let daemon = visible.find(name);
                    // Fall back to the last recorded allocation for a daemon
                    // that is no longer declared but may still be running.
                    let claim = daemon
                        .and_then(|d| d.port)
                        .or_else(|| previous.ports.get(name).copied());
                    let status = if let Ok(runtime) = &runtime
                        && !previous.namespace.is_empty()
                    {
                        runtime.status(&root, &id).await.ok()
                    } else {
                        None
                    };
                    let host = daemon.and_then(|d| d.host.as_deref());
                    rows.push(serde_json::json!({ "id": id, "name": name, "root": root, "source": daemon.map(|d| &d.source), "preset": daemon.and_then(|d| d.preset.as_ref()), "status": status.as_ref().and_then(|s| s["status"].as_str()).unwrap_or("available"), "pid": status.as_ref().and_then(|s| s["pid"].as_u64()), "port": claim.map(|c| c.port), "port_auto": claim.map(|c| c.is_auto()), "host": host, "url": host.map(|h| proxy.url(h)), "proxy": daemon.map(proxy_mode), "data_dir": daemon.and_then(|d| d.data_dir.as_ref()), "provider": daemon.and_then(|d| d.provider.as_ref()).map(|b| &b.provider.name), "resource": daemon.and_then(|d| d.provider.as_ref()).map(|b| &b.resource), "ownership": if daemon.is_some_and(|d| d.provider.is_some()) { "consumer" } else { "project" }, "state_dir": state_dir, "data_size": data_size, "data_size_human": daemons::prune::human_size(data_size) }));
                }
                continue;
            }
            let runtime = runtime?;
            if install {
                daemons::providers::install_set(&here).await?;
                // An unrelated daemon is registered but not started, so a
                // missing tool or task reference of its own must not fail this
                // command.
                crate::daemons::glue::validate_tools(&here, &scoped, &ts).await?;
                here.validate_tasks(&scoped).await?;
                // This root's own configuration, which the check above cannot
                // see: a referenced project declares its own imports.
                daemons::ensure_not_blocked(&set, &here, Some(&root))?;
            }
            let launching = starting_names(&set, &ids, &root_selectors, &here);
            let (state, _project_lock) = if install {
                let (state, lock) = runtime
                    .prepare(
                        &root,
                        &set,
                        true,
                        !foreign,
                        if action == "register" {
                            &[]
                        } else {
                            &launching
                        },
                    )
                    .await?;
                (state, Some(lock))
            } else {
                (previous, None)
            };
            if action == "register" {
                matched = true;
                miseprintln!("Registered daemons for {}", display_path(&root));
                continue;
            }
            // `root_selectors` came from the same set the request was validated
            // against, so selection cannot disagree with that validation.
            let mut selected: Vec<_> = state
                .ids
                .iter()
                .filter(|id| {
                    if install {
                        // The closure already answered this, including
                        // dependencies in projects nothing named directly.
                        set.find(id.rsplit('/').next().unwrap_or(id))
                            .is_some_and(|daemon| starting.contains(daemon))
                    } else {
                        root_selectors.is_empty()
                            || root_selectors.iter().any(|s| selects(&set, id, s))
                    }
                })
                .cloned()
                .collect();
            if foreign && !install {
                // Registering another project's daemons does not mean stopping
                // them; only the ones this project asked for.
                selected.retain(|id| {
                    requested
                        .find(id.rsplit('/').next().unwrap_or(id))
                        .is_some()
                });
            }
            if selected.is_empty() {
                continue;
            }
            matched = true;
            if action == "logs" && !runtime.supervisor_up(&root).await? {
                bail!("pitchfork supervisor is not running; run mise daemons start");
            }
            if action == "status" {
                for id in selected {
                    runtime
                        .exec(&root, [vec!["status".into(), id], flags.clone()].concat())
                        .await?;
                }
            } else {
                let mut forwarded = vec![action.into()];
                forwarded.extend(selected.iter().cloned());
                forwarded.extend(flags.clone());
                if install {
                    pending.push((
                        runtime,
                        root,
                        forwarded,
                        selected,
                        state.ports.clone(),
                        _project_lock,
                    ));
                } else {
                    runtime.exec(&root, forwarded).await?;
                }
            }
        }
        // Register and validate every dependency root before pitchfork starts
        // anything, regardless of the order projects appear in the config.
        for (runtime, root, forwarded, selected, ports, _project_lock) in pending {
            runtime
                .start(&root, forwarded, &selected, &ports, false)
                .await?;
        }
        if matches!(action, "ls" | "urls") {
            if json {
                miseprintln!("{}", serde_json::to_string_pretty(&rows)?);
            } else if action == "ls" {
                let mut table =
                    crate::ui::table::MiseTable::new(false, &["Daemon", "Status", "Source"]);
                for row in rows {
                    table.add_row(vec![
                        comfy_table::Cell::new(row["id"].as_str().unwrap_or_default()),
                        comfy_table::Cell::new(row["status"].as_str().unwrap_or_default()),
                        comfy_table::Cell::new(row["source"].as_str().unwrap_or_default()),
                    ]);
                }
                table.print()?;
            } else {
                print_urls(&rows, &listed_roots, proxy)?;
            }
        } else if !matched
            // Every daemon has been removed: there is nothing to report, stop,
            // or register, which is not the same as a project that has none.
            && !(registered
                && selectors.is_empty()
                && loaded.daemons.is_empty()
                && loaded.import_errors.is_empty()
                && matches!(action, "status" | "stop" | "register"))
        {
            bail!("no matching project daemons; define [daemons] in mise.toml");
        }
        Ok(())
    }
}

impl Prune {
    async fn run(self) -> Result<()> {
        let base = daemons::prune::base_dir();
        // Said here, where someone is reading prune's output, rather than from
        // the scan itself, which runs on ordinary commands too.
        for entry in daemons::prune::scan(&base)? {
            if let Some(why) = entry.unreadable_root() {
                warn!("{why}");
            }
        }
        let orphans = daemons::prune::orphans(&base)?;
        if orphans.is_empty() {
            info!(
                "no daemon state from deleted projects under {}",
                display_path(&base)
            );
            return Ok(());
        }
        // Entries whose absence proves less than it appears are never mixed in
        // with the rest: they get their own listing and their own answer, so
        // approving the confirmed ones never approves these too.
        let (uncertain, confirmed): (Vec<_>, Vec<_>) = orphans
            .into_iter()
            .partition(|entry| entry.ambiguity().is_some());
        let mut selected = self.decide(confirmed, None)?;
        if !uncertain.is_empty() {
            for entry in &uncertain {
                if let Some(why) = entry.ambiguity() {
                    warn!("{why}");
                }
            }
            selected.extend(self.decide(uncertain, Some("that may still be in use"))?);
        }
        if selected.is_empty() {
            return Ok(());
        }
        // Pitchfork is resolved once from the ambient configuration; each entry
        // falls back to the executable its own state recorded.
        let config = Config::get().await?;
        let (config, ts) = crate::daemons::glue::toolset(&config, None).await?;
        for (entry, size) in &selected {
            let runtime =
                crate::daemons::glue::runtime_from_toolset(&config, &ts, Some(&entry.state.bin))
                    .await
                    .ok();
            if daemons::prune::remove(entry, runtime.as_ref()).await?
                == daemons::prune::Outcome::Removed
            {
                info!(
                    "removed {} ({})",
                    display_path(&entry.dir),
                    daemons::prune::human_size(*size)
                );
            }
        }
        Ok(())
    }

    /// Reports one group of entries and returns those to remove, with their
    /// sizes.
    ///
    /// `caveat`, when present, marks a group whose absence proves less than it
    /// appears. Such a group is only ever removed on an explicit answer: the
    /// global `--yes` does not carry to it, and neither does the answer given
    /// for the ordinary group.
    fn decide(
        &self,
        entries: Vec<daemons::prune::Entry>,
        caveat: Option<&str>,
    ) -> Result<Vec<(daemons::prune::Entry, u64)>> {
        if entries.is_empty() {
            return Ok(vec![]);
        }
        let sized: Vec<_> = entries
            .into_iter()
            .map(|entry| {
                let size = daemons::prune::dir_size(&entry.dir);
                (entry, size)
            })
            .collect();
        for line in daemons::prune::describe(&sized) {
            if self.dry_run {
                info!("{line} {}", console::style("[dryrun]").bold());
            } else {
                info!("{line}");
            }
        }
        if self.dry_run {
            return Ok(vec![]);
        }
        if Settings::get().yes {
            // `--yes` answers the question prune would have asked. For a group
            // whose absence proves less than it appears, that question was
            // never "delete these too?" -- it is one only a person looking at
            // the paths can answer, so the flag skips the group rather than
            // approving it.
            if caveat.is_some() {
                warn!("keeping state that may still be in use; prune without --yes to decide");
                return Ok(vec![]);
            }
            return Ok(sized);
        }
        let total: u64 = sized.iter().map(|(_, size)| size).sum();
        let databases: usize = sized
            .iter()
            .map(|(entry, _)| entry.state.resources.len())
            .sum();
        let message = format!(
            "remove {} daemon state director{}{} and {} of data{}?",
            sized.len(),
            if sized.len() == 1 { "y" } else { "ies" },
            caveat.map(|c| format!(" {c}")).unwrap_or_default(),
            daemons::prune::human_size(total),
            match databases {
                0 => String::new(),
                1 => ", and drop 1 provider database".to_string(),
                n => format!(", and drop {n} provider databases"),
            },
        );
        // Defaults to no: the data is gone for good once this proceeds.
        match prompt::confirm_with_default(message, false)? {
            Confirmation::Yes => Ok(sized),
            // An unanswered prompt is a refusal, not a decision to delete.
            Confirmation::No | Confirmation::Unanswered => Ok(vec![]),
            Confirmation::Unavailable if caveat.is_some() => {
                warn!("keeping state that may still be in use: nobody could be asked about it");
                Ok(vec![])
            }
            Confirmation::Unavailable => bail!(
                "mise daemons prune requires confirmation but there was nobody to ask; pass --yes to prune non-interactively"
            ),
        }
    }
}

/// Points at daemon state whose project directory no longer exists. The current
/// project cannot be among them: it is the directory mise is running in. Nothing
/// is deleted here; pruning is always explicit.
///
/// Counts only what a plain `mise daemons prune` would remove. State that needs
/// a person to look at it is not something to nag about on every start.
fn hint_prunable_state() {
    let Ok(orphans) = daemons::prune::orphans(&daemons::prune::base_dir()) else {
        return;
    };
    let count = orphans
        .iter()
        .filter(|entry| entry.ambiguity().is_none())
        .count();
    if count == 0 {
        return;
    }
    let plural = if count == 1 { "y" } else { "ies" };
    info!(
        "{count} daemon state director{plural} belong to deleted projects; run `mise daemons prune` to remove them"
    );
}

/// Print every daemon's stable hostname next to the port it actually binds,
/// grouped by project root, followed by the pages pitchfork serves for the
/// whole stack. A daemon with `proxy = false` is listed with its port alone, so
/// a database is visible here rather than looking absent.
fn print_urls(
    rows: &[serde_json::Value],
    roots: &[(PathBuf, Option<daemons::urls::RootLabels>)],
    proxy: &daemons::urls::ProxySettings,
) -> Result<()> {
    for (root, labels) in roots {
        let display = crate::file::display_path(root);
        miseprintln!("{display}");
        let mut table =
            crate::ui::table::MiseTable::new(false, &["Daemon", "URL", "Port", "Proxy", "Status"]);
        for row in rows
            .iter()
            .filter(|row| row["root"].as_str().map(std::path::Path::new) == Some(root.as_path()))
        {
            table.add_row(vec![
                comfy_table::Cell::new(row["id"].as_str().unwrap_or_default()),
                comfy_table::Cell::new(row["url"].as_str().unwrap_or("-")),
                comfy_table::Cell::new(
                    row["port"]
                        .as_u64()
                        .map(|port| port.to_string())
                        .unwrap_or_else(|| "-".into()),
                ),
                comfy_table::Cell::new(row["proxy"].as_str().unwrap_or("off")),
                comfy_table::Cell::new(row["status"].as_str().unwrap_or_default()),
            ]);
        }
        table.print()?;
        // A root that declares nothing now has no labels and so no pages. The
        // primary checkout has no stack page of its own either; its stack is
        // the project, so only a worktree prints both.
        let Some(labels) = labels else {
            continue;
        };
        // A `proxy = "@"` daemon is served where pitchfork's page would be.
        // Without a `primary_label` the project's address is the primary
        // checkout's own, so its daemon takes the project page.
        let served = |url: &str| rows.iter().any(|row| row["url"].as_str() == Some(url));
        if let Some(stack) = proxy.stack_url(labels)
            && !served(&stack)
        {
            miseprintln!("  stack:   {stack}");
        }
        if let Some(project) = proxy.project_url(labels)
            && !served(&project)
        {
            miseprintln!("  project: {project}");
        }
    }
    Ok(())
}

/// How the proxy treats a daemon: `off` when it opted out, otherwise what it
/// does with TLS. Pitchfork terminates TLS unless the daemon asked it not to,
/// so an unset `proxy_tls` reports that default rather than nothing.
fn proxy_mode(daemon: &daemons::Daemon) -> &str {
    if daemon.host.is_none() {
        return "off";
    }
    daemon
        .table
        .get("proxy_tls")
        .and_then(toml::Value::as_str)
        .unwrap_or("terminate")
}

/// Daemon names this invocation will launch, so only their ports are conflict
/// checked. Selectors are matched against qualified ids, exactly as the daemon
/// selection does: a bare name never matches a selector written as
/// `<namespace>/<name>`, which would drop that daemon from the check while it
/// still started.
/// What a bare word selects, or None for a daemon name the caller qualifies.
///
/// Asks this project what the word means, nearest declaration first. An import
/// becomes the ID it answers to; a group stays bare so `selects` expands it
/// against the project that declares it, which is also how a group in an
/// unrelated project keeps its own meaning.
fn bare_selector(loaded: &daemons::DaemonSet, project_root: &Path, name: &str) -> Option<Selector> {
    match loaded.resolve_bare(project_root, name) {
        Some(daemons::BareName::Import(id)) => Some(Selector::Name(id.to_string())),
        Some(daemons::BareName::Group) => Some(Selector::Group(name.to_string())),
        // An unresolved import has no ID; the caller refuses it separately, so
        // this only keeps the name intact.
        Some(daemons::BareName::Unresolved(_)) => Some(Selector::Name(name.to_string())),
        // A daemon this project's hierarchy declares claims the word. A group
        // selector never falls back to a daemon, so letting one answer here
        // would leave that daemon unstartable by its own short name.
        Some(daemons::BareName::Daemon) => None,
        // A group no project in this tree declares can still belong to one of
        // the other loaded roots, which resolves it itself.
        None => loaded
            .groups
            .iter()
            .any(|group| group.name == name)
            .then(|| Selector::Group(name.to_string())),
    }
}

fn starting_names(
    set: &daemons::DaemonSet,
    ids: &[String],
    selectors: &[Selector],
    here: &daemons::DaemonSet,
) -> Vec<String> {
    let named: Vec<String> = ids
        .iter()
        .filter(|id| selectors.is_empty() || selectors.iter().any(|s| selects(set, id, s)))
        .filter_map(|id| {
            let name = id.rsplit('/').next().unwrap_or(id);
            set.daemons.contains_key(name).then(|| name.to_string())
        })
        .collect();
    // Pitchfork starts a daemon's dependencies with it, so their ports are
    // about to be bound too and belong in the check. Naming only what the
    // selectors matched would let a dependency collide with another project
    // and say nothing.
    let mut names: Vec<String> = set
        .with_dependencies(&named)
        .daemons
        .values()
        .map(|daemon| daemon.name.clone())
        .collect();
    // `ids` records what this root already had. A root reached only because
    // something depends on it arrives with none, so the ids alone would name
    // nothing here while its daemons still start. `here` is this root's part of
    // the dependency closure, which is what the command actually launches.
    for daemon in here.daemons.values() {
        if !names.contains(&daemon.name) {
            names.push(daemon.name.clone());
        }
    }
    names
}

fn matches_name(id: &str, name: &str) -> bool {
    id == name || id.rsplit('/').next() == Some(name)
}

/// What the user asked for. A positional argument may name a daemon or a group and
/// is resolved per project root; `--group` only ever names a group, so it can never
/// fall back to a same-named daemon in an unrelated project.
#[derive(Debug, Clone, PartialEq)]
enum Selector {
    Name(String),
    Group(String),
}

impl Selector {
    /// The word the user typed, for a message that has to name it back.
    fn name(&self) -> &str {
        match self {
            Selector::Name(name) | Selector::Group(name) => name,
        }
    }
}

/// Whether `id`, a daemon of `set`'s project, is selected. Groups are looked up in
/// that same project, so membership never crosses a project boundary.
fn selects(set: &daemons::DaemonSet, id: &str, selector: &Selector) -> bool {
    match selector {
        Selector::Group(name) => set
            .expand(name)
            .is_some_and(|members| members.iter().any(|member| matches_name(id, member))),
        Selector::Name(name) => match set.expand(name) {
            Some(members) => members.iter().any(|member| matches_name(id, member)),
            None => matches_name(id, name),
        },
    }
}

/// The selectors to apply to one project. A bare `start` or `restart` uses that
/// project's own `default` group; a project without one still covers all of its
/// daemons. `restart` is included because it starts daemons, and would otherwise
/// start the ones a `default` group deliberately leaves out. `--all` asks for
/// every daemon, so it never narrows to the `default` group.
fn effective_selectors(
    selectors: &[Selector],
    set: &daemons::DaemonSet,
    action: &str,
    all: bool,
) -> Vec<Selector> {
    if selectors.is_empty()
        && !all
        && matches!(action, "start" | "restart")
        && set.group("default").is_some()
    {
        return vec![Selector::Group("default".into())];
    }
    selectors.to_vec()
}

/// Consume pitchfork's `--all`/`-a` from `start`, `stop` and `restart`, where it
/// means every daemon in this project. Pitchfork's own meaning reaches daemons of
/// other projects, and it cannot be combined with the IDs mise passes for the
/// project, so mise selects the project's daemons itself and drops the flag.
fn take_all_flag(
    action: &str,
    names: &[String],
    groups: &[String],
    flags: &mut Vec<String>,
) -> Result<bool> {
    if !matches!(action, "start" | "stop" | "restart") {
        return Ok(false);
    }
    // `flags` holds option values next to the options, so skip a value even when it
    // is literally `-a` or `--all`, as in `--cmd -a`.
    let mut kept = Vec::with_capacity(flags.len());
    let mut all = false;
    let mut pending = std::mem::take(flags).into_iter();
    while let Some(flag) = pending.next() {
        if flag == "--all" || flag == "-a" {
            all = true;
            continue;
        }
        let value = if takes_value(action, &flag) {
            pending.next()
        } else {
            None
        };
        kept.push(flag);
        kept.extend(value);
    }
    *flags = kept;
    if all && (!names.is_empty() || !groups.is_empty()) {
        bail!(
            "--all selects every daemon in this project; drop it or drop the daemon names and --group"
        );
    }
    Ok(all)
}

/// Whether `arg` is a pitchfork option for `action` that consumes the next
/// argument as its value, so that value is never mistaken for a flag or a name.
fn takes_value(action: &str, arg: &str) -> bool {
    let takes_value = match action {
        "start" | "restart" => matches!(
            arg,
            "--delay"
                | "--output"
                | "--http"
                | "--port"
                | "--cmd"
                | "--health-cmd"
                | "--health-http"
                | "--health-port"
                | "--expected-port"
                | "--shell-pid"
        ),
        "logs" => matches!(
            arg,
            "-n" | "-s"
                | "--since"
                | "-u"
                | "--until"
                | "--grep"
                | "--regex"
                | "--level"
                | "--field"
                | "--jq"
        ),
        _ => false,
    };
    let short_value = action == "logs"
        && !arg.starts_with("--")
        && arg
            .char_indices()
            .skip(1)
            .find(|(_, ch)| matches!(ch, 'n' | 's' | 'u'))
            .is_some_and(|(index, ch)| index + ch.len_utf8() == arg.len());
    takes_value || short_value
}

/// Separate positional IDs, `--group` values, and pitchfork options before matching
/// project roots. Value-taking options must retain their values even when a value is
/// a daemon name.
fn split_args(action: &str, args: &[String]) -> Result<(Vec<String>, Vec<String>, Vec<String>)> {
    let mut names = Vec::new();
    let mut groups = Vec::new();
    let mut flags = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg == "--" {
            names.extend(args.cloned());
            break;
        }
        if !arg.starts_with('-') {
            names.push(arg.clone());
            continue;
        }
        if arg == "--group" || arg.starts_with("--group=") {
            let value = match arg.strip_prefix("--group=") {
                Some(value) => value.to_string(),
                None => args
                    .next()
                    .ok_or_else(|| jdx_err::err!("--group requires a value"))?
                    .clone(),
            };
            if value.is_empty() {
                bail!("--group requires a value");
            }
            groups.push(value);
            continue;
        }
        flags.push(arg.clone());
        if takes_value(action, arg) {
            let value = args
                .next()
                .ok_or_else(|| jdx_err::err!("{arg} requires a value"))?;
            flags.push(value.clone());
        } else if action == "start"
            && arg == "--bump"
            && args
                .clone()
                .next()
                .is_some_and(|value| value.parse::<u32>().is_ok())
        {
            flags.push(args.next().unwrap().clone());
        }
    }
    Ok((names, groups, flags))
}

/// What `ls --complete` prints: a tab-separated kind and name per line, and the daemons of a group.
///
/// The kind says where the name selects something: `daemon` and `group` as a bare word, and
/// `--group` only after that flag, because the bare word means something nearer. Only config is
/// read, not pitchfork's state.
fn completion_lines(loaded: &daemons::DaemonSet, project_root: &Path) -> Vec<String> {
    // A group name selects that group in every loaded project that declares it. One can be empty,
    // when a nested worktree leaves out every daemon of `default`, and then selects nothing.
    let mut groups: BTreeMap<&str, indexmap::IndexSet<&str>> = BTreeMap::new();
    for group in loaded.groups.iter().filter(|g| !g.daemons.is_empty()) {
        groups
            .entry(group.name.as_str())
            .or_default()
            .extend(group.daemons.iter().map(String::as_str));
    }
    // The same answer the command gives for a bare word; see `bare_selector`.
    let names_daemon = |name: &str| match loaded.resolve_bare(project_root, name) {
        Some(daemons::BareName::Daemon | daemons::BareName::Import(_)) => true,
        Some(daemons::BareName::Group | daemons::BareName::Unresolved(_)) => false,
        None => !loaded.groups.iter().any(|group| group.name == name),
    };
    let names_group = |name: &str| {
        matches!(
            loaded.resolve_bare(project_root, name),
            Some(daemons::BareName::Group) | None
        )
    };
    let own = loaded
        .daemons
        .values()
        .filter(|daemon| !daemon.imported)
        .map(|daemon| daemon.name.as_str());
    // An imported daemon answers to the name this project, or one it inherits from, gave it.
    let imported = loaded
        .aliases
        .keys()
        .filter(|(root, _)| project_root.starts_with(root))
        .map(|(_, name)| name.as_str());
    let names: BTreeSet<&str> = own
        .chain(imported)
        .filter(|name| names_daemon(name))
        .collect();
    names
        .into_iter()
        .map(|name| format!("daemon\t{name}"))
        .chain(groups.iter().map(|(name, members)| {
            let kind = if names_group(name) {
                "group"
            } else {
                "--group"
            };
            format!("{kind}\t{name}\t{}", members.iter().join(", "))
        }))
        .collect()
}

/// What the word at the cursor of a `start`, `stop`, `restart`, `logs` or `status` line can be,
/// with the names and `--group` values typed before it.
#[derive(Debug, PartialEq)]
struct Completing {
    /// Whether the word is the value of `--group`, rather than a bare name.
    group_value: bool,
    names: Vec<String>,
    groups: Vec<String>,
}

/// `None` where no name belongs: the value of a pitchfork option, or a line with `--all`.
fn completing(action: &str, typed: &[String]) -> Option<Completing> {
    let (group_value, typed) = match typed.split_last() {
        // An error means the flag still waits for its value, not that it is one, as in
        // `--cmd --group`.
        Some((last, before)) if last == "--group" && split_args(action, typed).is_err() => {
            (true, before)
        }
        _ => (false, typed),
    };
    let (names, groups, mut flags) = split_args(action, typed).ok()?;
    match take_all_flag(action, &names, &groups, &mut flags) {
        Ok(false) => Some(Completing {
            group_value,
            names,
            groups,
        }),
        _ => None,
    }
}

/// Complete the daemon and group names `start`, `stop`, `restart`, `logs` and `status` take.
fn complete_selectors(
    _partial: &<Args as usage_rs::spec::CommandArgs>::Partial,
    ctx: &usage_rs::complete::CompleteCtx<'_>,
) -> Vec<Candidate<'static>> {
    let Some((cli, mut child)) = super::completion::mise_for_line(ctx) else {
        return vec![];
    };
    // The arguments as parsed, which leaves out mise's own flags and their values.
    let Some(super::Commands::Daemons(daemons)) = &cli.command else {
        return vec![];
    };
    let Some(completing) = daemons
        .selecting()
        .and_then(|(action, typed)| completing(action, typed))
    else {
        return vec![];
    };
    let output = child
        .args(["daemons", "ls", "--complete"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output();
    match output {
        Ok(output) if output.status.success() => {
            selector_candidates(&String::from_utf8_lossy(&output.stdout), &completing)
        }
        _ => vec![],
    }
}

/// The candidates among the [`completion_lines`] in `listed`.
fn selector_candidates(listed: &str, completing: &Completing) -> Vec<Candidate<'static>> {
    listed
        .lines()
        .filter_map(|line| {
            let mut fields = line.splitn(3, '\t');
            let (kind, name) = (fields.next()?, fields.next()?);
            let named = completing.names.iter().any(|word| word == name);
            let grouped = completing.groups.iter().any(|word| word == name);
            let wanted = match kind {
                "daemon" => !completing.group_value && !named,
                "group" => !named && !grouped,
                _ => completing.group_value && !grouped,
            };
            wanted.then(|| match fields.next() {
                Some(members) => {
                    Candidate::described(name.to_string(), format!("group: {members}"))
                }
                None => Candidate::new(name.to_string()),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::config_file::ConfigFile;
    use crate::config::config_file::mise_toml::MiseToml;
    use std::sync::Arc;

    fn files(entries: &[(&str, &str)]) -> crate::config::ConfigMap {
        entries
            .iter()
            .map(|(path, body)| {
                let path = PathBuf::from(path);
                let cf: Arc<dyn ConfigFile> = Arc::new(MiseToml::from_str(body, &path).unwrap());
                (path, cf)
            })
            .collect()
    }

    #[test]
    fn completion_knows_what_the_cursor_is_on() {
        let at = |action: &str, line: &str| {
            let typed: Vec<String> = line.split_whitespace().map(str::to_string).collect();
            completing(action, &typed)
        };
        assert_eq!(at("start", ""), completing_after(false, &[], &[]));
        assert_eq!(
            at("stop", "web --group full"),
            completing_after(false, &["web"], &["full"])
        );
        assert_eq!(
            at("restart", "web --group full --group"),
            completing_after(true, &["web"], &["full"])
        );
        assert_eq!(at("logs", "-n"), None);
        assert_eq!(
            at("logs", "-n 50 web"),
            completing_after(false, &["web"], &[])
        );
        assert_eq!(
            at("start", "--cmd --group"),
            completing_after(false, &[], &[])
        );
        assert_eq!(
            at("start", "-- --group"),
            completing_after(false, &["--group"], &[])
        );
        // `--all` cannot be combined with names, but an option's value is not the flag.
        assert_eq!(at("start", "--all"), None);
        assert_eq!(at("stop", "-a --group"), None);
        assert_eq!(
            at("start", "--cmd --all"),
            completing_after(false, &[], &[])
        );
    }

    fn completing_after(group_value: bool, names: &[&str], groups: &[&str]) -> Option<Completing> {
        let owned = |words: &[&str]| words.iter().map(|word| word.to_string()).collect();
        Some(Completing {
            group_value,
            names: owned(names),
            groups: owned(groups),
        })
    }

    #[test]
    fn completion_offers_daemons_and_groups() {
        let set = crate::daemons::glue::load(&files(&[
            (
                "/parent/child/mise.toml",
                "[daemons.web]\nrun = 'child web'\n",
            ),
            (
                "/parent/mise.toml",
                "[daemons.api]\nrun = 'api'\n[daemon_groups]\nweb = ['api']\nstack = ['api']\n",
            ),
        ]))
        .unwrap();
        let root = set.daemons["web"].root.clone();
        let listed = completion_lines(&set, &root).join("\n");
        assert_eq!(
            listed,
            "daemon\tapi\ndaemon\tweb\ngroup\tstack\tapi\n--group\tweb\tapi"
        );
        let offered = |group_value, names: &[&str], groups: &[&str]| {
            selector_candidates(
                &listed,
                &completing_after(group_value, names, groups).unwrap(),
            )
            .into_iter()
            .map(|c| (c.value, c.description.map(|d| d.into_owned())))
            .collect::<Vec<_>>()
        };
        let group = Some("group: api".to_string());
        assert_eq!(
            offered(false, &["api"], &[]),
            [("web".into(), None), ("stack".into(), group.clone())]
        );
        assert_eq!(
            offered(true, &["web"], &[]),
            [
                ("stack".into(), group.clone()),
                ("web".into(), group.clone())
            ]
        );
        assert_eq!(offered(true, &[], &["stack"]), [("web".into(), group)]);
    }

    /// A bare word means the nearest declaration, so completion must not offer it as anything else.
    #[test]
    fn completion_follows_the_nearest_declaration() {
        let mut set = crate::daemons::glue::load(&files(&[
            (
                "/parent/child/mise.toml",
                "[daemons.api]\nrun = 'api'\n[daemon_groups]\nweb = ['api']\n",
            ),
            (
                "/parent/mise.toml",
                "[daemons.web]\nrun = 'web'\n[daemon_groups]\nauth = ['web']\n",
            ),
        ]))
        .unwrap();
        let root = set.daemons["api"].root.clone();
        // The child's group takes the name of the parent's daemon.
        assert_eq!(
            completion_lines(&set, &root),
            ["daemon\tapi", "group\tauth\tweb", "group\tweb\tapi"]
        );
        // An import that failed still claims its name, so only `--group` reaches the parent's.
        set.import_errors
            .insert((root.clone(), "auth".into()), "missing".into());
        assert_eq!(
            completion_lines(&set, &root),
            ["daemon\tapi", "--group\tauth\tweb", "group\tweb\tapi"]
        );
    }

    #[test]
    fn completion_describes_a_group_declared_in_two_projects() {
        let set = crate::daemons::glue::load(&files(&[
            (
                "/parent/child/mise.toml",
                "[daemons.web]\nrun = 'web'\n[daemon_groups]\nfull = ['web']\n",
            ),
            (
                "/parent/mise.toml",
                "[daemons.api]\nrun = 'api'\n[daemon_groups]\nfull = ['api']\n",
            ),
        ]))
        .unwrap();
        let root = set.daemons["web"].root.clone();
        let lines = completion_lines(&set, &root);
        let group = lines.last().unwrap();
        assert!(group.starts_with("group\tfull\t"), "{group}");
        assert!(group.contains("api") && group.contains("web"), "{group}");

        // A group left with no daemons selects nothing.
        let mut emptied = set;
        for group in &mut emptied.groups {
            group.daemons.clear();
        }
        assert_eq!(
            completion_lines(&emptied, &root),
            ["daemon\tapi", "daemon\tweb"]
        );
    }

    /// The selector decision for a bare word, which is where an ancestor's
    /// group could take a nearer project's daemon name: `resolve_bare` refusing
    /// to answer is not enough, because the fallback below it scans every
    /// loaded group.
    #[test]
    fn a_daemon_keeps_its_own_short_name_against_any_group() {
        let set = crate::daemons::glue::load(&files(&[
            (
                "/parent/child/mise.toml",
                "[daemons.web]\nrun = 'child web'\n",
            ),
            (
                "/parent/mise.toml",
                "[daemons.api]\nrun = 'api'\n[daemon_groups]\nweb = ['api']\n\
                 [daemon_groups.stack]\ndaemons = ['api']\n",
            ),
        ]))
        .unwrap();
        // Derived, not spelled out: a root's own path is what the comparison
        // turns on, and it is not the string the config was written under.
        let child = set.daemons["web"].root.clone();
        let parent = set.daemons["api"].root.clone();

        assert!(
            child != parent && child.starts_with(&parent),
            "the two projects must be nested and distinct for this to mean anything: {child:?} under {parent:?}"
        );
        // The child's own daemon, even though a group elsewhere shares the word.
        assert_eq!(bare_selector(&set, &child, "web"), None);
        // From the parent, that word is still the parent's group.
        assert_eq!(
            bare_selector(&set, &parent, "web"),
            Some(Selector::Group("web".into()))
        );
        // A group no nearer daemon claims still resolves from the child.
        assert_eq!(
            bare_selector(&set, &child, "stack"),
            Some(Selector::Group("stack".into()))
        );
        // A word nothing declares is left for the caller to qualify.
        assert_eq!(bare_selector(&set, &child, "nothing"), None);
    }

    #[test]
    fn qualified_selectors_still_reach_the_port_check() {
        // A root whose daemons this command does not reach through the closure.
        let empty = daemons::DaemonSet::default();
        let set = crate::daemons::glue::load(&files(&[(
            "/project/mise.toml",
            "[daemons.api]\nrun = 'server'\n[daemons.web]\nrun = 'web'\n",
        )]))
        .unwrap();
        let ids = ["ns/api".to_string(), "ns/web".to_string()];

        // Selecting by qualified id must still reach the conflict check. A bare
        // name never matches such a selector, so filtering on names would have
        // returned nothing here while the daemon was still started.
        let qualified = [Selector::Name("ns/api".to_string())];
        assert_eq!(starting_names(&set, &ids, &qualified, &empty), ["api"]);

        // The short spelling selects the same daemon, and only that one.
        let bare = [Selector::Name("api".to_string())];
        assert_eq!(starting_names(&set, &ids, &bare, &empty), ["api"]);

        // No selectors means everything this root would launch.
        assert_eq!(starting_names(&set, &ids, &[], &empty), ["api", "web"]);

        // An id with no matching daemon contributes nothing.
        let stale = ["ns/gone".to_string()];
        assert!(starting_names(&set, &stale, &[], &empty).is_empty());

        // Pitchfork starts a daemon's dependencies with it, so their ports are
        // bound by this same command and have to reach the conflict check.
        // Naming only what the selector matched would let one collide with
        // another project in silence.
        let set = crate::daemons::glue::load(&files(&[(
            "/project/mise.toml",
            "[daemons.api]\nrun = 'server'\nport = 3000\ndepends = ['db']\n\
             [daemons.db]\nrun = 'db'\nport = 5432\n",
        )]))
        .unwrap();
        let ids = ["ns/api".to_string(), "ns/db".to_string()];
        let mut launching =
            starting_names(&set, &ids, &[Selector::Name("ns/api".to_string())], &empty);
        launching.sort();
        assert_eq!(launching, ["api", "db"]);

        // A root reached only because something depends on it is added with no
        // recorded ids, so the ids name nothing for it. What this command
        // launches there comes from the closure instead, and has to reach the
        // check or a transitive dependency binds a port unannounced.
        let mut launching =
            starting_names(&set, &[], &[Selector::Name("ns/api".to_string())], &set);
        launching.sort();
        assert_eq!(launching, ["api", "db"]);
    }

    #[test]
    fn all_flag_is_consumed_for_project_wide_actions() {
        for action in ["start", "stop", "restart"] {
            for flag in ["--all", "-a"] {
                let mut flags = vec![flag.to_string(), "--force".to_string()];
                assert!(take_all_flag(action, &[], &[], &mut flags).unwrap());
                assert_eq!(flags, ["--force"]);
            }
        }
        let mut flags = vec!["--force".to_string()];
        assert!(!take_all_flag("stop", &[], &[], &mut flags).unwrap());
        assert_eq!(flags, ["--force"]);
        // `-a` means something else for logs and status; leave it to pitchfork.
        let mut flags = vec!["-a".to_string()];
        assert!(!take_all_flag("logs", &[], &[], &mut flags).unwrap());
        assert_eq!(flags, ["-a"]);
    }

    #[test]
    fn all_flag_ignores_option_values() {
        // `-a` is the value of `--cmd` here, not a request for every daemon.
        let args = ["web", "--cmd", "-a", "--force"].map(String::from);
        let (names, groups, mut flags) = split_args("start", &args).unwrap();
        assert!(!take_all_flag("start", &names, &groups, &mut flags).unwrap());
        assert_eq!(flags, ["--cmd", "-a", "--force"]);
        // A real `--all` after that value is still recognized.
        let args = ["--cmd", "--all", "-a"].map(String::from);
        let (names, groups, mut flags) = split_args("start", &args).unwrap();
        assert!(take_all_flag("start", &names, &groups, &mut flags).unwrap());
        assert_eq!(flags, ["--cmd", "--all"]);
    }

    #[test]
    fn all_flag_cannot_be_combined_with_names_or_groups() {
        let mut flags = vec!["--all".to_string()];
        assert!(take_all_flag("stop", &["web".into()], &[], &mut flags).is_err());
        let mut flags = vec!["--all".to_string()];
        assert!(take_all_flag("stop", &[], &["backend".into()], &mut flags).is_err());
    }

    #[test]
    fn names_are_independent_of_flag_order_and_values() {
        for args in [vec!["--force", "missing"], vec!["missing", "--force"]] {
            let args = args.into_iter().map(String::from).collect::<Vec<_>>();
            let (names, groups, flags) = split_args("start", &args).unwrap();
            assert_eq!(names, ["missing"]);
            assert!(groups.is_empty());
            assert_eq!(flags, ["--force"]);
        }
        let args = ["--grep", "api", "--since=5m", "web", "-n", "20"].map(String::from);
        let (names, _, flags) = split_args("logs", &args).unwrap();
        assert_eq!(names, ["web"]);
        assert_eq!(flags, ["--grep", "api", "--since=5m", "-n", "20"]);
        let (names, _, flags) =
            split_args("logs", &["-fn".into(), "20".into(), "web".into()]).unwrap();
        assert_eq!(names, ["web"]);
        assert_eq!(flags, ["-fn", "20"]);
        assert!(split_args("logs", &["--grep".into()]).is_err());
        let (names, _, _) = split_args("start", &["--".into(), "missing".into()]).unwrap();
        assert_eq!(names, ["missing"]);
    }

    #[test]
    fn group_flags_are_collected_without_reaching_pitchfork() {
        for action in ["start", "stop", "restart", "status", "logs"] {
            let args = ["api", "--group", "web", "--group=db"].map(String::from);
            let (names, groups, flags) = split_args(action, &args).unwrap();
            assert_eq!(names, ["api"]);
            assert_eq!(groups, ["web", "db"]);
            assert!(flags.is_empty());
        }
        assert!(split_args("start", &["--group".into()]).is_err());
        assert!(split_args("start", &["--group=".into()]).is_err());
    }

    #[test]
    fn group_names_select_every_member() {
        let set = crate::daemons::glue::load(&files(&[(
            "/project/mise.toml",
            "[daemons.api]\nrun = 'api'\n[daemons.worker]\nrun = 'worker'\n[daemons.web]\nrun = 'web'\n[daemon_groups]\nbackend = ['api', 'worker']\n",
        )]))
        .unwrap();
        let group = Selector::Group("backend".into());
        assert!(selects(&set, "proj/api", &group));
        assert!(selects(&set, "proj/worker", &group));
        assert!(!selects(&set, "proj/web", &group));
        // A positional argument resolves to the group of that name.
        assert!(selects(&set, "proj/api", &Selector::Name("backend".into())));
        // Daemon names keep working alongside groups.
        assert!(selects(&set, "proj/web", &Selector::Name("web".into())));
        assert!(selects(
            &set,
            "proj/web",
            &Selector::Name("proj/web".into())
        ));
        assert!(!selects(
            &set,
            "proj/web",
            &Selector::Name("missing".into())
        ));
    }

    #[test]
    fn a_group_selector_never_matches_a_same_named_daemon() {
        // One project declares the group; an unrelated project declares a daemon
        // that happens to share its name.
        let loaded = crate::daemons::glue::load(&files(&[
            (
                "/parent/child/mise.toml",
                "[daemons.api]\nrun = 'api'\n[daemon_groups]\nops = ['api']\n",
            ),
            ("/parent/mise.toml", "[daemons.ops]\nrun = 'ops'\n"),
        ]))
        .unwrap();
        // Roots are absolutized, so derive them instead of hardcoding a path.
        let other = loaded.for_root(&loaded.daemons["ops"].root.clone());
        assert!(!selects(
            &other,
            "parent/ops",
            &Selector::Group("ops".into())
        ));
        // The same word given positionally still selects that project's daemon.
        assert!(selects(&other, "parent/ops", &Selector::Name("ops".into())));
        let owner = loaded.for_root(&loaded.daemons["api"].root.clone());
        assert!(selects(&owner, "child/api", &Selector::Group("ops".into())));
    }

    #[test]
    fn a_positional_name_resolves_in_each_project_separately() {
        // `web` is a group in the child and a daemon in the parent.
        let loaded = crate::daemons::glue::load(&files(&[
            (
                "/parent/child/mise.toml",
                "[daemons.api]\nrun = 'api'\n[daemons.worker]\nrun = 'worker'\n[daemon_groups]\nweb = ['api']\n",
            ),
            ("/parent/mise.toml", "[daemons.web]\nrun = 'web'\n"),
        ]))
        .unwrap();
        let child = loaded.for_root(&loaded.daemons["api"].root.clone());
        let parent = loaded.for_root(&loaded.daemons["web"].root.clone());
        let positional = Selector::Name("web".into());
        // In the child it is the group, so it reaches the member and not the rest.
        assert!(selects(&child, "child/api", &positional));
        assert!(!selects(&child, "child/worker", &positional));
        // In the parent the same word is the daemon of that name.
        assert!(selects(&parent, "parent/web", &positional));
        // --group stays a group everywhere, so it never reaches the parent daemon.
        let group = Selector::Group("web".into());
        assert!(selects(&child, "child/api", &group));
        assert!(!selects(&parent, "parent/web", &group));
    }

    #[test]
    fn a_default_group_applies_only_to_the_project_declaring_it() {
        let loaded = crate::daemons::glue::load(&files(&[
            (
                "/parent/child/mise.toml",
                "[daemons.web]\nrun = 'web'\n[daemons.extra]\nrun = 'extra'\n[daemon_groups]\ndefault = ['web']\n",
            ),
            ("/parent/mise.toml", "[daemons.inherited]\nrun = 'x'\n"),
        ]))
        .unwrap();
        let child = loaded.for_root(&loaded.daemons["web"].root.clone());
        let parent = loaded.for_root(&loaded.daemons["inherited"].root.clone());
        assert_eq!(
            effective_selectors(&[], &child, "start", false),
            [Selector::Group("default".into())]
        );
        // The parent declares no default, so a bare start keeps every daemon.
        assert!(effective_selectors(&[], &parent, "start", false).is_empty());
        // restart starts daemons, so it uses the group too; stop does not.
        assert_eq!(
            effective_selectors(&[], &child, "restart", false),
            [Selector::Group("default".into())]
        );
        assert!(effective_selectors(&[], &child, "stop", false).is_empty());
        assert!(effective_selectors(&[], &child, "logs", false).is_empty());
        // `--all` asks for every daemon, so the default group does not narrow it.
        assert!(effective_selectors(&[], &child, "start", true).is_empty());
        assert!(effective_selectors(&[], &child, "restart", true).is_empty());
        // An explicit request is never replaced by the default group.
        assert_eq!(
            effective_selectors(&[Selector::Name("extra".into())], &child, "start", false),
            [Selector::Name("extra".into())]
        );
    }
}
