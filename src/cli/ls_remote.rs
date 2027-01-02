use std::sync::Arc;

use jdx_err::Result;
use jiff::Timestamp;
use serde::Serialize;

use crate::args::{BackendArg, ToolArg};
use crate::backend::{Backend, VersionInfo};
use crate::config::{Settings, SettingsExt};
use crate::install_before::{resolve_before_date_for_backend, resolve_cli_minimum_release_age};
use crate::toolset::{ToolRequest, resolve_sub_base};
use crate::ui::multi_progress_report::MultiProgressReport;
use crate::{backend, config::Config};

/// Output struct for --all --json mode with consistent null handling
#[derive(Serialize)]
struct VersionOutputAll {
    tool: String,
    version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    created_at: Option<String>,
    /// Pre-release flag, sourced from upstream metadata or backend opt-in
    /// detection. Always emitted so JSON consumers can rely on its presence:
    /// `true`/`false` when the source can tell, `null` when it cannot.
    prerelease: Option<bool>,
}

/// List tool versions available to install
///
/// Results may be cached; run `mise cache clear TOOL` to refresh one tool
/// before querying it again. Version formats and ordering are backend-specific.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example("mise ls-remote node", help = "List every node version"),
    example("mise ls-remote node@24", help = "List node 24.x versions"),
    example(
        "mise ls-remote node --minimum-release-age 30d",
        help = "Skip versions released in the last 30 days"
    ),
    example(
        "mise ls-remote github:cli/cli --json",
        help = "Include release dates, as JSON"
    ),
    aliases = ["list-all", "list-remote"]
)]
pub(crate) struct LsRemote {
    /// Tool to get versions for
    #[usage(value_name = "TOOL@VERSION", required_unless = "all")]
    pub plugin: Option<ToolArg>,

    /// Version prefix to filter by; same as `TOOL@PREFIX`
    #[usage(verbatim_doc_comment)]
    pub prefix: Option<String>,

    /// List available versions for every tool mise currently knows about
    #[usage(long, verbatim_doc_comment, conflicts = ["plugin", "prefix"])]
    pub all: bool,

    /// Only show versions released before a date or at least a duration ago
    ///
    /// Takes a date such as `2024-06-01` or a duration such as `90d` or `1y`.
    /// Overrides the `minimum_release_age` setting and tool option.
    #[usage(long, alias = "before", value_name = "AGE", verbatim_doc_comment)]
    pub minimum_release_age: Option<String>,

    /// Output in JSON format, with metadata such as `created_at` when available
    #[usage(short = 'J', long, verbatim_doc_comment)]
    pub json: bool,

    /// Fetch versions from the tool's upstream instead of mise's version mirror
    ///
    /// Same as `use_versions_host = false` for this command.
    #[usage(long, verbatim_doc_comment)]
    pub no_versions_host: bool,

    /// Include prerelease versions
    ///
    /// Works for backends that report prerelease metadata or detect prereleases by
    /// pattern. Same as MISE_PRERELEASES=1 or the `prereleases` setting, for this
    /// command only.
    #[usage(long, verbatim_doc_comment)]
    pub prerelease: bool,

    /// Exit with an error when release metadata cannot be fetched
    ///
    /// Without it, backends such as aqua and ruby fall back to a version list
    /// without release dates, or an empty one. Requires --json and
    /// --no-versions-host.
    #[usage(long, verbatim_doc_comment, requires = ["json", "no_versions_host"])]
    pub strict_metadata: bool,
}

impl LsRemote {
    pub(crate) async fn run(self) -> Result<()> {
        if self.prerelease || self.no_versions_host {
            // One override, one rebuild: each `override_with` loads settings again.
            Settings::override_with(|s| {
                if self.prerelease {
                    s.prereleases = Some(true);
                }
                if self.no_versions_host {
                    s.use_versions_host = Some(false);
                }
            })?;
        }
        backend::set_strict_metadata(self.strict_metadata);
        let config = Config::get().await?;
        let before_date = resolve_cli_minimum_release_age(self.minimum_release_age.as_deref())?;
        if let Some(plugin) = self.get_plugin(&config).await? {
            self.run_single(&config, plugin, before_date).await
        } else {
            self.run_all(&config, before_date).await
        }
    }

