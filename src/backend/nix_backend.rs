//! Explicit, cache-only Nix outputs. Selection is trusted separately from
//! cache signatures, which authenticate objects but not their package names.
use std::sync::Arc;

use async_trait::async_trait;
use eyre::{Result, ensure};

use crate::args::BackendArg;
use crate::backend::backend_type::BackendType;
use crate::backend::platform_target::PlatformTarget;
use crate::backend::{Backend, OptionSpec, VersionInfo};
use crate::config::{Config, Settings};
use crate::install_context::InstallContext;
use crate::lockfile::PlatformInfo;
use crate::toolset::{ToolVersion, ToolVersionOptions};

mod catalog;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod hosted;
use catalog::Output;

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod install;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod roots;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use roots::NixStoreRemoval;

const CACHE: &str = "https://cache.nixos.org";

#[derive(Debug)]
pub(crate) struct NixBackend {
    ba: Arc<BackendArg>,
}

impl NixBackend {
    pub(crate) fn from_arg(ba: BackendArg) -> Self {
        Self { ba: Arc::new(ba) }
    }

    async fn fetch(&self, platform: &str, version: Option<&str>) -> Result<Output> {
        Settings::get().ensure_experimental(mise_config::experimental::NIX.what)?;
        Output::fetch(&self.tool_name(), platform, version).await
    }

    fn catalog_matches(
        &self,
        mut versions: Vec<String>,
        query: &str,
        filter_prereleases: bool,
    ) -> Result<Vec<String>> {
        // The signed preference is last, even for a nonnumeric version.
        if query == "latest" {
            return Ok(versions.pop().into_iter().collect());
        }
        let preferred = versions.last().cloned();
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

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn output(&self, version: &str, platform: &str) -> Result<Output> {
        Settings::get().ensure_experimental(mise_config::experimental::NIX.what)?;
        Output::cached(&self.tool_name(), platform, version)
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
        let Some(identity) = &info.nix_record else {
            return Ok(false);
        };
        let receipt = tv.install_path().join(".mise-nix-record");
        Ok(receipt
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.len() == identity.len() as u64)
            && std::fs::read_to_string(receipt).is_ok_and(|actual| actual == *identity))
    }

    fn versions_host_tool(&self) -> std::result::Result<String, String> {
        Err("Nix versions come from the signed catalog".to_owned())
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
                .into_iter()
                .map(|version| VersionInfo {
                    version,
                    ..Default::default()
                })
                .collect(),
        )
    }

    async fn match_request(
        &self,
        _config: &Arc<Config>,
        versions: Vec<String>,
        query: &str,
        _selection_opts: &ToolVersionOptions,
        filter_prereleases: bool,
    ) -> Result<Vec<String>> {
        self.catalog_matches(versions, query, filter_prereleases)
    }

    async fn resolve_lock_info(
        &self,
        tv: &ToolVersion,
        target: &PlatformTarget,
    ) -> Result<PlatformInfo> {
        Ok(self
            .fetch(&target.to_key(), Some(&tv.version))
            .await?
            .lock())
    }

    fn locked_entry_error(
        &self,
        tv: &ToolVersion,
        platform: &str,
        locked: Option<&PlatformInfo>,
    ) -> Option<eyre::Report> {
        Settings::get()
            .ensure_experimental(mise_config::experimental::NIX.what)
            .and_then(|()| catalog::check_entry(&self.tool_name(), platform, &tv.version, locked))
            .err()
    }

    async fn prepare_install_version(
        &self,
        _ctx: &InstallContext,
        tv: ToolVersion,
    ) -> Result<ToolVersion> {
        let platform = self.get_platform_key();
        let output = self.fetch(&platform, Some(&tv.version)).await?;
        output.ensure_native()?;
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
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if !_ctx.dry_run {
            roots::prepare_data()?;
            roots::installation_root(&output, false)?;
        }
        Ok(tv)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    async fn verify_install_feasible(&self, _ctx: &InstallContext, tv: &ToolVersion) -> Result<()> {
        roots::installation_root(&self.output(&tv.version, &self.get_platform_key())?, true)?;
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn lock_install_publication(&self) -> Result<Option<std::fs::File>> {
        roots::lock_publication(&crate::dirs::DATA.canonicalize()?).map(Some)
    }

    async fn install_version_(
        &self,
        _ctx: &InstallContext,
        tv: ToolVersion,
    ) -> Result<ToolVersion> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let mut tv = tv;
            let platform = self.get_platform_key();
            let output = self.output(&tv.version, &platform)?;
            output.check_lock(tv.lock_platforms.get(&platform))?;
            let path = tv.install_path();
            let lock = output.lock();
            // A detached blocking task would outlive the slot and publication
            // guards if the caller cancelled this future. Keep the write in
            // this poll while allowing Tokio to schedule other tasks.
            tokio::task::block_in_place(|| install::install(&output, &path))?;
            tv.lock_platforms.insert(platform, lock);
            Ok(tv)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        eyre::bail!("cannot install {tv} on this host")
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    async fn verify_install(&self, _ctx: &InstallContext, tv: &ToolVersion) -> Result<()> {
        // Hooks run without the publication lock. In particular, an external
        // installs directory may have survived removal of the managed store.
        ensure!(
            self.is_install_path_healthy(&tv.install_path()),
            "the Nix installation for {tv} disappeared before completion"
        );
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn check_install_resources(&self, tv: &ToolVersion) -> Result<()> {
        // A wrong override or ownership mismatch must leave the existing
        // installation usable. Check before marking it incomplete.
        install::check_uninstall(&tv.install_path())?;
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn cleanup_install_resources(&self, tv: &ToolVersion) -> Result<()> {
        install::uninstall(&tv.install_path())
    }
}

#[cfg(test)]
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
