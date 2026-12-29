use jdx_err::Result;

use crate::config::config_file::{self, ConfigFile};
use crate::config::{Config, global_config_path};

/// Remove a shell alias from the global config
///
/// Edits the global config (~/.config/mise/config.toml by default). An alias
/// defined in a project's mise.toml has to be removed there.
#[derive(Debug, usage_rs::Args)]
#[usage(
    visible_aliases = ["rm", "remove", "delete", "del"],
    example(r###"mise shell-alias unset ll"###, help = "Remove ll from the global config"),
    verbatim_doc_comment
)]
pub(super) struct ShellAliasUnset {
    /// The alias to remove
    #[usage(name = "shell_alias")]
    pub alias: String,
}

impl ShellAliasUnset {
    pub(super) async fn run(self) -> Result<()> {
        let config = Config::get().await?;
        let _lock = config_file::lock_for_edit(&global_config_path())?;
        let mut global_config = config.global_config()?;
        global_config.remove_shell_alias(&self.alias)?;
        global_config.save()
    }
}
