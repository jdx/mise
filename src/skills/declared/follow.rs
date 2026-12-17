//! The versions of the tools that `[skills]` entries follow with `tool`.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use eyre::{Result, WrapErr, bail, eyre};
use futures_util::future::BoxFuture;
use mise_config::skills::SkillDecl;

use crate::args::BackendArg;
use crate::config::{Config, ConfigMap};
use crate::file::display_path;
use crate::install_context::backend_args_match;
use crate::toolset::{ResolveOptions, ToolRequestSet};

/// The version each `tool` of a `[skills]` entry stands at, by the config file
/// that declares the skill and the tool as it is written there. One that
/// could not be resolved holds why, which is reported where the skill is read.
#[derive(Default)]
pub(super) struct ToolVersions(HashMap<(PathBuf, String), Result<String, String>>);

impl ToolVersions {
    /// Resolve the tools the skills of `files` follow, each as the `[tools]`
    /// of the same file asks for it: the version `mise.lock` pins, else the
    /// one installed, else the newest that matches, as for the tool itself.
    pub(super) async fn of(config: &Arc<Config>, files: &ConfigMap) -> Self {
        let mut versions = HashMap::new();
        for (path, cf) in files {
            // every entry, as safe mode leaves them to `mise lock`
            let tools: BTreeSet<String> = cf
                .skills_to_lock()
                .into_values()
                .filter_map(|decl| decl.tool)
                .collect();
            if tools.is_empty() {
                continue;
            }
            let requests = cf.to_tool_request_set();
            for tool in tools {
                let version = match &requests {
                    Ok(requests) => resolve(config, requests, &tool).await,
                    Err(err) => Err(eyre!("{err:#}")),
                };
                let version = version.map_err(|err| {
                    format!(
                        "could not resolve the tool {tool} in {}: {err:#}",
                        display_path(path)
                    )
                });
                versions.insert((path.clone(), tool), version);
            }
        }
        Self(versions)
    }

    /// `decl` with the `version` of the tool it follows, from the config at
    /// `path`. A skill that follows no tool is left as it is.
    pub(super) fn bind(&self, name: &str, path: &Path, mut decl: SkillDecl) -> Result<SkillDecl> {
        let Some(tool) = &decl.tool else {
            return Ok(decl);
        };
        let version = match self.0.get(&(path.to_path_buf(), tool.clone())) {
            Some(Ok(version)) => version,
            Some(Err(why)) => bail!("skill {name} follows the tool {tool}: {why}"),
            None => bail!(
                "skill {name} follows the tool {tool}, whose version mise has not resolved for {}",
                display_path(path)
            ),
        };
        // what a release is looked up by, which a version such as `ref:main`
        // or `system` does not name
        if version.is_empty()
            || version == "system"
            || version.starts_with('-')
            || version.contains(|c: char| c == ':' || c.is_whitespace() || c.is_control())
        {
            bail!(
                "skill {name} follows the tool {tool}, which stands at {version}, not at a release"
            );
        }
        decl.version = Some(version.clone());
        Ok(decl)
    }
}

/// The version `tool`, as `[tools]` writes it in `requests`, resolves to here.
/// The future is boxed as a `dyn`, since resolving a tool can install a
/// backend's dependencies and lock them, which reads skills again: the
/// compiler could not otherwise tell that it is `Send`.
fn resolve<'a>(
    config: &'a Arc<Config>,
    requests: &'a ToolRequestSet,
    tool: &'a str,
) -> BoxFuture<'a, Result<String>> {
    Box::pin(async move {
        let ba = BackendArg::from(tool);
        let request = requests
            .tools
            .iter()
            .filter(|(declared, _)| backend_args_match(declared, &ba))
            .flat_map(|(_, requests)| requests)
            .find(|request| request.is_os_supported())
            .ok_or_else(|| eyre!("its [tools] does not list it for this platform"))?;
        let tv = request
            .resolve(config, &ResolveOptions::default())
            .await
            .wrap_err("could not resolve its version")?;
        Ok(tv.version)
    })
}
