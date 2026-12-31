use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use console::{Term, style};
use indexmap::{IndexMap, IndexSet};
use itertools::Itertools;
use jdx_err::{Report, Result, WrapErr, bail, err};
use jiff::Timestamp;

use crate::args::{BackendArg, ToolArg};
use crate::cli::install::combine_install_and_rebuild;
use crate::config::config_file::ConfigFile;
use crate::config::{
    Config, ConfigPathOptions, GlobalWriteSection, Settings, config_file,
    resolve_target_config_path,
};
use crate::errors::{Error, split_install_result};
use crate::file::display_path;
use crate::install_before::{resolve_cli_minimum_release_age, set_cli_minimum_release_age_cutoff};
use crate::lockfile::generate::ChangedDuringInstall;
use crate::toolset::{
    ConfigScope, InstallOptions, ResolveOptions, ToolRequest, ToolRequestSet, ToolSource,
    ToolVersion, ToolVersionOptions, ToolsetBuilder, apply_config_options_to_runtime_arg,
    parse_toml_keeping_float_spelling,
};
use crate::ui::ctrlc;
use crate::{config, env, exit, file};

/// Install a tool and add it to configuration
///
/// Run `mise use node@24` to select Node 24 for a project. mise installs a
/// matching version if needed and records the request in a config file.
/// Check `mise ls --current node` for the selected version and the file
/// that supplied it. If the project already declares its tools, run
/// `mise install` to install them without changing the requests.
///
/// By default, mise selects the nearest directory with a supported config and
/// writes to its lowest-precedence file, such as `mise.toml` rather than
/// `mise.local.toml`. If no project config exists, it creates one in the current
/// directory. Run from your home directory, it writes to the global config.
///
/// Use `--path` for an explicit file or directory, `--global` for personal
/// defaults, or `--env` to write `mise.ENV.toml` in the current directory (an
/// existing `.mise.ENV.toml` is used instead). If you pass more than one, the
/// last one wins.
///
/// If one of several tools fails to install, mise saves the others and exits with an
/// error. `--remove` then removes nothing.
///
/// See https://mise.jdx.dev/configuration.html#target-file-for-write-operations
/// for filename overrides and config precedence. The change takes effect in an
/// activated shell at its next prompt, and immediately in `mise exec` commands.
#[derive(Debug, Default, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    visible_alias = "u",
    example(
        r###"mise use"###,
        help = r###"Choose tools from an interactive selector"###
    ),
    example(
        r###"mise use node@24"###,
        help = r###"Use node 24.x in the project config and record the request `24`"###
    ),
    example(
        r###"mise use --postinstall "mbx setup --defaults" mr-boxington"###,
        help = r###"Run a command after installing a tool"###
    ),
    example(
        r###"mise use --postinstall "corepack enable" node@24 --postinstall "python -m pip install -U pip" python@3.13"###,
        help = r###"Give each tool its own postinstall command"###
    ),
    example(
        r###"mise use --tool-option mr_boxington=true rust mr-boxington"###,
        help = r###"Enable a Rust tool option while installing Rust and mbx"###
    ),
    example(
        r###"mise use -g --pin node@24"###,
        help = r###"Use node 24.x globally and record the exact version it resolves to"###
    ),
    example(
        r###"mise use --env local node@24"###,
        help = r###"Write mise.local.toml (an existing .mise.local.toml is used instead)"###
    ),
    example(
        r###"mise use --env staging node@24"###,
        help = r###"Write mise.staging.toml, which mise loads when MISE_ENV=staging"###
    ),
    unknown_flags = "error"
)]
pub(crate) struct Use {
    #[usage(clause)]
    tools: Vec<UseTool>,

    /// Write mise.<ENV>.toml in the current directory, or .mise.<ENV>.toml if that exists
    ///
    /// Not the same as the global -E, which only chooses which config files
    /// are loaded.
    #[usage(long, short, overrides = & ["global", "path"])]
    env: Option<String>,

    /// Reinstall even if already installed
    #[usage(long, short, requires = "tool")]
    force: bool,

