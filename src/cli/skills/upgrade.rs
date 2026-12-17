use eyre::{Result, bail};

use crate::config::Config;
use crate::install_before::resolve_cli_minimum_release_age;
use crate::skills::SkillsScope;

/// Move declared skills to the newest commit their `ref` or `version` names
///
/// Re-resolves the release `version`, branch, tag or default branch of each
/// `[skills]` entry, fetches the new commit, and records it in `mise.lock`. A
/// `ref` that is a full commit SHA never moves. `minimum_release_age` holds back
/// new releases and new commits of a branch. `mise upgrade` without a tool
/// argument does the same for every skill. Skills that tools ship move with
/// their tools.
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

    /// Move each `version` to the newest release first, keeping its precision
    ///
    /// Like `mise upgrade --bump` for tools: `"2.12"` becomes `"2.17"` and the
    /// new release is fetched. Writes the config file that declares the skill.
    #[usage(long, short)]
    bump: bool,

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
        let mut config = Config::get().await?;
        let scope = if self.global {
            SkillsScope::Global
        } else {
            SkillsScope::Active
        };
        let cutoff = resolve_cli_minimum_release_age(self.minimum_release_age.as_deref())?;
        let mut failed = vec![];
        if self.bump {
            let bumped =
                crate::skills::bump_declared(&config, scope, &self.names, cutoff, self.dry_run)
                    .await?;
            failed = bumped.unchecked;
            if !bumped.bumps.is_empty() && !self.dry_run {
                config = Config::reset().await?;
            }
        }
        let mut upgrade =
            crate::skills::upgrade_declared(&config, scope, &self.names, cutoff, self.dry_run)
                .await?;
        failed.append(&mut upgrade.failed);
        upgrade.failed = failed;
        if upgrade.declared == 0 {
            miseprintln!("no skills declared in [skills]");
        } else if upgrade.upgraded == 0 && upgrade.failed.is_empty() {
            info!("declared skills are up to date");
        }
        if upgrade.upgraded > 0 && !self.dry_run {
            crate::skills::sync_upgraded_skills(&config, &upgrade).await;
        }
        if !upgrade.failed.is_empty() {
            bail!("could not upgrade skills: {}", upgrade.failed.join(", "));
        }
        Ok(())
    }
}
