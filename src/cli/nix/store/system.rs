use crate::config::{Settings, SettingsExt};
use crate::ui::prompt;
use jdix_store::system::{self, Action, Plan, Sudo};
use jdx_err::{Result, bail};

const SETTING: &str = "nix.system_store";
const REOPEN: &str = "  then: reopen /nix/store, which an unfinished teardown closed";

/// [experimental] Set up a /nix/store of your own, with no relocation
///
/// mise keeps Nix objects in its own private store by default and needs no
/// root. With a /nix/store that you own, `mise nix dev` uses inputs at their
/// original paths, on macOS without copying or re-signing them. Shells from
/// `[flake]` or `--flake` still run from a private copy. `mise nix build`,
/// `mise nix run` (without `--sandbox`) and installed `nix:` tools
/// (`mise install nix:<tool>`) still use mise's private store. Setup prints
/// each root command, asks, then runs it through sudo. Steps that are already
/// done are skipped, so after an
/// interruption, a reboot or a macOS update, run it again to finish. It refuses
/// a /nix that belongs to a Nix installation or to someone else.
///
/// On Linux it creates /nix and /nix/store. On macOS it adds a hidden,
/// case-sensitive APFS volume mounted at /nix through /etc/synthetic.conf and
/// /etc/fstab. Last, it sets nix.system_store = true in your global config.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
pub(super) struct Setup {
    /// Print the plan without changing anything
    #[usage(long)]
    pub(super) dry_run: bool,
}

impl Setup {
    pub(super) fn run(self) -> Result<()> {
        Settings::get().ensure_experimental(mise_config::experimental::NIX.what)?;
        let _lock = lifecycle_lock()?;
        let plan = system::plan(Action::Setup)?;
        // The global config must hold the setting, whatever the environment
        // or other files say right now.
        let enable = stored()? != Some(true);
        if plan.is_done() && !enable {
            if system::status().is_healthy() {
                if !self.dry_run {
                    crate::backend::nix_flake::reopen_system_store()?;
                    forget_lost_receipts();
                } else if crate::backend::nix_flake::system_store_closed()? {
                    // A dry run never lifts the fence an unfinished
                    // teardown left.
                    println!("{REOPEN}");
                    warn_if_turned_off()?;
                    println!("Dry run: nothing was changed.");
                    return Ok(());
                }
            }
            warn_if_turned_off()?;
            println!("{}", system::status());
            return Ok(());
        }
        print_plan(&plan, "set up /nix/store");
        if crate::backend::nix_flake::system_store_closed().unwrap_or(false) {
            println!("{REOPEN}");
        }
        if enable {
            println!(
                "  then: set {SETTING} = true in {}",
                crate::config::global_config_path().display()
            );
        }
        warn_if_turned_off()?;
        if self.dry_run {
            println!("Dry run: nothing was changed.");
            return Ok(());
        }
        confirm("Run the remaining steps?", "mise nix store setup")?;
        run(&plan)?;
        let status = system::status();
        if !status.is_healthy() {
            bail!("{status}. {SETTING} is unchanged");
        }
        crate::backend::nix_flake::reopen_system_store()?;
        forget_lost_receipts();
        if enable {
            crate::cli::settings::set(SETTING, "true", false, false, false)?;
        }
        println!("{status}. {SETTING} = true is in your global config");
        Ok(())
    }
}

/// [experimental] Remove the /nix/store that `mise nix store setup` created
///
/// First unsets nix.system_store in your global config, so mise stops using
/// the store, then deletes the store and every package in it and reverses
/// each setup step it can attribute to mise. Other entries in
/// /etc/synthetic.conf and /etc/fstab are left alone. On macOS the empty
/// /nix goes away at the next reboot.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
pub(super) struct Teardown {
    /// Print the plan without changing anything
    #[usage(long)]
    pub(super) dry_run: bool,
}

/// The store works without this, so setup goes on if it fails.
fn forget_lost_receipts() {
    if let Err(err) = crate::backend::nix_flake::forget_lost_receipts() {
        warn!("could not remove the receipts of an earlier /nix/store: {err:#}");
    }
}

impl Teardown {
    pub(super) fn run(self) -> Result<()> {
        Settings::get().ensure_experimental(mise_config::experimental::NIX.what)?;
        let _lock = lifecycle_lock()?;
        let plan = system::plan(Action::Teardown)?;
        let disable = stored()? == Some(true);
        // Deleting a store that another source still turns on, once the
        // global config no longer does, would leave every Nix command
        // pointing at a missing store.
        if !plan.is_done()
            && let Some((source, true)) = effective(|_| None)?
        {
            bail!("{source} turns {SETTING} on. Turn it off there first");
        }
        if plan.is_done() && !disable {
            println!("Nothing to remove");
            for note in &plan.notes {
                println!("Note: {note}");
            }
            return Ok(());
        }
        if disable {
            println!(
                "First: unset {SETTING} in {}",
                crate::config::global_config_path().display()
            );
        }
        print_plan(&plan, "delete /nix/store and every package in it");
        if self.dry_run {
            println!("Dry run: nothing was changed.");
            return Ok(());
        }
        confirm(
            "Delete /nix/store and every package in it?",
            "mise nix store teardown",
        )?;
        if disable {
            crate::cli::settings::unset(SETTING, false, false)?;
        }
        // Never delete inputs a running command still uses.
        crate::backend::nix_flake::close_system_store()?;
        // Setup keeps them if this is interrupted and leaves some packages.
        if let Err(err) = crate::backend::nix_flake::forget_system_receipts() {
            warn!("could not remove the receipts of /nix/store: {err:#}");
        }
        run(&plan)?;
        if system::plan(Action::Teardown)?.is_done() {
            println!("The /nix/store mise set up is removed");
            Ok(())
        } else {
            bail!("teardown is incomplete. Run it again to continue")
        }
    }
}

