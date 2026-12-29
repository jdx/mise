use jdx_err::Result;

use crate::args::BackendArg;
use crate::config::config_file::{self, ConfigFile};
use crate::config::{Config, global_config_path};

/// Set a backend alias or a version alias in the global config
///
/// `mise tool-alias set TOOL BACKEND` makes TOOL install from BACKEND, written as
/// `[tool_alias] TOOL = "BACKEND"`. `mise tool-alias set TOOL ALIAS VERSION` makes
/// `TOOL@ALIAS` mean VERSION, written under `[tool_alias.TOOL.versions]`. Setting the
/// backend of an entry that is a table keeps its other keys, such as description and
/// os; edit them if they no longer fit. Writes the global config
/// (~/.config/mise/config.toml by default); add aliases to a project's mise.toml to
/// share them.
#[derive(Debug, usage_rs::Args)]
#[usage(
    visible_aliases = ["add", "create"],
    example(
        r###"mise tool-alias set ripgrep aqua:BurntSushi/ripgrep"###,
        help = "Install ripgrep from its aqua backend"
    ),
    example(
        r###"mise tool-alias set node project 20"###,
        help = "Make node@project mean node@20"
    ),
    verbatim_doc_comment
)]
pub(super) struct ToolAliasSet {
    /// The tool to alias
    #[usage(value_name = "TOOL")]
    pub tool: BackendArg,
    /// The version alias to set, or the backend when VALUE is omitted
    pub alias: String,
    /// The version request the alias stands for
    pub value: Option<String>,
}

impl ToolAliasSet {
    pub(super) async fn run(self) -> Result<()> {
        let config = Config::get().await?;
        let _lock = config_file::lock_for_edit(&global_config_path())?;
        let mut global_config = config.global_config()?;
        match &self.value {
            None => global_config.set_backend_alias(&self.tool, &self.alias)?,
            Some(val) => global_config.set_alias(&self.tool, &self.alias, val)?,
        }
        global_config.save()
    }
}
