use std::path::PathBuf;
use std::sync::Arc;

use eyre::Result;

use super::configured_args::sole_configured;
use crate::args::{BackendArg, ToolArg};
use crate::config::Config;
use crate::errors::Error;
use crate::toolset::{
    ResolveOptions, ToolRequest, ToolVersion, Toolset, ToolsetBuilder,
    apply_config_options_to_runtime_arg,
};

/// Show the install directory of a tool version
///
/// Fails if no matching version is installed.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example(
        r###"mise where node@20
~/.local/share/mise/installs/node/20.0.0"###,
        help = r###"Show the newest installed node 20.x"###
    ),
    example(
        r###"mise where node
~/.local/share/mise/installs/node/20.0.0"###,
        help = r###"Show the active node, or the newest installed node if no config requests one"###
    )
)]
pub(crate) struct Where {
    /// Tool to look up, such as ruby@3
    ///
    /// With a version prefix, shows the newest installed version that matches it.
    /// Otherwise, shows the active installed version.
    #[usage(value_name = "TOOL@VERSION")]
    tool: ToolArg,

    /// the version prefix to use when querying the latest version
    /// same as the first argument after the "@"
    /// used for asdf compatibility
    #[usage(hide = true, verbatim_doc_comment)]
    asdf_version: Option<String>,
}

impl Where {
    pub(crate) async fn run(self) -> Result<()> {
        let config = Config::get().await?;
        // A version named on the command line carries no install options.
        let named_here = self.tool.tvr.is_some() || self.asdf_version.is_some();
        if named_here {
            let tool = match (self.tool.tvr.is_some(), &self.asdf_version) {
                (false, Some(version)) => self.tool.with_version(version),
                _ => self.tool,
            };
            return where_version(&config, tool).await;
        }
        let ts = ToolsetBuilder::new().build(&config).await?;
        if let Some(dir) = active_install_dir(&config, &ts, &self.tool.ba).await? {
            miseprintln!("{}", dir.to_string_lossy());
            return Ok(());
        }
        // No config has the tool under the name given. An installation under that name
        // still wins, so this finds what `mise install <name>` just installed.
        let latest = self.tool.clone().with_version("latest");
        let configured = sole_configured(ts.versions.keys().map(|ba| ba.as_ref()), &self.tool);
        if !matches!(configured, Ok(None)) {
            if !is_relative(&config, &latest).await
                && let Some(dir) = local_install_dir(&config, &latest).await?
            {
                miseprintln!("{}", dir.to_string_lossy());
                return Ok(());
            }
            if let Some(tool) = configured?
                && let Some(dir) = active_install_dir(&config, &ts, &tool.ba).await?
            {
                miseprintln!("{}", dir.to_string_lossy());
                return Ok(());
            }
        }
        let request = latest.tvr.expect("latest was named");
        let tv = request.resolve(&config, &Default::default()).await?;
        if !tv.backend()?.is_version_installed(&config, &tv, true) {
            return Err(not_installed(&tv));
        }
        miseprintln!("{}", tv.install_path().to_string_lossy());
        Ok(())
    }
}

/// Where the active version of `ba` is installed, or `None` when no config has a tool
/// of that name.
async fn active_install_dir(
    config: &Arc<Config>,
    ts: &Toolset,
    ba: &BackendArg,
) -> Result<Option<PathBuf>> {
    let Some(tvl) = ts.versions.get(ba) else {
        return Ok(None);
    };
    let request = tvl
        .os_supported_requests()
        .next()
        .ok_or_else(|| eyre::eyre!("{ba} does not have an active version"))?;
    let tv = request.clone().resolve(config, &Default::default()).await?;
    if !tv.backend()?.is_version_installed(config, &tv, true) {
        return Err(not_installed(&tv));
    }
    Ok(Some(tv.install_path()))
}

