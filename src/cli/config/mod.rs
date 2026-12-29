use crate::config::{
    ConfigPathOptions, override_config_path, resolve_target_config_path, system_config_path,
    top_toml_config,
};
use jdx_err::Result;
use std::path::{Path, PathBuf};

mod explain;
mod get;
mod keys;
mod ls;
mod set;
mod unset;

/// Manage config files
///
/// With no subcommand, lists the config files mise loads, from lowest to highest
/// precedence, like `mise config ls`; the flags below apply to that listing.
#[derive(Debug, usage_rs::Args)]
#[usage(visible_alias = "cfg", alias = "toml")]
pub(crate) struct Config {
    #[usage(subcommand)]
    command: Option<Commands>,

    #[usage(flatten)]
    pub ls: ls::ConfigLs,
}

#[derive(Debug, usage_rs::Subcommands)]
enum Commands {
    Explain(explain::ConfigExplain),
    Get(get::ConfigGet),
    #[usage(visible_alias = "list")]
    Ls(ls::ConfigLs),
    Set(set::ConfigSet),
    Unset(unset::ConfigUnset),
}

impl Commands {
    pub(crate) async fn run(self) -> Result<()> {
        match self {
            Self::Explain(cmd) => cmd.run(),
            Self::Get(cmd) => cmd.run(),
            Self::Ls(cmd) => cmd.run().await,
            Self::Set(cmd) => cmd.run(),
            Self::Unset(cmd) => cmd.run(),
        }
    }
}

impl Config {
    /// Whether this only reads a named file, so it must work when the settings that file sets
    /// would fail to load: `config explain --file` describes a broken file rather than refusing.
    /// `dir` is the directory `--cd` selects, which a relative `--file` is in.
    pub(crate) fn is_file_only(&self, dir: Option<&std::path::Path>) -> bool {
        matches!(&self.command, Some(Commands::Explain(cmd)) if cmd.reads_named_file(dir))
    }

    /// The key and value given on the command line.
    pub(crate) fn stored_values(&self) -> Vec<(&str, &str)> {
        match &self.command {
            Some(Commands::Set(cmd)) => super::stored_value(&cmd.key, cmd.value.as_deref())
                .into_iter()
                .collect(),
            _ => vec![],
        }
    }

    pub(crate) async fn run(self) -> Result<()> {
        let cmd = self.command.unwrap_or(Commands::Ls(self.ls));

        cmd.run().await
    }
}

/// The TOML file `config get`, `config set` and `config unset` act on.
///
/// Only an explicitly named target goes through the shared resolver — the default is a
/// different rule (the top TOML config of the loaded set, not the nearest writable one).
fn target_file(
    file: Option<PathBuf>,
    global: bool,
    system: bool,
    override_file: bool,
    read_only: bool,
) -> Result<Option<PathBuf>> {
    Ok(match file {
        Some(path) => Some(resolve_target_config_path(ConfigPathOptions {
            path: Some(path),
            prefer_toml: true,
            read_only,
            ..Default::default()
        })?),
        None if override_file => Some(override_config_path(None)?),
        None if global => Some(resolve_target_config_path(ConfigPathOptions {
            global: true,
            prefer_toml: true,
            ..Default::default()
        })?),
        None if system => Some(system_config_path()),
        None => top_toml_config(),
    })
}

/// The text of the config file a config command reads, held to the same size limit as loading
/// it. A regular file is read as loading reads it. Anything else, which only `--file` names,
/// such as `/dev/stdin` or a process substitution, is read up to the limit and refused beyond it.
fn read_target(file: &Path) -> Result<String> {
    if file.metadata().is_ok_and(|m| m.is_file()) {
        return crate::file::read_config_to_string(file);
    }
    crate::file::read_config_from(file, std::fs::File::open(file)?)
}
