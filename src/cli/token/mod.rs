mod forgejo;
pub(super) mod git_credential;
pub(crate) mod github;
mod gitlab;

/// Show which Git provider token mise uses
///
/// Shows the token mise would send to a GitHub, GitLab, or Forgejo host and
/// where it came from, to debug authentication.
/// See https://mise.jdx.dev/dev-tools/github-tokens.html
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
pub(crate) struct Token {
    #[usage(subcommand)]
    subcommand: Commands,
}

#[derive(Debug, usage_rs::Subcommands)]
enum Commands {
    Forgejo(forgejo::Forgejo),
    Github(github::Github),
    Gitlab(gitlab::Gitlab),
}

impl Token {
    pub(crate) fn run_git_credential(&self) -> Option<jdx_err::Result<()>> {
        match &self.subcommand {
            Commands::Github(cmd) => cmd.git_credential.as_deref().map(git_credential::run),
            _ => None,
        }
    }

    pub(crate) async fn run(self) -> jdx_err::Result<()> {
        match self.subcommand {
            Commands::Forgejo(cmd) => cmd.run(),
            Commands::Github(cmd) => cmd.run(),
            Commands::Gitlab(cmd) => cmd.run(),
        }
    }
}
