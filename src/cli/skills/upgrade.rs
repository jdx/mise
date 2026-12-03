use eyre::{Result, bail};

use crate::config::{Config, Settings};
use crate::install_before::resolve_cli_minimum_release_age;
use crate::skills::SkillsScope;

/// Move declared skills to the newest commit their `ref` names
///
/// Re-resolves the branch, tag or default branch of each `[skills]` entry,
/// fetches the new commit, and records it in `mise.lock`. A `ref` that is a full
/// commit SHA never moves. `minimum_release_age` holds back new commits of a
/// branch. `mise upgrade` without a tool argument does the same for every skill.
/// Skills that tools ship move with their tools.
///
/// See https://mise.jdx.dev/dev-tools/packslip-resources.html#declared-skills
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
pub(super) struct SkillsUpgrade {
    /// Skills to upgrade, by their names in `[skills]`; all of them when omitted
    #[usage(value_name = "NAME")]
    names: Vec<String>,

    /// Only upgrade the skills of the global config
    #[usage(long, short)]
    global: bool,

    /// Show what would change without changing anything
    #[usage(long, short = 'n')]
    dry_run: bool,

    /// Only move to commits made before this date or older than this duration
    ///
    /// Overrides the `minimum_release_age` setting. Supports absolute dates such
    /// as "2024-06-01" and relative durations such as "90d".
    #[usage(long)]
    minimum_release_age: Option<String>,
}

impl SkillsUpgrade {
    pub(super) async fn run(self) -> Result<()> {
        let config = Config::get().await?;
        let scope = if self.global {
            SkillsScope::Global
        } else {
            SkillsScope::Active
        };
        let upgrade = crate::skills::upgrade_declared(
            &config,
            scope,
            &self.names,
            resolve_cli_minimum_release_age(self.minimum_release_age.as_deref())?,
            self.dry_run,
        )
        .await?;
        if upgrade.declared == 0 {
            miseprintln!("no skills declared in [skills]");
        } else if upgrade.upgraded == 0 && upgrade.failed.is_empty() {
            info!("declared skills are up to date");
        }
        if upgrade.upgraded > 0 && !self.dry_run {
            crate::skills::auto_sync_skills(&config).await;
            if !Settings::get().skills.auto_sync {
                info!("run `mise skills sync` to link the upgraded skills");
            }
        }
        if !upgrade.failed.is_empty() {
            bail!("could not upgrade skills: {}", upgrade.failed.join(", "));
        }
        Ok(())
    }
}
