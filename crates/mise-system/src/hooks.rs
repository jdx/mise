//! Bootstrap phase hooks for `[bootstrap.hooks]`.
//!
//! Hooks are imperative commands that run at named points during
//! `mise bootstrap`. They are intentionally explicit bootstrap behavior, not
//! part of `mise install` or shell activation.

use std::fmt;
use std::path::{Path, PathBuf};

use jdx_err::{Result, bail};
use serde::{Deserialize, Serialize};
use strum::{EnumIter, IntoEnumIterator};

use crate::bootstrap_user::{self, BootstrapUser};
use crate::host::Config;
use mise_settings::Settings;
use mise_util::tera::DryRunRender;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, EnumIter, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BootstrapHookPhase {
    PrePackages,
    PostPackages,
    PreRepos,
    PostRepos,
    PreDotfiles,
    PostDotfiles,
    PreDefaults,
    PostDefaults,
    PreUser,
    PostUser,
    PreTools,
    PostTools,
    Final,
}

impl BootstrapHookPhase {
    pub fn parse(raw: &str) -> Option<Self> {
        let normalized = raw.replace('_', "-");
        Self::iter().find(|phase| phase.as_str() == normalized)
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::PrePackages => "pre-packages",
            Self::PostPackages => "post-packages",
            Self::PreRepos => "pre-repos",
            Self::PostRepos => "post-repos",
            Self::PreDotfiles => "pre-dotfiles",
            Self::PostDotfiles => "post-dotfiles",
            Self::PreDefaults => "pre-defaults",
            Self::PostDefaults => "post-defaults",
            Self::PreUser => "pre-user",
            Self::PostUser => "post-user",
            Self::PreTools => "pre-tools",
            Self::PostTools => "post-tools",
            Self::Final => "final",
        }
    }
}

impl fmt::Display for BootstrapHookPhase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The values of `run_as`.
const BOOTSTRAP_USER: &str = "bootstrap-user";
const ROOT: &str = "root";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BootstrapHook {
    pub phase: BootstrapHookPhase,
    pub run: String,
    /// What `mise bootstrap` prints instead of the command
    pub description: Option<String>,
    /// A later command of a table with a `description`, which the description already stands for
    pub silent: bool,
    /// `run_as = "bootstrap-user"`: a root bootstrap runs it as the account it acts for
    pub as_bootstrap_user: bool,
    /// `run_as = "root"`: elevated, unless mise runs as root
    pub as_root: bool,
    pub config_path: PathBuf,
}

impl BootstrapHook {
    /// The account this hook runs as, when that is not the one running mise.
    /// Fails when root cannot run it as an account.
    fn account(&self) -> Result<Option<BootstrapUser>> {
        if !self.as_bootstrap_user || !crate::sudo::is_root() || bootstrap_user::running_as_user() {
            return Ok(None);
        }
        self.account_for_root(BootstrapUser::from_env()?, &std::env::current_dir()?)
    }

    /// Like [`Self::account`], for root acting for `user` in `checkout`.
    fn account_for_root<User>(&self, user: Option<User>, checkout: &Path) -> Result<Option<User>> {
        if !self.as_bootstrap_user {
            return Ok(None);
        }
        let declared = format!(
            "[bootstrap.hooks.{}] in {} sets run_as = {BOOTSTRAP_USER:?}",
            self.phase,
            self.config_path.display()
        );
        if user.is_none() {
            bail!(
                "{declared}, but root runs this bootstrap and acts for no account; name one with `mise bootstrap pull install --user`, or run `mise bootstrap` as the account"
            );
        }
        // the account's mise renders the hook, and of root's configuration only
        // the checkout is sure to be there
        if !self.config_path.starts_with(checkout) {
            bail!(
                "{declared}, but the account gets only the configuration in {}; declare the hook there",
                checkout.display()
            );
        }
        Ok(user)
    }

    pub(crate) fn from_toml(
        phase_raw: &str,
        value: toml::Value,
        config_path: PathBuf,
    ) -> Result<Vec<Self>> {
        Self::from_toml_for(phase_raw, value, config_path, cfg!(windows))
    }