    /// Write to the global config instead of the project config
    ///
    /// Updates the global config file that already declares the tool, otherwise
    /// the file set by the `write_targets.tools` setting, otherwise
    /// ~/.config/mise/config.toml.
    #[usage(short, long, overrides = & ["path", "env"])]
    global: bool,

    /// Number of jobs to run in parallel (default: the `jobs` setting)
    #[usage(long, short, env = "MISE_JOBS", verbatim_doc_comment)]
    jobs: Option<usize>,

    /// Show what would change without changing anything
    #[usage(long, short = 'n', verbatim_doc_comment)]
    dry_run: bool,

    /// Write to this config file, or to the config file in this directory
    ///
    /// For a directory, mise picks the file by the usual write-target rules.
    // No `--file` alias here: `-f` on this command is `--force`, so offering `--file`
    // invites `-f <path>`, which is a different action. See `mise unset --path` for the
    // commands where the short form is free.
    #[usage(short, long, overrides = & ["global", "env"], value_hint = usage_rs::ValueHint::FilePath)]
    path: Option<PathBuf>,

    /// Write to the global override file, `config.override.toml`
    ///
    /// The override file outranks all project config. With `--env`, writes
    /// `config.<ENV>.override.toml` instead. See
    /// https://mise.jdx.dev/configuration.html#override-file
    #[usage(long = "override", conflicts = ["global", "path"])]
    override_file: bool,

    /// Like --dry-run, but exit with code 1 if there are changes to make
    ///
    /// Use it in scripts that check whether tools need to be added or removed.
    #[usage(long)]
    dry_run_code: bool,

    /// Write the version as requested, such as `20` for node@20
    ///
    /// This is the default unless the `pin` setting is on.
    #[usage(long, overrides = "pin")]
    fuzzy: bool,

    /// Only install versions released before this date or older than this duration
    ///
    /// Supports absolute dates such as "2024-06-01" and relative durations such as
    /// "90d" or "1y".
    #[usage(long, alias = "before")]
    minimum_release_age: Option<String>,

    /// Write the resolved version, such as `20.19.5` for node@20
    ///
    /// If the request exactly matches an available release, mise uses that release
    /// rather than an installed version that only matches it as a prefix.
    /// Write `prefix:` before the version, as in `node@prefix:20`, to force prefix
    /// matching. Make this the default with the `pin` setting (`MISE_PIN=1`).
    ///
    /// To record exact versions without editing mise.toml, use a lockfile:
    /// https://mise.jdx.dev/dev-tools/mise-lock.html
    #[usage(long, overrides = "fuzzy")]
    pin: bool,

    /// Connect the install commands' stdin, stdout, and stderr to the terminal
    ///
    /// Implies `--jobs=1`.
    #[usage(long, overrides = "jobs")]
    raw: bool,

    /// Remove these tools from the config file
    #[usage(long, value_name = "TOOL", aliases = ["rm", "unset"])]
    remove: Vec<BackendArg>,
}

#[derive(Debug, usage_rs::Args)]
struct UseTool {
    /// Command to run after installing this tool
    #[usage(long, value_name = "COMMAND")]
    postinstall: Option<String>,

    /// Set an option for the tool that follows; repeat for several options
    ///
    /// Values use inline tool-option types; unquoted text is a string.
    /// Put these flags before the tool they apply to.
    #[usage(long, value_name = "KEY=VALUE")]
    tool_option: Vec<String>,

    /// Tool to add to the config file, such as node@24, cargo:ripgrep@latest, or npm:prettier@3
    ///
    /// Without a version, mise requests `latest` but reuses the newest installed version.
    /// Write `@latest` to install the newest release; in locked mode the lockfile still decides.
    /// With --pin it writes the resolved version.
    /// Tool options can also be set inline:
    ///
    ///     mise use "cargo:ripgrep[features=pcre2]"
    #[usage(value_name = "TOOL@VERSION", verbatim_doc_comment)]
    tool: ToolArg,
}

impl UseTool {
    fn has_options(&self) -> bool {
        self.postinstall.is_some() || !self.tool_option.is_empty()
    }

