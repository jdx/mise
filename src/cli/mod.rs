use crate::config::config_file::CommandOrigin;
use crate::config::settings::SettingsPartial;
use crate::config::{Config, Settings, SettingsExt, config_file};
use crate::task::TaskOutput;
use crate::ui::{self, ctrlc};
use crate::{Result, backend, request_exit};
use crate::{cli::args::ToolArg, path::PathExt};
use crate::{hook_env as hook_env_module, logger, migrate};
use confique::Layer as _;
use futures_util::future::LocalBoxFuture;
use jdx_err::{Report, bail};
use std::path::PathBuf;
use usage_rs::config::{Layers, PropMeta, Registry as SettingsRegistry, Ty, Value};

static CLI_SETTING_PROPS: &[PropMeta] = &[
    PropMeta {
        cli: &["--truncate", "--no-truncate"],
        ..PropMeta::new("truncate", Ty::Bool)
    },
    PropMeta {
        cli: &["--no-cache"],
        ..PropMeta::new("task.remote_no_cache", Ty::Bool)
    },
    PropMeta {
        cli: &["--check"],
        ..PropMeta::new("offline", Ty::Bool)
    },
];
const CLI_SETTINGS_REGISTRY: SettingsRegistry = SettingsRegistry::new(CLI_SETTING_PROPS);

/// The settings layer given by command-local flags declared with `setting = "..."`.
fn command_local_settings(layer: &usage_rs::config::CliLayer) -> Result<SettingsPartial> {
    let resolved = usage_rs::config::resolve(CLI_SETTINGS_REGISTRY, Layers::new().then(layer))?;
    let get_bool = |key: &str| match resolved.get_key(key) {
        Some(Value::Bool(value)) => Some(*value),
        None => None,
        Some(value) => unreachable!("{key} resolved as {}", value.type_name()),
    };
    let mut s = SettingsPartial::empty();
    s.truncate = get_bool("truncate");
    s.task.remote_no_cache = get_bool("task.remote_no_cache");
    s.offline = get_bool("offline");
    Ok(s)
}

mod activate;
pub(crate) use crate::args;
mod asdf;
mod audit;
pub(crate) mod backends;
mod bin_paths;
mod bootstrap;
mod cache;
mod completion;
mod config;
mod configured_args;
mod current;
mod daemons;
mod deactivate;
mod direnv;
#[cfg(test)]
mod docs_commands;
mod doctor;
pub(crate) mod dotfiles;
mod en;
mod env;
pub(crate) mod exec;
mod external;
pub(crate) mod flake_args;
mod fmt;
mod generate;
mod github;
mod global;
mod hook_env;
mod hook_not_found;
mod task_updates;
mod tool_alias;
mod tool_update;

mod command_effects;
mod deps;
pub(crate) mod edit;
mod editor;
mod implode;
mod install;
mod install_into;
mod installs;
mod latest;
mod link;
mod local;
pub(crate) mod lock;
mod ls;
mod ls_remote;
mod lsp;
mod mcp;
pub(crate) mod nix;
mod oci;
mod outdated;
mod packages;
mod packslip;
mod patrons;
mod plugins;
mod project_tools;
pub(crate) mod prune;
mod publish_system_install;
mod registry;
#[cfg(debug_assertions)]
mod render_help;
mod reshim;
pub(crate) mod run;
mod run_at;
mod sbom;
mod search;
mod secrets;
#[cfg_attr(not(feature = "self_update"), path = "self_update_stub.rs")]
pub(crate) mod self_update;
mod set;
mod settings;
mod shell;
mod shell_alias;
mod shim;
mod skills;
mod sponsors;
mod ssh;
mod status;
mod sync;
pub(crate) mod system;
mod tasks;
mod test_tool;
mod token;
mod tool;
pub(crate) mod tool_stub;
mod trust;
mod uninstall;
mod unset;
mod untrust;
mod unuse;
mod upgrade;
mod upgrade_groups;
mod upgrade_pr;
mod usage;
mod r#use;
mod vars;
pub(crate) mod version;
mod watch;
mod r#where;
mod r#which;

#[derive(usage_rs::ValueEnum, Debug, Clone, strum::Display)]
#[strum(serialize_all = "kebab-case")]
pub(crate) enum LevelFilter {
    Trace,
    Debug,
    Info,
    // `warn` is the spelling the `log_level` setting documents and the `log` crate parses;
    // `warning` stays for old scripts.
    #[usage(alias = "warning")]
    Warn,
    Error,
}

#[derive(usage_rs::Cli)]
#[usage(
    name = "mise", about, long_about = LONG_ABOUT, settings,
    // The chef's toque and the wink, in block characters. In a file rather than in this
    // attribute because art is edited by looking at it, and a raw string indented to match
    // this list would not be what prints.
    logo = include_str!("../assets/logo.txt"),
    logo_style = "green",
    example("mise use node@24", help = "Install node 24 and add it to the project's mise.toml"),
    example("mise use -g node@24", help = "Make node 24 your global default"),
    example("mise install", help = "Install every tool the config requests"),
    example("mise x -- npm install", help = "Run a command with the project's tools on PATH"),
    example("mise x python@3.13 -- python app.py", help = "Run a command with a tool that is not in the config"),
    example("mise set NODE_ENV=production", help = "Add an environment variable to mise.toml"),
    example("mise run build", help = "Run the build task"),
    example("mise watch build", help = "Rerun the build task when its sources change"),
    example("mise upgrade --interactive", help = "Choose tools to upgrade from a menu"),
    example("mise settings color=0", help = "Turn off color in the global config"),
    author = "Jeff Dickey <@jdx>", arg_required_else_help = true, completion = true, unknown_flags = "error"
)]
pub(crate) struct Cli {
    #[usage(subcommand)]
    pub command: Option<Commands>,
    /// Task to run
    #[usage(
        name = "TASK",
        double_dash = "automatic",
        long_help = r#"Task to run

Shorthand for `mise run <TASK>`."#
    )]
    pub task: Option<String>,
    /// Task arguments
    #[usage(hide = true)]
    pub task_args: Option<Vec<String>>,
    #[usage(double_dash = "required", hide = true)]
    pub task_args_last: Vec<String>,
    /// Continue running tasks even if one fails
    #[usage(long, short = 'c', hide = true, verbatim_doc_comment)]
    pub continue_on_error: bool,
    /// Run as if mise were started in DIR
    #[usage(short='C', long, global=true, value_name="DIR", value_hint=usage_rs::ValueHint::DirPath)]
    pub cd: Option<PathBuf>,
    /// Load the `mise.<ENV>.toml` config files (same as MISE_ENV)
    ///
    /// Repeat the flag or separate names with commas to load several environments.
    #[usage(short = 'E', long, global = true)]
    pub env: Option<Vec<String>>,
    /// Force the operation
    #[usage(long, short, hide = true)]
    pub force: bool,
    /// How many jobs to run in parallel; defaults to the `jobs` setting
    ///
    /// Values below 1 are treated as 1.
    #[usage(long, short, global = true, env = "MISE_JOBS")]
    pub jobs: Option<usize>,
    /// Dry run, don't actually do anything
    #[usage(short = 'n', long, hide = true)]
    pub dry_run: bool,
    /// Set the profile (environment)
    #[usage(short = 'P', long, global = true, hide = true, conflicts = "env")]
    pub profile: Option<Vec<String>>,
    /// Suppress non-error messages
    #[usage(short = 'q', long, global = true, env = "MISE_QUIET", overrides = &["silent", "trace", "verbose", "debug", "log_level"])]
    pub quiet: bool,
    #[usage(long, short, hide = true)]
    pub shell: Option<String>,
    /// Tools to load in addition to those in mise.toml, such as `node@24 python@3.13`
    #[usage(short, long, hide = true, value_name = "TOOL@VERSION")]
    pub tool: Vec<ToolArg>,
    /// Show extra output (use -vv for even more)
    #[usage(short='v', long, global=true, count, overrides = &["quiet", "silent", "trace", "debug"])]
    pub verbose: u8,
    #[usage(long, short = 'V', hide = true)]
    pub version: bool,
    /// Answer yes to all confirmation prompts
    #[usage(short = 'y', long, global = true)]
    pub yes: bool,
    /// Set the log level to debug
    #[usage(long, global = true, hide = true, overrides = &["quiet", "trace", "verbose", "silent", "log_level"])]
    pub debug: bool,
    #[usage(long, global = true, hide = true, value_name = "LEVEL", value_enum, overrides = &["quiet", "trace", "verbose", "silent", "debug"])]
    pub log_level: Option<LevelFilter>,
    /// Do not load any config files
    ///
    /// Same as `MISE_NO_CONFIG=1`.
    #[usage(long)]
    pub no_config: bool,
    /// Do not load environment variables from config files
    ///
    /// Same as `MISE_NO_ENV=1`.
    #[usage(long)]
    pub no_env: bool,
    /// Do not run hooks from config files
    ///
    /// Same as `MISE_NO_HOOKS=1`.
    #[usage(long)]
    pub no_hooks: bool,
    /// Hide the elapsed time printed after each task completes
    ///
    /// Set `MISE_TASK_TIMINGS=0` to hide it by default
    #[usage(long, alias = "no-timing", hide = true, verbatim_doc_comment)]
    pub no_timings: bool,
    /// How task output is displayed when running a task (same as `mise run --output`)
    #[usage(long, hide = true)]
    pub output: Option<TaskOutput>,
    /// Connect tasks and install commands directly to the terminal
    ///
    /// Commands then run one at a time. Same as `MISE_RAW=1` or the `raw` setting.
    #[usage(long, global = true)]
    pub raw: bool,
    /// Require download URLs from the lockfile when installing
    ///
    /// Installing fails when the lockfile has no pre-resolved URL for a tool on the
    /// current platform, so mise does not call the GitHub or aqua registry APIs to find
    /// one. Same as `MISE_LOCKED=1` or the `locked` setting.
    #[usage(long, global = true)]
    pub locked: bool,
    /// Suppress all task output and mise non-error messages
    #[usage(long, global = true, overrides = &["quiet", "trace", "verbose", "debug", "log_level"])]
    pub silent: bool,
    /// Show the elapsed time after each task completes
    ///
    /// Set `MISE_TASK_TIMINGS=1` to show it by default
    #[usage(long, alias = "timing", verbatim_doc_comment, hide = true)]
    pub timings: bool,
    /// Set the log level to trace
    #[usage(long, global = true, hide = true, overrides = &["quiet", "silent", "verbose", "debug", "log_level"])]
    pub trace: bool,
}

/// Whether a help page mise prints should carry colour.
///
/// mise's own policy, not the renderer's: `Settings` folds `color`, `MISE_COLOR`, `CLICOLOR`,
/// `CLICOLOR_FORCE`, `NO_COLOR` and CI detection into `console`, so a user who turned colour
/// off has said so in one place. `Style::auto()` would ask the terminal directly and miss all
/// of it. This is the rule `render_task_help` already follows.
fn help_style() -> usage_rs::help::Style {
    help_style_for(console::colors_enabled())
}

/// The same question for a page going to stderr, which `console` tracks separately.
fn help_style_stderr() -> usage_rs::help::Style {
    help_style_for(console::colors_enabled_stderr())
}

/// The answer, given what `console` decided. Split out so it can be tested: the test binary
/// disables colour and sets `NO_COLOR` for every test in it, which makes a rendered page plain
/// whichever policy produced it, so only the mapping itself can be pinned.
fn help_style_for(coloured: bool) -> usage_rs::help::Style {
    if coloured {
        usage_rs::help::Style::COLOURED
    } else {
        usage_rs::help::Style::PLAIN
    }
}

/// A help page as this process should print it.
///
/// `usage_rs::help::render` is the plain form, for a page going into a document. mise
/// dispatches `Error::Help` itself rather than letting `parse()` exit, so the colour policy
/// `parse()` would have applied has to be applied here.
fn render_page(
    spec: &usage_rs::spec::Spec<'static>,
    cmd: &usage_rs::Command<'_>,
    long: bool,
) -> Option<String> {
    usage_rs::help::render_styled(spec, cmd, long, help_style())
}

fn render_subcommand_help(name: &str, long: bool) -> String {
    let spec = Cli::spec();
    let command = spec
        .root
        .subcommands
        .iter()
        .find(|command| command.cmd.name == name)
        .unwrap_or_else(|| panic!("missing generated {name} command"));
    usage_rs::help::render_styled(spec, command.cmd, long, help_style())
        .unwrap_or_else(|| panic!("generated {name} command is outside the usage spec"))
}