    /// `windows` picks `run_windows` over `run` when a table sets it.
    fn from_toml_for(
        phase_raw: &str,
        value: toml::Value,
        config_path: PathBuf,
        windows: bool,
    ) -> Result<Vec<Self>> {
        let Some(phase) = BootstrapHookPhase::parse(phase_raw) else {
            let valid = BootstrapHookPhase::iter()
                .map(|phase| phase.as_str())
                .collect::<Vec<_>>();
            bail!(
                "unknown bootstrap hook phase {phase_raw:?}; valid phases are: {}",
                valid.join(", ")
            );
        };
        let mut description = None;
        let mut as_bootstrap_user = false;
        let mut as_root = false;
        let runs = match value {
            toml::Value::String(run) => vec![run],
            toml::Value::Array(values) => string_array(values, "expected string commands")?,
            toml::Value::Table(mut table) => {
                let run = table.remove("run");
                let run_windows = table.remove("run_windows");
                description = match table.remove("description") {
                    None => None,
                    Some(toml::Value::String(description)) => {
                        Some(description.trim().to_string()).filter(|d| !d.is_empty())
                    }
                    Some(_) => bail!("expected `description` to be a string"),
                };
                // never ignored: the hook would run as another account
                match table.remove("run_as") {
                    None => {}
                    Some(toml::Value::String(account)) if account == BOOTSTRAP_USER => {
                        as_bootstrap_user = true;
                    }
                    Some(toml::Value::String(account)) if account == ROOT => as_root = true,
                    Some(value) => {
                        bail!("expected `run_as` to be {BOOTSTRAP_USER:?} or {ROOT:?}, not {value}")
                    }
                }
                if run.is_none() && run_windows.is_none() {
                    bail!("expected a `run` or `run_windows` command");
                }
                // what is left is a key no hook reads; a guessed one such as
                // `env` would otherwise look like it works
                for key in table.keys() {
                    warn_once!("[bootstrap.hooks.{phase}]: unknown key {key:?}, ignoring it");
                }
                // `run_windows` replaces `run` on Windows; a hook with only
                // `run_windows` does nothing elsewhere.
                let (field, selected) = match (windows, run_windows) {
                    (true, Some(run_windows)) => ("run_windows", Some(run_windows)),
                    _ => ("run", run),
                };
                match selected {
                    Some(toml::Value::String(run)) => vec![run],
                    Some(toml::Value::Array(values)) => string_array(
                        values,
                        &format!("expected `{field}` to contain string commands"),
                    )?,
                    Some(_) => bail!("expected `{field}` to be a string or array of strings"),
                    None => vec![],
                }
            }
            _ => bail!("expected a string, array of strings, or table with `run`"),
        };
        let mut hooks: Vec<Self> = vec![];
        for run in runs {
            let run = run.trim().to_string();
            if run.is_empty() {
                warn!("[bootstrap.hooks.{phase}]: empty command, ignoring entry");
                continue;
            }
            hooks.push(Self {
                phase,
                run,
                // the description names the table, so it is printed once, for its first command
                silent: description.is_some() && !hooks.is_empty(),
                description: description.clone().filter(|_| hooks.is_empty()),
                as_bootstrap_user,
                as_root,
                config_path: config_path.clone(),
            });
        }
        Ok(hooks)
    }
}

fn string_array(values: Vec<toml::Value>, message: &str) -> Result<Vec<String>> {
    let mut out = vec![];
    for value in values {
        match value {
            toml::Value::String(s) => out.push(s),
            _ => bail!("{message}"),
        }
    }
    Ok(out)
}

/// Checks that every one of `hooks` has an account to run as, before any runs.
pub fn check_accounts<'a>(hooks: impl IntoIterator<Item = &'a BootstrapHook>) -> Result<()> {
    hooks
        .into_iter()
        .try_for_each(|hook| hook.account().map(drop))
}

