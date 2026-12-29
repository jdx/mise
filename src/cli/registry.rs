use crate::args::BackendArg;
use crate::backend::backend_type::BackendType;
use crate::backend::{self, SecurityFeature};
use crate::config::Settings;
use crate::registry::{REGISTRY, RegistryTool, tool_enabled};
use crate::ui::table::MiseTable;
use itertools::Itertools;
use jdx_err::{Result, bail};
use serde::Serialize;
use std::sync::Arc;
use tokio::{sync::Semaphore, task::JoinSet};

/// List registry shorthand names and their backends
///
/// The registry maps short names to backends. For example, `node` uses the
/// built-in node backend (`core:node`). When a tool lists several backends, mise
/// uses the first one that this platform and your settings allow. An explicit
/// identifier such as `aqua:jqlang/jq`, a `[tool_alias]` entry, or a
/// `MISE_BACKENDS_<TOOL>` environment variable overrides that choice.
///
/// This is not a list of every tool mise can install. Use an explicit identifier
/// such as `github:owner/repo` for a source without a registry shorthand.
#[derive(Debug, usage_rs::Args)]
#[usage(
    example(
        r###"mise registry"###,
        help = "List every registry tool and its backends"
    ),
    example(
        r###"mise registry jq
aqua:jqlang/jq asdf:mise-plugins/asdf-jq"###,
        help = "Show the backends for one tool"
    ),
    example(
        r###"mise registry --backend aqua"###,
        help = "List the tools that have an aqua backend"
    ),
    example(r###"mise registry --json"###, help = "Print the registry as JSON"),
    verbatim_doc_comment
)]
pub(crate) struct Registry {
    /// Show only this tool's backends, in the order mise prefers them
    name: Option<String>,

    /// Show only tools for this backend
    #[usage(short, long)]
    backend: Option<BackendType>,

    /// Print all tools with descriptions for shell completions
    #[usage(long, hide = true)]
    complete: bool,

    /// Hide names that are aliases of another registry tool
    #[usage(long)]
    hide_aliased: bool,

    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,

    /// Include security features for each tool's backends in JSON output
    ///
    /// Requires --json. Features are merged across a tool's backends. Each backend
    /// is resolved separately, so this slows down a full listing.
    #[usage(long, requires = "json")]
    security: bool,
}

#[derive(Serialize)]
struct RegistryToolOutput {
    short: String,
    backends: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    bins: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    aliases: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    security: Vec<SecurityFeature>,
}

struct RegistryToolOutputArgs {
    short: String,
    backends: Vec<String>,
    bins: Vec<String>,
    description: Option<String>,
    url: Option<String>,
    aliases: Vec<String>,
}

impl Registry {
    pub(crate) async fn run(self) -> Result<()> {
        if let Some(name) = &self.name {
            if let Some(rt) = REGISTRY.get(name.as_str()) {
                if self.json {
                    let tool = to_output(self.output_args(name, rt), self.security).await;
                    miseprintln!("{}", serde_json::to_string_pretty(&tool)?);
                } else {
                    miseprintln!("{}", self.filter_backends(rt).join(" "));
                }
            } else {
                bail!("tool not found in registry: {name}");
            }
        } else if self.complete {
            self.complete()?;
        } else if self.json {
            self.display_json().await?;
        } else {
            self.display_table()?;
        }
        Ok(())
    }