    /// Whether the command line gives this tool a `postinstall` hook.
    fn sets_postinstall(&self) -> Result<bool> {
        let inline = match &self.tool.tvr {
            Some(tvr) => tvr.options().postinstall().is_some(),
            None => self.tool.ba.opts().postinstall().is_some(),
        };
        Ok(inline || self.request_options()?.postinstall().is_some())
    }

    fn request_options(&self) -> Result<ToolVersionOptions> {
        let mut options = ToolVersionOptions::default();
        let mut entries = Vec::new();
        if let Some(command) = &self.postinstall {
            entries.push((
                "postinstall".to_string(),
                toml::Value::String(command.clone()),
                "--postinstall",
            ));
        }
        for option in &self.tool_option {
            let (key, value) = option
                .split_once('=')
                .ok_or_else(|| err!("--tool-option expects KEY=VALUE: {option}"))?;
            let key = key.trim();
            if key.is_empty() {
                bail!("--tool-option requires a non-empty key");
            }
            let value = parse_toml_keeping_float_spelling(&format!("value = {value}"))
                .filter(|table| table.len() == 1)
                .and_then(|mut table| table.remove("value"))
                .unwrap_or_else(|| toml::Value::String(value.to_string()));
            entries.push((key.to_string(), value, "--tool-option"));
        }
        let mut seen = std::collections::HashSet::new();
        for (key, value, flag) in entries {
            if !seen.insert(key.clone()) {
                bail!(
                    "tool option {key:?} was specified more than once for {}",
                    self.tool
                );
            }
            if self
                .tool
                .ba
                .explicit_opts()
                .is_some_and(|options| options.contains_key(&key))
            {
                bail!(
                    "cannot combine {flag} with an inline {key} option for {}",
                    self.tool
                );
            }
            options
                .insert_option(key, value)
                .map_err(|error| err!(error))?;
        }
        Ok(options)
    }
}

impl Use {
    pub(super) async fn use_global_registry_tool(tool: &str) -> Result<()> {
        Self {
            tools: vec![UseTool {
                postinstall: None,
                tool_option: Vec::new(),
                tool: tool.parse()?,
            }],
            global: true,
            ..Default::default()
        }
        .run()
        .await
    }

    pub(super) fn is_dry_run(&self) -> bool {
        self.dry_run || self.dry_run_code
    }