#[derive(usage_rs::Subcommands, strum::Display)]
#[strum(serialize_all = "kebab-case")]
pub(crate) enum Commands {
    Activate(activate::Activate),
    ToolAlias(Box<tool_alias::ToolAlias>),
    #[usage(name = "__tool-update", hide = true)]
    ToolUpdate(tool_update::ToolUpdate),
    Asdf(asdf::Asdf),
    Audit(audit::Audit),
    Backends(backends::Backends),
    BinPaths(bin_paths::BinPaths),
    #[usage(visible_alias = "bs")]
    Bootstrap(bootstrap::Bootstrap),
    Cache(cache::Cache),
    Completion(completion::Completion),
    Config(config::Config),
    Current(current::Current),
    Deactivate(deactivate::Deactivate),
    Daemons(daemons::Daemons),
    Direnv(direnv::Direnv),
    #[usage(visible_alias = "dot")]
    Dotfiles(dotfiles::Dotfiles),
    Doctor(doctor::Doctor),
    En(en::En),
    Env(env::Env),
    Exec(exec::Exec),
    Fmt(fmt::Fmt),
    Generate(generate::Generate),
    Github(github::Github),
    Global(global::Global),
    HookEnv(hook_env::HookEnv),
    HookNotFound(hook_not_found::HookNotFound),
    Implode(implode::Implode),
    Edit(edit::Edit),
    Install(install::Install),
    InstallInto(install_into::InstallInto),
    Installs(installs::Installs),
    Latest(latest::Latest),
    Link(link::Link),
    Local(local::Local),
    Lock(lock::Lock),
    Ls(ls::Ls),
    LsRemote(ls_remote::LsRemote),
    Lsp(lsp::Lsp),
    Mcp(mcp::Mcp),
    Nix(nix::Nix),
    Oci(oci::Oci),
    Packages(packages::Packages),
    Packslip(packslip::Packslip),
    Outdated(outdated::Outdated),
    Patrons(patrons::Patrons),
    Plugins(plugins::Plugins),
    Deps(deps::Deps),
    Prune(prune::Prune),
    #[usage(name = "__publish-system-install", hide = true)]
    PublishSystemInstall(publish_system_install::PublishSystemInstall),
    Registry(registry::Registry),
    #[cfg(debug_assertions)]
    RenderHelp(render_help::RenderHelp),
    Reshim(reshim::Reshim),
    Run(Box<run::Run>),
    Sbom(sbom::Sbom),
    Search(search::Search),
    Secrets(secrets::Secrets),
    SelfUpdate(self_update::SelfUpdate),
    Set(set::Set),
    Settings(settings::Settings),
    Shell(shell::Shell),
    Ssh(ssh::Ssh),
    Status(status::Status),
    ShellAlias(shell_alias::ShellAlias),
    Skills(skills::Skills),
    Sponsors(sponsors::Sponsors),
    Sync(sync::Sync),
    Tasks(tasks::Tasks),
    TestTool(test_tool::TestTool),
    Token(token::Token),
    Tool(tool::Tool),
    ToolStub(tool_stub::ToolStub),
    Trust(trust::Trust),
    Uninstall(uninstall::Uninstall),
    Unset(unset::Unset),
    Untrust(untrust::Untrust),
    Unuse(unuse::Unuse),
    Upgrade(upgrade::Upgrade),
    Usage(usage::Usage),
    Use(r#use::Use),
    Vars(vars::Vars),
    Version(version::Version),
    Watch(Box<watch::Watch>),
    Where(r#where::Where),
    Which(which::Which),
}

impl Commands {
    /// The keys and values given on the command line for the command to write to a config file.
    fn stored_values(&self) -> Vec<(&str, &str)> {
        match self {
            Self::Config(cmd) => cmd.stored_values(),
            Self::Set(cmd) => cmd.stored_values(),
            Self::Settings(cmd) => cmd.stored_values(),
            Self::Tasks(cmd) => cmd.stored_values(),
            _ => vec![],
        }
    }

    fn is_dry_run(&self) -> bool {
        match self {
            Self::Bootstrap(cmd) => cmd.is_dry_run(),
            Self::Edit(cmd) => cmd.is_dry_run(),
            Self::Implode(cmd) => cmd.is_dry_run(),
            Self::Install(cmd) => cmd.is_dry_run(),
            Self::Lock(cmd) => cmd.dry_run,
            Self::Nix(cmd) => cmd.is_dry_run(),
            Self::Packages(cmd) => cmd.is_dry_run(),
            Self::Prune(cmd) => cmd.is_dry_run(),
            Self::Run(cmd) => cmd.dry_run,
            Self::Uninstall(cmd) => cmd.is_dry_run(),
            Self::Upgrade(cmd) => cmd.is_dry_run(),
            Self::Use(cmd) => cmd.is_dry_run(),
            _ => false,
        }
    }

    /// Commands that run as a service, with no terminal reading their output.
    ///
    /// Windows gives a Scheduled Task's console program a console of its own,
    /// and a watcher would keep its window open for as long as it runs. This
    /// is checked after invocation validation and before automatic updates,
    /// so validation errors remain visible without keeping a window open
    /// throughout an update download.
    fn runs_unattended(&self) -> bool {
        match self {
            Self::Dotfiles(cmd) => cmd.is_watch(),
            Self::Bootstrap(cmd) => cmd.runs_unattended(),
            Self::ToolUpdate(cmd) => cmd.is_watch(),
            _ => false,
        }
    }

    /// Whether this parsed command may trigger a pre-command automatic update.
    ///
    /// This operates on clap's canonical command variant so aliases such as
    /// `dr` inherit the same policy as `doctor`.
    fn allows_auto_update(&self) -> bool {
        !matches!(
            self,
            Self::Activate(_)
                | Self::Completion(_)
                | Self::Deactivate(_)
                | Self::Doctor(_)
                | Self::HookEnv(_)
                | Self::HookNotFound(_)
                | Self::Implode(_)
                | Self::Lsp(_)
                | Self::PublishSystemInstall(_)
                | Self::SelfUpdate(_)
                | Self::ToolUpdate(_)
                | Self::Settings(_)
                | Self::Shell(_)
                | Self::Ssh(_)
                | Self::Status(_)
                | Self::Usage(_)
                | Self::Version(_)
        ) && !self.is_completion_query()
    }

    /// Whether a completer started this command to list candidates, so it must only read.
    fn is_completion_query(&self) -> bool {
        match self {
            Self::Bootstrap(cmd) => cmd.is_completion_query(),
            Self::Daemons(cmd) => cmd.is_completion_query(),
            _ => false,
        }
    }

    /// Who ran this command, as far as trust is concerned: a shell integration runs some without
    /// the user typing a mise command, and none of those is consent to trust the project.
    fn command_origin(&self) -> CommandOrigin {
        match self {
            Self::HookEnv(_) => CommandOrigin::PromptHook,
            Self::Completion(_) | Self::HookNotFound(_) | Self::Usage(_) => {
                CommandOrigin::ShellIntegration
            }
            Self::ToolStub(_) => CommandOrigin::ToolStub,
            _ => CommandOrigin::Typed,
        }
    }

    /// Shell integration runs on startup and every prompt, so it must not do
    /// an all-project tracked-config scan or mutate installed tools. Deferred
    /// cleanup will run on the next ordinary command instead. The cleanup also
    /// loads the current directory's config, which `trust` and `untrust` are
    /// deciding about and so must not load. `lock --check` only reads the
    /// lockfile, so it must not uninstall tools either, and `status` only reads.
    /// A completion query runs when the user presses Tab.
    fn allows_tool_purgatory_auto_prune(&self) -> bool {
        !matches!(
            self,
            Self::Activate(_)
                | Self::Deactivate(_)
                | Self::HookEnv(_)
                | Self::HookNotFound(_)
                | Self::Lsp(_)
                | Self::PublishSystemInstall(_)
                | Self::Sbom(_)
                | Self::Ssh(_)
                | Self::Status(_)
                | Self::ToolUpdate(_)
                | Self::Trust(_)
                | Self::Untrust(_)
        ) && !matches!(self, Self::Lock(cmd) if cmd.check)
            && !matches!(self, Self::Nix(cmd) if cmd.is_store_gc() || cmd.is_lock_check())
            && !self.is_completion_query()
    }

    /// Whether running this command is the user's decision to run the project's code. Asking for
    /// help or a preview is not: the parser leaves `--help` to the task for `run` and `watch`, so
    /// those see it here.
    fn implicitly_trusts_active_config(&self) -> bool {
        if self.is_dry_run() {
            return false;
        }
        // A shim that is not mise itself (the Windows `exe` and `file` modes, the scripts
        // `reshim` writes for an asdf plugin's shims) runs `mise x -- <tool>` in place of
        // `handle_shim` and names itself in `__MISE_SHIM_PATH`. The user typed the tool's name,
        // not `mise exec`, so that dispatch trusts no more than `handle_shim` does.
        if matches!(self, Self::Exec(_)) && crate::env::MISE_SHIM_PATH.read().unwrap().is_some() {
            return false;
        }
        matches!(self, Self::Daemons(cmd) if cmd.starts())
            || matches!(self, Self::Run(cmd) if !cmd.only_prints_help() && !cmd.asks_task_help())
            || matches!(self, Self::Watch(cmd) if !cmd.only_prints_help()
                && !cmd.asks_task_help()
                && !cmd.shows_manual())
            || matches!(self, Self::Exec(_) | Self::Install(_))
    }

    /// Builds the subcommand's future on the heap instead of awaiting it
    /// here. An unoptimized build gives every arm's future its own slot in an
    /// `async fn`'s poll frame, and that frame stays on the stack for the
    /// whole command: as an `async fn` this dispatcher alone took ~1.8 MB of
    /// a debug build's main stack. Building the futures in a plain `fn` frees
    /// that frame before the command is polled. The other dispatchers
    /// underneath (`bootstrap`, `dotfiles`) follow this pattern too.
    pub(crate) fn run(self) -> LocalBoxFuture<'static, Result<()>> {
        match self {
            Self::Activate(cmd) => Box::pin(async move { cmd.run() }),
            Self::ToolAlias(cmd) => Box::pin(cmd.run()),
            Self::ToolUpdate(cmd) => Box::pin(cmd.run()),
            Self::Asdf(cmd) => Box::pin(cmd.run()),
            Self::Audit(cmd) => Box::pin(cmd.run()),
            Self::Backends(cmd) => Box::pin(cmd.run()),
            Self::BinPaths(cmd) => Box::pin(cmd.run()),
            Self::Bootstrap(cmd) => Box::pin(cmd.run()),
            Self::Cache(cmd) => Box::pin(cmd.run()),
            Self::Completion(cmd) => Box::pin(cmd.run()),
            Self::Config(cmd) => Box::pin(cmd.run()),
            Self::Current(cmd) => Box::pin(cmd.run()),
            Self::Deactivate(cmd) => Box::pin(async move { cmd.run() }),
            Self::Daemons(cmd) => Box::pin(cmd.run()),
            Self::Direnv(cmd) => Box::pin(cmd.run()),
            Self::Dotfiles(cmd) => Box::pin(cmd.run()),
            Self::Doctor(cmd) => Box::pin(cmd.run()),
            Self::En(cmd) => Box::pin(cmd.run()),
            Self::Env(cmd) => Box::pin(cmd.run()),
            Self::Exec(cmd) => Box::pin(cmd.run()),
            Self::Fmt(cmd) => Box::pin(async move { cmd.run() }),
            Self::Generate(cmd) => Box::pin(cmd.run()),
            Self::Github(cmd) => Box::pin(cmd.run()),
            Self::Global(cmd) => Box::pin(cmd.run()),
            Self::HookEnv(cmd) => Box::pin(cmd.run()),
            Self::HookNotFound(cmd) => Box::pin(cmd.run()),
            Self::Implode(cmd) => Box::pin(async move { cmd.run() }),
            Self::Edit(cmd) => Box::pin(cmd.run()),
            Self::Install(cmd) => Box::pin(cmd.run()),
            Self::InstallInto(cmd) => Box::pin(cmd.run()),
            Self::Installs(cmd) => Box::pin(cmd.run()),
            Self::Latest(cmd) => Box::pin(cmd.run()),
            Self::Link(cmd) => Box::pin(cmd.run()),
            Self::Local(cmd) => Box::pin(cmd.run()),
            Self::Lock(cmd) => Box::pin(cmd.run()),
            Self::Ls(cmd) => Box::pin(cmd.run()),
            Self::LsRemote(cmd) => Box::pin(cmd.run()),
            Self::Lsp(cmd) => Box::pin(cmd.run()),
            Self::Mcp(cmd) => Box::pin(cmd.run()),
            Self::Nix(cmd) => Box::pin(cmd.run()),
            Self::Oci(cmd) => Box::pin(cmd.run()),
            Self::Packages(cmd) => Box::pin(cmd.run()),
            Self::Packslip(cmd) => Box::pin(cmd.run()),
            Self::Outdated(cmd) => Box::pin(cmd.run()),
            Self::Patrons(cmd) => Box::pin(cmd.run()),
            Self::Plugins(cmd) => Box::pin(cmd.run()),
            Self::Deps(cmd) => Box::pin(cmd.run()),
            Self::Prune(cmd) => Box::pin(cmd.run()),
            Self::PublishSystemInstall(cmd) => Box::pin(async move { cmd.run() }),
            Self::Registry(cmd) => Box::pin(cmd.run()),
            #[cfg(debug_assertions)]
            Self::RenderHelp(cmd) => Box::pin(async move { cmd.run() }),
            Self::Reshim(cmd) => Box::pin(cmd.run()),
            Self::Run(cmd) => Box::pin((*cmd).run()),
            Self::Sbom(cmd) => Box::pin(cmd.run()),
            Self::Search(cmd) => Box::pin(cmd.run()),
            Self::Secrets(cmd) => Box::pin(cmd.run()),
            Self::SelfUpdate(cmd) => Box::pin(cmd.run()),
            Self::Set(cmd) => Box::pin(cmd.run()),
            Self::Settings(cmd) => Box::pin(cmd.run()),
            Self::Shell(cmd) => Box::pin(cmd.run()),
            Self::Ssh(cmd) => Box::pin(cmd.run()),
            Self::Status(cmd) => Box::pin(cmd.run()),
            Self::ShellAlias(cmd) => Box::pin(cmd.run()),
            Self::Skills(cmd) => Box::pin(cmd.run()),
            Self::Sponsors(cmd) => Box::pin(async move { cmd.run() }),
            Self::Sync(cmd) => Box::pin(cmd.run()),
            Self::Tasks(cmd) => Box::pin(cmd.run()),
            Self::TestTool(cmd) => Box::pin(cmd.run()),
            Self::Token(cmd) => Box::pin(cmd.run()),
            Self::Tool(cmd) => Box::pin(cmd.run()),
            Self::ToolStub(cmd) => Box::pin(cmd.run()),
            Self::Trust(cmd) => Box::pin(cmd.run()),
            Self::Uninstall(cmd) => Box::pin(cmd.run()),
            Self::Unset(cmd) => Box::pin(cmd.run()),
            Self::Untrust(cmd) => Box::pin(cmd.run()),
            Self::Unuse(cmd) => Box::pin(cmd.run()),
            Self::Upgrade(cmd) => Box::pin(cmd.run()),
            Self::Usage(cmd) => Box::pin(async move { cmd.run() }),
            Self::Use(cmd) => Box::pin(cmd.run()),
            Self::Vars(cmd) => Box::pin(cmd.run()),
            Self::Version(cmd) => Box::pin(cmd.run()),
            Self::Watch(cmd) => Box::pin(cmd.run()),
            Self::Where(cmd) => Box::pin(cmd.run()),
            Self::Which(cmd) => Box::pin(cmd.run()),
        }
    }
}

// Explicit cache commands choose their own scope, and previews and `status`, which only
// reads, must not run the opportunistic all-cache sweep before the command.
fn allows_cache_auto_prune(command: Option<&Commands>, dry_run_requested: bool) -> bool {
    !dry_run_requested
        && !matches!(command, Some(Commands::Cache(_) | Commands::Status(_)))
        && !matches!(command, Some(Commands::Nix(cmd)) if cmd.is_store_gc() || cmd.is_lock_check())
        && !command.is_some_and(Commands::is_completion_query)
}

fn has_dry_run_flag(args: &[String], allow_short: bool) -> bool {
    args.iter()
        .take_while(|arg| arg.as_str() != "--")
        .any(|arg| {
            matches!(arg.as_str(), "--dry-run" | "--dry-run-code")
                || allow_short
                    && arg
                        .strip_prefix('-')
                        .is_some_and(|flags| !flags.starts_with('-') && flags.contains('n'))
        })
}

fn get_global_flags(cmd: &usage_rs::Command<'_>) -> (Vec<String>, Vec<String>) {
    let mut flags_with_values = Vec::new();
    let mut boolean_flags = Vec::new();

    for arg in cmd.flags() {
        let takes_value = arg.takes_value();
        let is_bool = !takes_value;

        if takes_value {
            if let Some(long) = arg.longs().first() {
                flags_with_values.push(format!("--{}", long));
            }
            if let Some(short) = arg.shorts().first() {
                flags_with_values.push(format!("-{}", *short as char));
            }
        } else if is_bool {
            if let Some(long) = arg.longs().first() {
                boolean_flags.push(format!("--{}", long));
            }
            if let Some(short) = arg.shorts().first() {
                boolean_flags.push(format!("-{}", *short as char));
            }
        }
    }

    (flags_with_values, boolean_flags)
}

/// Get all flags (with values and boolean) from both global Cli and Run subcommand
fn get_all_run_flags(cmd: &usage_rs::Command<'_>) -> (Vec<String>, Vec<String>) {
    // Get global flags from Cli
    let (mut flags_with_values, mut boolean_flags) = get_global_flags(cmd);

    // Get run-specific flags from Run subcommand
    if let Some(run_cmd) = cmd.subcommands.iter().find(|s| s.name == "run") {
        let (run_vals, run_bools) = get_global_flags(run_cmd);
        flags_with_values.extend(run_vals);
        boolean_flags.extend(run_bools);
    }

    (flags_with_values, boolean_flags)
}

fn get_value_taking_short_flags(cmd: &usage_rs::Command<'_>) -> Vec<(String, String)> {
    cmd.flags()
        .filter(|arg| arg.takes_value())
        .filter_map(|arg| Some((*arg.shorts().first()? as char, arg.longs().first()?)))
        .map(|(short, long)| (format!("-{short}"), format!("--{long}")))
        .collect()
}

fn get_all_run_value_taking_short_flags(cmd: &usage_rs::Command<'_>) -> Vec<(String, String)> {
    let mut flags = get_value_taking_short_flags(cmd);
    if let Some(run_cmd) = cmd
        .subcommands
        .iter()
        .find(|subcommand| subcommand.name == "run")
    {
        flags.extend(get_value_taking_short_flags(run_cmd));
    }
    flags
}

/// Prefix used to escape flags that should be passed to tasks, not mise
const TASK_ARG_ESCAPE_PREFIX: &str = "\x00MISE_TASK_ARG\x00";

/// One task-side argument, with a leading flag hidden from the parser.
///
/// A lone `-` is the conventional stdin placeholder rather than a flag, so it passes through. That
/// exception was written out at each of the three places that needed this rule; this is the only
/// copy of it now.
fn escape_flag_arg(arg: &str) -> String {
    if arg.starts_with('-') && arg != "-" {
        format!("{TASK_ARG_ESCAPE_PREFIX}{arg}")
    } else {
        arg.to_string()
    }
}

fn escape_args_after_separator(args: &[String], separator_idx: usize) -> Vec<String> {
    let mut result = args[..=separator_idx].to_vec();
    result.extend(args[separator_idx + 1..].iter().map(|a| escape_flag_arg(a)));
    result
}

use mise_util::args::first_non_global_arg_idx_with;

/// Index of the first argument that is not a global flag or one of its values.
///
/// Takes a `&Command` so callers that have already built one (argument parsing)
/// use its real flag set. Callers without one want
/// [`first_non_global_arg_idx_cached`].
pub(crate) fn first_non_global_arg_idx(
    cmd: &usage_rs::Command<'_>,
    args: &[String],
) -> Option<usize> {
    let flags = get_global_flags(cmd).0;
    first_non_global_arg_idx_with(|f| flags.iter().any(|x| x == f), args)
}

fn is_known_subcommand(cmd: &usage_rs::Command<'_>, arg: &str) -> bool {
    cmd.subcommands
        .iter()
        .flat_map(|s| std::iter::once(s.name).chain(s.aliases.iter().copied()))
        .any(|name| name == arg)
}

fn uses_deprecated_backends_alias(cmd: &usage_rs::Command<'_>, args: &[String]) -> bool {
    matches!(
        first_non_global_arg_idx(cmd, args).and_then(|idx| args.get(idx)),
        Some(arg) if arg == "b"
    )
}

fn warn_deprecated_backends_alias(uses_alias: bool) {
    if uses_alias {
        deprecated_at!(
            "2026.4.0",
            "2027.4.0",
            "cli.backends.b",
            "`mise b` is deprecated. Use `mise backends` instead."
        );
    }
}

/// Escape flags after task names so clap doesn't parse them as mise flags.
/// This preserves ::: separators for multi-task handling while preventing
/// clap from consuming flags like --jobs that appear after task names.
fn escape_task_args(cmd: &usage_rs::Command<'_>, args: &[String]) -> Vec<String> {
    // Find the mise `run` subcommand position. Do not scan past `--`; values
    // after that boundary belong to another command or a task.
    let first_idx = first_non_global_arg_idx(cmd, args);
    let run_pos = first_idx.filter(|&pos| args[pos] == "run");
    let run_pos = match run_pos {
        Some(pos) => pos,
        None => {
            if let (Some(task_idx), Some(separator_idx)) =
                (first_idx, args.iter().position(|a| a == "--"))
            {
                if is_known_subcommand(cmd, &args[task_idx]) || separator_idx <= task_idx {
                    return args.to_vec();
                }
                return escape_args_after_separator(args, separator_idx);
            }
            return args.to_vec();
        }
    };

    if let Some(separator_idx) = args[run_pos + 1..].iter().position(|a| a == "--") {
        let separator_idx = run_pos + 1 + separator_idx;
        // First protect task-side flags before the separator (`run TASK -q -- ...`),
        // then preserve the existing escaping for its tail.
        let mut result = escape_task_args(cmd, &args[..separator_idx]);
        // `separator_idx` was found by matching `"--"`, so the slice starting there begins with it:
        // `escape_args_after_separator(.., 0)` emits that element and then escapes the tail, which
        // is what this branch used to build by hand.
        result.extend(escape_args_after_separator(&args[separator_idx..], 0));
        return result;
    }

    let (flags_with_values, _) = get_all_run_flags(cmd);
    let short_flags_with_values = get_all_run_value_taking_short_flags(cmd);

    // Build result, escaping flags that appear after task names
    let mut result = args[..=run_pos].to_vec(); // Include up to and including "run"
    let mut in_task_args = false; // true after we've seen a task name

    let mut i = run_pos + 1;
    while i < args.len() {
        let arg = &args[i];

        // ::: starts a new task, so reset to looking for task name
        if arg == ":::" {
            result.push(arg.clone());
            in_task_args = false;
            i += 1;
            continue;
        }

        if !in_task_args {
            // Looking for task name - skip any mise flags
            if arg.starts_with('-') {
                // clap treats attached values for short options as positional
                // values when the positional allows hyphens. Normalize them to
                // unambiguous long options before parsing.
                let attached_short_value =
                    short_flags_with_values.iter().find_map(|(short, long)| {
                        arg.strip_prefix(short)
                            .filter(|value| !value.is_empty())
                            .map(|value| (long, value))
                    });

                if let Some((long, value)) = attached_short_value {
                    let value = value.strip_prefix('=').unwrap_or(value);
                    result.push(format!("{long}={value}"));
                    i += 1;
                    continue;
                }

                // It's a flag - keep it as-is for mise to parse
                result.push(arg.clone());

                // Check if this flag takes a value (and needs to consume the next arg)
                let flag_takes_value = if arg.starts_with("--") {
                    if arg.contains('=') {
                        false // --flag=value, no separate value
                    } else {
                        flags_with_values.iter().any(|f| f == arg)
                    }
                } else if arg.len() > 2 {
                    // Short flag with embedded value (e.g., -j4), no separate value needed
                    false
                } else if arg.len() == 2 {
                    let flag_name = &arg[..2];
                    flags_with_values.iter().any(|f| f == flag_name)
                } else {
                    false
                };

                if flag_takes_value && i + 1 < args.len() && !args[i + 1].starts_with('-') {
                    i += 1;
                    result.push(args[i].clone());
                }
            } else {
                // Found task name
                result.push(arg.clone());
                in_task_args = true;
            }
        } else {
            // In task args - escape flags so the parser doesn't take them
            result.push(escape_flag_arg(arg));
        }

        i += 1;
    }

    result
}

/// The command line, without the program name, for the `mise` that `mise run --at` starts in
/// its worktree: `args` (a full `argv`) without the options the parent has acted on. Those are
/// `--at`, `--at-setup`, `--report-file`, and `--cd`, which would send the child back to the
/// user's checkout. The child's report path is passed separately.
/// In each `:::` segment, only options before the task name are mise's; the rest belongs to
/// the task.
pub(crate) fn run_at_child_args(args: &[String]) -> Vec<String> {
    let cmd = Cli::command();
    let args = preprocess_args_for_naked_run(cmd, args);
    let (flags_with_values, _) = get_all_run_flags(cmd);
    let takes_value = |flag: &str| flags_with_values.iter().any(|f| f == flag);
    let mut result = Vec::with_capacity(args.len());
    // The command path is `run` (`r`), or `tasks run` (`t`/`task`, then `run`/`r`).
    let mut in_tasks = false;
    let mut seen_run = false;
    // Inside a task's own arguments, which run until the next `:::`.
    let mut in_task = false;
    let mut i = 1;
    while i < args.len() {
        let arg = &args[i];
        i += 1;
        if arg == "--" {
            result.extend_from_slice(&args[i - 1..]);
            break;
        }
        if seen_run && arg == ":::" {
            in_task = false;
            result.push(arg.clone());
            continue;
        }
        if in_task {
            result.push(arg.clone());
            continue;
        }
        if !arg.starts_with('-') || arg == "-" {
            if seen_run {
                in_task = true;
            } else if !in_tasks && matches!(arg.as_str(), "tasks" | "task" | "t") {
                in_tasks = true;
            } else {
                seen_run = true;
            }
            result.push(arg.clone());
            continue;
        }
        if arg.starts_with("--") {
            let (name, attached) = match arg.split_once('=') {
                Some((name, _)) => (name, true),
                None => (arg.as_str(), false),
            };
            let consumed = matches!(name, "--at" | "--at-setup" | "--cd" | "--report-file");
            if !consumed {
                result.push(arg.clone());
            }
            if !attached && i < args.len() {
                if consumed {
                    i += 1;
                } else if takes_value(name) && !args[i].starts_with('-') {
                    result.push(args[i].clone());
                    i += 1;
                }
            }
            continue;
        }
        // Short flags, alone or clustered (`-q`, `-j4`, `-qC dir`): the first that takes a
        // value takes the rest of the cluster as it, or else the next argument.
        let letters = &arg[1..];
        let mut kept = String::from("-");
        let mut value_flag = None;
        for (idx, ch) in letters.char_indices() {
            if takes_value(&format!("-{ch}")) {
                value_flag = Some((ch, &letters[idx + ch.len_utf8()..]));
                break;
            }
            kept.push(ch);
        }
        match value_flag {
            None => result.push(arg.clone()),
            Some(('C', rest)) => {
                if kept.len() > 1 {
                    result.push(kept);
                }
                if rest.is_empty() {
                    i += 1;
                }
            }
            Some((_, rest)) => {
                result.push(arg.clone());
                if rest.is_empty() && args.get(i).is_some_and(|next| !next.starts_with('-')) {
                    result.push(args[i].clone());
                    i += 1;
                }
            }
        }
    }
    result
}

/// Unescape task args that were escaped by escape_task_args
pub(crate) fn unescape_task_args(args: &[String]) -> Vec<String> {
    args.iter()
        .map(|arg| {
            if let Some(stripped) = arg.strip_prefix(TASK_ARG_ESCAPE_PREFIX) {
                stripped.to_string()
            } else {
                arg.clone()
            }
        })
        .collect()
}

fn preprocess_args_for_naked_run(cmd: &usage_rs::Command<'_>, args: &[String]) -> Vec<String> {
    // Check if this might be a naked run (no subcommand)
    if args.len() < 2 {
        return args.to_vec();
    }

    // If there's already a '--' separator, let clap handle the naked task path.
    // escape_task_args will still protect task-side flags after the separator.
    if args.iter().any(|i| i == "--") {
        return args.to_vec();
    }

    // Skip global flags to find the first non-flag argument (subcommand or task)
    let Some(i) = first_non_global_arg_idx(cmd, args) else {
        return args.to_vec();
    };

    // Check if the first non-flag argument is a known subcommand
    if is_known_subcommand(cmd, &args[i]) {
        return args.to_vec();
    }

    // Special case: "help" should print help, not be treated as a task
    if args[i] == "help" || args[i] == "-h" || args[i] == "--help" {
        return args.to_vec();
    }

    // This is a naked run - inject "run" subcommand so clap routes it correctly
    // Format: ["mise", "-q", "task", "arg1"] becomes ["mise", "-q", "run", "task", "arg1"]
    // This preserves global flags while making it an explicit run command
    let mut result = args[..i].to_vec(); // Keep program name + global flags
    result.push("run".to_string()); // Insert "run" subcommand
    result.extend_from_slice(&args[i..]); // Add task name and args
    result
}

/// Before settings can cache a CI trust decision, and while the process is
/// single threaded, pass the agent's trust policy on to nested mise commands.
pub(crate) fn init_agent_trust(args: &[String]) {
    if !args
        .iter()
        .skip(1)
        .any(|arg| matches!(arg.as_str(), "mcp" | "--require-trust"))
    {
        return;
    }
    *crate::env::ARGS.write().unwrap() = args.to_vec();
    if !crate::env::is_mise_binary(*crate::env::MISE_BIN_NAME) || *crate::env::MISE_TOOL_STUB {
        return;
    }
    let argv = args
        .iter()
        .skip(1)
        .map(std::ffi::OsStr::new)
        .collect::<Vec<_>>();
    let mut parser = usage_rs::Parser::new(Cli::command(), &argv);
    let mut env_command = false;
    while let Some(Ok(event)) = parser.next_event() {
        match event {
            usage_rs::Event::Command(command) => match command.name {
                "mcp" => {}
                "env" => {
                    env_command = true;
                    continue;
                }
                _ => return,
            },
            usage_rs::Event::Flag { flag, .. }
                if env_command && flag.longs().contains("require-trust") => {}
            _ => continue,
        }
        crate::env::set_var(config_file::REQUIRE_EXPLICIT_TRUST_ENV, "agent");
        return;
    }
}

/// Load `.miserc.toml` for the directory this run works in.
fn init_miserc(args: &[String]) -> Result<()> {
    // A shim's or a tool stub's arguments are the tool's, not mise's.
    let args =
        if crate::env::is_mise_binary(*crate::env::MISE_BIN_NAME) && !*crate::env::MISE_TOOL_STUB {
            args
        } else {
            &[]
        };
    // Taken as written, like the later change of directory: no `~` expansion.
    let cd = cd_flag(args).or_else(|| {
        std::env::var_os("MISE_CD")
            .filter(|cd| !cd.is_empty())
            .map(PathBuf::from)
    });
    crate::config::miserc::init(cd.as_deref())
}

/// The `--cd`/`-C` directory in `args`, read ahead of argument parsing: what
/// `.miserc.toml` sets is needed before arguments can be parsed in full.
fn cd_flag(args: &[String]) -> Option<PathBuf> {
    // Most command lines have no such flag, and need no parsing for it.
    let may_cd = args.iter().skip(1).any(|arg| {
        arg.starts_with("--cd")
            || (arg.starts_with('-') && !arg.starts_with("--") && arg.contains('C'))
    });
    if !may_cd {
        return None;
    }
    // Rewritten as for the real parse, so a task's own `-C` stays the task's.
    let cmd = Cli::command();
    let args = escape_task_args(cmd, &preprocess_args_for_naked_run(cmd, args));
    let argv = args
        .iter()
        .skip(1)
        .map(std::ffi::OsStr::new)
        .collect::<Vec<_>>();
    let mut parser = usage_rs::Parser::new(cmd, &argv);
    let mut cd = None;
    // An error is left for the real parse to report.
    while let Some(Ok(event)) = parser.next_event() {
        if let usage_rs::Event::Flag {
            flag,
            value: Some(value),
            ..
        } = event
            && flag.longs().contains("cd")
        {
            cd = std::str::from_utf8(value).ok().map(PathBuf::from);
        }
    }
    cd
}

/// Decide whether to start the supervisor before creating a runtime.
/// Use the same command tree and task-argument escaping as the real parse:
/// a task's own `--silent` must not silence mise.
#[cfg(unix)]
pub(crate) fn progress_label(args: &[String]) -> Option<&'static str> {
    use usage_rs::Event;