    fn filter_backends(&self, rt: &RegistryTool) -> Vec<&'static str> {
        if let Some(backend) = &self.backend {
            rt.backends()
                .into_iter()
                .filter(|full| full.starts_with(&format!("{backend}:")))
                .collect()
        } else {
            rt.backends()
        }
    }

    fn output_args(&self, short: &str, rt: &RegistryTool) -> RegistryToolOutputArgs {
        let backends: Vec<String> = self
            .filter_backends(rt)
            .iter()
            .map(|s| s.to_string())
            .collect();
        RegistryToolOutputArgs {
            short: short.to_string(),
            backends,
            bins: rt.bins.iter().map(|bin| (*bin).to_string()).collect(),
            description: rt.description.map(|s| s.to_string()),
            url: rt.url.map(|s| s.to_string()),
            aliases: rt.aliases.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn filtered_tools(&self) -> impl Iterator<Item = (&'static str, &'static RegistryTool)> {
        let hide_aliased = self.hide_aliased;
        REGISTRY
            .iter()
            .filter(|(short, _)| filter_enabled(short))
            .filter(move |(short, rt)| !hide_aliased || *short == rt.short)
    }

    fn display_table(&self) -> Result<()> {
        let mut table = MiseTable::new(false, &["Tool", "Backends"]);
        let data = self
            .filtered_tools()
            .map(|(short, rt)| (short.to_string(), self.filter_backends(rt).join(" ")))
            .filter(|(_, backends)| !backends.is_empty())
            .map(|(short, backends)| vec![short, backends])
            .collect_vec();
        for row in data {
            table.add_row(row);
        }
        table.print()
    }

    fn complete(&self) -> Result<()> {
        for (short, rt) in self.filtered_tools() {
            let description = rt
                .description
                .or(rt.backends().first().cloned())
                .unwrap_or_default();
            miseprintln!(
                "{}:{}",
                short.replace(":", "\\:"),
                description.replace(":", "\\:")
            );
        }
        Ok(())
    }

    async fn display_json(&self) -> Result<()> {
        // Collect owned output args before async work so parallel tasks do not
        // borrow from the static registry map.
        let tools: Vec<RegistryToolOutputArgs> = self
            .filtered_tools()
            .filter(|(_, rt)| !self.filter_backends(rt).is_empty())
            .map(|(short, rt)| self.output_args(short, rt))
            .collect();

        let mut outputs: Vec<RegistryToolOutput> = Vec::with_capacity(tools.len());
        if self.security {
            let semaphore = Arc::new(Semaphore::new(crate::jobs::normalize(Settings::get().jobs)));
            let mut jset: JoinSet<RegistryToolOutput> = JoinSet::new();
            for tool in tools {
                let permit = semaphore.clone().acquire_owned().await?;
                jset.spawn(async move {
                    let _permit = permit;
                    to_output(tool, true).await
                });
            }
            while let Some(result) = jset.join_next().await {
                outputs.push(result?);
            }
            outputs.sort_by(|a, b| a.short.cmp(&b.short));
        } else {
            for tool in tools {
                outputs.push(to_output(tool, false).await);
            }
        }
        miseprintln!("{}", serde_json::to_string_pretty(&outputs)?);
        Ok(())
    }
}

/// Resolve and merge security features across every backend for a tool.
/// Duplicate features (same variant + payload) are collapsed.
async fn collect_security(backends: &[String]) -> Vec<SecurityFeature> {
    let mut features: Vec<SecurityFeature> = Vec::new();
    for full in backends {
        let ba = BackendArg::from(full.as_str());
        let Some(backend) = backend::arg_to_backend(ba) else {
            continue;
        };
        for feature in backend.security_info().await {
            if !features.contains(&feature) {
                features.push(feature);
            }
        }
    }
    features
}

async fn to_output(tool: RegistryToolOutputArgs, security: bool) -> RegistryToolOutput {
    let security = if security {
        collect_security(&tool.backends).await
    } else {
        vec![]
    };

    RegistryToolOutput {
        short: tool.short,
        backends: tool.backends,
        bins: tool.bins,
        description: tool.description,
        url: tool.url,
        aliases: tool.aliases,
        security,
    }
}

pub(super) fn filter_enabled(short: &str) -> bool {
    let settings = Settings::get();
    let enable_tools = settings.enable_tools();
    let disable_tools = settings.disable_tools();
    tool_enabled(enable_tools.as_ref(), &disable_tools, &short.to_string())
}
