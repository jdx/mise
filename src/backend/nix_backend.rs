//! Explicit, cache-only Nix outputs. Selection is trusted separately from
//! cache signatures, which authenticate objects but not their package names.
use std::sync::Arc;

use async_trait::async_trait;
use eyre::{Result, ensure, eyre};

use crate::args::BackendArg;
use crate::backend::backend_type::BackendType;
use crate::backend::platform_target::PlatformTarget;
use crate::backend::{Backend, OptionSpec, VersionInfo};
use crate::config::{Config, Settings};
use crate::install_context::InstallContext;
use crate::lockfile::PlatformInfo;
use crate::toolset::{ToolRequest, ToolVersion, ToolVersionOptions};

#[cfg(nix_store)]
pub(crate) mod admission;
mod catalog;
#[cfg(nix_store)]
pub mod flake;
#[cfg(nix_store)]
mod hosted;
use catalog::{CatalogVersions, Output};

#[cfg(nix_store)]
pub(crate) mod gc;
#[cfg(nix_store)]
mod install;
#[cfg(nix_store)]
pub(crate) mod nixpkgs;
#[cfg(nix_platform)]
mod roots;
#[cfg(nix_store)]
pub(crate) use install::transport as cache_transport;
#[cfg(nix_store)]
pub use roots::NixRoot;
#[cfg(nix_platform)]
pub use roots::NixStoreRemoval;
#[cfg(nix_store)]
pub(crate) use roots::{hint_short_root, private};

const CACHE: &str = "https://cache.nixos.org";

#[derive(Debug)]
pub(crate) struct NixBackend {
    ba: Arc<BackendArg>,
}

impl NixBackend {
    pub(crate) fn from_arg(ba: BackendArg) -> Self {
        Self {
            ba: Arc::new(ba.with_registry_install().unwrap_or(ba)),
        }
    }

    async fn fetch(
        &self,
        platform: &str,
        version: &str,
        locked: Option<&PlatformInfo>,
    ) -> Result<Output> {
        Settings::get().ensure_experimental(mise_config::experimental::NIX.what)?;
        Output::fetch(&self.tool_name(), platform, version, locked).await
    }

    /// Whether `request` can resolve to `version`.
    fn request_accepts(&self, request: &ToolRequest, version: &str) -> bool {
        let query = match request {
            ToolRequest::Version { version, .. } => version,
            ToolRequest::Prefix { prefix, .. } => prefix,
            _ => return false,
        };
        query == "latest"
            || !self
                .fuzzy_match_filter(vec![version.to_owned()], query, false)
                .is_empty()
    }

    fn catalog_matches(
        &self,
        listing: CatalogVersions,
        query: &str,
        filter_prereleases: bool,
    ) -> Result<Vec<String>> {
        let CatalogVersions {
            versions,
            preferred,
        } = listing;
        if query == "latest" {
            let version = preferred.ok_or_else(|| {
                eyre!("ambiguous Nix version preference for {}", self.tool_name())
            })?;
            return Ok(vec![version]);
        }
        let matches = self.fuzzy_match_filter(versions, query, filter_prereleases);
        if matches.len() > 1 && matches.last() != preferred.as_ref() {
            // A prefix: request takes the last candidate. With no matching
            // preference, retain only the exact match if it exists.
            ensure!(
                matches.iter().any(|v| v == query),
                "multiple Nix versions match {query} without a matching catalog preference. Specify an exact version"
            );
            return Ok(vec![query.to_owned()]);
        }
        Ok(matches)
    }

    #[cfg(nix_store)]
    async fn output(&self, tv: &ToolVersion, platform: &str) -> Result<Output> {
        Settings::get().ensure_experimental(mise_config::experimental::NIX.what)?;
        Output::cached(
            &self.tool_name(),
            platform,
            &tv.version,
            tv.lock_platforms.get(platform),
        )
        .await
    }
}

#[async_trait]
impl Backend for NixBackend {
    fn option_spec(&self) -> Option<OptionSpec> {
        Some(OptionSpec::new(&[]))
    }

    fn get_type(&self) -> BackendType {
        BackendType::Nix
    }

    fn ba(&self) -> &Arc<BackendArg> {
        &self.ba
    }

