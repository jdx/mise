use crate::config::Settings;
use crate::ui::prompt;
use eyre::{Result, bail};
use mise_pkg_store::system::{self, Action, Plan, Sudo};

const SETTING: &str = "nix.system_store";

/// [experimental] Set up a /nix/store of your own, with no relocation
///
/// mise keeps Nix packages in its own private store by default and needs no
/// root. With a /nix/store that you own, packages stay at their original
/// paths, so macOS development shells run without copying or re-signing
/// their inputs. Setup prints each root command, asks, then runs it through
/// sudo. Steps that are already done are skipped, so after an interruption,
/// a reboot or a macOS update, run it again to finish. It refuses a /nix that
/// belongs to a Nix installation or to someone else.
///
/// On Linux it creates /nix and /nix/store. On macOS it adds a hidden,
/// case-sensitive APFS volume mounted at /nix through /etc/synthetic.conf and
/// /etc/fstab. Last, it sets nix.system_store = true in your global config.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
pub(super) struct Setup {
    /// Print the plan without changing anything
    #[usage(long)]
    dry_run: bool,
}

impl Setup {
    pub(super) fn run(self) -> Result<()> {
        Settings::get().ensure_experimental(mise_config::experimental::NIX.what)?;
        let plan = system::plan(Action::Setup)?;
        // The global config must hold the setting, whatever the environment
        // or other files say right now.
        let enable = stored()? != Some(true);
        if plan.is_done() && !enable {
            println!("{}", system::status());
            return Ok(());
        }
        print_plan(&plan, "set up /nix/store");
        if enable {
            println!(
                "  then: set {SETTING} = true in {}",
                crate::config::global_config_path().display()
            );
        }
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
        if enable {
            crate::cli::settings::set(SETTING, "true", false, false, false)?;
        }
        if overridden_off() {
            warn!(
                "{ENV}=false overrides {SETTING} = true in {}, so mise does not use the store yet",
                crate::config::global_config_path().display()
            );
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
    dry_run: bool,
}

impl Teardown {
    pub(super) fn run(self) -> Result<()> {
        Settings::get().ensure_experimental(mise_config::experimental::NIX.what)?;
        let plan = system::plan(Action::Teardown)?;
        let disable = stored()? == Some(true);
        // Deleting a store that another source still turns on would leave
        // every Nix command pointing at a missing store.
        if !plan.is_done() && Settings::get().nix.system_store && !disable {
            bail!(
                "{SETTING} is on, but not in {}: it comes from {}. Turn it off there first",
                crate::config::global_config_path().display(),
                if overridden_on() {
                    format!("the {ENV} environment variable")
                } else {
                    "another config file".to_string()
                }
            );
        }
        if !plan.is_done() && overridden_on() {
            bail!("{ENV} turns {SETTING} on. Unset it first");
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
        match (enabled, status.is_healthy()) {
            (true, false) => warn!(
                "{SETTING} is on but the store is not usable, so Nix commands fail. \
                 Run `mise nix store setup` to finish it, or `mise settings unset {SETTING}`"
            ),
            (false, true) => {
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
    let dotted = settings.and_then(|table| table.get(SETTING));
    Ok(nested.or(dotted).and_then(|item| item.as_bool()))
}

/// The environment variable's value, if it is set to a boolean.
fn env_value() -> Option<bool> {
    let value = std::env::var(ENV).ok()?;
    match value.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" | "" => Some(false),
        _ => None,
    }
}

fn overridden_on() -> bool {
    env_value() == Some(true)
}

fn overridden_off() -> bool {
    env_value() == Some(false)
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
        eyre::eyre!("{err}. Steps before it are done. Run the command again to continue")
    })
}