    pub(crate) async fn run(mut self) -> Result<()> {
        mise_util::output::ignore_closed_if(self.dry_run_code);
        // Before anything lists versions, so cached lists are kept no longer
        // than this cutoff allows.
        if let Some(cutoff) = self.get_before_date()? {
            set_cli_minimum_release_age_cutoff(cutoff);
        }
        if self.tools.is_empty() && self.remove.is_empty() {
            self.tools = vec![UseTool {
                postinstall: None,
                tool_option: Vec::new(),
                tool: self.tool_selector().await?,
            }];
        }
        let tool_args = self
            .tools
            .iter()
            .map(|target| target.tool.clone())
            .collect::<Vec<_>>();
        env::TOOL_ARGS.write().unwrap().clone_from(&tool_args);
        let mut config = Config::get().await?;
        let scope = if self.global {
            ConfigScope::GlobalOnly
        } else {
            ConfigScope::All
        };
        let mut ts = ToolsetBuilder::new()
            .with_scope(scope)
            .build(&config)
            .await?;
        let mut cf = self.get_config_file(&config).await?;
        let content_before = std::fs::read(cf.get_path()).ok();
        if self.tools.iter().any(|target| target.postinstall.is_some())
            && !matches!(cf.source(), ToolSource::MiseToml(_))
        {
            bail!("--postinstall requires a TOML config file");
        }
        if self
            .tools
            .iter()
            .any(|target| !target.tool_option.is_empty())
            && !matches!(cf.source(), ToolSource::MiseToml(_))
        {
            bail!("--tool-option requires a TOML config file");
        }
        // Refuse a destination the save would refuse before installing anything, so a refused
        // write leaves the installed tools as they were. The save checks again, as the links can
        // change while the tools install.
        if !self.is_dry_run() {
            config_file::symlink_check_before_write(cf.get_path())?;
            if matches!(
                cf.source(),
                ToolSource::MiseToml(_) | ToolSource::ToolVersions(_)
            ) {
                config_file::permission_check_before_write(cf.get_path())?;
            }
        }
        let mut target_view = None;
        let unloaded_target = self.unloaded_target(&config, &cf).await?;
        if let Some(target) = &unloaded_target {
            target_view = self.target_view(&config, target.as_ref()).await?;
            if let Some(view) = &target_view {
                render_as_seen_from(target.as_ref(), view).await?;
            }
            let mut entries = self.target_entries(target.as_ref())?;
            if withhold_alias_credentials(&config, target.as_ref(), &entries).await {
                entries = self.target_entries(target.as_ref())?;
            }
            // Loading the project's config can run its env scripts, so a dry run, which runs
            // no hook, leaves it out.
            let mut runs_hook = false;
            if !self.is_dry_run() {
                for (ba, requests, _) in entries.iter() {
                    runs_hook |= requests
                        .iter()
                        .any(|request| request.options().postinstall().is_some());
                    for added in self.tools.iter().filter(|t| t.tool.ba.short == ba.short) {
                        runs_hook |= added.sets_postinstall()?;
                    }
                }
            }
            let hook_view = match &target_view {
                _ if !runs_hook => None,
                Some(view) => Some(view.clone()),
                None => Some(self.load_target_view(&config, target.as_ref()).await?),
            };
            ts.take_options_from(&entries, hook_view);
            // Backends read the options that list a tool's versions from the config.
            let mut requests = config.get_tool_request_set().await?.clone();
            for (ba, declared, source) in entries.iter() {
                // As in that project, a tool that depends on this one gets the version that
                // the command line names, not the one it replaces.
                let named = tool_args
                    .iter()
                    .filter(|arg| arg.ba == *ba)
                    .filter_map(|arg| arg.tvr.clone())
                    .map(|tvr| apply_config_options_to_runtime_arg(&entries, tvr))
                    .collect::<Vec<_>>();
                let (versions, source) = if named.is_empty() {
                    (declared.clone(), source.clone())
                } else {
                    (named, ToolSource::Argument)
                };
                requests.sources.insert(ba.clone(), source);
                requests.tools.insert(ba.clone(), versions);
            }
            config = config.with_tool_request_set(requests);
        }
        let pin = self.pin || !self.fuzzy && (Settings::get().pin || Settings::get().asdf_compat);
        let mut resolve_options = ResolveOptions {
            latest_versions: false,
            latest_versions_for_all_requests: false,
            latest_versions_for_arguments_only: false,
            use_locked_version: true,
            resolve_rolling_channels: false,
            prefer_exact_version: pin,
            before_date: self.get_before_date()?,
            before_date_from_default: false,
            filter_installed_versions_by_release_date: false,
            offline: false,
            refresh_remote_versions: false,
            inactive: false,
            outdated_release_urls: false,
            warn_not_in_lockfile: true,
            defer_missing_lazy_tools: false,
            defer_missing_lazy_online: false,
            keep_moved_alias_pins: false,
            locked: false,
        };
        let versions: Vec<_> = self
            .tools
            .iter()
            .map(|target| {
                let request_options = target.request_options()?;
                match target.tool.tvr.clone() {
                    Some(tvr) => {
                        // An alias for `latest`, such as `flutter@stable`, asks for the same.
                        if config.asks_for_latest(tvr.ba(), &tvr.version())
                            && !Settings::get().locked
                        {
                            // user specified `@latest` so we should resolve the latest version
                            // TODO: this should only happen on this tool, not all of them
                            resolve_options.latest_versions = true;
                            resolve_options.use_locked_version = false;
                        }
                        let mut tvr = tvr;
                        // Before the source changes: it marks the request as one
                        // from the command line.
                        tvr.reapply_alias_options();
                        if Settings::get().generate_lockfiles() {
                            tvr.set_source(cf.source());
                        }
                        if target.has_options() {
                            tvr.set_options(request_options);
                        }
                        Ok(tvr)
                    }
                    None => ToolRequest::new_with_options(
                        target.tool.ba.clone(),
                        "latest",
                        request_options,
                        ToolSource::MiseToml(cf.get_path().to_path_buf()),
                    ),
                }
            })
            .collect::<Result<_>>()?;
        let installed = ts
            .install_all_versions(
                &mut config,
                versions.clone(),
                &InstallOptions {
                    reason: "use".to_string(),
                    force: self.force,
                    jobs: self.jobs,
                    raw: self.raw,
                    dry_run: self.is_dry_run(),
                    global_hooks_only: self.global,
                    resolve_options,
                    ..Default::default()
                },
            )
            .await;
        // A tool that failed does not keep the others out of the config. The command still
        // fails, after saving them.
        let (mut versions, failure) = split_install_result(installed);
        let mut removals: Vec<String> = vec![];
        if let Err(err) = &failure {
            versions = self.versions_to_save(versions, err);
            if versions.is_empty() || self.is_dry_run() {
                return failure;
            }
            // `mise use new --remove old` must not leave the project with neither.
            removals = self.remove.drain(..).map(|ba| ba.short).collect();
        }

        // An error from here on must not hide which tools failed.
        let saved = async {
            // Installation can take long enough for another `mise use` process to update this file.
            // Serialize only the read-modify-write phase, then re-read under the lock so we apply our
            // changes to the latest contents instead of overwriting them with the stale snapshot used
            // during resolution and installation.
            let mut config_lock = if self.is_dry_run() {
                None
            } else {
                let (lock, latest_cf) = config_file::lock_and_parse_or_init(cf.get_path()).await?;
                // After a failure, don't write over what a hook or another process has saved.
                if failure.is_err() && std::fs::read(cf.get_path()).ok() != content_before {
                    bail!(
                        "{} changed during installation, so the tools that installed were not saved",
                        display_path(cf.get_path())
                    );
                }
                cf = latest_cf;
                // The templates the file has are written back only if they render as they did above.
                if let Some(view) = &target_view {
                    render_as_seen_from(cf.as_ref(), view).await?;
                }
                if let Some(target) = unloaded_target {
                    cf.set_loaded_with_includes(target);
                }
                Some(lock)
            };

            // Tools named with a version and no options of their own.
            let versioned: std::collections::HashSet<_> = self
                .tools
                .iter()
                .filter(|target| !target.has_options())
                .filter_map(|target| target.tool.tvr.as_ref())
                .map(|tvr| &tvr.ba().short)
                .collect();

            // `mise use a@1 b@1 a@2` saves both versions of `a`.
            let mut by_tool: IndexMap<_, Vec<_>> = IndexMap::new();
            for tv in &versions {
                by_tool.entry(tv.ba()).or_default().push(tv);
            }
            for (ba, tvl) in by_tool {
                let versions: Vec<_> = tvl
                    .into_iter()
                    .map(|tv| {
                        let mut request = tv.request.clone();
                        if pin
                            && let ToolRequest::Version {
                                version: _version,
                                source,
                                lockfile_scope,
                                options,
                                backend,
                            } = request
                        {
                            request = ToolRequest::Version {
                                version: tv.version.clone(),
                                source,
                                lockfile_scope,
                                options,
                                backend,
                            };
                        }
                        // Alias options were for installing: copying them could put
                        // one file's settings or credentials into another. Those of
                        // a `[tools]` entry that applies are config options and stay.
                        if versioned.contains(&ba.short) {
                            request.remove_alias_options();
                        }
                        request
                    })
                    .collect();
                cf.replace_versions(ba, versions)?;
            }

            if self.global {
                self.warn_if_hidden(&config, cf.get_path()).await;
            }
            for tool_name in &self.remove {
                cf.remove_tool(tool_name)?;
            }

            let mut rebuilt = Ok(());
            if !self.is_dry_run() {
                cf.save()?;
                drop(config_lock.take());
                for tv in &mut versions {
                    // update the source so the lockfile is updated correctly
                    tv.request.set_source(cf.source());
                }

                let config = Config::reset().await?;
                let ts = config.get_toolset().await?;
                rebuilt = config::rebuild_shims_and_runtime_symlinks(
                    &config,
                    ts,
                    &versions,
                    crate::lockfile::LockfileUpdateMode::Normal,
                )
                .await;
                // With a failed tool, say first what was saved.
                if failure.is_ok() {
                    rebuilt?;
                    rebuilt = Ok(());
                }
                if self.global {
                    crate::skills::auto_sync_global_skills(&config).await;
                } else {
                    crate::skills::auto_sync_skills(&config).await;
                }
            }

            self.render_success_message(cf.as_ref(), &versions, &self.remove)?;
            if failure.is_err() {
                let saved = versions.iter().map(|tv| tv.short()).collect_vec();
                let added = self.added_tools();
                let left_out = added
                    .iter()
                    .filter(|short| !saved.contains(&short.as_str()));
                warn!(
                    "{} was not changed for {}, as not everything installed",
                    display_path(cf.get_path()),
                    left_out.chain(&removals).unique().join(", ")
                );
            }
            rebuilt
        }
        .await;
        combine_install_and_rebuild(failure, saved)
    }

