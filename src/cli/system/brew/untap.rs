use std::path::PathBuf;

use jdx_err::Result;

use crate::config::config_file::mise_toml::MiseToml;
use crate::config::config_file::{self, ConfigFile};
use crate::config::{ConfigPathOptions, resolve_target_config_path};
use crate::file::display_path;

/// Remove Homebrew tap URLs from `[bootstrap.brew.taps]`
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    visible_aliases = ["remove", "rm"],
    example(
        "mise bootstrap packages brew untap acme/tools",
        help = "Remove a tap entry from the global config"
    )
)]
pub(crate) struct SystemBrewUntap {
    /// Tap names, e.g. `owner/repo`
    #[usage(required = true)]
    taps: Vec<String>,

    /// Write to the local config instead of the global config
    #[usage(long, short)]
    local: bool,

    /// Show the config change without writing it
    #[usage(long, short = 'n')]
    pub(super) dry_run: bool,

    /// Write to this config file or directory
    #[usage(
        long,
        short,
        visible_alias = "file",
        value_name = "PATH",
        conflicts = "local"
    )]
    path: Option<PathBuf>,
}

impl SystemBrewUntap {
    pub(crate) fn run(self) -> Result<()> {
        let path = resolve_target_config_path(ConfigPathOptions {
            global: !self.local,
            path: self.path,
            env: None,
            cwd: None,
            prefer_toml: true,
            prevent_home_local: true,
            read_only: self.dry_run,
            ..Default::default()
        })?;
        if self.dry_run {
            for tap in &self.taps {
                miseprintln!(
                    "{}: remove [bootstrap.brew.taps].\"{}\"",
                    display_path(&path),
                    tap
                );
            }
            return Ok(());
        }
        if !path.exists() {
            info!(
                "{}: no config file found; nothing to remove",
                display_path(&path)
            );
            return Ok(());
        }
        let _lock = config_file::lock_for_edit(&path)?;
        let mut cf = MiseToml::from_file(&path)?;
        for tap in &self.taps {
            cf.remove_bootstrap_brew_tap(tap)?;
        }
        cf.save()?;
        info!(
            "{}: removed brew taps {}",
            display_path(&path),
            self.taps.join(", ")
        );
        Ok(())
    }
}
