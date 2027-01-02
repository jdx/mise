//! `mise bootstrap plan` and `mise bootstrap unapply`: resource-level changes
//! that applying, or removing, the bootstrap sections would make.

use std::ffi::OsString;
use std::process::Command;

use jdx_err::{Result, bail};

use super::bootstrap_hooks_enabled;
use super::source::global_option_takes_value;

use crate::config::{self, Config};
use crate::path::PathExt;
use crate::system;
use crate::system::history::OperationScope;
use crate::ui::prompt::Confirmation;
use crate::ui::table::MiseTable;

/// Show what applying bootstrap resources would change
///
/// Covers the hostname and timezone, accounts, packages, files and
/// directories, system and user services, the firewall, Compose projects, Git
/// repositories, and macOS Spotlight indexing, in dependency order. Hooks are
/// listed with the action `run`, since a command cannot be diffed; they do not
/// count as changes for `--detailed-exitcode`. The `on_change` commands of
/// files and directories are listed the same way while they are due, and do
/// count. Dotfiles, shell activation, macOS defaults, LaunchAgents and
/// LaunchDaemons, systemd user units, the login shell, tools, and the
/// `bootstrap` task are not planned; preview the whole run with
/// `mise bootstrap --dry-run`.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example("mise bootstrap plan", help = "Show the planned changes"),
    example("mise bootstrap plan --json", help = "Print the plan as JSON"),
    example(
        "mise bootstrap plan --detailed-exitcode",
        help = "Exit with status 2 if anything would change"
    )
)]
pub(super) struct BootstrapPlan {
    /// Output a stable machine-readable plan in JSON format
    #[usage(long, short = 'J')]
    json: bool,

    /// Exit 0 if nothing would change, 2 if something would, 1 on errors or unknown state
    ///
    /// A resource's state is unknown when mise cannot reach its declared state
    /// on its own, for example a package whose manager is not available on this
    /// machine or cannot install the pinned version, or a service whose unit
    /// does not exist.
    #[usage(long)]
    detailed_exitcode: bool,

    /// Prompt securely for missing bootstrap secret inputs
    #[usage(long)]
    prompt_secrets: bool,

    /// Never ask for a sudo password; report state only root can read as unknown
    ///
    /// Files, directories, and the firewall that only root can inspect show
    /// `unknown (needs sudo)` instead, unless mise runs as root or `sudo -n`
    /// already works (a NOPASSWD rule or cached credentials).
    /// `mise bootstrap remote status` plans hosts this way.
    #[usage(long)]
    unprivileged: bool,
}

/// Remove what a config environment's bootstrap sections created
///
/// Removes the files, directories, user services, systemd user units, and
/// dotfile entries and edits that the named environments declare. Each named
/// environment's config is loaded for this command even when `-E` or
/// `MISE_ENV` does not select it.
///
/// mise plans the removal from the current config, not from a record of past
/// runs, so keep the environment's config files until cleanup is done. Anything
/// another selected config still declares is kept, and so is anything changed
/// since it was applied unless you pass `--force`. A directory is removed only
/// if it is empty afterward. Dotfile sources and config entries are left in
/// place.
///
/// It asks before removing anything unless `--yes`, `MISE_YES`, or the `yes`
/// setting is set, and fails when there is no terminal to ask. mise turns on
/// the `yes` setting when `CI` is set and not empty, `0`, `no` or `false`.
///
/// Packages, repositories, and Compose projects are not removed; the output
/// says how to clean them up. Accounts, system services, the firewall, and
/// other sections are left alone.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example(
        "mise bootstrap unapply ssh --dry-run",
        help = "Preview what removing the `ssh` environment's resources would do"
    ),
    example(
        "mise bootstrap unapply ssh",
        help = "Remove them after a confirmation prompt"
    ),
    example(
        "mise bootstrap unapply ssh gpg --yes",
        help = "Remove the resources of two environments without a prompt"
    )
)]
pub(super) struct BootstrapUnapply {
    /// Config environments whose resources should be removed
    #[usage(value_name = "ENV", required = true)]
    environment: Vec<String>,

    /// Remove targets that changed since they were applied
    #[usage(long, short)]
    force: bool,

    /// Show what would be removed without removing anything
    #[usage(long, short = 'n')]
    pub(super) dry_run: bool,

    /// Skip the confirmation prompt
    #[usage(long, short)]
    yes: bool,

    /// Prompt securely for missing bootstrap secret inputs
    #[usage(long)]
    prompt_secrets: bool,
}