    /// Of the `installed` versions, those of tools that installed completely. The config keeps
    /// the entry it has for a tool with a version that failed, and nothing is saved after an
    /// interrupt, or when something else edited the config meanwhile.
    fn versions_to_save(&self, installed: Vec<ToolVersion>, err: &Report) -> Vec<ToolVersion> {
        let Some(Error::InstallFailed {
            failed_installations,
            failed_tools,
            ..
        }) = err.downcast_ref::<Error>()
        else {
            return vec![];
        };
        if mise_util::cancel::is_cancelled()
            || failed_installations
                .iter()
                .any(|(_, err)| Error::is_sigint(err) || err.is::<ChangedDuringInstall>())
        {
            return vec![];
        }
        installed
            .into_iter()
            .filter(|tv| !failed_tools.contains(&tv.ba().short))
            .collect()
    }

    async fn get_config_file(&self, config: &Config) -> Result<Arc<dyn ConfigFile>> {
        let cwd = env::current_dir()?;
        let has_options = self.tools.iter().any(UseTool::has_options);
        let explicit_file = self.path.as_ref().is_some_and(|path| !path.is_dir());
        let (existing_global_paths, has_new_global_entries) = self.global_write_paths(config)?;
        let opts = ConfigPathOptions {
            global: self.global,
            path: self.path.clone(),
            env: self.env.clone(),
            cwd: Some(cwd),
            prefer_toml: false,
            prevent_home_local: true, // When in HOME, use global config
            override_file: self.override_file,
            global_write_section: Some(GlobalWriteSection::Tools),
            existing_global_paths,
            has_new_global_entries,
            // A dry run writes nothing, so it previews a path the write check would refuse.
            read_only: self.is_dry_run(),
        };
        let mut path = resolve_target_config_path(opts)?;
        if has_options && !explicit_file && path.extension().is_none_or(|ext| ext != "toml") {
            // Tool-level options cannot be represented in .tool-versions or idiomatic
            // version files. Keep the selected directory, but write the hook to its
            // default TOML config rather than unexpectedly selecting a TOML file above it.
            path.set_file_name(&*env::MISE_DEFAULT_CONFIG_FILENAME);
        }

        // A dry run writes nothing, so it previews a dangling link's new config instead of
        // refusing it the way a write does. A real run refuses it here and again when it saves.
        if self.is_dry_run() && path.is_symlink() && !path.exists() {
            return config_file::init(&path).await;
        }
        config_file::parse_or_init(&path).await
    }