/// [experimental] Report whether /nix/store is set up and whether mise uses it
#[derive(Debug, usage_rs::Args)]
pub(super) struct Status {}

impl Status {
    pub(super) fn run(self) -> Result<()> {
        let status = system::status();
        let enabled = Settings::get().nix.system_store;
        println!("{status}");
        println!("{SETTING} = {enabled}");
        let closed = crate::backend::nix_flake::system_store_closed()?;
        match (enabled, status.is_healthy(), closed) {
            (true, false, _) | (true, _, true) => warn!(
                "{SETTING} is on but the store is not usable, so commands that use it, such as \
                 `mise nix dev`, fail. Run `mise nix store setup` to finish it, or `mise settings unset {SETTING}`"
            ),
            (false, true, true) => info!(
                "the store is closed by an unfinished teardown. \
                 Run `mise nix store setup` to reopen it, or `mise nix store teardown` to finish removing it"
            ),
            (false, true, false) => {
                info!(
                    "the store is set up but unused. Run `mise settings set {SETTING} true` to use it"
                )
            }
            _ => {}
        }
        Ok(())
    }
}

const ENV: &str = "MISE_NIX_SYSTEM_STORE";

/// The value of the setting in the global config file, which setup and
/// teardown edit. An absent file holds no value.
fn stored() -> Result<Option<bool>> {
    let path = crate::config::global_config_path();
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    let config: toml_edit::DocumentMut = raw.parse()?;
    let settings = config.get("settings").and_then(|item| item.as_table_like());
    let nested = settings
        .and_then(|table| table.get("nix"))
        .and_then(|item| item.as_table_like())
        .and_then(|table| table.get("system_store"));
    // The settings loader reads only the nested form, never a quoted
    // "nix.system_store" key.
    Ok(nested.and_then(|item| item.as_bool()))
}

/// The environment variable's value, if it is set to a boolean. An empty
/// value leaves the setting to the config files, as the settings loader does.
fn env_value() -> Option<bool> {
    let value = std::env::var(ENV).ok()?;
    match value.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// The setting's value, and the source it comes from, with the global
/// config file holding what `global` returns for it instead of its own
/// value: setup's write, or teardown's unset. Sources are checked in
/// precedence order: the environment, then every global config file,
/// highest first, as the settings loader reads them. The setting is
/// global-only, so the loader ignores it in any other config file, and it
/// skips a file it cannot parse, so these are skipped here too.
fn effective(global: impl Fn(&std::path::Path) -> Option<bool>) -> Result<Option<(String, bool)>> {
    if let Some(value) = env_value() {
        return Ok(Some((format!("the {ENV} environment variable"), value)));
    }
    let global_path = crate::config::global_config_path();
    for path in crate::config::ALL_TOML_CONFIG_FILES.iter() {
        if !crate::config::is_global_config(path) {
            continue;
        }
        let value = if *path == global_path {
            global(path)
        } else {
            match Settings::parse_settings_file(path) {
                Ok(settings) => settings.nix.system_store,
                Err(err) => {
                    warn!(
                        "ignoring the settings in {}, which cannot be read: {err}",
                        crate::file::display_path(path)
                    );
                    None
                }
            }
        };
        if let Some(value) = value {
            return Ok(Some((crate::file::display_path(path), value)));
        }
    }
    Ok(None)
}

/// Warn if a source above the global config keeps the store unused once
/// the global config turns it on.
fn warn_if_turned_off() -> Result<()> {
    if let Some((source, false)) = effective(|_| Some(true))? {
        warn!(
            "{source} turns {SETTING} off, overriding {}, so mise does not use the store yet",
            crate::config::global_config_path().display()
        );
    }
    Ok(())
}

/// Setup and teardown each hold this lock from their first look at the
/// store until they finish, so neither can check the store or the setting
/// while the other is changing them.
fn lifecycle_lock() -> Result<std::fs::File> {
    let dir = crate::dirs::STATE.join("nix");
    crate::file::create_dir_all(&dir)?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("system-store.lock"))?;
    match file.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            info!("waiting for another `mise nix store` setup or teardown to finish");
            file.lock()?;
        }
        Err(std::fs::TryLockError::Error(err)) => return Err(err.into()),
    }
    Ok(file)
}

fn print_plan(plan: &Plan, what: &str) {
    println!("To {what}, mise will run these commands as root:");
    for (number, step) in plan.steps.iter().enumerate() {
        let number = number + 1;
        if step.done {
            println!("  {number}. {} (done)", step.summary);
        } else {
            println!("  {number}. {}", step.summary);
            println!("     sudo {}", step.command);
        }
    }
    for note in &plan.notes {
        println!("Note: {note}");
    }
}

fn confirm(question: &str, command: &str) -> Result<()> {
    if !Settings::get().yes && !prompt::confirm_destructive(question, command)? {
        bail!("cancelled. Nothing was changed");
    }
    Ok(())
}

fn run(plan: &Plan) -> Result<()> {
    plan.run(&mut Sudo).map_err(|err| {
        jdx_err::err!("{err}. Steps before it are done. Run the command again to continue")
    })
}