/// Runs the hooks of `phase` in order. `run_as` runs one as an account that is
/// not the one running mise, or prints it when its last argument, `dry_run`, is
/// set.
pub async fn run_phase(
    config: &Config,
    hooks: &[BootstrapHook],
    phase: BootstrapHookPhase,
    dry_run: bool,
    run_as: impl Fn(&BootstrapUser, &BootstrapHook, bool) -> Result<()>,
) -> Result<()> {
    let phase_hooks: Vec<_> = hooks.iter().filter(|hook| hook.phase == phase).collect();
    if phase_hooks.is_empty() {
        return Ok(());
    }
    info!("bootstrap: {phase} hooks");
    for hook in phase_hooks {
        if let Some(user) = hook.account()? {
            run_as(&user, hook, dry_run)?;
        } else if dry_run {
            miseprintln!("{}", hook.preview(config)?);
        } else {
            hook.run(config).await?;
        }
    }
    Ok(())
}

impl BootstrapHook {
    fn render(&self, config: &Config, dry_run: bool) -> Result<String> {
        let what = format!("[bootstrap.hooks.{}]", self.phase);
        render_command(config, &self.run, &self.config_path, dry_run, &what)
    }

    /// The command line a dry run shows, rendered as the account running mise.
    pub fn preview(&self, config: &Config) -> Result<String> {
        let run = self.render(config, true)?;
        Ok(command_line(&inline_shell()?, &run, self.as_root))
    }

    /// Renders and runs the command as the account running mise.
    pub async fn run(&self, config: &Config) -> Result<()> {
        let shell = inline_shell()?;
        let run = self.render(config, false)?;
        if !self.silent {
            info!(
                "{}",
                hook_header(
                    self.description.as_deref(),
                    &run,
                    Settings::get().verbose,
                    truncate_width(&Settings::get()),
                )
            );
        }
        execute(&shell, &run, self.as_root).await
    }
}

/// The shell hook commands run in, with its arguments.
pub(crate) fn inline_shell() -> Result<Vec<String>> {
    let shell = mise_util::shells::default_inline_shell(&Settings::get())?;
    if shell.is_empty() {
        bail!("default inline shell args must not be empty");
    }
    Ok(shell)
}

/// `command` as `config_path` declares it, with its template rendered. `what`
/// names the declaration in messages.
pub(crate) fn render_command(
    config: &Config,
    command: &str,
    config_path: &Path,
    dry_run: bool,
    what: &str,
) -> Result<String> {
    if !mise_util::tera::contains_template_syntax(command) {
        return Ok(command.to_string());
    }
    let mut context = config.bootstrap_tera_ctx(config_path).clone();
    if context.get("config_root").is_none() {
        let config_root = crate::host::config_root(config_path);
        context.insert("config_root", &config_root.to_string_lossy());
    }
    crate::host_context::insert(&mut context);
    let rendered = if dry_run {
        match mise_util::tera::render_for_dry_run(
            config_path.parent(),
            command,
            &context,
            config.bootstrap_dry_run_unresolved_vars(config_path),
        ) {
            DryRunRender::Rendered(run) => Ok(run),
            // the failure may come from exec() output or a var the
            // dry run did not compute, so only a real run can tell;
            // show the command as written with the error
            DryRunRender::Unrendered(err) => {
                info!(
                    "{what} in {}: showing the command unrendered because a dry run does not run exec() or compute the vars that need it; render error: {}",
                    config_path.display(),
                    mise_util::tera::error_chain(&err)
                );
                Ok(command.to_string())
            }
            DryRunRender::Failed(err) => Err(err),
        }
    } else {
        let mut tera = mise_util::tera::get_tera(config_path.parent());
        crate::host::render_config_str(&mut tera, command, &context, config_path)
    };
    rendered.map_err(|err| {
        jdx_err::err!(
            "{what} in {}: failed to render template: {err}",
            config_path.display()
        )
    })
}

/// Whether a command declared `as_root` has to be elevated.
fn elevates(as_root: bool) -> bool {
    as_root && cfg!(unix) && !crate::sudo::is_root()
}