    /// `cf`, the file to write, with its includes, when it declares a tool this command adds but
    /// is not loaded from the current directory, as with `--path ../other/mise.toml`.
    async fn unloaded_target(
        &self,
        config: &Config,
        cf: &Arc<dyn ConfigFile>,
    ) -> Result<Option<Arc<dyn ConfigFile>>> {
        let is_loaded = config
            .config_files
            .keys()
            .any(|path| file::same_file(path, cf.get_path()));
        if is_loaded {
            return Ok(None);
        }
        let added = self.added_tools();
        let declared = cf.tool_backends();
        // The entries of the file itself rank above those of its includes.
        if added.iter().all(|short| declared.contains(short)) {
            return Ok((!added.is_empty()).then(|| cf.clone()));
        }
        let target = config::apply_includes(cf.clone(), Some(&cf.config_root())).await?;
        let declared = target.tool_backends();
        Ok(added
            .iter()
            .any(|short| declared.contains(short))
            .then_some(target))
    }

    fn added_tools(&self) -> Vec<String> {
        self.tools
            .iter()
            .map(|target| target.tool.ba.short.to_string())
            .collect()
    }

    /// The config as seen from the directory of `cf`, when that is needed to render the entry
    /// this command rewrites: its templates can use the vars and env of that project.
    ///
    /// Fails when that config does not load or resolve. The vars and env of the current directory
    /// are no substitute: a template could render with them to another value than it has there.
    async fn target_view(
        &self,
        config: &Arc<Config>,
        cf: &dyn ConfigFile,
    ) -> Result<Option<Arc<Config>>> {
        if !cf.has_templates_of(&self.added_tools()) {
            return Ok(None);
        }
        Ok(Some(self.load_target_view(config, cf).await?))
    }