    let cmd = Cli::command();
    let args = escape_task_args(cmd, &preprocess_args_for_naked_run(cmd, args));
    let argv = args
        .iter()
        .skip(1)
        .map(std::ffi::OsStr::new)
        .collect::<Vec<_>>();
    let mut parser = usage_rs::Parser::new(cmd, &argv);
    let mut label = None;
    let mut quiet = None;
    let mut hidden_output = None;
    while let Some(event) = parser.next_event() {
        match event.ok()? {
            Event::Command(command) if label.is_none() => match command.name {
                "run" => label = Some("mise run"),
                "bootstrap" => label = Some("mise bootstrap"),
                _ => return None,
            },
            Event::Command(command)
                if label == Some("mise bootstrap")
                    && matches!(command.name, "status" | "pull" | "plan" | "ls" | "run") =>
            {
                return None;
            }
            // With a separator, `mise TASK -- ARGS` binds the task on
            // the root command instead of inserting a run subcommand.
            Event::Arg { value, .. } if label.is_none() => {
                if parser.double_dash_seen() || matches!(value, b"help" | b"-h" | b"--help") {
                    return None;
                }
                label = Some("mise run");
            }
            Event::Flag { flag, value, .. } => {
                let names = flag.longs();
                // CLI values override environment defaults. Global logging
                // flags override one another, independently of task style.
                if names.contains("output") {
                    hidden_output = Some(matches!(value, Some(b"silent" | b"quiet")));
                } else if names.contains("quiet") || names.contains("silent") {
                    quiet = Some(true);
                } else if ["verbose", "debug", "trace", "log-level"]
                    .iter()
                    .any(|&name| names.contains(name))
                {
                    quiet = Some(false);
                } else if names.contains("raw")
                    || names.contains("help")
                    || names.contains("json")
                    || names.contains("version")
                {
                    return None;
                }
            }
            _ => {}
        }
    }
    let label = label?;
    let run = label == "mise run";
    let quiet = quiet.unwrap_or_else(|| {
        crate::env::var_is_true("MISE_QUIET") || (run && crate::env::var_is_true("MISE_SILENT"))
    });
    let hidden_output = hidden_output.unwrap_or_else(|| {
        run && matches!(
            std::env::var("MISE_TASK_OUTPUT").as_deref(),
            Ok("silent" | "quiet")
        )
    });
    (!quiet && !hidden_output).then_some(label)
}