/// The variables an elevated command gets, as `sudo` resets the environment.
fn elevated_env() -> Vec<(String, String)> {
    crate::host::mise_env_for_child()
        .into_iter()
        .map(|(name, value)| (name.to_string(), value))
        .collect()
}

/// The command line [`execute`] runs, for a dry run.
pub(crate) fn command_line(shell: &[String], command: &str, as_root: bool) -> String {
    let command = shell_words::quote(command);
    match shell.split_first() {
        Some((program, args)) if elevates(as_root) => {
            let shell = crate::sudo::join_quoted(&crate::sudo::argv_with_env(
                program,
                args,
                &elevated_env(),
            ));
            let settings = Settings::get();
            let packages = &settings.system_packages;
            // an empty `elevate_with` runs it as the current user
            let unelevated = packages.elevate_with.as_deref().map(str::trim) == Some("");
            if packages.sudo || unelevated {
                format!("{shell} {command}")
            } else {
                format!("{shell} {command} # fails: needs root, and system_packages.sudo is false")
            }
        }
        _ => format!("{} {command}", shell.join(" ")),
    }
}

/// What a plan shows for `command`. Windows ignores `as_root`.
pub(crate) fn planned_command(command: &str, as_root: bool) -> String {
    if as_root && cfg!(unix) {
        format!("{command} (as root)")
    } else {
        command.to_string()
    }
}

/// Run `command` in `shell`, as the current user, or as root when `as_root`.
pub(crate) async fn execute(shell: &[String], command: &str, as_root: bool) -> Result<()> {
    let Some((program, shell_args)) = shell.split_first() else {
        bail!("default inline shell args must not be empty");
    };
    if elevates(as_root) {
        let args = shell_args
            .iter()
            .cloned()
            .chain([command.to_string()])
            .collect::<Vec<_>>();
        return crate::sudo::run(program, &args, &elevated_env());
    }
    mise_util::cmd::CmdLineRunner::new(program)
        .cmd_body_args(shell_args, command)
        .envs(crate::host::mise_env_for_child())
        .optimize_inline(command, &[], mise_util::shells::implicit_inline_shell())
        .raw(true)
        .execute_async()
        .await?;
    Ok(())
}

/// The width to cut a command line to, or `None` when output is not truncated.
pub(crate) fn truncate_width(settings: &Settings) -> Option<usize> {
    let truncate = settings.truncate && !*mise_util::env::AI_AGENT && !settings.ci;
    // room for the `mise ` prefix of the log line, and at least 20 characters of the command
    truncate.then(|| mise_util::env::TERM_WIDTH.saturating_sub(6).max(20))
}