/// Re-run this invocation with `environments` selected, preserving every other
/// argument so options such as `--cd` and `--log-level` still apply.
fn unapply_child_args(environments: &str, args: &[String]) -> Vec<OsString> {
    let mut forwarded = vec![OsString::from("--env"), OsString::from(environments)];
    let mut args = args.iter().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            // The selection is replaced, and `--cd` already took effect in this
            // process: the child inherits that directory, and a relative path
            // would resolve a second time from it.
            "--env" | "-E" | "--profile" | "-P" | "--cd" | "-C" => {
                args.next();
            }
            _ if arg.starts_with("--env=")
                || arg.starts_with("--profile=")
                || arg.starts_with("--cd=")
                || (arg.starts_with("-E") || arg.starts_with("-P") || arg.starts_with("-C"))
                    && arg.len() > 2 => {}
            _ => {
                forwarded.push(arg.into());
                if global_option_takes_value(arg)
                    && let Some(value) = args.next()
                {
                    forwarded.push(value.into());
                }
            }
        }
    }
    forwarded
}

impl BootstrapPlan {
    pub(super) async fn run(self) -> Result<()> {
        mise_util::output::ignore_closed_if(self.detailed_exitcode);
        if self.unprivileged {
            crate::ui::sudo::set_inspection_without_prompt(true);
        }
        let folders = super::conf_d::prepare(true, false, config::Settings::get().yes).await?;
        let config = Config::get().await?;
        system::repeat::check(&*config)?;
        let secrets = system::secrets::resolve(&config, self.prompt_secrets)?;
        let mut plan = system::resources::plan(
            &config,
            &secrets,
            system::resources::PlanParts {
                firewall: true,
                host: true,
                windows_environment: true,
                compose: true,
                on_change: bootstrap_hooks_enabled(),
                plugin_services: true,
            },
            system::managed_files::PlannedPrincipals::MustExist,
        )
        .await?;
        system::resources::add_repos_and_hooks(&mut plan, &config, bootstrap_hooks_enabled())
            .await?;
        let output = plan.output()?;
        if self.json {
            if let Some(folders) = folders {
                let mut json = serde_json::to_value(&output)?;
                json["conf_d"] = serde_json::to_value(&folders.selected)?;
                miseprintln!("{}", serde_json::to_string_pretty(&json)?);
            } else {
                miseprintln!("{}", serde_json::to_string_pretty(&output)?);
            }
        } else if output.resources.is_empty() {
            info!("nothing configured for bootstrap planning");
        } else {
            let mut table = MiseTable::new(
                false,
                &[
                    "Action", "Resource", "Phase", "Current", "Desired", "Config",
                ],
            );
            for resource in &output.resources {
                table.add_row(vec![
                    resource.action_label(),
                    resource.id.to_string(),
                    resource
                        .phase
                        .map(|phase| phase.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    resource.current.clone(),
                    resource.desired.clone(),
                    resource
                        .origin
                        .as_ref()
                        .map(|origin| origin.config.display_user())
                        .unwrap_or_default(),
                ]);
            }
            table.print()?;
            miseprintln!(
                "Plan: {} create, {} update, {} unchanged, {} remove, {} run, {} unknown",
                output.summary.create,
                output.summary.update,
                output.summary.unchanged,
                output.summary.remove,
                output.summary.run,
                output.summary.unknown,
            );
        }
        if self.detailed_exitcode {
            if output.summary.has_unknown() {
                bail!("bootstrap plan contains resources with unknown state");
            }
            if output.has_changes() {
                return Err(crate::request_exit(2));
            }
        }
        Ok(())
    }
}

impl BootstrapUnapply {
    pub(super) async fn run(self) -> Result<()> {
        if let Some(status) = self.run_with_environments_selected()? {
            if !status.success() {
                bail!("bootstrap unapply failed with {status}");
            }
            return Ok(());
        }
        OperationScope::wrap("bootstrap unapply", self.dry_run, self.run_inner()).await
    }

    /// Re-run this command with the requested environments selected.
    ///
    /// Their config files are only loaded when they are part of the selection,
    /// and the rest of the selection has to stay in place so a resource another
    /// module still declares is visible. Returns `None` once nothing is missing.
    fn run_with_environments_selected(&self) -> Result<Option<std::process::ExitStatus>> {
        let selected = &*crate::env::MISE_ENV;
        if self
            .environment
            .iter()
            .all(|environment| selected.contains(environment))
        {
            return Ok(None);
        }
        let mut environments = selected.clone();
        for environment in &self.environment {
            if !environments.contains(environment) {
                environments.push(environment.clone());
            }
        }
        let mut command = Command::new(std::env::current_exe()?);
        command.args(unapply_child_args(
            &environments.join(","),
            &crate::env::ARGS.read().unwrap(),
        ));
        // The directory has already been entered, by `--cd` or by this variable.
        // The child inherits it, and a relative value would be applied a second
        // time, landing one level deeper or failing outright.
        command.env_remove("MISE_CD");
        Ok(Some(command.status()?))
    }

