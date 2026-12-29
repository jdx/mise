use std::sync::Arc;

use crate::args::BackendArg;
use crate::backend::VersionInfo;
use crate::backend::backend_type::BackendType;
use crate::backend::options::BackendOptions;
use crate::cmd::CmdLineRunner;
use crate::config::Settings;
use crate::http::HTTP_FETCH;
use crate::toolset::{ToolVersion, ToolVersionOptions};
use crate::{backend::Backend, config::Config};
use async_trait::async_trait;
use jdx_err::err;

pub(crate) const EXPERIMENTAL: bool = false;

/// The `dotnet.registry_url` default: nuget.org.
const DEFAULT_NUGET_REGISTRY_URL: &str = "https://api.nuget.org/v3/index.json";

#[derive(Debug)]
pub(crate) struct DotnetBackend {
    ba: Arc<BackendArg>,
}

#[derive(Debug, Clone, Copy)]
struct DotnetOptions<'a> {
    values: BackendOptions<'a>,
}

impl<'a> DotnetOptions<'a> {
    fn new(raw: &'a ToolVersionOptions) -> Self {
        Self {
            values: BackendOptions::new(raw),
        }
    }

    fn prerelease(&self) -> bool {
        self.values.bool("prerelease")
    }
}

#[async_trait]
impl Backend for DotnetBackend {
    fn get_type(&self) -> BackendType {
        BackendType::Dotnet
    }

    fn ba(&self) -> &Arc<BackendArg> {
        &self.ba
    }

    fn option_spec(&self) -> Option<crate::backend::OptionSpec> {
        Some(crate::backend::OptionSpec::warn_only(&[]))
    }

    fn get_dependencies(&self) -> jdx_err::Result<Vec<&str>> {
        Ok(vec!["dotnet"])
    }

    fn supports_lockfile_url(&self) -> bool {
        false
    }

    fn mark_prereleases_from_version_pattern(&self) -> bool {
        true
    }

    /// A NuGet service index other than nuget.org lists its own packages.
    async fn remote_version_cache_context(
        &self,
        _config: &Arc<Config>,
    ) -> jdx_err::Result<Option<String>> {
        let registry_url = Settings::get().dotnet.registry_url.clone();
        Ok((registry_url != DEFAULT_NUGET_REGISTRY_URL).then_some(registry_url))
    }

    async fn _list_remote_versions(
        &self,
        _config: &Arc<Config>,
    ) -> jdx_err::Result<Vec<VersionInfo>> {
        let feed_url = nuget_search_url().await?;

        let feed: NugetFeedSearch = HTTP_FETCH
            .json(format!(
                // semVerLevel=2.0.0 matches the official dotnet CLI: without it NuGet's
                // search API hides packages whose versions are all SemVer 2.0.0 (e.g.
                // roslyn-language-server), and omits SemVer2 versions from the returned
                // version arrays of packages that are visible.
                "{}?q={}&packageType=dotnettool&take=1&prerelease={}&semVerLevel=2.0.0",
                feed_url,
                self.tool_name(),
                true
            ))
            .await?;

        if feed.total_hits == 0 {
            return Err(err!("No tool found"));
        }

        let data = feed.data.first().ok_or_else(|| err!("No data found"))?;

        // Because the nuget API is a search API we need to check name of the tool we are looking for
        if data.id.to_lowercase() != self.tool_name().to_lowercase() {
            return Err(err!("Tool {} not found", &self.tool_name()));
        }

        Ok(data
            .versions
            .iter()
            .map(|x| VersionInfo {
                version: x.version.clone(),
                ..Default::default()
            })
            .collect())
    }

    async fn resolve_exact_version(
        &self,
        _config: &Arc<Config>,
        version: &str,
    ) -> jdx_err::Result<Option<String>> {
        // NuGet allows legacy 4-part versions, which do not parse as semver
        // and keep using remote discovery. A full semver request is exact;
        // `dotnet tool install --version` fails when it does not exist
        // upstream.
        Ok(versions::SemVer::new(version).map(|_| version.to_string()))
    }

