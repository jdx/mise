use crate::args::TruncateOptions;
use crate::config::tracking::Tracker;
use crate::config::{Config, Settings, is_override_config};
use crate::file::display_path;
use crate::ui::table::MiseTable;
use comfy_table::{Attribute, Cell};
use itertools::Itertools;
use jdx_err::Result;

/// List config files currently in use, from lowest to highest precedence
///
/// Later files override earlier ones. Global override files
/// (`config.override.toml`) rank above all project config and are labeled
/// `override`.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example(
        r###"mise config ls
Path                        Tools
~/.config/mise/config.toml  node, python
~/work/api/mise.toml        node, terraform"###,
        help = "List the loaded config files and the tools each one requests"
    )
)]
pub(crate) struct ConfigLs {
    #[usage(flatten)]
    truncate: TruncateOptions,

    /// Output in JSON format
    #[usage(short = 'J', long, verbatim_doc_comment)]
    pub json: bool,

    /// Do not print the table header
    #[usage(long, alias = "no-headers", verbatim_doc_comment)]
    pub no_header: bool,

    /// List every config file mise has loaded, in any project
    ///
    /// mise remembers the config files it loads so `mise prune` keeps the versions
    /// they use.
    #[usage(long, verbatim_doc_comment)]
    pub tracked_configs: bool,
}

impl ConfigLs {
    pub(crate) async fn run(self) -> Result<()> {
        if self.tracked_configs {
            self.display_tracked_configs().await?;
        } else if self.json {
            self.display_json().await?;
        } else {
            self.display().await?;
        }
        Ok(())
    }

    async fn display(&self) -> Result<()> {
        let config = Config::get().await?;
        let env_results = config.env_results().await?;
        let configs = config
            .config_files
            .values()
            .rev()
            .map(|cf| cf.as_ref())
            .collect_vec();
        // Only label tiers when an override file is loaded, so the table keeps its shape otherwise.
        let has_override = configs.iter().any(|cfg| is_override_config(cfg.get_path()));
        let mut table = if has_override {
            MiseTable::new(self.no_header, &["Path", "Tools", "Tier"])
        } else {
            MiseTable::new(self.no_header, &["Path", "Tools"])
        };
        table.truncate(self.truncate.truncate);
        for cfg in configs {
            let ts = cfg.to_tool_request_set()?;
            let tools = ts
                .list_tools()
                .into_iter()
                .map(|ba| crate::toolset::install_state::state_short(&ba.short))
                .join(", ");
            let tools = if tools.is_empty() {
                Cell::new("(none)")
                    .add_attribute(Attribute::Italic)
                    .add_attribute(Attribute::Dim)
            } else {
                Cell::new(tools).add_attribute(Attribute::Dim)
            };
            let mut row = vec![Cell::new(display_path(cfg.get_path())), tools];
            if has_override {
                row.push(if is_override_config(cfg.get_path()) {
                    Cell::new("override")
                } else {
                    Cell::new("")
                });
            }
            table.add_row(row);
        }
        let verbose = Settings::get().verbose;
        for f in &env_results.env_files {
            let description = if verbose {
                env_results
                    .env
                    .iter()
                    .filter(|(_, (_, src))| src == f)
                    .map(|(k, _)| k.as_str())
                    .join(", ")
            } else {
                String::new()
            };
            let tools = if description.is_empty() {
                Cell::new("(none)")
                    .add_attribute(Attribute::Italic)
                    .add_attribute(Attribute::Dim)
            } else {
                Cell::new(description).add_attribute(Attribute::Dim)
            };
            let mut row = vec![Cell::new(display_path(f)), tools];
            if has_override {
                row.push(Cell::new(""));
            }
            table.add_row(row);
        }
        table.print()
    }

    async fn display_json(&self) -> Result<()> {
        let config = Config::get().await?;
        let env_results = config.env_results().await?;
        let array_items: Vec<serde_json::Value> = config
            .config_files
            .values()
            .map(|cf| -> Result<serde_json::Value> {
                let tools: Vec<String> = cf
                    .to_tool_request_set()?
                    .list_tools()
                    .into_iter()
                    .map(|ba| crate::toolset::install_state::state_short(&ba.short).into_owned())
                    .collect();
                Ok(serde_json::json!({
                    "path": cf.get_path().to_string_lossy(),
                    "tools": tools,
                    "override": is_override_config(cf.get_path()),
                }))
            })
            .chain(env_results.env_files.iter().map(|f| {
                Ok(serde_json::json!({
                    "path": f.to_string_lossy(),
                    "tools": [],
                    "override": false,
                }))
            }))
            .collect::<Result<_>>()?;
        miseprintln!("{}", serde_json::to_string_pretty(&array_items)?);
        Ok(())
    }

    async fn display_tracked_configs(&self) -> Result<()> {
        let tracked_configs = Tracker::list_all()?.into_iter().unique().sorted();
        for path in tracked_configs {
            miseprintln!("{}", path.display());
        }
        Ok(())
    }
}
