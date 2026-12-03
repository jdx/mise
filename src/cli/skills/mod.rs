use eyre::Result;

mod ls;
mod sync;
mod upgrade;

/// List and link agent skills
///
/// An agent skill is a directory holding `SKILL.md` and whatever it references,
/// in the Agent Skills format. A tool installed with the `packslip:` backend may
/// ship one, and mise knows which version of each tool is active here, so it can
/// hand an agent the skill for exactly that version. `[skills]` in `mise.toml`
/// declares others, from GitHub repositories.
///
/// With no subcommand, lists the skills (same as `mise skills ls`).
/// See https://mise.jdx.dev/dev-tools/packslip-resources.html#skills
#[derive(Debug, usage_rs::Args)]
#[usage(alias = "skill", verbatim_doc_comment)]
pub(crate) struct Skills {
    #[usage(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, usage_rs::Subcommands)]
enum Commands {
    Ls(ls::SkillsLs),
    Sync(sync::SkillsSync),
    Upgrade(upgrade::SkillsUpgrade),
}

impl Commands {
    async fn run(self) -> Result<()> {
        match self {
            Self::Ls(cmd) => cmd.run().await,
            Self::Sync(cmd) => cmd.run().await,
            Self::Upgrade(cmd) => cmd.run().await,
        }
    }
}

impl Skills {
    pub(crate) async fn run(self) -> Result<()> {
        self.command
            .unwrap_or(Commands::Ls(ls::SkillsLs::default()))
            .run()
            .await
    }
}