    fn is_install_path_healthy(&self, slot: &std::path::Path) -> bool {
        // MISE_INSTALLS_DIR can outlive the store in the data directory.
        // A surviving slot with a dangling bin link needs a reinstall.
        slot.join(".mise-nix").is_dir() && slot.join("bin").is_dir()
    }

    async fn is_install_satisfied(
        &self,
        config: &Arc<Config>,
        tv: &ToolVersion,
        check_symlink: bool,
    ) -> Result<bool> {
        if !self.is_version_installed(config, tv, check_symlink) {
            return Ok(false);
        }
        let Some(info) = tv.lock_platforms.get(&self.get_platform_key()) else {
            return Ok(true);
        };
        // A matching installed version can skip prepare_install_version.
        // Reject a changed origin or a conflicting local pin here too.
        catalog::check_entry(&self.tool_name(), &self.get_platform_key(), Some(info))?;
        let identity = catalog::receipt(info)?;
        let receipt = tv.install_path().join(".mise-nix-record");
        Ok(receipt
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.len() == identity.len() as u64)
            && std::fs::read_to_string(receipt).is_ok_and(|actual| actual == identity))
    }

    fn versions_host_tool(&self) -> std::result::Result<String, String> {
        Err("Nix versions come from the signed catalog or pinned nixpkgs".to_owned())
    }

    async fn list_remote_versions_with_info_and_options(
        &self,
        config: &Arc<Config>,
        _listing_opts: &ToolVersionOptions,
        _selection_opts: &ToolVersionOptions,
        _refresh: bool,
        _has_local_version_listing_override: bool,
    ) -> Result<Vec<VersionInfo>> {
        // Hosted requests recheck the channel on every online listing.
        self._list_remote_versions(config).await
    }

    async fn _list_remote_versions(&self, _: &Arc<Config>) -> Result<Vec<VersionInfo>> {
        Settings::get().ensure_experimental(mise_config::experimental::NIX.what)?;
        Ok(
            Output::versions(&self.tool_name(), &self.get_platform_key())
                .await?
                .versions
                .into_iter()
                .map(|version| VersionInfo {
                    version,
                    ..Default::default()
                })
                .collect(),
        )
    }

    async fn list_versions_matching_with_selection_options(
        &self,
        config: &Arc<Config>,
        query: &str,
        selection_opts: &ToolVersionOptions,
        before_date: Option<jiff::Timestamp>,
        _refresh: bool,
    ) -> Result<Vec<String>> {
        Settings::get().ensure_experimental(mise_config::experimental::NIX.what)?;
        let order = self.version_order(selection_opts)?;
        let listing = Output::versions(&self.tool_name(), &self.get_platform_key()).await?;
        let mut matches = order.order(self.catalog_matches(
            listing,
            query,
            !self.include_prereleases(selection_opts),
        )?);
        if let Some(before) = before_date {
            self.drop_matches_hidden_by_cutoff(config, &mut matches, before, selection_opts, query)
                .await?;
            ensure!(
                query != "latest" || !matches.is_empty(),
                "the preferred Nix version for {} is newer than the release cutoff",
                self.tool_name()
            );
        }
        Ok(matches)
    }

    async fn resolve_lock_info(
        &self,
        tv: &ToolVersion,
        target: &PlatformTarget,
    ) -> Result<PlatformInfo> {
        Settings::get().ensure_experimental(mise_config::experimental::NIX.what)?;
        let accepts = |version: &str| self.request_accepts(&tv.request, version);
        let output =
            Output::fetch_to_lock(&self.tool_name(), &target.to_key(), &tv.version, accepts)
                .await?;
        Ok(output.lock())
    }

    fn locked_entry_error(
        &self,
        _tv: &ToolVersion,
        platform: &str,
        locked: Option<&PlatformInfo>,
    ) -> Option<eyre::Report> {
        Settings::get()
            .ensure_experimental(mise_config::experimental::NIX.what)
            .and_then(|()| catalog::check_entry(&self.tool_name(), platform, locked))
            .err()
    }

    async fn prepare_install_version(
        &self,
        _ctx: &InstallContext,
        tv: ToolVersion,
    ) -> Result<ToolVersion> {
        let platform = self.get_platform_key();
        let locked = tv.lock_platforms.get(&platform);
        ensure!(!_ctx.locked || locked.is_some(), "missing Nix lock entry");
        let output = self.fetch(&platform, &tv.version, locked).await?;
        output.ensure_native()?;
        // The entry can have the version of another platform. An exact request for that
        // version must not get what the entry has for this one.
        ensure!(
            output.version() == tv.version || self.request_accepts(&tv.request, output.version()),
            "{tv} is not available on {platform}: mise.lock has nix:{}@{} for it",
            output.name(),
            output.version()
        );
        ensure!(
            !tv.install_path_is_explicit,
            "Nix outputs require a private user install and cannot use --system, --shared or an explicit destination"
        );
        let mut tv = tv;
        if let Some(info) = tv.lock_platforms.get(&platform) {
            output.check_lock(Some(info))?;
        } else if !_ctx.locked {
            // Bind an unlocked selection across the wait for the slot lock.
            // Never manufacture a missing --locked entry.
            tv.lock_platforms.insert(platform, output.lock());
        }
        #[cfg(nix_store)]
        if !_ctx.dry_run {
            roots::prepare_data()?;
            roots::installation_root(&output, false)?;
        }
        Ok(tv)
    }

    #[cfg(nix_store)]
    async fn verify_install_feasible(&self, _ctx: &InstallContext, tv: &ToolVersion) -> Result<()> {
        roots::installation_root(&self.output(tv, &self.get_platform_key()).await?, true)?;
        Ok(())
    }

    #[cfg(nix_store)]
    fn lock_install_publication(&self) -> Result<Option<std::fs::File>> {
        roots::lock_publication(&crate::dirs::DATA.canonicalize()?).map(Some)
    }

    async fn install_version_(
        &self,
        _ctx: &InstallContext,
        tv: ToolVersion,
    ) -> Result<ToolVersion> {
        #[cfg(nix_store)]
        {
            let mut tv = tv;
            let platform = self.get_platform_key();
            let output = self.output(&tv, &platform).await?;
            let path = tv.install_path();
            let lock = output.lock();
            // A detached blocking task would outlive the slot and publication
            // guards if the caller cancelled this future. Keep the write in
            // this poll while allowing Tokio to schedule other tasks.
            tokio::task::block_in_place(|| install::install(&output, &path))?;
            tv.lock_platforms.insert(platform, lock);
            Ok(tv)
        }
        #[cfg(not(nix_store))]
        eyre::bail!("cannot install {tv} on this host")
    }

    #[cfg(nix_store)]
    async fn verify_install(&self, _ctx: &InstallContext, tv: &ToolVersion) -> Result<()> {
        // Hooks run without the publication lock. In particular, an external
        // installs directory may have survived removal of the managed store.
        ensure!(
            self.is_install_path_healthy(&tv.install_path()),
            "the Nix installation for {tv} disappeared before completion"
        );
        Ok(())
    }

    #[cfg(nix_store)]
    fn check_install_resources(&self, tv: &ToolVersion) -> Result<()> {
        // A wrong override or ownership mismatch must leave the existing
        // installation usable. Check before marking it incomplete.
        install::check_uninstall(&tv.install_path())?;
        Ok(())
    }

    /// Without the backend the private prefix cannot be retired, so refuse
    /// before uninstall deletes the slot and leaves the prefix behind.
    #[cfg(all(nix_platform, not(nix_store)))]
    fn check_install_resources(&self, tv: &ToolVersion) -> Result<()> {
        eyre::bail!(
            "removing {tv} requires mise's Nix backend (Linux or macOS, built with the `nix` feature)"
        )
    }

    #[cfg(nix_store)]
    fn cleanup_install_resources(&self, tv: &ToolVersion) -> Result<()> {
        install::uninstall(&tv.install_path())
    }
}

#[cfg(all(test, nix_store))]
mod tests {
    use super::*;

    #[test]
    fn only_accepts_the_indexed_narinfo() {
        let output = Output::lookup("jq", "linux-x64").unwrap();
        assert!(output.check_lock(None).is_err());
        let mut lock = output.lock();
        output.check_lock(Some(&lock)).unwrap();
        lock.url = None;
        output.check_lock(Some(&lock)).unwrap();
        lock.checksum = Some(format!("sha256:{}", "0".repeat(64)));
        assert!(output.check_lock(Some(&lock)).is_err());
        lock = output.lock();
        lock.url = Some("https://example.invalid/cache".into());
        assert!(output.check_lock(Some(&lock)).is_err());
    }
}