/// Recognize the query path before configuration loading, even when query arguments are invalid.
/// Parser events distinguish command names from flag values and task or exec payloads.
fn is_packages_where_query(args: &[String]) -> bool {
    let argv = args
        .iter()
        .skip(1)
        .map(std::ffi::OsStr::new)
        .collect::<Vec<_>>();
    let mut parser = usage_rs::Parser::new(Cli::command(), &argv);
    let mut path = ["bootstrap", "packages", "where"].into_iter();
    while let Some(event) = parser.next_event() {
        if parser.double_dash_seen() {
            return false;
        }
        match event {
            Ok(usage_rs::Event::Command(command)) => {
                if Some(command.name) != path.next() {
                    return false;
                }
                if path.len() == 0 {
                    return true;
                }
            }
            Ok(usage_rs::Event::Flag { .. }) => {}
            _ => return false,
        }
    }
    false
}

/// The fast path reads no settings, so unless something loaded them there is
/// nothing to report; setting up the logger would load them.
fn finish_hook_env_fast_exit() {
    if crate::config::settings::is_loaded() {
        measure!("logger", { logger::init() });
        Settings::flush_pending_warnings_before_exit();
    }
}

/// Hand core the pieces of CLI behavior it calls into (see [`crate::frontend`]).
pub(crate) fn register_frontend() {
    crate::frontend::register(crate::frontend::Frontend {
        lockfiles_after_install: |config, installed, mode, projects| {
            Box::pin(async move {
                lock::Lock::generate_after_install(config, &installed, mode, projects).await
            })
        },
        subcommand_names,
    });
}

/// Every visible command name and alias, for "did you mean" suggestions.
fn subcommand_names() -> Vec<String> {
    self::usage::spec()
        .cmd
        .subcommands
        .iter()
        .filter(|(_, s)| !s.hide)
        .flat_map(|(name, s)| std::iter::once(name).chain(s.aliases.iter()))
        .cloned()
        .collect()
}

impl Cli {
    /// The flags among these that decide which config loads, for another mise that has to read
    /// the same config. `--cd` is not one of them: a caller may already have changed directory.
    fn config_selection_args(&self) -> Vec<std::ffi::OsString> {
        let mut args: Vec<std::ffi::OsString> = vec![];
        for env in self.env.iter().flatten() {
            args.extend(["-E".into(), env.into()]);
        }
        for profile in self.profile.iter().flatten() {
            args.extend(["-P".into(), profile.into()]);
        }
        if self.no_config {
            args.push("--no-config".into());
        }
        if self.no_env {
            args.push("--no-env".into());
        }
        args
    }

    /// The settings layer the global flags set on top of `command_local`,
    /// for `Settings::add_cli_matches`.
    fn settings_layer(&self, command_local: SettingsPartial) -> SettingsPartial {
        let mut s = command_local;
        if self.raw {
            s.raw = Some(true);
        }
        if self.locked {
            s.locked = Some(true);
        }
        if let Some(cd) = &self.cd {
            s.cd = Some(cd.clone());
        }
        if let Some(jobs) = self.jobs {
            s.jobs = Some(jobs);
        }
        if self.profile.is_some() {
            s.env = self.profile.clone();
        }
        if self.env.is_some() {
            s.env = self.env.clone();
        }
        if self.yes {
            s.yes = Some(true);
        }
        if self.quiet || self.silent {
            s.quiet = Some(true);
        }
        if self.silent {
            s.silent = Some(true);
        }
        if self.trace {
            s.log_level = Some("trace".to_string());
        }
        if self.debug {
            s.log_level = Some("debug".to_string());
        }
        if let Some(log_level) = &self.log_level {
            s.log_level = Some(log_level.to_string());
        }
        if self.verbose > 0 {
            s.verbose = Some(true);
        }
        if self.verbose > 1 {
            s.log_level = Some("trace".to_string());
        }
        s
    }

    /// Answers an unchanged `hook-env` before `main` starts the async runtime.
    ///
    /// The shell hook runs before every prompt and nearly always finds nothing
    /// changed. Building the runtime spawns up to 16 worker threads, which
    /// costs more than the check, so this repeats the steps of `run_inner` that
    /// come before its fast path and runs that fast path here. Anything it
    /// cannot settle returns false, and `run` then goes through `run_inner` as
    /// usual.
    pub(crate) fn exit_early_for_unchanged_hook_env(args: &[String]) -> bool {
        if args.get(1).map(String::as_str) != Some("hook-env") || *crate::env::MISE_TOOL_STUB {
            return false;
        }
        *crate::env::ARGS.write().unwrap() = args.to_vec();
        if init_miserc(args).is_err() {
            return false;
        }
        if hook_env_module::should_exit_early_fast() {
            finish_hook_env_fast_exit();
            return true;
        }
        hook_env_module::replay::try_replay(args)
    }

    /// Answers the lookup an agent plugin makes before each command with the last result, before
    /// `main` starts the async runtime, when nothing has changed since. Otherwise `run` loads the
    /// config as usual.
    pub(crate) fn replay_agent_env(args: &[String]) -> bool {
        if !hook_env_module::replay::is_agent_env(args)
            || !crate::env::is_mise_binary(*crate::env::MISE_BIN_NAME)
            || *crate::env::MISE_TOOL_STUB
        {
            return false;
        }
        *crate::env::ARGS.write().unwrap() = args.to_vec();
        init_miserc(args).is_ok() && hook_env_module::replay::try_replay_env(args)
    }

    /// Runs the command a wrapper shim ran last time, before `main` starts the
    /// async runtime, when the shell's session shows nothing has changed since.
    /// Returns when it cannot, and `run` then handles the shim in full.
    #[cfg(unix)]
    pub(crate) fn replay_command_wrapper(args: &[String]) {
        shim::replay::try_exec(args);
    }

    pub(crate) async fn run(args: &Vec<String>) -> Result<()> {
        // Boxed: a command's future is some 80 KB, and held inline it is copied
        // into the `select!` here and again, twice that size, as `main` hands
        // its own future to the runtime.
        run_with_exit_signal(Box::pin(Self::run_inner(args)), ctrlc::exit_signal()).await
    }

    async fn run_inner(args: &Vec<String>) -> Result<()> {
        // Git invokes this exact internal form while holding repository locks.
        // Avoid project configuration, shims, and normal CLI initialization.
        if args.len() == 5 && args[1..4] == ["token", "github", "--git-credential"] {
            crate::env::ARGS.write().unwrap().clone_from(args);
            Settings::init_git_credential()?;
            return token::git_credential::run(&args[4]);
        }
        // sudo runs the remote bootstrap's askpass helper in this exact form,
        // from whatever directory a hook is in: a broken project config there
        // must not keep the password from reaching sudo.
        if args.len() == 4 && args[1..3] == ["ssh", "--sudo-askpass"] {
            crate::env::ARGS.write().unwrap().clone_from(args);
            Settings::init_git_credential()?;
            return crate::system::remote_sudo::askpass(std::path::Path::new(&args[3])).await;
        }
        // usage-rs's generated `parse()` intercepts this, but mise never calls
        // `parse()` — it uses `parse_from_argv` after shim/naked-run rewriting.
        // Handle the hidden completion protocol here, before config or tools load.
        // Record ARGS first: an error from this path (a closed stdout, an unreadable
        // spec) still reaches `handle_err`, whose logger setup reads them.
        crate::env::ARGS.write().unwrap().clone_from(args);
        if let Some(result) = deps::upgrade::try_upgrade_hook(args).await {
            return result;
        }
        // Only when invoked as mise itself: a shim (`aube`, `pitchfork`, ...) is this same
        // binary, and its `__complete_word__` request is for the tool behind the shim, which
        // `handle_shim` forwards to. Answering here would offer mise's own commands instead.
        if crate::env::is_mise_binary(*crate::env::MISE_BIN_NAME) {
            let completion_argv: Vec<std::ffi::OsString> =
                args.iter().skip(1).map(std::ffi::OsString::from).collect();
            if let Some(answer) = completion::usage_spec_request(&completion_argv) {
                miseprint!("{}", answer?)?;
                return Ok(());
            }
            if let Some(answer) = completion::completion_request(&completion_argv) {
                miseprint!("{answer}")?;
                return Ok(());
            }
        }
        if is_packages_where_query(args) {
            Settings::select_package_query_sources();
            crate::env::ARGS.write().unwrap().clone_from(args);
            let argv = args.iter().map(std::ffi::OsStr::new).collect::<Vec<_>>();
            let cli = Cli::parse_from_argv(&argv).map_err(|err| usage_error(&argv[1..], err))?;
            if !matches!(&cli.command, Some(Commands::Bootstrap(cmd)) if cmd.is_packages_where()) {
                bail!("internal error: recognized package query parsed as another command");
            }
            validate_cd_path(&cli.cd)?;
            Settings::init_package_query(cli.settings_layer(SettingsPartial::empty()))?;
            logger::init();
            let Some(Commands::Bootstrap(command)) = cli.command else {
                unreachable!("package query variant was checked");
            };
            return command.run().await;
        }
        crate::env::ARGS.write().unwrap().clone_from(args);
        let original_cwd = std::env::current_dir().ok();
        // Load .miserc.toml early, before MISE_ENV and other early settings are accessed.
        // This allows setting MISE_ENV in a config file instead of only via env vars.
        init_miserc(args)?;
        if *crate::env::MISE_TOOL_STUB && args.len() >= 2 {
            tool_stub::short_circuit_stub(&args[2..]).await?;
        }
        // Fast-path for hook-env: exit early if nothing has changed
        // This avoids expensive backend::load_tools() and config loading
        if hook_env_module::should_exit_early_fast() {
            finish_hook_env_fast_exit();
            return Ok(());
        }
        measure!("logger", { logger::init() });
        check_working_directory();
        measure!("handle_shim", { shim::handle_shim().await })?;
        let print_version = version::print_version_if_requested(args)?;
        // Clap's tool argument parsers consult installed plugin/tool metadata while
        // resolving registry options. Initialize that filesystem-only state before
        // parsing, while leaving full backend loading until after registry refresh.
        if !print_version {
            measure!("install_state::init", {
                crate::toolset::install_state::init().await?
            });
        }
        // Pre-process args to handle naked runs before parsing
        let cmd = measure!("build_cli_command", { Cli::command() });
        let processed_args = preprocess_args_for_naked_run(cmd, args);
        let naked_run = processed_args != *args;
        // Escape flags after task names so they go to tasks, not mise
        let processed_args = escape_task_args(cmd, &processed_args);
        let deprecated_backends_alias = uses_deprecated_backends_alias(cmd, args);

        let parsed_argv: Vec<&std::ffi::OsStr> =
            processed_args.iter().map(std::ffi::OsStr::new).collect();
        let (mut cli, cli_settings) = measure!("parse_args", {
            Cli::parse_from_argv_with_settings(&parsed_argv)
                .map_err(|err| usage_error(&parsed_argv[1..], err))
        })?;
        if let Some(Commands::Bootstrap(bootstrap)) = &mut cli.command {
            bootstrap.inherit_root_flags(cli.dry_run, cli.yes);
        }
        if let Some(Commands::Install(install)) = &mut cli.command {
            install.inherit_root_yes(cli.yes);
        }
        if let Some(Commands::Upgrade(upgrade)) = &mut cli.command {
            upgrade.inherit_root_dry_run(cli.dry_run);
        }
        if let Some(Commands::ToolStub(tool_stub)) = &mut cli.command {
            tool_stub.inherit_root_cd(cli.cd.is_some());
        }
        config_file::set_implicitly_trust_active_config(cli.implicitly_trusts_active_config());
        config_file::set_task_shorthand(naked_run || cli.task.is_some());
        let _shorthand_trust = config_file::ShorthandTrustGuard;
        config_file::set_command_origin(
            cli.command
                .as_ref()
                .map_or(CommandOrigin::Typed, Commands::command_origin),
        );
        // Validate --cd path BEFORE Settings processes it and changes the directory
        validate_cd_path(&cli.cd)?;
        let mut command_local = command_local_settings(&cli_settings)?;
        // `mise status` promises a summary without the network, from startup on: the registry
        // refresh and version aliases read this, not only the toolset it resolves. Pressing Tab
        // must not wait on the network either.
        if cli.command.as_ref().is_some_and(|command| {
            matches!(command, Commands::Status(_)) || command.is_completion_query()
        }) {
            command_local.offline = Some(true);
        }
        measure!("add_cli_matches", {
            Settings::add_cli_matches(cli.settings_layer(command_local))
        });
        let cd = cli
            .cd
            .clone()
            .or_else(|| std::env::var_os("MISE_CD").map(PathBuf::from));
        if matches!(&cli.command, Some(Commands::Settings(cmd)) if cmd.is_repair())
            || matches!(&cli.command, Some(Commands::Config(cmd)) if cmd.is_file_only(cd.as_deref()))
        {
            // These file-only commands must remain available when the settings they read or fix
            // would fail to load. Honor directory selection without loading those settings.
            if let Some(cd) = cd {
                crate::env::set_current_dir(cd)?;
            }
            return match cli.command.take() {
                Some(Commands::Settings(cmd)) => cmd.run().await,
                Some(Commands::Config(cmd)) => cmd.run().await,
                _ => unreachable!("a file-only command was checked"),
            };
        }
        // Propagated, not discarded: this is where `--cd` is actually applied, and a directory
        // that passed the checks above can still refuse the `chdir` — no execute permission, or a
        // path past the length `SetCurrentDirectory` accepts. Dropping the error here does not
        // avoid it, it only defers it: `BASE_SETTINGS` stays empty, so the next `Settings::get()`
        // repeats the same failure and unwraps it.
        measure!("settings", { Settings::try_get() })?;
        // A shim that runs `mise x -- <tool>` stands in for `handle_shim`, so it follows the
        // shim's setting for untrusted config.
        if let Some(Commands::Exec(exec)) = &cli.command {
            exec.apply_native_shim_untrusted_config()?;
        }
        // Git may hold installation locks while asking for credentials. Do not
        // refresh registries, migrate, or auto-update from its helper process.
        if let Some(Commands::Token(token)) = &cli.command
            && let Some(result) = token.run_git_credential()
        {
            return result;
        }
        // The system publication helper runs as root: nothing beyond settings
        // may run before it, or root-owned caches, registries and updates land
        // in the invoking user's directories.
        if let Some(Commands::PublishSystemInstall(cmd)) = &cli.command {
            return cmd.run();
        }
        // After everything that can still refuse this invocation — a bad
        // `--cd`, unbuildable settings, an untrusted config — so their errors
        // land in a console somebody can still read, and before the
        // auto-update that could otherwise leave the window up for a download.
        if cli.command.as_ref().is_some_and(Commands::runs_unattended) {
            crate::windows_console::hide_if_unattended()?;
        }
        let auto_update_command_eligible = !print_version
            && cli
                .command
                .as_ref()
                .is_some_and(Commands::allows_auto_update);
        measure!("auto_update", {
            self_update::maybe_auto_update(
                args,
                original_cwd.as_deref(),
                auto_update_command_eligible,
            )
            .await?
        });
        measure!("trust_active_config", {
            config_file::trust_active_config()?
        });
        measure!("logger", { logger::init() });
        if matches!(cli.command, Some(Commands::Oci(_))) {
            // The image gets `[oci.env]`, so a `required` var it defines needn't be set
            // on the build host. Must precede the first config load, which validates
            // `[env]`.
            crate::config::env_directive::oci_env_satisfies_required();
        }
        if !print_version {
            measure!("registry::refresh", { crate::registry::refresh().await });
            let _ = measure!("backend::load_tools", { backend::load_tools().await });
        }
        warn_deprecated_backends_alias(deprecated_backends_alias);
        measure!("migrate", { migrate::run().await });
        let dry_run_requested = cli.dry_run
            || cli.command.as_ref().is_some_and(Commands::is_dry_run)
            // Nested command structs are private to their modules, so inspect
            // their parsed argument span as a fallback. Task/exec arguments
            // after `--` cannot affect this policy. `watch -n` means
            // `--no-shell`, unlike every other mise `-n` flag.
            || has_dry_run_flag(
                &processed_args,
                !matches!(cli.command.as_ref(), Some(Commands::Watch(_))),
            );
        if allows_cache_auto_prune(cli.command.as_ref(), dry_run_requested)
            && let Err(err) = crate::cache::auto_prune()
        {
            warn!("auto_prune failed: {err:?}");
        }
        if !print_version
            && !dry_run_requested
            && !Settings::no_config()
            && cli
                .command
                .as_ref()
                .is_none_or(Commands::allows_tool_purgatory_auto_prune)
            && let Err(err) = crate::tool_purgatory::auto_prune().await
        {
            warn!("tool purgatory cleanup failed: {err:#}");
        }

        let stored = cli
            .command
            .as_ref()
            .map(Commands::stored_values)
            .unwrap_or_default();
        debug!("ARGS: {}", display_args(args, &stored));
        trace!("MISE_BIN: {}", crate::env::MISE_BIN.display_user());
        if print_version {
            version::show_latest().await;
            version::show_version_hint();
            return Err(request_exit(0));
        }
        let _remote_task_artifacts = crate::task::task_fetcher::RemoteTaskArtifactsGuard::new();
        let cmd = cli.get_command().await?;
        measure!("run {cmd}", { cmd.run().await })
    }

