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
        let plan = system::plan(Action::Setup)?;
        let enable = !Settings::get().nix.system_store;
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
        println!("{status}. mise uses it for Nix packages ({SETTING} = true)");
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
        let plan = system::plan(Action::Teardown)?;
        let disable = Settings::get().nix.system_store;
        if plan.is_done() && !disable {
            println!("Nothing to remove");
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