    async fn install_version_(
        &self,
        ctx: &crate::install_context::InstallContext,
        tv: crate::toolset::ToolVersion,
    ) -> jdx_err::Result<crate::toolset::ToolVersion> {
        // Check if dotnet is available
        self.warn_if_dependency_missing(
            &ctx.config,
            "dotnet",
            &["dotnet"],
            "To use dotnet tools with mise, you need to install .NET SDK first:\n\
              mise use dotnet@latest\n\n\
            Or install .NET SDK via https://dotnet.microsoft.com/download",
        )
        .await;

        let mut cli = CmdLineRunner::new(
            self.spawn_program(&ctx.config, Some(&ctx.ts), "dotnet")
                .await,
        )
        .arg("tool")
        .arg("install")
        .arg(self.tool_name())
        .arg("--tool-path")
        .arg(tv.install_path().join("bin"));

        if &tv.version != "latest" {
            cli = cli.arg("--version").arg(&tv.version);
        }

        cli.with_pr(ctx.pr.as_ref())
            .envs(self.dependency_env(&ctx.config).await?)
            .env_values(tv.install_env())
            .execute()?;

        Ok(tv)
    }

    fn include_prereleases(&self, opts: &ToolVersionOptions) -> bool {
        if Settings::get().prereleases {
            return true;
        }

        DotnetOptions::new(opts).prerelease() || dotnet_legacy_prerelease_package_flag_enabled()
    }

    /// `dotnet tool install` reads its sources from `NuGet.Config`, which mise
    /// does not parse, so the feed mise lists versions from stands in for
    /// where a tool came from. With another feed there, a package can be a
    /// private one named like a nuget.org package, so it is not checked.
    async fn advisory_queries(
        &self,
        _config: &Arc<Config>,
        tv: &ToolVersion,
    ) -> Vec<crate::audit::AdvisoryQuery> {
        if !is_nuget_org_feed(&Settings::get().dotnet.registry_url) {
            return vec![];
        }
        crate::audit::queries_for(&self.get_type(), &self.tool_name(), &tv.version)
    }
}

impl DotnetBackend {
    pub(crate) fn from_arg(ba: BackendArg) -> Self {
        Self { ba: Arc::new(ba) }
    }
}

fn is_nuget_org_feed(registry_url: &str) -> bool {
    url::Url::parse(registry_url).is_ok_and(|url| url.host_str() == Some("api.nuget.org"))
}

async fn nuget_search_url() -> jdx_err::Result<String> {
    let settings = Settings::get();
    let nuget_registry = settings.dotnet.registry_url.as_str();

    let services: NugetFeed = HTTP_FETCH.json(nuget_registry).await?;

    let feed = services
        .resources
        .iter()
        .find(|x| x.service_type == "SearchQueryService/3.5.0")
        .or_else(|| {
            services
                .resources
                .iter()
                .find(|x| x.service_type == "SearchQueryService")
        })
        .ok_or_else(|| err!("No SearchQueryService found"))?;

    Ok(feed.id.clone())
}

/// Search the configured NuGet feed for .NET tool packages matching `query`.
pub(crate) async fn search_tools(
    query: &str,
    limit: usize,
) -> jdx_err::Result<Vec<vfox::BackendTool>> {
    let feed_url = nuget_search_url().await?;
    let url = url::Url::parse_with_params(
        &feed_url,
        [
            ("q", query),
            ("packageType", "dotnettool"),
            ("take", &limit.to_string()),
            ("prerelease", "false"),
            ("semVerLevel", "2.0.0"),
        ],
    )?;
    let feed: NugetFeedSearch = HTTP_FETCH.json(url).await?;
    Ok(feed
        .data
        .into_iter()
        .map(|d| vfox::BackendTool {
            name: d.id,
            description: d.description,
        })
        .collect())
}