/// Prints where the version named on the command line is installed: under the name
/// given, or else under the name the configuration has for the same tool.
async fn where_version(config: &Arc<Config>, tool: ToolArg) -> Result<()> {
    let trs = config.get_tool_request_set().await?;
    let other = match sole_configured(trs.tools.keys().map(|ba| ba.as_ref()), &tool) {
        Ok(Some(configured)) if configured.ba == tool.ba => Ok(None),
        other => other,
    };
    if !matches!(other, Ok(None)) && !is_relative(config, &tool).await {
        for tool in std::iter::once(&tool).chain(other.iter().flatten()) {
            if let Some(dir) = local_install_dir(config, tool).await? {
                miseprintln!("{}", dir.to_string_lossy());
                return Ok(());
            }
        }
    }
    let named = resolve_named(config, &tool, &Default::default()).await;
    if let Ok(tv) = &named
        && let Some(dir) = named_install_dir(config, tv)?
    {
        miseprintln!("{}", dir.to_string_lossy());
        return Ok(());
    }
    // Several configured names are only a problem once the name given has none.
    if let Some(other) = &other?
        && let Ok(tv) = resolve_named(config, other, &Default::default()).await
        && let Some(dir) = named_install_dir(config, &tv)?
    {
        miseprintln!("{}", dir.to_string_lossy());
        return Ok(());
    }
    Err(not_installed(&named?))
}

/// Whether `tool` names a version relative to the releases, such as `sub-1:latest` or a
/// version alias of it. What is installed cannot answer that: a link an earlier install
/// left for it may name an old release.
async fn is_relative(config: &Arc<Config>, tool: &ToolArg) -> bool {
    let Some(request) = &tool.tvr else {
        return false;
    };
    if matches!(request, ToolRequest::Sub { .. }) {
        return true;
    }
    let Ok(backend) = request.backend() else {
        return false;
    };
    config
        .resolve_alias(&backend, &request.version())
        .await
        .is_ok_and(|version| version.starts_with("sub-") && version.contains(':'))
}

/// Where the version `tool` names is installed, going by what is on disk: with two
/// names to try, the first having no installation is no reason to ask the network for
/// its releases.
async fn local_install_dir(config: &Arc<Config>, tool: &ToolArg) -> Result<Option<PathBuf>> {
    let offline = ResolveOptions {
        offline: true,
        ..Default::default()
    };
    match resolve_named(config, tool, &offline).await {
        Ok(tv) => named_install_dir(config, &tv),
        Err(err) => {
            debug!("no installed version of {} found: {err:#}", tool.ba);
            Ok(None)
        }
    }
}

/// The options a configuration sets for the tool apply to a version named on the
/// command line too (as `tool@version` or `tool version`), as they do for
/// `mise x tool@version`.
async fn resolve_named(
    config: &Arc<Config>,
    tool: &ToolArg,
    opts: &ResolveOptions,
) -> Result<ToolVersion> {
    let trs = config.get_tool_request_set().await?;
    let tvr = tool.tvr.clone().expect("a version was named");
    apply_config_options_to_runtime_arg(trs, tvr)
        .resolve(config, opts)
        .await
}

fn named_install_dir(config: &Arc<Config>, tv: &ToolVersion) -> Result<Option<PathBuf>> {
    if tv.backend()?.is_version_installed(config, tv, true) {
        return Ok(Some(tv.install_path()));
    }
    if tv.resolved_from_lockfile() {
        return Ok(None);
    }
    // The version was installed with options a configuration sets; the one named
    // here carries none.
    installed_variant(tv)
}

fn not_installed(tv: &ToolVersion) -> eyre::Report {
    Error::VersionNotInstalled(Box::new(tv.ba().clone()), tv.version.clone()).into()
}

/// The installation of `tv`'s tool and version made with install options, when the
/// version as named installs nothing of its own and there is exactly one. With
/// several, which one is meant depends on options the command line did not give,
/// so it is an error that lists them rather than a guess (the version link names
/// only the most recent one).
fn installed_variant(tv: &ToolVersion) -> Result<Option<PathBuf>> {
    let mut variants = crate::install_layout::resolver::variants_of(tv);
    if variants.len() > 1 {
        let list = variants
            .iter()
            .map(|dir| format!("  {}", crate::file::display_path(dir)))
            .collect::<Vec<_>>()
            .join("\n");
        eyre::bail!(
            "{} is installed with several sets of options:\n{list}\n\
             Run this where the configuration that sets them applies, or name them, \
             for example `{}[option=value]@{}`",
            tv.style(),
            tv.ba().short,
            tv.version
        );
    }
    Ok(variants.pop())
}
