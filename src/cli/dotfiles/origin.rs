use eyre::{Result, bail};

use crate::system::history::sync::SyncMode;
use crate::system::history::sync::origin;

/// Show, connect, or disconnect the origin repository
///
/// The origin is a Git repository that shares the history of your tracked
/// files with your other machines. With no subcommand, prints the connected
/// URL, its branch, the config file that declares it, and the sync mode (the
/// `history.sync` setting). `--remove` disconnects; local checkpoints and
/// fetched history stay.
///
/// See https://mise.jdx.dev/dotfiles/sync.html
#[derive(Debug, usage_rs::Args)]
#[usage(
    example("mise dot origin", help = "Show the connected repository"),
    example(
        "mise dot origin set git@github.com:you/dotfiles.git",
        help = "Connect a repository"
    ),
    example("mise dot origin --remove", help = "Disconnect the repository")
)]
pub(crate) struct DotfilesOrigin {
    #[usage(subcommand)]
    command: Option<DotfilesOriginCommands>,

    /// Disconnect the origin by removing `[history.origin]`; local checkpoints and
    /// fetched history stay
    #[usage(long, effect = "destructive")]
    remove: bool,
}

#[derive(Debug, usage_rs::Subcommands)]
enum DotfilesOriginCommands {
    Set(DotfilesOriginSet),
}

/// Connect an origin repository
///
/// `OWNER/REPO` is short for `https://github.com/OWNER/REPO.git`, as in
/// `mise bootstrap --adopt`. Git URLs and local paths work too. If `OWNER/REPO`
/// also exists as a local path, mise refuses to guess: write `./OWNER/REPO` for
/// the path, or the full URL for GitHub. A relative local path is saved as an
/// absolute one, so later syncs find it from any directory.
///
/// Use a private repository: every saved checkpoint is shared, including those
/// saved before you connect. mise prints the sync mode and the tracked files,
/// then connects and runs the first sync: it fetches in every mode, and pushes
/// your saved checkpoints unless the mode is `fetch-only`. It never replaces a repository
/// that has unrelated history, and it refuses to push older plaintext versions
/// of files you now encrypt. The connection is written to `[history.origin]` in
/// `config.local.toml` next to your global config, so it stays on this machine.
///
/// The origin holds tracked-file history, not a checkout of your global config:
/// connect a repository of its own, or a separate branch (`--branch`) of the one
/// you adopt as global config with `mise bootstrap --adopt`.
#[derive(Debug, usage_rs::Args)]
#[usage(
    example(
        "mise dot origin set https://github.com/you/dotfiles.git",
        help = "Connect and choose a sync mode at the prompt"
    ),
    example(
        "mise dot origin set you/dotfiles --sync fetch-only",
        help = "Name a GitHub repository by `OWNER/REPO`"
    ),
    example(
        "mise dot origin set git@github.com:you/dotfiles.git --sync manual",
        help = "Connect, then sync only when you run `mise dot sync`"
    )
)]
pub(crate) struct DotfilesOriginSet {
    /// The repository: a Git URL, a local path, or `OWNER/REPO` on GitHub (use a
    /// private repository)
    #[usage(value_name = "GIT_URL|OWNER/REPO")]
    url: String,

    /// The branch to sync (default: the repository's default branch)
    ///
    /// Reconnecting a repository this machine already follows keeps that
    /// connection's branch. A repository with no branches gets `main`, which the
    /// first push creates.
    #[usage(long, value_name = "BRANCH")]
    branch: Option<String>,

    /// How to sync with the repository: sync, fetch-only, or manual
    ///
    /// `sync` pushes saved checkpoints and applies incoming changes
    /// automatically. `fetch-only` fetches automatically and never pushes.
    /// `manual` makes no network calls after the first sync that connecting
    /// runs: `mise dot sync` pushes and fetches, and `mise dot pull` applies,
    /// only when you run them; local history is still saved automatically.
    /// mise writes a mode you choose here or at the prompt to the
    /// `history.sync` setting in the file that holds the connection, even
    /// when another config file already sets it. When omitted, mise prompts;
    /// with `--yes`, it uses the `history.sync` setting and writes nothing,
    /// so the mode keeps following that setting.
    #[usage(long, value_name = "MODE")]
    sync: Option<String>,

    /// Skip the sync mode prompt and use the `history.sync` setting
    #[usage(long, short)]
    yes: bool,
}

impl DotfilesOrigin {
    pub(crate) async fn run(self) -> Result<()> {
        match self.command {
            Some(DotfilesOriginCommands::Set(cmd)) => cmd.run().await,
            None if self.remove => origin::remove(),
            None => {
                match crate::system::history::config::origin()? {
                    Some((path, origin)) => {
                        miseprintln!(
                            "{} (branch {}) declared in {}; mode {}",
                            origin.url,
                            origin.branch,
                            crate::file::display_path(&path),
                            SyncMode::current()?.as_str()
                        );
                    }
                    None => miseprintln!(
                        "no setup repository is connected; `mise dot origin set <url>` connects one"
                    ),
                }
                Ok(())
            }
        }
    }
}

impl DotfilesOriginSet {
    async fn run(self) -> Result<()> {
        if !crate::config::Settings::get().history.enabled {
            bail!("history is disabled (history.enabled = false)");
        }
        // before the prompt, so a value that names nothing fails without one
        let expanded = crate::github_relay::expand_repository(&self.url)?;
        let url = absolute_local_path(&expanded)?;
        let typed_path = (url != expanded).then_some(expanded);
        // only `--yes` without `--sync` takes the mode from the settings;
        // a mode named here or answered at the prompt is this connection's
        let mut mode_chosen = true;
        let mode = match self.sync.as_deref() {
            Some(mode) => SyncMode::parse(mode)?,
            None if self.yes || crate::config::Settings::get().yes => {
                mode_chosen = false;
                SyncMode::current()?
            }
            None => match crate::ui::prompt::confirm_with_default(
                "Automatically publish saved edits AND apply incoming changes to live files? Choose no for manual sharing; local autosave continues in either mode.",
                false,
            )? {
                crate::ui::prompt::Confirmation::Yes => SyncMode::Sync,
                crate::ui::prompt::Confirmation::No => SyncMode::Manual,
                crate::ui::prompt::Confirmation::Unanswered => {
                    bail!(
                        "not connected: stdin ended before an answer; choose --sync manual, --sync sync, or --sync fetch-only"
                    );
                }
                crate::ui::prompt::Confirmation::Unavailable => {
                    bail!(
                        "not connected: choose --sync manual, --sync sync, or --sync fetch-only to connect without a mode prompt"
                    );
                }
            },
        };
        let (store, tracked, _) = super::history::open().await?;
        if let Some(reason) = store.unavailable() {
            bail!("cannot connect a setup repository: {reason}");
        }
        origin::set(
            &store,
            &tracked,
            &origin::SetOptions {
                url,
                typed_path,
                branch: self.branch.clone(),
                mode,
                mode_chosen,
            },
        )
        .await
    }
}

/// Each sync runs git from whatever directory mise is in, so a relative path
/// to a local repository is saved as an absolute one.
fn absolute_local_path(url: &str) -> Result<String> {
    let path = std::path::Path::new(url);
    // to git, a `:` before the first `/` makes it a URL or `host:path`
    let remote = url
        .split('/')
        .next()
        .is_some_and(|first| first.contains(':'));
    if remote || path.is_absolute() || !path.exists() {
        return Ok(url.to_string());
    }
    std::path::absolute(path)?
        .into_os_string()
        .into_string()
        .map_err(|path| eyre::eyre!("the repository path is not valid UTF-8: {path:?}"))
}