fn dotnet_legacy_prerelease_package_flag_enabled() -> bool {
    let enabled = Settings::get()
        .dotnet
        .package_flags
        .iter()
        .any(|flag| flag == "prerelease");
    if enabled {
        deprecated_at!(
            "2026.11.0",
            "2027.11.0",
            "setting.dotnet.package_flags.prerelease",
            "`dotnet.package_flags = [\"prerelease\"]` is deprecated. Use the `prerelease = true` tool option instead."
        );
    }
    enabled
}

#[derive(serde::Deserialize)]
struct NugetFeed {
    resources: Vec<NugetFeedResource>,
}

#[derive(serde::Deserialize)]
struct NugetFeedResource {
    #[serde(rename = "@id")]
    id: String,
    #[serde(rename = "@type")]
    service_type: String,
}

#[derive(serde::Deserialize)]
struct NugetFeedSearch {
    #[serde(rename = "totalHits")]
    total_hits: i32,
    data: Vec<NugetFeedSearchData>,
}

#[derive(serde::Deserialize)]
struct NugetFeedSearchData {
    id: String,
    #[serde(default)]
    description: Option<String>,
    versions: Vec<NugetFeedSearchDataVersion>,
}

#[derive(serde::Deserialize)]
struct NugetFeedSearchDataVersion {
    version: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts_with_prerelease(value: toml::Value) -> ToolVersionOptions {
        let mut opts = ToolVersionOptions::default();
        opts.opts.insert("prerelease".to_string(), value);
        opts
    }

    #[tokio::test]
    async fn exact_semver_versions_resolve_without_remote_discovery() {
        let config = Config::get().await.unwrap();
        let backend = DotnetBackend::from_arg("dotnet:GitVersion.Tool".into());

        assert_eq!(
            backend
                .resolve_exact_version(&config, "5.12.0")
                .await
                .unwrap()
                .as_deref(),
            Some("5.12.0")
        );
    }

    #[tokio::test]
    async fn non_semver_versions_require_remote_discovery() {
        let config = Config::get().await.unwrap();
        let backend = DotnetBackend::from_arg("dotnet:GitVersion.Tool".into());

        // Legacy 4-part NuGet versions are not semver and must keep
        // resolving against the remote version list.
        for version in ["latest", "5", "5.12", "1.2.3.4"] {
            assert_eq!(
                backend
                    .resolve_exact_version(&config, version)
                    .await
                    .unwrap(),
                None,
                "{version} should use remote discovery"
            );
        }
    }

    #[test]
    fn test_is_nuget_org_feed() {
        assert!(is_nuget_org_feed(DEFAULT_NUGET_REGISTRY_URL));
        assert!(!is_nuget_org_feed(
            "https://nuget.example.com/v3/index.json"
        ));
        assert!(!is_nuget_org_feed(
            "https://api.nuget.org.example.com/v3/index.json"
        ));
        assert!(!is_nuget_org_feed("not a url"));
    }

    #[test]
    fn dotnet_options_reads_prerelease() {
        assert!(!DotnetOptions::new(&ToolVersionOptions::default()).prerelease());
        assert!(DotnetOptions::new(&opts_with_prerelease(toml::Value::Boolean(true))).prerelease());
        assert!(
            !DotnetOptions::new(&opts_with_prerelease(toml::Value::Boolean(false))).prerelease()
        );
        assert!(
            DotnetOptions::new(&opts_with_prerelease(toml::Value::String(
                "true".to_string()
            )))
            .prerelease()
        );
        assert!(
            !DotnetOptions::new(&opts_with_prerelease(toml::Value::String(
                "FALSE".to_string()
            )))
            .prerelease()
        );
        assert!(
            DotnetOptions::new(&opts_with_prerelease(toml::Value::String("1".to_string())))
                .prerelease()
        );
        assert!(
            !DotnetOptions::new(&opts_with_prerelease(toml::Value::String("0".to_string())))
                .prerelease()
        );
        assert!(
            !DotnetOptions::new(&opts_with_prerelease(toml::Value::String("00".to_string())))
                .prerelease()
        );
    }
}