    /// [`Commands::implicitly_trusts_active_config`] for the whole command line, task shorthand
    /// included.
    fn implicitly_trusts_active_config(&self) -> bool {
        if self.dry_run {
            return false;
        }
        let shorthand = self
            .task
            .as_deref()
            .is_some_and(|task| !matches!(task, "help" | "-h" | "--help"))
            && !self.task_args.as_deref().is_some_and(run::is_task_help);
        shorthand
            || self
                .command
                .as_ref()
                .is_some_and(Commands::implicitly_trusts_active_config)
    }

    async fn get_command(self) -> Result<Commands> {
        if let Some(mut cmd) = self.command {
            // The root and subcommand parsers accept -n on opposite sides
            // of "prune", "nix", and "packages". Either form must prevent writes.
            match &mut cmd {
                Commands::Prune(prune) => prune.dry_run |= self.dry_run,
                Commands::Nix(nix) => nix.inherit_dry_run(self.dry_run),
                Commands::Packages(packages) => packages.inherit_dry_run(self.dry_run),
                _ => {}
            }
            Ok(cmd)
        } else {
            if let Some(task) = self.task {
                // Handle special case: "help", "-h", or "--help" as task should print help
                if task == "help" || task == "-h" || task == "--help" {
                    if let Some(page) = render_page(Cli::spec(), Cli::command(), false) {
                        miseprint!("{page}")?;
                    }
                    return Err(request_exit(0));
                }

                let config = Config::get().await?;

                // Expand :task pattern to match tasks in current directory's config root
                let task = crate::task::expand_colon_task_syntax(&task, &config)?;

                // For monorepo task patterns (starting with //), we need to load
                // tasks from the entire monorepo, not just the current hierarchy
                let tasks = if task.starts_with("//") {
                    let ctx = crate::task::TaskLoadContext::from_pattern(&task);
                    config.tasks_with_context(Some(&ctx)).await?
                } else {
                    config.tasks().await?
                };
                if tasks.iter().any(|(_, t)| t.is_match(&task)) {
                    return Ok(Commands::Run(Box::new(run::Run {
                        task: Some(task),
                        args: self.task_args.unwrap_or_default(),
                        args_last: self.task_args_last,
                        all: false,
                        global: false,
                        no_global: false,
                        multi: false,
                        at: None,
                        at_setup: None,
                        affected: false,
                        affected_base: None,
                        affected_head: None,
                        affected_explain: false,
                        affected_json: false,
                        affected_committed: false,
                        affected_uncommitted: false,
                        affected_untracked: false,
                        tag: vec![],
                        cd: self.cd,
                        continue_on_error: self.continue_on_error,
                        dry_run: self.dry_run,
                        force: self.force,
                        is_linear: false,
                        jobs: self.jobs,
                        no_timings: self.no_timings,
                        output: self.output,
                        shell: self.shell,
                        quiet: self.quiet,
                        silent: self.silent,
                        raw: self.raw,
                        timings: self.timings,
                        tmpdir: Default::default(),
                        tool: Default::default(),
                        matrix: vec![],
                        matrix_json: false,
                        output_handler: None,
                        context_builder: Default::default(),
                        flake: Default::default(),
                        executor: None,
                        telemetry: None,
                        task_history: None,
                        stop_after: Default::default(),
                        secrets_denied: None,
                        cli_secrets: None,
                        secrets: vec![],
                        secrets_all: false,
                        no_cache: Default::default(),
                        task_cache: crate::task::TaskCacheMode::from_env()?,
                        task_cache_explain: false,
                        task_cache_explain_json: false,
                        task_cache_stats: false,
                        on: None,
                        outputs_archive: None,
                        remote_worker: false,
                        // `mise run` reads this from its flag; a bare `mise <task>` has none.
                        report_file: std::env::var_os(crate::task::run_report::REPORT_FILE_ENV)
                            .filter(|path| !path.is_empty())
                            .map(PathBuf::from),
                        run_report: None,
                        timeout: None,
                        shard: None,
                        retry: None,
                        lock_timeout: None,
                        skip_deps: false,
                        skip_tools: false,
                        no_deps: false,
                        fresh_env: false,
                        deny_all: false,
                        deny_read: false,
                        deny_write: false,
                        deny_net: false,
                        deny_unix: false,
                        deny_env: false,
                        allow_read: vec![],
                        allow_write: vec![],
                        allow_net: vec![],
                        allow_unix: vec![],
                        allow_env: vec![],
                    })));
                } else if let Some(cmd) = external::COMMANDS.get(&task) {
                    config_file::confirm_task_shorthand();
                    external::execute(
                        &task.into(),
                        cmd.clone(),
                        self.task_args
                            .unwrap_or_default()
                            .into_iter()
                            .chain(self.task_args_last)
                            .collect(),
                    )?;
                    return Err(request_exit(0));
                }
            }
            if let Some(page) = render_page(Cli::spec(), Cli::command(), false) {
                miseprint!("{page}")?;
            }
            Err(request_exit(1))
        }
    }
}

/// Whether the command only failed because a signal ended a build it was waiting for.
fn stopped_by_signal() -> bool {
    #[cfg(unix)]
    return mise_util::wind_down::interrupted();
    #[cfg(not(unix))]
    false
}

async fn run_with_exit_signal<T>(
    command: impl std::future::Future<Output = Result<T>>,
    exit_signal: impl std::future::Future<Output = i32>,
) -> Result<T> {
    tokio::pin!(exit_signal);
    tokio::select! {
        // The exit signal goes first: its first poll installs the SIGINT
        // handler, and a command polled before that can start a child while
        // SIGINT is still ignored, as a shell leaves it for `mise run task &`.
        // The child inherits the ignored signal, a shell cannot trap one that
        // was ignored when it started, and mise then waits forever for a task
        // that never sees the Ctrl-C it passes on.
        biased;
        code = &mut exit_signal => Err(request_exit(code)),
        result = command => match result {
            // The exit signal is on its way then. Not so if Ctrl-C only stops what a command
            // runs, as in `mise run`.
            Err(err) if stopped_by_signal() => {
                tokio::time::timeout(std::time::Duration::from_millis(100), exit_signal)
                    .await
                    .map_or(Err(err), |code| Err(request_exit(code)))
            }
            result => result,
        },
    }
}

/// The help page for the command a parse error is about, by the words the user typed.
///
/// A `Subcommands` type mounted under two parents is one address, so finding the command by
/// address alone answers with whichever mount comes first: `mise dot add --help` printed the
/// page for `mise bootstrap dotfiles add`. Rebuilding the route from `argv` (without argv0)
/// tells the mounts apart, and falls back to the address lookup where it cannot.
fn invoked_page(
    argv: &[&std::ffi::OsStr],
    cmd: &usage_rs::Command<'_>,
    page: usage_rs::help::Page,
    style: usage_rs::help::Style,
) -> Option<String> {
    usage_rs::help::page(Cli::spec(), Cli::command(), argv, cmd, page, style)
}

fn usage_error(argv: &[&std::ffi::OsStr], err: usage_rs::Error<'_, '_>) -> Report {
    use usage_rs::help::Page;
    let spec = Cli::spec();
    match err {
        usage_rs::Error::Help { cmd, long } => {
            let page = if long { Page::Long } else { Page::Short };
            if let Some(page) = invoked_page(argv, cmd, page, help_style())
                && let Err(err) = miseprint!("{page}")
            {
                return err.into();
            }
            request_exit(0)
        }
        usage_rs::Error::HelpAll { cmd } => {
            if let Some(page) = invoked_page(argv, cmd, Page::All, help_style())
                && let Err(err) = miseprint!("{page}")
            {
                return err.into();
            }
            request_exit(0)
        }
        usage_rs::Error::MissingArgsHelp { cmd } => {
            // stderr, which `console` tracks separately from stdout.
            if let Some(page) = invoked_page(argv, cmd, Page::Short, help_style_stderr()) {
                let _ = mise_util::stderr!("{page}");
            }
            request_exit(2)
        }
        usage_rs::Error::Version { long } => {
            let version = if long {
                spec.long_version.or(spec.version)
            } else {
                spec.version
            }
            .unwrap_or_default();
            if let Err(err) = miseprint!("{} {version}\n", spec.name) {
                return err.into();
            }
            request_exit(0)
        }
        err => {
            let _ = mise_util::stderr!("{}", usage_rs::render_failure(spec, argv, &err));
            if let Some(hint) = nix::usage_hint(argv, &err) {
                let _ = mise_util::stderrln!("\n{hint}");
            }
            request_exit(2)
        }
    }
}

const LONG_ABOUT: &str = "mise installs the development tools your projects need, sets their environment variables, and runs their tasks.

You declare tools, environment variables, and tasks in mise.toml. `mise use <TOOL>` installs a tool and adds it to the project's mise.toml, `mise install` installs everything the config requests, and `mise run <TASK>` runs a task. Docs: https://mise.jdx.dev";

/// Check if the current working directory exists and warn if not
fn check_working_directory() {
    if std::env::current_dir().is_err() {
        // Try to get the directory path from PWD env var, which might still contain the old path
        let dir_path = std::env::var("PWD")
            .or_else(|_| std::env::var("OLDPWD"))
            .unwrap_or_else(|_| "(unknown)".to_string());
        warn!(
            "Current directory does not exist or is not accessible: {}",
            dir_path
        );
    }
}

/// Validate the --cd path if provided and return an error if it doesn't exist
fn validate_cd_path(cd: &Option<PathBuf>) -> Result<()> {
    if let Some(path) = cd {
        if !path.exists() {
            bail!(
                "Directory specified with --cd does not exist: {}\n\
                 Please check the path and try again.",
                ui::style::epath(path)
            );
        }
        if !path.is_dir() {
            bail!(
                "Path specified with --cd is not a directory: {}\n\
                 Please provide a valid directory path.",
                ui::style::epath(path)
            );
        }
    }
    Ok(())
}

/// The key and value of a `KEY VALUE` or `KEY=VALUE` command line.
fn stored_value<'a>(key: &'a str, value: Option<&'a str>) -> Option<(&'a str, &'a str)> {
    match value {
        Some(value) => Some((key, value)),
        None => key.split_once('='),
    }
}