    async fn run_single(
        self,
        config: &Arc<Config>,
        mut plugin: Arc<dyn Backend>,
        before_date: Option<Timestamp>,
    ) -> Result<()> {
        let before_date =
            resolve_before_date_for_backend(config, plugin.as_ref(), before_date).await?;
        let prefix = match &self.plugin {
            Some(tool_arg) => match &tool_arg.tvr {
                Some(ToolRequest::Version { version: v, .. }) => Some(v.clone()),
                Some(ToolRequest::Prefix { prefix, .. }) => Some(prefix.clone()),
                Some(ToolRequest::Sub {
                    sub, orig_version, ..
                }) => Some(
                    resolve_sub_base(config, &plugin, sub, orig_version, before_date, false)
                        .await?,
                ),
                _ => self.prefix.clone(),
            },
            _ => self.prefix.clone(),
        };
        let prefix = match prefix {
            Some(prefix) => {
                let prefix = config.resolve_alias(&plugin, &prefix).await?;
                Some(
                    prefix
                        .strip_prefix("prefix:")
                        .unwrap_or(&prefix)
                        .to_string(),
                )
            }
            None => None,
        };
        let matches_prefix = |v: &str| prefix.as_ref().is_none_or(|p| v.starts_with(p));

        // A tool whose registry backends serve different version ranges lists
        // each range from its own backend.
        let listed = match &self.plugin {
            Some(tool_arg) => {
                backend::list_remote_versions_across_ranges(config, &tool_arg.ba, prefix.as_deref())
                    .await?
            }
            None => None,
        };
        let listed = match listed {
            Some(listed) => listed,
            None => {
                if let Some(ba) = prefix
                    .as_deref()
                    .and_then(|prefix| plugin.ba().with_registry_version(prefix))
                {
                    plugin = ba.backend()?;
                }
                let listed = plugin.list_remote_versions_with_info(config).await?;
                ensure_version_listing_succeeded(plugin.ba(), plugin.id())?;
                listed
            }
        };
        let versions_matching_prefix = listed
            .into_iter()
            .filter(|v| matches_prefix(&v.version))
            .collect::<Vec<_>>();
        let listed_count = versions_matching_prefix.len();
        let mut versions = filter_versions_by_date(versions_matching_prefix, before_date);
        if let Some(before) = before_date {
            plugin
                .drop_listed_published_after_cutoff(config, &mut versions, before)
                .await;
        }
        let hidden_versions = listed_count - versions.len();

        if self.json {
            miseprintln!("{}", serde_json::to_string(&versions)?);
        } else {
            for v in &versions {
                miseprintln!("{}", v.version);
            }
            report_hidden_versions(plugin.id(), hidden_versions, versions.len());
        }
        Ok(())
    }

    async fn run_all(self, config: &Arc<Config>, before_date: Option<Timestamp>) -> Result<()> {
        let mut versions = vec![];
        let mut hidden_versions = 0;
        for b in backend::list() {
            if let Err(err) = crate::backend::url_logins::ensure_safe_url_tool_key(b.ba()) {
                debug!("skipping {}: {err}", b.id());
                continue;
            }
            let tool = b.id().to_string();
            let before_date =
                resolve_before_date_for_backend(config, b.as_ref(), before_date).await?;
            let all_versions = b.list_remote_versions_with_info(config).await?;
            let listed_count = all_versions.len();
            let mut shown = filter_versions_by_date(all_versions, before_date);
            if let Some(before) = before_date {
                b.drop_listed_published_after_cutoff(config, &mut shown, before)
                    .await;
            }
            hidden_versions += listed_count - shown.len();
            for v in shown {
                versions.push(VersionOutputAll {
                    tool: tool.clone(),
                    version: v.version,
                    created_at: v.created_at,
                    prerelease: v.prerelease,
                });
            }
        }
        versions.sort_by(|a, b| a.tool.cmp(&b.tool));

        if self.json {
            miseprintln!("{}", serde_json::to_string(&versions)?);
        } else {
            for v in &versions {
                miseprintln!("{}@{}", v.tool, v.version);
            }
            report_hidden_versions("tools", hidden_versions, versions.len());
        }
        Ok(())
    }