    async fn load_target_view(
        &self,
        config: &Arc<Config>,
        cf: &dyn ConfigFile,
    ) -> Result<Arc<Config>> {
        let path = cf.get_path();
        Box::pin(config.seen_from_root_strict(&cf.config_root(), Some(path)))
            .await
            .wrap_err_with(|| {
                format!(
                    "failed to load the config that {} is used with",
                    display_path(path)
                )
            })
    }

    /// The entries `cf` has for the tools this command adds. Their options apply to the new
    /// version, as they do when the command runs in the directory of `cf`.
    ///
    /// Fails when they do not render: going on would replace the options in `cf` with those of
    /// the current directory, or with none.
    fn target_entries(&self, cf: &dyn ConfigFile) -> Result<ToolRequestSet> {
        cf.to_tool_request_set_of(&self.added_tools())
            .wrap_err_with(|| {
                format!(
                    "failed to read the options of the tools to update in {}",
                    display_path(cf.get_path())
                )
            })
    }

    fn global_write_paths(&self, config: &Config) -> Result<(IndexSet<PathBuf>, bool)> {
        if !(self.global || env::in_home_dir())
            || self.path.is_some()
            || self.env.is_some()
            || self.override_file
        {
            return Ok((Default::default(), false));
        }
        let additions = self
            .tools
            .iter()
            .map(|tool| tool.tool.ba.as_ref().clone())
            .collect::<IndexSet<_>>();
        let requested = additions
            .iter()
            .cloned()
            .chain(self.remove.iter().cloned())
            .collect::<IndexSet<_>>();
        let mut paths = IndexSet::new();
        let mut existing = IndexSet::new();
        for (path, cf) in &config.config_files {
            if !config::is_global_config(path)
                || config::is_system_config(path)
                || config::is_override_config(path)
            {
                continue;
            }
            let tools = cf.to_tool_request_set()?;
            for ba in &requested {
                if tools.tools.contains_key(ba) {
                    paths.insert(path.clone());
                    existing.insert(ba.clone());
                }
            }
        }
        let has_new_additions = additions.iter().any(|ba| !existing.contains(ba));
        Ok((paths, has_new_additions))
    }

    async fn warn_if_hidden(&self, config: &Arc<Config>, global: &Path) {
        let ts = ToolsetBuilder::new()
            .build(config)
            .await
            .unwrap_or_default();
        let warn = |targ: &ToolArg, p| {
            let plugin = &targ.ba;
            let p = display_path(p);
            let global = display_path(global);
            warn!("{plugin} is defined in {p} which overrides the global config ({global})");
        };
        for target in &self.tools {
            let targ = &target.tool;
            if let Some(tv) = ts.versions.get(targ.ba.as_ref())
                && let ToolSource::MiseToml(p) | ToolSource::ToolVersions(p) = &tv.source
                && !file::same_file(p, global)
                && !config::is_system_config(p)
            {
                warn(targ, p);
            }
        }
    }