/// `args` joined for the debug log. Each argument is redacted on its own:
/// once joined, a space inside a URL's userinfo looks like an argument break,
/// and registered secrets are matched in the argument as written, so one that
/// is a whole URL is hidden whole.
///
/// `stored` are the keys and values the command writes to a config file. A
/// value can be a secret nobody registered, so it is hidden, in `KEY=VALUE` or
/// as an argument after its key.
fn display_args(args: &[String], stored: &[(&str, &str)]) -> String {
    let before_value = |i: usize, arg: &'_ str| {
        stored
            .iter()
            .filter(|(_, value)| !value.is_empty())
            .filter_map(|(key, value)| {
                let before = arg.strip_suffix(value)?.len();
                let hide = match arg[..before].strip_suffix('=') {
                    // `KEY=VALUE` or `--flag=KEY=VALUE`, and nothing else: cutting the end off
                    // a URL would keep its credentials from being recognized.
                    Some(name) => name.strip_suffix(key).is_some_and(|flag| {
                        flag.is_empty()
                            || flag
                                .strip_suffix('=')
                                .is_some_and(|flag| flag.starts_with("--") && !flag.contains('='))
                    }),
                    None => before == 0 && args[..i].iter().any(|arg| arg == key),
                };
                hide.then_some(before)
            })
            // One value can end another that has a `=` in it: hide the longest.
            .min()
    };
    args.iter()
        .enumerate()
        .map(|(i, arg)| match before_value(i, arg) {
            Some(end) => format!(
                "{}[redacted]",
                mise_util::redactions::redact_output_in_arg(&arg[..end])
            ),
            None => mise_util::redactions::redact_output_in_arg(arg),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suggestion_candidates_leave_out_hidden_commands() {
        let names = subcommand_names();
        assert!(names.iter().any(|n| n == "list"), "{names:?}");
        for hidden in ["__publish-system-install", "hook-env"] {
            assert!(!names.iter().any(|n| n == hidden), "{hidden} in {names:?}");
        }
    }
    use mise_util::args::GLOBAL_FLAGS_WITH_VALUES;

    #[test]
    fn display_args_redacts_url_userinfo_per_argument() {
        let args = [
            "mise",
            "x",
            "http:demo[url=https://user:my TOKEN@host/x.tar.gz]@1",
            "https://host:8080",
            "me@example.com",
        ]
        .map(str::to_string);
        assert_eq!(
            display_args(&args, &[]),
            "mise x http:demo[url=https://[redacted]@host/x.tar.gz]@1 https://host:8080 me@example.com"
        );
    }

    /// A secret that is a whole URL is matched in the argument as written,
    /// before its query token is marked.
    #[test]
    fn display_args_hides_an_argument_that_is_a_registered_url() {
        let url = "https://debug-args-host-5c1f.example/private?token=T&path=HIDDEN";
        {
            let mut redactor = mise_util::redactions::GLOBAL_REDACTOR.lock().unwrap();
            *redactor = redactor.with_additional([url.to_string()]);
        }
        let args = ["mise", "x", url].map(str::to_string);
        assert_eq!(display_args(&args, &[]), "mise x [redacted]");
    }

    #[test]
    fn display_args_hides_the_values_a_command_stores() {
        for (args, expected) in [
            (
                &["mise", "set", "-g", "A=hunter2", "B=x=y", "C="][..],
                "mise set -g A=[redacted] B=[redacted] C=",
            ),
            (
                &["mise", "set", "A=tail", "B=private=tail"],
                "mise set A=[redacted] B=[redacted]",
            ),
            (
                &["mise", "set", "A==", "B=c2VjcmV0=="],
                "mise set A=[redacted] B=[redacted]",
            ),
            (
                &["mise", "set", "B=A=tail", "A=tail"],
                "mise set B=[redacted] A=[redacted]",
            ),
            // a URL that ends like a stored value keeps its own redaction
            (
                &[
                    "mise",
                    "tasks",
                    "add",
                    "t",
                    "--env-var",
                    "MAIL=me@example.com",
                    "--",
                    "curl",
                    "https://alice:pw=MAIL=me@example.com",
                    "--url=https://alice:pw=MAIL=me@example.com",
                ],
                "mise tasks add t --env-var MAIL=[redacted] -- curl https://[redacted]@example.com --url=https://[redacted]@example.com",
            ),
            // an argument that only looks like the value stays
            (&["mise", "set", "A=set"], "mise set A=[redacted]"),
            (
                &["mise", "config", "set", "env.A", "config"],
                "mise config set env.A [redacted]",
            ),
            (&["mise", "set", "A"], "mise set A"),
            (
                &[
                    "mise",
                    "settings",
                    "set",
                    "task.cache.remote_token",
                    "hunter2",
                ],
                "mise settings set task.cache.remote_token [redacted]",
            ),
            (
                &["mise", "settings", "task.cache.remote_token=hunter2"],
                "mise settings task.cache.remote_token=[redacted]",
            ),
            (
                &["mise", "settings", "task.cache.remote_token", "hunter2"],
                "mise settings task.cache.remote_token [redacted]",
            ),
            (
                &["mise", "config", "set", "env.A", "hunter2"],
                "mise config set env.A [redacted]",
            ),
            (
                &[
                    "mise",
                    "tasks",
                    "add",
                    "t",
                    "--env-var",
                    "A=hunter2",
                    "--",
                    "ls",
                ],
                "mise tasks add t --env-var A=[redacted] -- ls",
            ),
            (
                &["mise", "tasks", "set", "t", "--env-var=A=hunter2"],
                "mise tasks set t --env-var=A=[redacted]",
            ),
        ] {
            let cli = parse_cli(args).unwrap();
            let args = args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
            let stored = cli.command.as_ref().unwrap().stored_values();
            assert_eq!(display_args(&args, &stored), expected);
        }
    }

    #[test]
    /// A help page follows mise's colour decision, not the terminal's.
    ///
    /// `Style::auto()` asks the terminal and so ignored `color`, `MISE_COLOR` and `CLICOLOR`,
    /// which `Settings` folds into `console` — a user who turned colour off still got a
    /// coloured help page. This pins the mapping the fix put in its place.
    fn help_colour_follows_mise_rather_than_the_terminal() {
        assert_eq!(help_style_for(true), usage_rs::help::Style::COLOURED);
        assert_eq!(help_style_for(false), usage_rs::help::Style::PLAIN);
    }

    #[test]
    /// Keep early recognition consistent with the full parser across inherited flag placements.
    fn packages_where_classifier_accepts_global_and_parent_flags() {
        let cases: &[&[&str]] = &[
            &["mise", "bootstrap", "packages", "where", "brew:widget"],
            &[
                "mise",
                "--quiet",
                "--cd",
                ".",
                "bootstrap",
                "packages",
                "where",
                "brew:widget",
            ],
            &[
                "mise",
                "bootstrap",
                "--yes",
                "--only",
                "packages",
                "packages",
                "where",
                "brew:widget",
            ],
            &[
                "mise",
                "bootstrap",
                "packages",
                "where",
                "--cd",
                ".",
                "--quiet",
                "brew:widget",
            ],
            &[
                "mise",
                "bootstrap",
                "packages",
                "where",
                "brew:widget",
                "--cd=.",
                "--quiet",
            ],
            &[
                "mise",
                "-C.",
                "bootstrap",
                "packages",
                "where",
                "--",
                "brew:widget",
            ],
            &[
                "mise",
                "--env",
                "bootstrap",
                "bootstrap",
                "packages",
                "where",
                "brew:widget",
            ],
            &[
                "mise",
                "bootstrap",
                "--from",
                "packages",
                "packages",
                "where",
                "brew:widget",
            ],
        ];
        for args in cases {
            let argv: Vec<String> = args.iter().map(ToString::to_string).collect();
            assert!(is_packages_where_query(&argv), "{args:?}");
            let cli = parse_cli(args).unwrap_or_else(|error| panic!("{args:?}: {error:?}"));
            let Some(Commands::Bootstrap(bootstrap)) = cli.command else {
                panic!("expected bootstrap for {args:?}");
            };
            assert!(bootstrap.is_packages_where(), "{args:?}");
        }
    }

    #[test]
    /// Isolate malformed queries so configuration errors cannot mask their argument diagnostics.
    fn packages_where_recognition_precedes_query_argument_validation() {
        let cases: &[&[&str]] = &[
            &["mise", "bootstrap", "packages", "where"],
            &[
                "mise",
                "bootstrap",
                "packages",
                "where",
                "--unknown-query-flag",
            ],
            &[
                "mise",
                "bootstrap",
                "packages",
                "where",
                "--unknown-query-flag",
                "brew:widget",
            ],
            &[
                "mise",
                "bootstrap",
                "packages",
                "where",
                "brew:widget",
                "--unknown-query-flag",
            ],
            &[
                "mise",
                "bootstrap",
                "packages",
                "where",
                "brew:widget",
                "brew:extra",
            ],
            &["mise", "bootstrap", "packages", "where", "--help"],
            &["mise", "bootstrap", "packages", "where", "--cd"],
            &["mise", "--cd", "/missing", "bootstrap", "packages", "where"],
            &["mise", "bootstrap", "--only=packages", "packages", "where"],
            &["mise", "-q", "bootstrap", "-y", "packages", "where"],
        ];
        for args in cases {
            let argv: Vec<String> = args.iter().map(ToString::to_string).collect();
            assert!(is_packages_where_query(&argv), "{args:?}");
        }
    }

    #[test]
    /// Preserve normal startup when query-like words occur in flag values or another command payload.
    fn packages_where_recognizer_distinguishes_flag_values_tasks_exec_and_separators() {
        let cases: &[&[&str]] = &[
            &["mise"],
            &["mise", "bootstrap", "packages"],
            &["mise", "bootstrap", "packages", "status"],
            &[
                "mise",
                "--env",
                "bootstrap",
                "packages",
                "where",
                "brew:widget",
            ],
            &[
                "mise",
                "--env=bootstrap",
                "packages",
                "where",
                "brew:widget",
            ],
            &["mise", "-Ebootstrap", "packages", "where", "brew:widget"],
            &[
                "mise",
                "--cd",
                "bootstrap",
                "packages",
                "where",
                "brew:widget",
            ],
            &[
                "mise",
                "bootstrap",
                "--from",
                "packages",
                "where",
                "brew:widget",
            ],
            &[
                "mise",
                "bootstrap",
                "--from=packages",
                "where",
                "brew:widget",
            ],
            &[
                "mise",
                "bootstrap",
                "--only",
                "packages",
                "where",
                "brew:widget",
            ],
            &[
                "mise",
                "exec",
                "--",
                "bootstrap",
                "packages",
                "where",
                "brew:widget",
            ],
            &[
                "mise",
                "x",
                "--",
                "bootstrap",
                "packages",
                "where",
                "brew:widget",
            ],
            &[
                "mise",
                "run",
                "bootstrap",
                "packages",
                "where",
                "brew:widget",
            ],
            &[
                "mise",
                "task-name",
                "bootstrap",
                "packages",
                "where",
                "brew:widget",
            ],
            &[
                "mise",
                "--",
                "bootstrap",
                "packages",
                "where",
                "brew:widget",
            ],
            &[
                "mise",
                "bootstrap",
                "--",
                "packages",
                "where",
                "brew:widget",
            ],
            &[
                "mise",
                "bootstrap",
                "packages",
                "--",
                "where",
                "brew:widget",
            ],
        ];
        for args in cases {
            let argv: Vec<String> = args.iter().map(ToString::to_string).collect();
            assert!(!is_packages_where_query(&argv), "{args:?}");
        }
    }

    #[test]
    /// Keep other bootstrap operations on their normal configuration and execution path.
    fn packages_where_classifier_distinguishes_other_bootstrap_commands() {
        let cases: &[&[&str]] = &[
            &["mise", "bootstrap"],
            &["mise", "bootstrap", "packages", "status"],
            &["mise", "bootstrap", "packages", "apply", "brew:widget"],
            &["mise", "bootstrap", "status"],
            &["mise", "bootstrap", "--from", "where", "packages", "status"],
        ];
        for args in cases {
            let cli = parse_cli(args).unwrap_or_else(|error| panic!("{args:?}: {error:?}"));
            let Some(Commands::Bootstrap(bootstrap)) = cli.command else {
                panic!("expected bootstrap for {args:?}");
            };
            assert!(!bootstrap.is_packages_where(), "{args:?}");
        }
    }

    #[test]
    /// Enforce the single-formula query interface before installation lookup can run.
    fn packages_where_parser_requires_exactly_one_package_and_valid_flags() {
        let cases: &[&[&str]] = &[
            &[],
            &["brew:widget", "brew:another"],
            &["brew:widget", "--json"],
            &["brew:widget", "--install"],
            &["brew:widget", "--version", "1"],
            &["brew:widget", "--unknown-query-flag"],
        ];
        for suffix in cases {
            let mut args = vec!["mise", "bootstrap", "packages", "where"];
            args.extend_from_slice(suffix);
            assert!(parse_cli(&args).is_err(), "{args:?}");
        }
    }

    fn parse_cli<'a>(args: &'a [&'a str]) -> std::result::Result<Cli, usage_rs::Error<'a, 'a>> {
        let argv: Vec<&std::ffi::OsStr> = args.iter().map(std::ffi::OsStr::new).collect();
        Cli::parse_from_argv(&argv)
    }

    /// Only a command that is really about to run unattended hides its
    /// console: it happens before the command runs, and a hidden window
    /// cannot be handed back to print an error in. See jdx/mise#13426.
    #[test]
    fn only_a_starting_watcher_runs_unattended() {
        fn unattended(args: &[&str]) -> bool {
            parse_cli(args)
                .unwrap()
                .command
                .as_ref()
                .is_some_and(Commands::runs_unattended)
        }

        assert!(unattended(&["mise", "dot", "watch"]));
        assert!(unattended(&["mise", "dotfiles", "watch"]));
        assert!(unattended(&["mise", "bootstrap", "dotfiles", "watch"]));

        // the launcher a Windows user service's task starts is handed a
        // console the same way. Validate settings and the invocation first so
        // errors stay readable, then prepare it before automatic updates.
        assert!(unattended(&[
            "mise",
            "bootstrap",
            "__service-exec",
            "--launch",
            "C:\\state\\mise-history.launches/abc.json",
            "--digest",
            "abc",
            "--",
            "mise-history",
        ]));

        // the tool-update service is a Scheduled Task on Windows too
        assert!(unattended(&["mise", "__tool-update", "--watch"]));
        assert!(!unattended(&["mise", "__tool-update", "node"]));

        // every other dotfiles command has a terminal reading it
        assert!(!unattended(&["mise", "dot", "status"]));
        assert!(!unattended(&["mise", "bootstrap", "dotfiles", "status"]));
        assert!(!unattended(&["mise", "bootstrap"]));
        assert!(!unattended(&["mise", "run", "build"]));

        // `run` rejects a setup source alongside a subcommand, so these never
        // reach the watcher and must keep a console to say so
        for source in ["--from", "--adopt"] {
            assert!(
                !unattended(&[
                    "mise",
                    "bootstrap",
                    source,
                    "https://example.com/setup.git",
                    "dotfiles",
                    "watch",
                ]),
                "{source} names a setup repository, not a watcher"
            );
        }
    }

    fn parse_command_local_settings(args: &[&str]) -> SettingsPartial {
        let argv: Vec<&std::ffi::OsStr> = args.iter().map(std::ffi::OsStr::new).collect();
        let (_, layer) = Cli::parse_from_argv_with_settings(&argv).unwrap();
        command_local_settings(&layer).unwrap()
    }

    #[test]
    /// The flag takes the names the `log_level` setting lists in settings.toml (`off`, which the
    /// `log` crate also parses, is not one of them).
    fn log_level_flag_accepts_the_documented_log_level_names() {
        let parse = |level: &str| {
            parse_cli(&["mise", "--log-level", level, "version"])
                .unwrap()
                .settings_layer(SettingsPartial::empty())
                .log_level
                .unwrap()
        };
        for level in ["trace", "debug", "info", "warn", "error"] {
            assert_eq!(parse(level), level);
            assert!(level.parse::<log::LevelFilter>().is_ok(), "{level}");
        }
        // `warning` was the only spelling the flag took, and it meant `info` to the logger
        assert_eq!(parse("warning"), "warn");
    }

    fn parse_truncate(args: &[&str]) -> Option<bool> {
        parse_command_local_settings(args).truncate
    }

    #[test]
    fn truncate_flags_are_command_local_negatable_settings() {
        assert_eq!(parse_truncate(&["mise", "ls"]), None);
        assert_eq!(
            parse_truncate(&["mise", "config", "ls", "--no-truncate"]),
            Some(false)
        );
        assert_eq!(
            parse_truncate(&[
                "mise",
                "bootstrap",
                "dotfiles",
                "status",
                "--truncate",
                "--no-truncate",
            ]),
            Some(false)
        );
        assert_eq!(
            parse_truncate(&[
                "mise",
                "bootstrap",
                "dotfiles",
                "status",
                "--no-truncate",
                "--truncate",
            ]),
            Some(true)
        );

        for args in [
            &["mise", "registry", "--no-truncate"][..],
            &["mise", "config", "get", "--no-truncate"],
        ] {
            let argv = args.iter().map(std::ffi::OsStr::new).collect::<Vec<_>>();
            assert!(Cli::parse_from_argv_with_settings(&argv).is_err());
        }
    }

    fn parse_task_remote_no_cache(args: &[&str]) -> Option<bool> {
        parse_command_local_settings(args).task.remote_no_cache
    }

    #[test]
    fn run_no_cache_flag_sets_task_remote_no_cache() {
        assert_eq!(parse_task_remote_no_cache(&["mise", "run", "build"]), None);
        assert_eq!(
            parse_task_remote_no_cache(&["mise", "run", "--no-cache", "build"]),
            Some(true)
        );
        assert_eq!(
            parse_task_remote_no_cache(&["mise", "tasks", "run", "--no-cache", "build"]),
            Some(true)
        );
        // `oci build --no-cache` is about image layers, not remote tasks.
        assert_eq!(
            parse_task_remote_no_cache(&["mise", "oci", "build", "--no-cache"]),
            None
        );
    }

    #[test]
    fn lock_check_flag_sets_offline_before_config_loads() {
        let offline = |args: &[&str]| parse_command_local_settings(args).offline;
        assert_eq!(offline(&["mise", "lock"]), None);
        assert_eq!(offline(&["mise", "lock", "--check"]), Some(true));
        assert_eq!(offline(&["mise", "nix", "lock", "--check"]), Some(true));
        // Another command's `--check` is its own.
        assert_eq!(offline(&["mise", "fmt", "--check"]), None);
    }

    #[test]
    fn dry_run_flag_scan_handles_nested_clusters_and_separator() {
        let args = |args: &[&str]| args.iter().map(ToString::to_string).collect::<Vec<_>>();

        assert!(has_dry_run_flag(
            &args(&["mise", "cache", "prune", "--dry-run"]),
            true
        ));
        assert!(has_dry_run_flag(
            &args(&["mise", "bootstrap", "files", "apply", "-nq"]),
            true
        ));
        assert!(!has_dry_run_flag(
            &args(&["mise", "exec", "--", "tool", "--dry-run"]),
            true
        ));
        assert!(!has_dry_run_flag(&args(&["mise", "watch", "-n"]), false));
    }

    #[test]
    fn run_keeps_its_custom_help_route() {
        let cli = parse_cli(&["mise", "run", "--help"]).unwrap();
        let Some(Commands::Run(run)) = cli.command else {
            panic!("expected the run command");
        };
        assert_eq!(run.task.as_deref(), Some("--help"));
    }

    #[test]
    fn bootstrap_inherits_root_yes_and_dry_run_flags() {
        for args in [
            ["mise", "--yes", "bootstrap"].as_slice(),
            ["mise", "--dry-run", "bootstrap"].as_slice(),
            ["mise", "--yes", "--dry-run", "bootstrap"].as_slice(),
        ] {
            let mut cli = parse_cli(args).unwrap();
            let root_flags = (cli.dry_run, cli.yes);
            let Some(Commands::Bootstrap(bootstrap)) = &mut cli.command else {
                panic!("expected bootstrap for {args:?}")
            };
            bootstrap.inherit_root_flags(root_flags.0, root_flags.1);
            assert_eq!(bootstrap.inherited_root_flags(), root_flags, "{args:?}");
        }
    }

    #[test]
    fn tool_stub_forwards_flag_like_arguments() {
        let cli = parse_cli(&["mise", "tool-stub", "jqstub", "--version"]).unwrap();
        let Some(Commands::ToolStub(tool_stub)) = cli.command else {
            panic!("expected tool-stub command")
        };
        assert_eq!(tool_stub.file, PathBuf::from("jqstub"));
        assert_eq!(tool_stub.args, ["--version"]);
    }

    /// A stub's shebang runs `mise tool-stub` when the user runs the tool, so running it on a
    /// terminal is not consent to trust the directory it runs in.
    #[test]
    fn tool_stub_is_not_a_typed_command() {
        for args in [
            vec!["mise", "tool-stub", "jqstub"],
            vec!["mise", "-q", "tool-stub", "jqstub", "--version"],
        ] {
            let cli = parse_cli(&args).unwrap();
            let origin = cli.command.as_ref().map(Commands::command_origin);
            assert_eq!(origin, Some(CommandOrigin::ToolStub), "{args:?}");
        }
        let cli = parse_cli(&["mise", "exec", "--", "jq"]).unwrap();
        let origin = cli.command.as_ref().map(Commands::command_origin);
        assert_eq!(origin, Some(CommandOrigin::Typed));
    }

    #[tokio::test]
    async fn prune_inherits_root_preview() {
        for flag in ["--dry-run", "-n"] {
            let cmd = parse_cli(&["mise", flag, "prune"])
                .unwrap()
                .get_command()
                .await
                .unwrap();
            assert!(matches!(cmd, Commands::Prune(prune) if prune.dry_run));
            for args in [
                vec!["mise", flag, "nix", "store", "gc"],
                vec!["mise", "nix", "store", "gc", flag],
            ] {
                let cmd = parse_cli(&args).unwrap().get_command().await.unwrap();
                assert!(cmd.is_dry_run(), "{args:?}");
            }
        }
    }

    #[tokio::test]
    async fn packages_inherits_root_preview() {
        for subcommand in ["add", "remove", "rm", "upgrade"] {
            let cmd = parse_cli(&["mise", "packages", subcommand, "zlib"])
                .unwrap()
                .get_command()
                .await
                .unwrap();
            assert!(!cmd.is_dry_run(), "{subcommand} without dry-run");
            for flag in ["--dry-run", "-n"] {
                for args in [
                    vec!["mise", flag, "packages", subcommand, "zlib"],
                    vec!["mise", flag, "pkg", subcommand, "zlib"],
                    vec!["mise", "packages", subcommand, flag, "zlib"],
                    vec!["mise", "pkg", subcommand, "zlib", flag],
                ] {
                    let cmd = parse_cli(&args).unwrap().get_command().await.unwrap();
                    assert!(cmd.is_dry_run(), "{args:?}");
                }
            }
        }
    }

    #[test]
    fn nix_store_cleanup_is_explicit_and_skips_unrelated_pruning() {
        let cli = parse_cli(&["mise", "prune"]).unwrap();
        assert!(cli.command.unwrap().allows_tool_purgatory_auto_prune());
        assert!(parse_cli(&["mise", "prune", "--nix-store"]).is_err());
        for dry in [false, true] {
            let mut args = vec!["mise", "nix", "store", "gc"];
            if dry {
                args.push("--dry-run");
            }
            let command = parse_cli(&args).unwrap().command.unwrap();
            assert_eq!(command.is_dry_run(), dry);
            assert!(!command.implicitly_trusts_active_config());
            assert!(!command.allows_tool_purgatory_auto_prune());
            assert!(!allows_cache_auto_prune(Some(&command), false));
        }
        assert!(parse_cli(&["mise", "nix", "store", "gc", "jq"]).is_err());
    }

    #[test]
    fn cache_commands_and_previews_skip_global_cache_auto_prune() {
        for args in [
            vec!["mise", "cache", "prune", "node"],
            vec!["mise", "cache", "prune", "node", "--dry-run"],
            vec!["mise", "cache", "task", "build"],
            vec!["mise", "status"],
            vec!["mise", "nix", "lock", "--check"],
        ] {
            let cli = parse_cli(&args).unwrap();
            assert!(
                !allows_cache_auto_prune(cli.command.as_ref(), false),
                "{args:?}"
            );
        }
        let install = parse_cli(&["mise", "install", "node"]).unwrap();
        assert!(allows_cache_auto_prune(install.command.as_ref(), false));

        let preview = parse_cli(&["mise", "install", "node", "--dry-run"]).unwrap();
        let command = preview.command.as_ref();
        let dry_run_requested = command.is_some_and(Commands::is_dry_run);
        assert!(!allows_cache_auto_prune(command, dry_run_requested));
    }

    #[test]
    fn trust_commands_do_not_allow_tool_purgatory_auto_prune() {
        for args in [
            vec!["mise", "trust"],
            vec!["mise", "trust", "--show"],
            vec!["mise", "trust", "--ignore"],
            vec!["mise", "untrust"],
        ] {
            let cli = parse_cli(&args).unwrap();
            assert!(
                !cli.command
                    .as_ref()
                    .is_some_and(Commands::allows_tool_purgatory_auto_prune),
                "expected {args:?} to skip deferred pruning"
            );
        }
        let cli = parse_cli(&["mise", "ls"]).unwrap();
        assert!(
            cli.command
                .as_ref()
                .is_some_and(Commands::allows_tool_purgatory_auto_prune)
        );
    }

    /// Completion starts these when the user presses Tab, so they must only read.
    #[test]
    fn completion_queries_skip_updates_and_pruning() {
        for args in [
            &["mise", "daemons", "ls"][..],
            &["mise", "bootstrap", "packages", "status"],
        ] {
            let maintains = |args: &[&str]| {
                let command = parse_cli(args).unwrap().command.unwrap();
                [
                    command.allows_auto_update(),
                    command.allows_tool_purgatory_auto_prune(),
                    allows_cache_auto_prune(Some(&command), false),
                ]
            };
            assert_eq!(maintains(args), [true; 3], "{args:?}");
            let query = [args, &["--complete"]].concat();
            assert_eq!(maintains(&query), [false; 3], "{query:?}");
        }
    }

    #[test]
    fn lock_check_does_not_allow_tool_purgatory_auto_prune() {
        let allows = |args: &[&str]| {
            parse_cli(args)
                .unwrap()
                .command
                .as_ref()
                .is_some_and(Commands::allows_tool_purgatory_auto_prune)
        };
        assert!(!allows(&["mise", "lock", "--check"]));
        assert!(!allows(&["mise", "nix", "lock", "--check"]));
        assert!(allows(&["mise", "nix", "lock"]));
        assert!(allows(&["mise", "lock"]));
    }

    #[test]
    fn test_commands_that_implicitly_trust_active_config() {
        let trusting = [
            vec!["mise", "run", "task"],
            vec!["mise", "install"],
            vec!["mise", "exec", "--", "true"],
            vec!["mise", "watch", "task"],
        ];
        for args in trusting {
            let cli = parse_cli(&args).unwrap();
            assert!(
                cli.command
                    .as_ref()
                    .is_some_and(Commands::implicitly_trusts_active_config),
                "expected {args:?} to imply config trust"
            );
        }

        let non_trusting = [
            vec!["mise", "hook-env", "-s", "bash"],
            vec!["mise", "env"],
            vec!["mise", "ls"],
            vec!["mise", "run", "--help"],
            vec!["mise", "run", "-h"],
            vec!["mise", "run", "--force", "--help"],
            vec!["mise", "watch", "--", "--help"],
            vec!["mise", "watch", "--", "-h"],
        ];
        for args in non_trusting {
            let cli = parse_cli(&args).unwrap();
            assert!(
                !cli.command
                    .as_ref()
                    .is_some_and(Commands::implicitly_trusts_active_config),
                "expected {args:?} not to imply config trust"
            );
        }
    }

    #[test]
    fn shell_commands_and_aliases_do_not_allow_auto_update() {
        for args in [
            vec!["mise", "doctor"],
            vec!["mise", "dr"],
            vec!["mise", "hook-env"],
            vec!["mise", "hook-not-found", "missing-bin"],
            vec!["mise", "version"],
            vec!["mise", "v"],
        ] {
            let cli = parse_cli(&args).unwrap();
            assert!(
                !cli.command
                    .as_ref()
                    .is_some_and(Commands::allows_auto_update),
                "expected {args:?} to skip automatic updates"
            );
        }

        let cli = parse_cli(&["mise", "install"]).unwrap();
        assert!(
            cli.command
                .as_ref()
                .is_some_and(Commands::allows_auto_update)
        );
    }

    /// Guards [`GLOBAL_FLAGS_WITH_VALUES`]. It is hardcoded so that startup does
    /// not have to walk the generated tables; this keeps it honest. If you added a
    /// value-taking flag to `Cli`, add it to that list too.
    #[test]
    fn test_global_flags_with_values_matches_generated_tables() {
        let derived = get_global_flags(Cli::command()).0;
        let mut derived_sorted = derived.clone();
        derived_sorted.sort();
        let mut hardcoded: Vec<String> = GLOBAL_FLAGS_WITH_VALUES
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        hardcoded.sort();
        assert_eq!(
            hardcoded, derived_sorted,
            "GLOBAL_FLAGS_WITH_VALUES is stale; usage-rs reports {derived:?}"
        );
    }
    #[tokio::test]
    async fn exit_signal_drops_command_future_before_returning() {
        struct DropGuard(std::sync::Arc<std::sync::atomic::AtomicBool>);

        impl Drop for DropGuard {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }

        let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let guard = DropGuard(dropped.clone());
        let command = async move {
            let _guard = guard;
            std::future::pending::<Result<()>>().await
        };

        let err = run_with_exit_signal(command, std::future::ready(42))
            .await
            .unwrap_err();

        assert_eq!(crate::exit::requested_exit_code(&err), Some(42));
        assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn exit_signal_is_polled_before_the_command() {
        use std::sync::atomic::{AtomicBool, Ordering};

        // The order used to be random, so one pass would prove nothing.
        for _ in 0..64 {
            let installed = std::sync::Arc::new(AtomicBool::new(false));
            let exit_signal = {
                let installed = installed.clone();
                async move {
                    installed.store(true, Ordering::SeqCst);
                    std::future::pending::<i32>().await
                }
            };
            let command = async move { Ok(installed.load(Ordering::SeqCst)) };

            let handler_was_installed = run_with_exit_signal(command, exit_signal).await.unwrap();

            assert!(handler_was_installed);
        }
    }

    #[test]
    fn test_bootstrap_command_tree_is_static_and_parses_aliases() {
        let cmd = Cli::command();
        let bootstrap = cmd
            .subcommands
            .iter()
            .find(|subcommand| subcommand.name == "bootstrap")
            .unwrap();
        assert!(!bootstrap.subcommands.is_empty());

        let alias_args = vec![
            "mise".to_string(),
            "bs".to_string(),
            "status".to_string(),
            "--json".to_string(),
        ];
        assert_eq!(preprocess_args_for_naked_run(cmd, &alias_args), alias_args);
        assert!(parse_cli(&["mise", "bs", "status", "--json"]).is_ok());
        assert!(parse_cli(&["mise", "bootstrap", "status", "--json"]).is_ok());
    }

    #[test]
    fn test_dotfiles_command_and_alias_expose_the_full_command_tree() {
        let cmd = Cli::command();
        let dotfiles = cmd
            .subcommands
            .iter()
            .find(|subcommand| subcommand.name == "dotfiles")
            .unwrap();

        assert_eq!(dotfiles.aliases, &["dot"]);
        assert!(
            dotfiles
                .subcommands
                .iter()
                .any(|command| command.name == "track")
        );
        assert!(
            dotfiles
                .subcommands
                .iter()
                .any(|command| command.name == "history")
        );
        assert!(parse_cli(&["mise", "dotfiles", "track", "~/.zshrc"]).is_ok());
        assert!(parse_cli(&["mise", "dot", "track", "~/.zshrc"]).is_ok());
        assert!(parse_cli(&["mise", "bootstrap", "dotfiles", "track", "~/.zshrc"]).is_ok());
    }

    /// Commands that name a config file to write to accept both spellings, so it
    /// does not matter which one you remember. See
    /// <https://github.com/jdx/mise/discussions/4881>.
    ///
    /// Asserted through the generated tables rather than end-to-end because several of these
    /// commands install or apply something when actually run.
    #[test]
    fn test_config_target_options_accept_both_names() {
        // (command path, argument id, expected alias, available on this platform)
        // `use` and `dotfiles add` are deliberately absent: `-f` is `--force` on both, so
        // they carry `--path` only. See the shadowing test below.
        let cases: &[(&[&str], &str, &str, bool)] = &[
            (&["unuse"], "path", "file", true),
            (&["set"], "file", "path", true),
            (&["unset"], "file", "path", true),
            (&["config", "get"], "file", "path", true),
            (&["config", "set"], "file", "path", true),
            (&["bootstrap", "packages", "use"], "path", "file", true),
            (&["bootstrap", "packages", "import"], "path", "file", true),
            // the brew manager is not registered on Windows
            (
                &["bootstrap", "packages", "brew", "tap"],
                "path",
                "file",
                cfg!(not(windows)),
            ),
            (
                &["bootstrap", "packages", "brew", "untap"],
                "path",
                "file",
                cfg!(not(windows)),
            ),
        ];
        let root = Cli::command();

        for (path, arg_name, alias, available) in cases {
            if !available {
                continue;
            }
            let command = path.iter().fold(root, |command, name| {
                command
                    .subcommands
                    .iter()
                    .find(|subcommand| subcommand.name == *name)
                    .unwrap_or_else(|| panic!("missing command path {}", path.join(" ")))
            });
            let arg = command
                .flags()
                .find(|arg| arg.name() == *arg_name)
                .unwrap_or_else(|| panic!("missing --{arg_name} on {}", path.join(" ")));

            assert!(
                arg.longs().contains(alias),
                "missing visible --{alias} alias for --{arg_name} on {}",
                path.join(" ")
            );
        }
    }

    /// A `--file`/`--path` alias whose natural short form belongs to a *different* argument
    /// on the same command teaches the wrong flag. `mise dot add` carried `--file` as an
    /// alias of `--path` while `-f` was `--force`, and because its targets accept any string,
    /// `mise dot add -f <path>` silently adopted that config file as a dotfile instead of
    /// writing to it — no error, and `--force` meant no prompt either.
    ///
    /// Walks the whole CLI rather than a fixed list, so re-adding the alias anywhere fails
    /// even if the case table above is left alone.
    #[test]
    fn config_target_aliases_do_not_shadow_another_short_flag() {
        fn check(command: &usage_rs::Command<'_>, path: &mut Vec<String>) {
            for arg in command.flags() {
                for alias in arg.longs().skip(1) {
                    // Only this vocabulary — an unrelated alias sharing a letter with some
                    // other flag is ordinary and not what this is about.
                    if alias != "file" && alias != "path" {
                        continue;
                    }
                    let short = alias.chars().next().unwrap();
                    if let Some(owner) = command.flags().find(|other| {
                        other.key() != arg.key() && other.shorts().contains(&(short as u8))
                    }) {
                        panic!(
                            "mise {}: --{alias} aliases --{}, but -{short} is --{} — \
                             drop the alias or the collision",
                            path.join(" "),
                            arg.name(),
                            owner.name()
                        );
                    }
                }
            }
            for subcommand in command.subcommands {
                path.push(subcommand.name.to_string());
                check(subcommand, path);
                path.pop();
            }
        }

        check(Cli::command(), &mut Vec::new());
    }

    #[test]
    fn test_escape_flag_arg_leaves_a_lone_hyphen_alone() {
        // The exception the three copies of this rule each carried: `-` on its own is the
        // conventional stdin placeholder, not a flag, and a task that reads stdin needs it to
        // arrive unchanged. Now that the rule has one home, it is asserted there.
        assert_eq!(escape_flag_arg("-"), "-");
        assert_eq!(escape_flag_arg("plain"), "plain");
        assert!(escape_flag_arg("--help").starts_with(TASK_ARG_ESCAPE_PREFIX));
        assert!(escape_flag_arg("-q").starts_with(TASK_ARG_ESCAPE_PREFIX));
        assert_eq!(
            unescape_task_args(&[escape_flag_arg("--help")]),
            vec!["--help".to_string()]
        );
    }

    #[test]
    fn test_escape_task_args_preserves_task_separator_tail() {
        let cmd = Cli::command();
        let args = vec![
            "mise".to_string(),
            "run".to_string(),
            "atask".to_string(),
            "-q".to_string(),
            "--".to_string(),
            "--".to_string(),
            "--help".to_string(),
        ];

        let escaped = escape_task_args(cmd, &args);
        let separator_idx = escaped.iter().position(|arg| arg == "--").unwrap();
        assert_eq!(escaped[..3], args[..3]);
        assert!(escaped[3].starts_with(TASK_ARG_ESCAPE_PREFIX));
        assert_eq!(separator_idx, 4);
        assert!(escaped[separator_idx + 1].starts_with(TASK_ARG_ESCAPE_PREFIX));
        assert!(escaped[separator_idx + 2].starts_with(TASK_ARG_ESCAPE_PREFIX));
        assert_eq!(
            unescape_task_args(&escaped[separator_idx + 1..]),
            vec!["--".to_string(), "--help".to_string()]
        );
    }

    #[test]
    fn quiet_owns_the_mise_quiet_environment_binding() {
        let quiet = Cli::spec()
            .root
            .flags()
            .find(|flag| flag.flag().name() == "quiet")
            .expect("--quiet");
        let tool = Cli::spec()
            .root
            .flags()
            .find(|flag| flag.flag().name() == "tool")
            .expect("--tool");
        assert_eq!(quiet.env(), Some("MISE_QUIET"));
        assert_eq!(tool.env(), None);
    }

    #[test]
    fn test_run_parser_consumes_the_task_separator() {
        let cmd = Cli::command();
        let args = [
            "mise",
            "run",
            "show-output-on-failure",
            "--",
            "mise",
            "x",
            "node@latest",
            "--",
            "npx",
            "--version",
        ]
        .map(str::to_string);
        let escaped = escape_task_args(cmd, &args);
        let refs = escaped.iter().map(String::as_str).collect::<Vec<_>>();
        let cli = parse_cli(&refs).expect("nested task invocation should parse");
        let Some(Commands::Run(run)) = cli.command else {
            panic!("expected run command");
        };
        assert_eq!(run.task.as_deref(), Some("show-output-on-failure"));
        assert!(run.args.is_empty(), "ordinary args: {:?}", run.args);
        assert_eq!(
            unescape_task_args(&run.args_last),
            ["mise", "x", "node@latest", "--", "npx", "--version"]
        );
    }

    #[test]
    fn test_run_at_child_args_drops_the_options_the_parent_acted_on() {
        let args = |line: &str| line.split(' ').map(str::to_string).collect::<Vec<_>>();
        assert_eq!(
            run_at_child_args(&args(
                "mise -C pkg -q run --at main -j 2 --at-setup=true -Cx build --at y ::: lint"
            )),
            args("-q run -j 2 build --at y ::: lint")
        );
        assert_eq!(
            run_at_child_args(&args("mise --cd=pkg run --at=HEAD~1 --cd dir -- t --at z")),
            args("run -- t --at z")
        );
        // Every `:::` segment has mise options before its task.
        assert_eq!(
            run_at_child_args(&args("mise run hi -C x ::: --at HEAD -j 2 --cd y hi -C z")),
            args("run hi -C x ::: -j 2 hi -C z")
        );
        assert_eq!(
            run_at_child_args(&args(
                "mise run --at=HEAD --report-file result.json hi --report-file arg ::: --report-file=other.json lint"
            )),
            args("run hi --report-file arg ::: lint")
        );
        // A `-C` value is everything after the flag, `=` included; a cluster keeps its others.
        assert_eq!(
            run_at_child_args(&args("mise -C/home/u/repo=demo -qCpkg run -vC d -qj4 hi")),
            args("-q run -v -qj4 hi")
        );
        // `tasks run` is the same command, under two words.
        assert_eq!(
            run_at_child_args(&args("mise tasks run --at HEAD hi --at x")),
            args("tasks run hi --at x")
        );
        assert_eq!(
            run_at_child_args(&args("mise t r --at=HEAD -C d hi")),
            args("t r hi")
        );
        // A naked run gains its `run`.
        assert_eq!(
            run_at_child_args(&args("mise -q mytask")),
            args("-q run mytask")
        );
    }

    #[test]
    fn test_escape_task_args_splits_attached_short_option_values_before_task() {
        let cmd = Cli::command();
        let args = vec![
            "mise".to_string(),
            "run".to_string(),
            "-j1".to_string(),
            "-Ctmp".to_string(),
            "-oprefix".to_string(),
            "atask".to_string(),
        ];

        assert_eq!(
            escape_task_args(cmd, &args),
            [
                "mise",
                "run",
                "--jobs=1",
                "--cd=tmp",
                "--output=prefix",
                "atask",
            ]
            .map(str::to_string)
        );
    }

    #[test]
    fn test_escape_task_args_preserves_equals_attached_option_values() {
        let cmd = Cli::command();
        let args = ["mise", "run", "-C=/tmp", "-o=prefix", "atask"].map(str::to_string);
        let processed = escape_task_args(cmd, &args);

        assert_eq!(
            processed,
            ["mise", "run", "--cd=/tmp", "--output=prefix", "atask"].map(str::to_string)
        );
        let refs: Vec<&str> = processed.iter().map(String::as_str).collect();
        let cli = parse_cli(&refs).unwrap();
        assert_eq!(cli.cd, Some(PathBuf::from("/tmp")));
        let Some(Commands::Run(run)) = cli.command else {
            panic!("expected run command");
        };
        assert_eq!(run.task.as_deref(), Some("atask"));
    }

    #[test]
    fn test_escape_task_args_keeps_hyphen_prefixed_attached_value_bound_to_option() {
        let cmd = Cli::command();
        let args = ["mise", "run", "-C-dir", "atask"].map(str::to_string);
        let processed = escape_task_args(cmd, &args);

        assert_eq!(
            processed,
            ["mise", "run", "--cd=-dir", "atask"].map(str::to_string)
        );

        let refs: Vec<&str> = processed.iter().map(String::as_str).collect();
        let cli = parse_cli(&refs).unwrap();
        assert_eq!(cli.cd, Some(PathBuf::from("-dir")));
        let Some(Commands::Run(run)) = cli.command else {
            panic!("expected run command");
        };
        assert_eq!(run.task.as_deref(), Some("atask"));
    }

    #[test]
    fn test_aube_node_gyp_bootstrap_would_become_naked_run_without_early_intercept() {
        // Embedded aube re-execs the host as `__node-gyp-bootstrap`. That name is
        // not a mise subcommand, so the naked-run rewrite injects `run` — which is
        // exactly the gemini-cli / node-pty failure mode. `main` must intercept
        // this argv *before* preprocess_args_for_naked_run runs.
        let cmd = Cli::command();
        let args = [
            "mise".to_string(),
            "__node-gyp-bootstrap".to_string(),
            "/tmp/project".to_string(),
        ];
        let processed = preprocess_args_for_naked_run(cmd, &args);
        assert_eq!(
            processed,
            [
                "mise".to_string(),
                "run".to_string(),
                "__node-gyp-bootstrap".to_string(),
                "/tmp/project".to_string(),
            ],
            "if this no longer rewrites to `run`, update main's early aube dispatch"
        );
    }

    #[test]
    fn test_escape_task_args_preserves_naked_task_separator_tail() {
        let cmd = Cli::command();
        let args = vec![
            "mise".to_string(),
            "atask".to_string(),
            "-q".to_string(),
            "--".to_string(),
            "--help".to_string(),
        ];

        assert_eq!(preprocess_args_for_naked_run(cmd, &args), args);
        let escaped = escape_task_args(cmd, &args);
        let separator_idx = escaped.iter().position(|arg| arg == "--").unwrap();
        assert_eq!(escaped[..=separator_idx], args[..=separator_idx]);
        assert!(escaped[separator_idx + 1].starts_with(TASK_ARG_ESCAPE_PREFIX));
        assert_eq!(
            unescape_task_args(&escaped[separator_idx + 1..]),
            vec!["--help".to_string()]
        );
    }

    #[test]
    fn test_escape_task_args_leaves_subcommand_separator_tail_alone() {
        let cmd = Cli::command();
        let args = vec![
            "mise".to_string(),
            "exec".to_string(),
            "--".to_string(),
            "sh".to_string(),
            "--flag".to_string(),
        ];

        assert_eq!(escape_task_args(cmd, &args), args);
    }

    #[test]
    fn test_uses_deprecated_backends_alias() {
        let cmd = Cli::command();
        let args = vec!["mise".to_string(), "b".to_string()];

        assert!(uses_deprecated_backends_alias(cmd, &args));
    }

    #[test]
    fn test_uses_deprecated_backends_alias_after_global_flag() {
        let cmd = Cli::command();
        let args = vec![
            "mise".to_string(),
            "--cd".to_string(),
            "project".to_string(),
            "b".to_string(),
        ];

        assert!(uses_deprecated_backends_alias(cmd, &args));
    }

    #[test]
    fn test_uses_deprecated_backends_alias_ignores_global_flag_value() {
        let cmd = Cli::command();
        let args = vec![
            "mise".to_string(),
            "--cd".to_string(),
            "b".to_string(),
            "backends".to_string(),
        ];

        assert!(!uses_deprecated_backends_alias(cmd, &args));
    }

    #[test]
    fn test_first_non_global_arg_idx_handles_attached_short_flag_values() {
        let cmd = Cli::command();
        let args = |args: &[&str]| {
            args.iter()
                .map(|arg| (*arg).to_string())
                .collect::<Vec<_>>()
        };

        for args in [
            args(&["mise", "-C", "/tmp", "lock"]),
            args(&["mise", "-C/tmp", "lock"]),
            args(&["mise", "-C=/tmp", "lock"]),
            args(&["mise", "-j8", "lock"]),
        ] {
            let idx = first_non_global_arg_idx(cmd, &args).unwrap();
            assert_eq!(args[idx], "lock");
        }
    }

    #[test]
    fn test_uses_deprecated_backends_alias_ignores_task_arg() {
        let cmd = Cli::command();
        let args = vec!["mise".to_string(), "run".to_string(), "b".to_string()];

        assert!(!uses_deprecated_backends_alias(cmd, &args));
    }

    #[test]
    fn test_escape_task_args_ignores_run_after_subcommand_separator() {
        let cmd = Cli::command();
        let args = vec![
            "mise".to_string(),
            "exec".to_string(),
            "--".to_string(),
            "npm".to_string(),
            "run".to_string(),
            "test".to_string(),
            "--help".to_string(),
        ];

        assert_eq!(escape_task_args(cmd, &args), args);
    }
}