/// The line printed before a hook runs: its description, else the command cut to its first line
/// and to `width`, as tasks print theirs. `verbose` prints the whole command.
pub(crate) fn hook_header(
    description: Option<&str>,
    run: &str,
    verbose: bool,
    width: Option<usize>,
) -> String {
    if verbose {
        return format!("$ {run}");
    }
    if let Some(description) = description {
        return description.to_string();
    }
    let first_line = run.lines().next().unwrap_or_default();
    let line = format!("$ {first_line}");
    match width {
        Some(width) => console::truncate_str(&line, width, "…").to_string(),
        None => line,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The schema is generated from `mise_config::bootstrap::BOOTSTRAP_HOOK_PHASES`; the code
    // reads `BootstrapHookPhase`. A phase added to one without the other fails here.
    #[test]
    fn the_declared_hook_phases_are_the_phases_the_code_reads() {
        let read: Vec<&str> = BootstrapHookPhase::iter()
            .map(BootstrapHookPhase::as_str)
            .collect();
        assert_eq!(read, mise_config::bootstrap::BOOTSTRAP_HOOK_PHASES);
    }

    #[test]
    fn parses_known_phases_with_hyphen_or_underscore() {
        assert_eq!(
            BootstrapHookPhase::parse("pre-packages"),
            Some(BootstrapHookPhase::PrePackages)
        );
        assert_eq!(
            BootstrapHookPhase::parse("post_tools"),
            Some(BootstrapHookPhase::PostTools)
        );
        assert_eq!(BootstrapHookPhase::parse("nope"), None);
    }

    #[test]
    fn unknown_phase_error_lists_valid_phases() {
        let err = BootstrapHook::from_toml(
            "pre-things",
            toml::Value::String("echo nope".into()),
            "mise.toml".into(),
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("pre-things"));
        assert!(msg.contains("pre-packages"));
        assert!(msg.contains("final"));
    }

    #[test]
    fn parses_hook_values() {
        let hooks = BootstrapHook::from_toml(
            "pre-packages",
            toml::Value::String("echo preparing".into()),
            "mise.toml".into(),
        )
        .unwrap();
        assert_eq!(
            hooks,
            vec![BootstrapHook {
                phase: BootstrapHookPhase::PrePackages,
                run: "echo preparing".into(),
                description: None,
                silent: false,
                as_bootstrap_user: false,
                as_root: false,
                config_path: "mise.toml".into(),
            }]
        );

        let mut table = toml::map::Map::new();
        table.insert(
            "run".into(),
            toml::Value::Array(vec![
                toml::Value::String("echo one".into()),
                toml::Value::String("echo two".into()),
            ]),
        );
        let hooks =
            BootstrapHook::from_toml("final", toml::Value::Table(table), "mise.toml".into())
                .unwrap();
        assert_eq!(hooks.len(), 2);
        assert_eq!(hooks[1].run, "echo two");
    }

    #[test]
    fn root_runs_a_hook_as_the_account_or_not_at_all() {
        let hook = |as_bootstrap_user, config_path: &Path| BootstrapHook {
            phase: BootstrapHookPhase::Final,
            run: "true".into(),
            description: None,
            silent: false,
            as_bootstrap_user,
            as_root: false,
            config_path: config_path.into(),
        };
        let checkout = Path::new("/checkout");
        let config = checkout.join("mise.toml");
        let account =
            |hook: BootstrapHook, user: Option<&'static str>| hook.account_for_root(user, checkout);

        assert_eq!(account(hook(false, &config), Some("me")).unwrap(), None);
        assert_eq!(account(hook(false, &config), None).unwrap(), None);
        assert_eq!(
            account(hook(true, &config), Some("me")).unwrap(),
            Some("me")
        );
        let err = account(hook(true, &config), None).unwrap_err().to_string();
        assert!(err.contains("acts for no account"), "{err}");
        // the account may not be able to read these
        for config in ["/root/.config/mise/config.toml", "/etc/mise/config.toml"] {
            let err = account(hook(true, Path::new(config)), Some("me"))
                .unwrap_err()
                .to_string();
            assert!(err.contains("declare the hook there"), "{err}");
        }
    }

    #[test]
    fn run_as_names_the_bootstrap_user_or_root() {
        let parse = |run_as: toml::Value| {
            let mut table = toml::map::Map::new();
            let run = ["echo one", "echo two"].map(|run| toml::Value::String(run.into()));
            table.insert("run".into(), toml::Value::Array(run.into()));
            table.insert("run_as".into(), run_as);
            BootstrapHook::from_toml("final", toml::Value::Table(table), "mise.toml".into())
        };
        let hooks = parse("bootstrap-user".into()).unwrap();
        assert_eq!(hooks.len(), 2);
        assert!(
            hooks
                .iter()
                .all(|hook| hook.as_bootstrap_user && !hook.as_root)
        );
        let hooks = parse("root".into()).unwrap();
        assert_eq!(hooks.len(), 2);
        assert!(
            hooks
                .iter()
                .all(|hook| hook.as_root && !hook.as_bootstrap_user)
        );
        // the hook is dropped rather than run as another account
        for other in ["admin".into(), "bootstrap_user".into(), true.into()] {
            let err = parse(other).unwrap_err().to_string();
            assert!(
                err.contains("expected `run_as` to be \"bootstrap-user\" or \"root\""),
                "{err}"
            );
        }
    }

    #[test]
    fn run_windows_replaces_run_on_windows_only() {
        let table = || {
            let mut table = toml::map::Map::new();
            table.insert("run".into(), toml::Value::String("echo unix".into()));
            table.insert(
                "run_windows".into(),
                toml::Value::String("echo windows".into()),
            );
            toml::Value::Table(table)
        };
        let unix = BootstrapHook::from_toml_for("final", table(), "mise.toml".into(), false);
        assert_eq!(unix.unwrap()[0].run, "echo unix");
        let windows = BootstrapHook::from_toml_for("final", table(), "mise.toml".into(), true);
        assert_eq!(windows.unwrap()[0].run, "echo windows");

        let only_windows = || {
            let mut table = toml::map::Map::new();
            table.insert(
                "run_windows".into(),
                toml::Value::String("echo windows".into()),
            );
            toml::Value::Table(table)
        };
        let unix = BootstrapHook::from_toml_for("final", only_windows(), "mise.toml".into(), false);
        assert!(unix.unwrap().is_empty());
        let windows =
            BootstrapHook::from_toml_for("final", only_windows(), "mise.toml".into(), true);
        assert_eq!(windows.unwrap().len(), 1);
    }

    #[test]
    fn type_errors_name_the_selected_field() {
        let table = || {
            let mut table = toml::map::Map::new();
            table.insert("run".into(), toml::Value::String("echo unix".into()));
            table.insert("run_windows".into(), toml::Value::Integer(1));
            toml::Value::Table(table)
        };
        let err =
            BootstrapHook::from_toml_for("final", table(), "mise.toml".into(), true).unwrap_err();
        assert!(err.to_string().contains("`run_windows`"), "{err}");
        assert!(BootstrapHook::from_toml_for("final", table(), "mise.toml".into(), false).is_ok());
    }

    #[test]
    fn a_description_names_the_first_command_only() {
        let parse = |run: toml::Value| {
            let mut table = toml::map::Map::new();
            table.insert("run".into(), run);
            table.insert("description".into(), " Tidy up ".into());
            BootstrapHook::from_toml("final", toml::Value::Table(table), "mise.toml".into())
                .unwrap()
        };
        let hooks = parse("echo one".into());
        assert_eq!(hooks[0].description.as_deref(), Some("Tidy up"));
        assert!(!hooks[0].silent);

        let hooks = parse(toml::Value::Array(vec![
            "echo one".into(),
            "echo two".into(),
        ]));
        assert_eq!(hooks[0].description.as_deref(), Some("Tidy up"));
        assert!(!hooks[0].silent);
        assert_eq!(hooks[1].description, None);
        assert!(hooks[1].silent);
    }

    #[test]
    fn a_description_must_be_a_string() {
        let mut table = toml::map::Map::new();
        table.insert("run".into(), "echo one".into());
        table.insert("description".into(), toml::Value::Integer(1));
        let err = BootstrapHook::from_toml("final", toml::Value::Table(table), "mise.toml".into())
            .unwrap_err();
        assert!(err.to_string().contains("`description`"), "{err}");
    }

    #[test]
    fn the_header_is_the_description_or_one_truncated_line() {
        let script = "copy=/usr/local/lib/pam/pam_reattach.so\nif [ -e \"$copy\" ]; then\n  rm \"$copy\"\nfi";
        assert_eq!(
            hook_header(Some("Remove the copy"), script, false, Some(80)),
            "Remove the copy"
        );
        assert_eq!(
            hook_header(None, script, false, Some(80)),
            "$ copy=/usr/local/lib/pam/pam_reattach.so"
        );
        assert_eq!(hook_header(None, script, false, Some(12)), "$ copy=/usr…");
        assert_eq!(hook_header(None, "echo hi", false, None), "$ echo hi");
        // verbose prints the whole script, description or not
        assert_eq!(
            hook_header(Some("Remove the copy"), script, true, Some(80)),
            format!("$ {script}")
        );
    }
}