    fn render_success_message(
        &self,
        cf: &dyn ConfigFile,
        versions: &[ToolVersion],
        remove: &[BackendArg],
    ) -> Result<()> {
        let path = display_path(cf.get_path());
        let quiet = Settings::get().quiet;

        if self.is_dry_run() {
            let mut messages = vec![];

            if !versions.is_empty() {
                let tools = versions.iter().map(|t| t.style()).join(", ");
                messages.push(format!("add: {tools}"));
            }

            if !remove.is_empty() {
                let tools_to_remove = remove
                    .iter()
                    .map(|r| crate::toolset::install_state::state_short(&r.short))
                    .join(", ");
                messages.push(format!("remove: {tools_to_remove}"));
            }

            if !messages.is_empty() {
                if !quiet {
                    miseprintln!(
                        "{} would update {} ({})",
                        style("mise").green(),
                        style(&path).cyan().for_stderr(),
                        messages.join(", ")
                    );
                }
                if self.dry_run_code {
                    return Err(exit::request(1));
                }
            }
        } else if !quiet {
            if !versions.is_empty() {
                let tools = versions.iter().map(|t| t.style()).join(", ");
                miseprintln!(
                    "{} {} tools: {tools}",
                    style("mise").green(),
                    style(&path).cyan().for_stderr(),
                );
            }
            if !remove.is_empty() {
                let tools_to_remove = remove
                    .iter()
                    .map(|r| crate::toolset::install_state::state_short(&r.short))
                    .join(", ");
                miseprintln!(
                    "{} {} removed: {tools_to_remove}",
                    style("mise").green(),
                    style(&path).cyan().for_stderr(),
                );
            }
        }
        Ok(())
    }

    async fn tool_selector(&self) -> Result<ToolArg> {
        if !console::user_attended_stderr() || mise_util::env::prompts_disabled() {
            bail!("No tool specified and not running interactively");
        }
        let theme = crate::ui::theme::get_theme();
        let mut s = demand::Select::new("Tools")
            .description("Select a tool to install")
            .filtering(true)
            .filterable(true)
            .theme(&theme);
        for tool in crate::tool_catalog::search("")
            .await
            .into_iter()
            .filter(|tool| tool.selectable())
            .unique_by(|tool| tool.canonical_id().to_string())
        {
            let id = tool.canonical_id().to_string();
            let description = tool.selector_description().to_string();
            s = s.option(demand::DemandOption::new(id).description(&description));
        }
        ctrlc::show_cursor_after_ctrl_c();
        match s.run() {
            Ok(tool) => tool.parse(),
            Err(err) => {
                Term::stderr().show_cursor()?;
                Err(err!(err))
            }
        }
    }

    /// Get the minimum_release_age cutoff from the CLI --minimum-release-age flag only.
    /// Per-tool and global setting fallbacks are handled in ToolRequest::resolve.
    fn get_before_date(&self) -> Result<Option<Timestamp>> {
        resolve_cli_minimum_release_age(self.minimum_release_age.as_deref())
    }
}

/// Keep the credentials of an alias that the current project gives a tool of `entries` from the
/// URLs those entries name, unless the same alias applies in the project of `cf`. Returns whether
/// there is such an alias, whose credentials `entries` then already have.
async fn withhold_alias_credentials(
    config: &Config,
    cf: &dyn ConfigFile,
    entries: &ToolRequestSet,
) -> bool {
    let mut withheld = false;
    for (ba, requests, _) in entries.iter() {
        // An entry without options of its own uses the alias as it is.
        let alias = BackendArg::from(ba.short.as_str()).opts().opts;
        if !ba.alias_has_credentials() || requests.iter().all(|r| r.options().opts == alias) {
            continue;
        }
        let shared = config
            .shares_tool_alias(&ba.short, &cf.config_root(), Some(cf.get_path()))
            .await
            .unwrap_or_else(|err| {
                debug!("cannot tell which alias of {ba} applies there: {err:#}");
                false
            });
        if !shared {
            config::record_other_project_options(ba);
            withheld = true;
        }
    }
    withheld
}

/// Render the templates of `cf` with the vars and env of `view`, the config as seen from the
/// directory of `cf`, instead of those of the current directory.
async fn render_as_seen_from(cf: &dyn ConfigFile, view: &Arc<Config>) -> Result<()> {
    cf.set_template_view(&cf.config_root(), &view.vars, None);
    cf.set_template_env(view.env_results().await?);
    Ok(())
}