    async fn get_plugin(&self, config: &Arc<Config>) -> Result<Option<Arc<dyn Backend>>> {
        match &self.plugin {
            Some(tool_arg) => {
                let ba = self
                    .prefix
                    .as_deref()
                    .and_then(|prefix| tool_arg.ba.with_registry_version(prefix));
                let ba = ba.as_ref().unwrap_or(&tool_arg.ba);
                crate::backend::url_logins::ensure_safe_url_tool_key(ba)?;
                let mut backend = ba.backend()?;
                backend::ensure_backend_enabled(&backend.get_type())?;
                let mpr = MultiProgressReport::get();
                if let Some(plugin) = backend.plugin() {
                    plugin.ensure_installed(config, &mpr, false, false).await?;
                    backend = ba.backend()?;
                }
                Ok(Some(backend))
            }
            None => Ok(None),
        }
    }
}

fn ensure_version_listing_succeeded(ba: &BackendArg, id: &str) -> Result<()> {
    if let Some(cause) = backend::version_listing_failure(ba) {
        return Err(jdx_err::err!("unable to fetch versions for {id}: {cause}"));
    }
    Ok(())
}

/// Says how many releases minimum_release_age left out of the list. That is only
/// a warning when it left nothing to list.
fn report_hidden_versions(tool: &str, hidden_versions: usize, listed_versions: usize) {
    // usage sets __USAGE when running complete scripts; skip so Tab does not spam stderr
    if hidden_versions == 0 || crate::env::__USAGE.is_some() {
        return;
    }
    let s = if hidden_versions == 1 { "" } else { "s" };
    let level = match listed_versions {
        0 => log::Level::Warn,
        _ => log::Level::Info,
    };
    log::log!(
        level,
        "{hidden_versions} newer {tool} release{s} hidden by minimum_release_age"
    );
}

fn filter_versions_by_date(
    versions: Vec<VersionInfo>,
    before_date: Option<Timestamp>,
) -> Vec<VersionInfo> {
    match before_date {
        Some(before) => VersionInfo::filter_by_date(versions, before),
        None => versions,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_single_tool_listing_surfaces_recorded_backend_failure() {
        let _config = Config::get().await.unwrap();
        let ba: BackendArg = "test-ls-remote-recorded-failure".into();
        backend::record_version_listing_failure(&ba, &jdx_err::err!("second page request failed"));

        let err = ensure_version_listing_succeeded(&ba, &ba.short).unwrap_err();
        assert_eq!(
            err.to_string(),
            "unable to fetch versions for test-ls-remote-recorded-failure: second page request failed"
        );
    }

    #[test]
    fn test_all_json_output_always_carries_prerelease() {
        // The --all --json contract: the field is always present — true/false
        // when the source can tell, null when it cannot. (Single-tool --json
        // serializes VersionInfo instead, which omits the key when unknown.)
        let known = VersionOutputAll {
            tool: "a".into(),
            version: "1.0.0".into(),
            created_at: None,
            prerelease: Some(false),
        };
        assert_eq!(
            serde_json::to_string(&known).unwrap(),
            r#"{"tool":"a","version":"1.0.0","prerelease":false}"#
        );

        let unknown = VersionOutputAll {
            tool: "a".into(),
            version: "2.0.0".into(),
            created_at: None,
            prerelease: None,
        };
        assert_eq!(
            serde_json::to_string(&unknown).unwrap(),
            r#"{"tool":"a","version":"2.0.0","prerelease":null}"#
        );
    }
}