    async fn run_inner(self) -> Result<()> {
        let config = Config::get().await?;
        let secrets = system::secrets::resolve(&config, self.prompt_secrets)?;
        let opts = system::unapply::UnapplyOpts {
            dry_run: self.dry_run,
            force: self.force,
            verbose: config::Settings::get().verbose,
        };
        let unapply = system::unapply::plan(&config, &self.environment, &secrets, &opts).await?;
        for skip in &unapply.skipped {
            warn!("{} {}: keeping it, {}", skip.kind, skip.name, skip.reason);
        }
        for uncovered in &unapply.uncovered {
            info!(
                "{} declaration(s) in [{}] are not removed by unapply: {}",
                uncovered.count, uncovered.section, uncovered.command
            );
        }
        if unapply.is_empty() {
            unapply.release(self.dry_run)?;
            info!("nothing to remove for {}", self.environment.join(", "));
            return Ok(());
        }
        let mut table = MiseTable::new(false, &["Action", "Resource"]);
        for removal in &unapply.removals {
            table.add_row(vec![
                "remove".to_string(),
                format!("{}:{}", removal.kind, removal.name),
            ]);
        }
        table.print()?;
        // The global `--yes`, `MISE_YES`, and the `yes` setting answer this
        // question as much as the subcommand flag does.
        if !self.dry_run && !self.yes && !config::Settings::get().yes {
            let message = format!(
                "bootstrap: remove {} resource(s) contributed by {}?",
                unapply.removals.len(),
                self.environment.join(", ")
            );
            // Defaults to no: this removes resources, so neither an unanswered
            // prompt nor one nobody saw may be read as consent.
            match crate::ui::prompt::confirm_with_default(message, false)? {
                Confirmation::Yes => {}
                Confirmation::No | Confirmation::Unanswered => {
                    info!("bootstrap unapply: skipped");
                    return Ok(());
                }
                Confirmation::Unavailable => bail!(
                    "mise bootstrap unapply requires confirmation but there was nobody to ask; pass --yes to remove non-interactively"
                ),
            }
        }
        system::unapply::execute(&config, &unapply, &secrets, &opts).await
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::unapply_child_args;

    #[test]
    fn unapply_reexec_replaces_the_selection_and_keeps_other_arguments() {
        let args = [
            "mise",
            "--log-level",
            "debug",
            "-E",
            "gpg",
            "bootstrap",
            "unapply",
            "ssh",
            "--yes",
        ]
        .map(String::from);
        assert_eq!(
            unapply_child_args("gpg,ssh", &args),
            [
                "--env",
                "gpg,ssh",
                "--log-level",
                "debug",
                "bootstrap",
                "unapply",
                "ssh",
                "--yes"
            ]
            .map(OsString::from)
        );
    }

    #[test]
    fn unapply_reexec_drops_a_directory_this_process_already_entered() {
        // `--cd` took effect before the re-invocation, so the child inherits
        // that directory; forwarding a relative path would resolve it again.
        for directory in [
            vec!["--cd", "sub"],
            vec!["--cd=sub"],
            vec!["-C", "sub"],
            vec!["-Csub"],
        ] {
            let mut args = vec!["mise".to_string()];
            args.extend(directory.iter().map(|arg| arg.to_string()));
            args.extend(["bootstrap", "unapply", "ssh"].map(String::from));
            assert_eq!(
                unapply_child_args("ssh", &args),
                ["--env", "ssh", "bootstrap", "unapply", "ssh"].map(OsString::from)
            );
        }
    }

    #[test]
    fn unapply_reexec_removes_every_selection_spelling() {
        for selection in [
            vec!["--env", "work"],
            vec!["--env=work"],
            vec!["-E", "work"],
            vec!["-Ework"],
            vec!["--profile", "work"],
            vec!["--profile=work"],
            vec!["-P", "work"],
            vec!["-Pwork"],
        ] {
            let mut args = vec!["mise".to_string()];
            args.extend(selection.iter().map(|arg| arg.to_string()));
            args.extend(["bootstrap", "unapply", "ssh"].map(String::from));
            assert_eq!(
                unapply_child_args("work,ssh", &args),
                ["--env", "work,ssh", "bootstrap", "unapply", "ssh"].map(OsString::from)
            );
        }
    }
}
