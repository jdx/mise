use std::sync::Arc;
use std::time::Duration;

use jdx_err::Result;
use log::LevelFilter;

use crate::config::Config;
use crate::{dirs, env, file};

mod activate;
mod envrc;
mod exec;

const DAILY: Duration = Duration::from_secs(24 * 60 * 60);

/// Print `use_mise`, a direnv function that loads mise inside direnv
///
/// Running mise inside direnv is unsupported. To move a project from direnv to mise,
/// see https://mise.jdx.dev/direnv.html.
#[derive(Debug, usage_rs::Args)]
#[usage(hide = true, verbatim_doc_comment)]
pub(crate) struct Direnv {
    #[usage(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, usage_rs::Subcommands)]
enum Commands {
    Activate(activate::DirenvActivate),
    Envrc(envrc::Envrc),
    Exec(exec::DirenvExec),
}

impl Commands {
    pub(crate) async fn run(self, config: &Arc<Config>) -> Result<()> {
        match self {
            Self::Activate(cmd) => {
                warn_deprecated();
                cmd.run().await
            }
            Self::Envrc(cmd) => {
                warn_deprecated_daily();
                cmd.run(config).await
            }
            Self::Exec(cmd) => {
                warn_deprecated_daily();
                cmd.run(config).await
            }
        }
    }
}

fn warn_deprecated() {
    deprecated_at!(
        "2026.10.4",
        "2027.10.4",
        "cli.direnv",
        "`mise direnv` and the `use mise` direnv integration are deprecated. Use `mise activate`, and move .envrc settings into mise.toml `[env]` (see https://mise.jdx.dev/direnv.html)."
    );
}

/// [`warn_deprecated`] for the commands direnv runs each time it loads an
/// `.envrc` with `use mise`, at most once a day so that it does not print on
/// every directory change. They have to warn too: whoever set up the
/// integration has no reason to run `mise direnv activate` again, so this is
/// the only notice they get before it is removed.
fn warn_deprecated_daily() {
    let warned = dirs::STATE.join("direnv-deprecation-warned");
    if file::modified_duration(&warned).is_ok_and(|age| age < DAILY) {
        return;
    }
    warn_deprecated();
    // A load that hides warnings, such as one with `MISE_QUIET`, showed nothing,
    // so it must not silence the next one that would.
    if env::term_log_level() < LevelFilter::Warn {
        return;
    }
    if let Err(err) = file::touch_file(&warned) {
        debug!("failed to touch {}: {err:#}", warned.display());
    }
}

impl Direnv {
    pub(crate) async fn run(self) -> Result<()> {
        let config = Config::get().await?;
        let cmd = self
            .command
            .unwrap_or(Commands::Activate(activate::DirenvActivate {}));
        cmd.run(&config).await
    }
}
