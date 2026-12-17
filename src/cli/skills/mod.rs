use eyre::Result;

mod add;
mod agents_md;
mod ls;
mod remove;
mod sync;
mod upgrade;

/// Add, remove, list and link agent skills
///
/// An agent skill is a directory holding `SKILL.md` and whatever it references,
/// in the Agent Skills format. A tool installed with the `packslip:` backend may
/// ship one, and mise knows which version of each tool is active here, so it can
/// hand an agent the skill for exactly that version. `[skills]` in `mise.toml`
/// declares others, from GitHub repositories. mise also provides one of its own,
/// named `mise`, that describes the version that is running; see
/// https://mise.jdx.dev/agents.html#mise-skill
///
/// `mise skills add` writes such an entry from a GitHub URL, and
/// `mise skills remove` takes it out again.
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
    Add(add::SkillsAdd),
    Ls(ls::SkillsLs),
    Remove(remove::SkillsRemove),
    Sync(sync::SkillsSync),
    Upgrade(upgrade::SkillsUpgrade),
}

impl Commands {
    async fn run(self) -> Result<()> {
        match self {
            Self::Add(cmd) => cmd.run().await,
            Self::Ls(cmd) => cmd.run().await,
            Self::Remove(cmd) => cmd.run().await,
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
