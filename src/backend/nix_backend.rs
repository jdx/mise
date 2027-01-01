//! Explicit, cache-only Nix outputs. Selection is trusted separately from
//! cache signatures, which authenticate objects but not their package names.
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

use async_trait::async_trait;
use jdx_err::{Result, ensure, err};

use crate::args::BackendArg;
use crate::backend::backend_type::BackendType;
use crate::backend::platform_target::PlatformTarget;
use crate::backend::{Backend, OptionSpec, VersionInfo};
use crate::config::{Config, Settings, SettingsExt};
use crate::install_context::InstallContext;
use crate::lockfile::PlatformInfo;
use crate::toolset::{ToolVersion, ToolVersionOptions, missing_platform};

#[cfg(nix_store)]
pub(crate) mod admission;
mod catalog;
#[cfg(nix_store)]
mod certificates;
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
pub(crate) mod status;
#[cfg(nix_store)]
pub(crate) use install::transport as cache_transport;
#[cfg(nix_store)]
pub use roots::NixRoot;
#[cfg(nix_platform)]
pub use roots::NixStoreRemoval;
#[cfg(nix_store)]
pub use roots::report as store_report;
#[cfg(nix_store)]
pub(crate) use roots::{hint_short_root, private};

const CACHE: &str = "https://cache.nixos.org";

/// In the folder of a tool that mise built: a link to the finished build, which keeps it from
/// cleanup. It goes with the folder, and then a later cleanup removes the build.
const BUILT_LINK: &str = ".mise-nix-build";

/// The packages of the tool installed at `slot`, its own and those that it needs.
pub(crate) fn tool_packages(
    slot: &std::path::Path,
) -> impl Iterator<Item = std::path::PathBuf> + use<> {
    [".mise-nix", BUILT_LINK]
        .map(|link| slot.join(link).join("r"))
        .into_iter()
        .flat_map(packages_in)
}

/// What is in `dir`, which holds packages. Nothing if it can't be read.
pub(crate) fn packages_in(dir: std::path::PathBuf) -> impl Iterator<Item = std::path::PathBuf> {
    let entries = std::fs::read_dir(dir).into_iter().flatten();
    entries.filter_map(|entry| Some(entry.ok()?.path()))
}

/// Ask whether the user meant one of `names`, which is not empty.
#[cfg(nix_store)]
fn did_you_mean(names: &[String]) -> String {
    match names {
        [others @ .., last] if !others.is_empty() => {
            format!("Did you mean {} or {last}?", others.join(", "))
        }
        _ => format!("Did you mean {}?", names.concat()),
    }
}

/// Whether the user lets mise build this tool if the cache does not have it.
#[cfg(nix_store)]
fn may_build(tv: &ToolVersion) -> Result<bool> {
    let options = tv.request.options();
    build_option(options.opts.get("build"))
        .map_err(|err| err.wrap_err(format!("tool {}", tv.ba().full())))
}

#[cfg(nix_store)]
fn build_option(value: Option<&toml::Value>) -> Result<bool> {
    match value {
        None => Ok(false),
        Some(toml::Value::Boolean(build)) => Ok(*build),
        // As `mise use` writes it. A number is text by now too, and 1 is not true here.
        Some(toml::Value::String(text)) if text.eq_ignore_ascii_case("true") => Ok(true),
        Some(toml::Value::String(text)) if text.eq_ignore_ascii_case("false") => Ok(false),
        Some(value) => jdx_err::bail!("the `build` option must be true or false, not {value}"),
    }
}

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

    /// The versions this process looked up, unless `refresh`. One command asks
    /// for them several times, and each lookup costs a request to the hosted
    /// index and reads all of nixpkgs again. Lookups of one tool wait for each
    /// other. A new process always asks again, and installs check their version
    /// themselves.
    async fn versions(&self, refresh: bool) -> Result<CatalogVersions> {
        type Known = Arc<tokio::sync::Mutex<Option<CatalogVersions>>>;
        // `backend::get` makes a new backend for each call with a `nix:` name,
        // so the result cannot live in the backend.
        static KNOWN: LazyLock<Mutex<HashMap<String, Known>>> = LazyLock::new(Default::default);
        let known = {
            let mut tools = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
            Arc::clone(tools.entry(self.tool_name()).or_default())
        };
        let mut known = known.lock().await;
        if let Some(versions) = known.as_ref().filter(|_| !refresh) {
            return Ok(versions.clone());
        }
        let versions = Output::versions(&self.tool_name(), &self.get_platform_key()).await;
        #[cfg(nix_store)]
        let versions = versions.map_err(hosted::explain_no_connection);
        let versions = versions?;
        *known = Some(versions.clone());
        Ok(versions)
    }

    async fn version_infos(&self, refresh: bool) -> Result<Vec<VersionInfo>> {
        Settings::get().ensure_experimental(mise_config::experimental::NIX.what)?;
        Ok(self
            .versions(refresh)
            .await?
            .versions
            .into_iter()
            .map(|version| VersionInfo {
                version,
                ..Default::default()
            })
            .collect())
    }

    async fn fetch(
        &self,
        platform: &str,
        version: &str,
        locked: Option<&PlatformInfo>,
        suggest: bool,
    ) -> Result<Output> {
        Settings::get().ensure_experimental(mise_config::experimental::NIX.what)?;
        Output::fetch(&self.tool_name(), platform, version, locked, suggest).await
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
            let version = preferred
                .ok_or_else(|| err!("ambiguous Nix version preference for {}", self.tool_name()))?;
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

    /// Select a build for `output` if the user allows it and the cache does not have it.
    /// `locked` stays as it is with `--locked`: what was locked as signed is never built then.
    #[cfg(nix_store)]
    async fn choose_build(
        &self,
        ctx: &InstallContext,
        tv: &ToolVersion,
        locked: Option<&PlatformInfo>,
        output: Output,
    ) -> Result<Output> {
        let offline = Settings::get().offline();
        let output = if output.is_build()
            || !may_build(tv)?
            || (locked.is_some() && (ctx.locked || offline))
        {
            output
        } else if offline {
            // Nobody can be asked: a finished build, unless a signed copy was installed before.
            let root = roots::installation_root(&output, true)?;
            let signed = install::metadata(&root, &output).try_exists()?;
            output.with_build(!signed)
        } else {
            output.or_build().await?
        };
        if output.is_build() {
            ensure!(
                flake::local_builds_enabled(false),
                "the Nix cache has no build of nix:{}@{}, and nix.local_builds = false forbids to build it",
                output.name(),
                output.version()
            );
            if locked.is_some_and(|info| !catalog::is_build(Some(info))) {
                info!(
                    "the Nix cache does not have nix:{}@{}. mise.lock now says to build it",
                    output.name(),
                    output.version()
                );
            }
        }
        Ok(output)
    }

    /// The error for a platform without an entry, if the lockfile says that the tool is not there.
    fn recorded_as_unsupported(&self, tv: &ToolVersion, platform: &str) -> Option<jdx_err::Report> {
        tv.lock_unsupported_platforms.contains(platform).then(|| {
            jdx_err::err!(
                "nix:{}@{} is not available for {platform}, as the lockfile records (--locked mode)\n\
                 hint: Use another version or backend there, or skip {platform} with the tool's \
                 `os` option",
                self.tool_name(),
                tv.version
            )
        })
    }

    /// The first usable entry from a pinned nixpkgs, for a platform that has none itself.
    fn locked_elsewhere<'a>(&self, tv: &'a ToolVersion) -> Option<&'a PlatformInfo> {
        (tv.lock_platforms.keys())
            .filter_map(|key| Some((key, locked_from_nixpkgs(&tv.lock_platforms, key)?)))
            .find(|(key, info)| catalog::check_entry(&self.tool_name(), key, Some(info)).is_ok())
            .map(|(_, info)| info)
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

    /// Select what to install, and check it.
    async fn prepare(&self, _ctx: &InstallContext, tv: ToolVersion) -> Result<ToolVersion> {
        let platform = self.get_platform_key();
        let locked = tv.lock_platforms.get(&platform);
        if _ctx.locked && locked.is_none() {
            if let Some(error) = self.recorded_as_unsupported(&tv, &platform) {
                return Err(error);
            }
            let (lockfile, hint) = missing_platform(&_ctx.config, &tv.request, &platform);
            let tool = format!("nix:{}@{}", self.tool_name(), tv.version);
            let problem = match lockfile {
                Some(lockfile) => format!("{lockfile} has no entry for {tool} on {platform}"),
                None => format!("no lockfile has an entry for {tool} on {platform}"),
            };
            jdx_err::bail!("{problem} (--locked mode)\nhint: {hint}");
        }
        #[cfg(nix_store)]
        if !may_build(&tv)? && catalog::is_build(locked) {
            let name = self.tool_name();
            // The license matters for the decision, but the answer is the same without it.
            let output = self.fetch(&platform, &tv.version, locked, false).await;
            let licenses = output.and_then(|output| catalog::unfree(&output, true));
            let licenses = licenses.unwrap_or_default().into_iter();
            jdx_err::bail!(
                "mise.lock expects mise to build nix:{name}, but its `build` option is not set. {}{}",
                licenses.map(|line| line + ". ").collect::<String>(),
                catalog::to_build(&name, &tv.version)
            );
        }
        let output = self.fetch(&platform, &tv.version, locked, true).await?;
        // The entry of another platform decides which output of the package this one gets, as
        // when locking.
        #[cfg(nix_store)]
        let output = match self.locked_elsewhere(&tv) {
            Some(info) if locked.is_none() && output.has_choice() => {
                let output = self.fetch(&platform, &tv.version, Some(info), true).await?;
                output.with_build(false)
            }
            _ => output,
        };
        #[cfg(nix_store)]
        let licenses = catalog::unfree(&output, may_build(&tv)?)?;
        #[cfg(nix_store)]
        let output = {
            let output = match locked {
                Some(info) => output.keep_man(info),
                None => output,
            };
            // Before choose_build may replace the entry with one for a build.
            let output = if locked.is_some() {
                output.check_lock(locked)?;
                output
            } else {
                output.or_named(may_build(&tv)?).await?
            };
            self.choose_build(_ctx, &tv, locked, output).await?
        };
        output.ensure_native()?;
        #[cfg(nix_store)]
        for license in licenses {
            info!("{license}");
        }
        ensure!(
            !tv.install_path_is_explicit,
            "Nix outputs require a private user install and cannot use --system, --shared or an explicit destination"
        );
        #[cfg(nix_store)]
        let output = if _ctx.dry_run {
            output
        } else {
            roots::prepare_data()?;
            if output.is_build() {
                // A build has the root of flake builds, and checks it itself.
                output
            } else {
                let root = roots::installation_root(&output, false)?;
                match locked {
                    Some(_) => output,
                    None => output.choose_man(Some(&root)).await?,
                }
            }
        };
        #[cfg(nix_store)]
        if locked.is_none() {
            output.warn_ignored_output(_ctx.dry_run);
        }
        let mut tv = tv;
        #[cfg(nix_store)]
        if output.is_build() && !catalog::is_build(tv.lock_platforms.get(&platform)) {
            // Without a lock entry, or with one that choose_build may replace.
            tv.lock_platforms.insert(platform.clone(), output.lock());
        }
        if let Some(info) = tv.lock_platforms.get(&platform) {
            output.check_lock(Some(info))?;
        } else if !_ctx.locked {
            // Bind an unlocked selection across the wait for the slot lock.
            // Never manufacture a missing --locked entry.
            tv.lock_platforms.insert(platform, output.lock());
        }
        Ok(tv)
    }
}

/// The locked entry of `platform`, if it is from a pinned nixpkgs and not the hosted catalog.
fn locked_from_nixpkgs<'a>(
    platforms: &'a std::collections::BTreeMap<String, PlatformInfo>,
    platform: &str,
) -> Option<&'a PlatformInfo> {
    platforms.get(platform).filter(|info| {
        (info.nix_record.as_deref())
            .is_some_and(|r| r.starts_with("nixpkgs-v1-") || r.starts_with("nixpkgs-build-v1-"))
    })
}

#[async_trait]
impl Backend for NixBackend {
    fn option_spec(&self) -> Option<OptionSpec> {
        Some(OptionSpec::new(&["tool_nix_options"]))
    }

    fn get_type(&self) -> BackendType {
        BackendType::Nix
    }

    fn identity_ignored_options(&self) -> &'static [&'static str] {
        // The package is the same, signed or built.
        &["build"]
    }

    fn ba(&self) -> &Arc<BackendArg> {
        &self.ba
    }

    fn is_install_path_healthy(&self, slot: &std::path::Path) -> bool {
        // MISE_INSTALLS_DIR can outlive the store in the data directory.
        // A surviving slot with a dangling bin link needs a reinstall.
        let held = [".mise-nix", BUILT_LINK].map(|link| slot.join(link).is_dir());
        held.contains(&true) && slot.join("bin").is_dir()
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
        _config: &Arc<Config>,
        _listing_opts: &ToolVersionOptions,
        _selection_opts: &ToolVersionOptions,
        refresh: bool,
        _has_local_version_listing_override: bool,
    ) -> Result<Vec<VersionInfo>> {
        // Every online command rechecks the hosted channel, so nothing is
        // cached on disk.
        self.version_infos(refresh).await
    }

    async fn _list_remote_versions(&self, _: &Arc<Config>) -> Result<Vec<VersionInfo>> {
        self.version_infos(false).await
    }

    async fn list_versions_matching_with_selection_options(
        &self,
        config: &Arc<Config>,
        query: &str,
        selection_opts: &ToolVersionOptions,
        before_date: Option<jiff::Timestamp>,
        refresh: bool,
    ) -> Result<Vec<String>> {
        Settings::get().ensure_experimental(mise_config::experimental::NIX.what)?;
        let order = self.version_order(selection_opts)?;
        let listing = self.versions(refresh).await?;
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
        #[cfg(nix_store)]
        let build = may_build(tv)?;
        let platform = target.to_key();
        let own = locked_from_nixpkgs(&tv.lock_platforms, &platform);
        if let Some(info) = own
            && Settings::safe_mode()
            && let Some(info) = catalog::unevaluated(info)
        {
            // Safe mode does not evaluate nixpkgs, and an install checks the entry anyway.
            return Ok(info);
        }
        // The version stays on the nixpkgs revision it was locked from. A platform that is
        // missing from the entry comes from the revision of the others.
        let usable = |platform: &str, info: &PlatformInfo| {
            catalog::check_entry(&self.tool_name(), platform, Some(info))
        };
        let pinned = match own.map(|info| usable(&platform, info)) {
            Some(Err(error)) => {
                warn_once!(
                    "locking nix:{}@{} again, since mise cannot use its lockfile entry: {error:#}",
                    self.tool_name(),
                    tv.version
                );
                None
            }
            Some(Ok(())) => own,
            // An explicit choice of the index is not overridden by another platform's entry.
            None if tv.lock_platforms.contains_key(&platform) || catalog::only_hosted() => None,
            None => self.locked_elsewhere(tv),
        };
        // Only `mise install` uses the notes about what nixpkgs lacks.
        #[cfg(nix_store)]
        let absence = (tv.use_absence_notes)
            .then(|| {
                let (dir, name) = (self.ba.cache_path(), self.tool_name());
                catalog::Absence::new(dir, &name, &platform, &tv.version, pinned, build).ok()
            })
            .flatten();
        #[cfg(nix_store)]
        let noted = (absence.as_ref())
            .filter(|_| tv.lock_unsupported_platforms.contains(&platform))
            .and_then(|absence| absence.read());
        #[cfg(not(nix_store))]
        let noted = None;
        // This runs for every platform, so don't also look for another package on each.
        Settings::get().ensure_experimental(mise_config::experimental::NIX.what)?;
        let name = self.tool_name();
        let output =
            Output::fetch_unless(&name, &platform, &tv.version, pinned, false, noted).await;
        #[cfg(nix_store)]
        if let Err(error) = &output
            && let Some(catalog::Noted(message)) = error.downcast_ref()
        {
            debug!("{message} (noted by an earlier install)");
            return Err(crate::errors::Error::UnsupportedTarget(message.clone()).into());
        }
        #[cfg(nix_store)]
        let output = output.and_then(|output| {
            catalog::unfree(&output, build)?;
            Ok(output)
        });
        #[cfg(nix_store)]
        if let Err(error) = &output
            && let Some(message) = catalog::left_out(
                error,
                &self.tool_name(),
                &platform,
                &tv.version,
                pinned,
                build,
            )
            .await
        {
            // Lock the platforms that have this version, instead of none.
            if tv.lock_unsupported_platforms.contains(&platform) {
                debug!("{message}");
            } else {
                warn_once!("{message}");
            }
            // In safe mode, only the hosted index was asked. There is no absence then.
            if let Some(absence) = &absence {
                absence.write(&message);
            }
            return Err(crate::errors::Error::UnsupportedTarget(message).into());
        }
        #[cfg(nix_store)]
        let unreachable = |error| match hosted::is_unreachable(&error) {
            true => hosted::explain_no_connection(error).wrap_err(crate::errors::Unreachable),
            false => error,
        };
        #[cfg(nix_store)]
        let output = output.map_err(unreachable).map_err(|error| {
            if platform == self.get_platform_key() {
                error
            } else {
                catalog::not_known(error, &platform)
            }
        });
        let output = output?;
        #[cfg(nix_store)]
        let output = output.or_named(build).await.map_err(unreachable)?;
        #[cfg(nix_store)]
        let output = if !build {
            output.with_build(false)
        } else if own.is_some() && (catalog::is_build(own) || Settings::get().offline()) {
            output
        } else {
            output.or_build().await.map_err(unreachable)?
        };
        #[cfg(nix_store)]
        let output = match own.filter(|_| pinned.is_some()) {
            Some(info) => output.keep_man(info),
            None => {
                // The store tells what is there in offline mode, for the platform it is for.
                let root = (output.ensure_native().ok())
                    .and_then(|()| roots::installation_root(&output, true).ok());
                (output.choose_man(root.as_deref()).await).map_err(unreachable)?
            }
        };
        #[cfg(nix_store)]
        // Man pages can be missing on another platform and installed on this one, so an entry for
        // another platform neither warns about them nor says that this one did.
        let is_new = match output.asks_for_man() {
            true => platform == self.get_platform_key() && (own.is_none() || pinned.is_none()),
            false => pinned.is_none(),
        };
        #[cfg(nix_store)]
        if is_new {
            output.warn_ignored_output(false);
        }
        Ok(output.lock())
    }

    /// An entry from a pinned nixpkgs names its revision and a digest of what was selected
    /// there, so evaluating that revision again gives the same entry. If the digest is wrong,
    /// installs refuse the entry and `mise lock` corrects it. The signed catalog can supersede
    /// its entries, so those are looked up again, which needs no evaluation.
    #[cfg(nix_store)]
    fn kept_lock_info(
        &self,
        tv: &ToolVersion,
        platform: &str,
        locked: &PlatformInfo,
    ) -> Option<PlatformInfo> {
        // The lockfile does not have the `build` option among those that an entry must match.
        // With it, an entry that is not a build becomes one if the cache lost the package.
        if may_build(tv).ok()? != catalog::is_build(Some(locked))
            || self
                .locked_entry_error(tv, platform, Some(locked))
                .is_some()
        {
            return None;
        }
        catalog::unevaluated(locked)
    }

    fn locked_entry_error(
        &self,
        tv: &ToolVersion,
        platform: &str,
        locked: Option<&PlatformInfo>,
    ) -> Option<jdx_err::Report> {
        if locked.is_none()
            && let Some(error) = self.recorded_as_unsupported(tv, platform)
        {
            return Some(error);
        }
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
        let prepared = self.prepare(_ctx, tv).await;
        #[cfg(nix_store)]
        let prepared = prepared.map_err(hosted::explain_no_connection);
        prepared
    }

    #[cfg(nix_store)]
    async fn verify_install_feasible(&self, _ctx: &InstallContext, tv: &ToolVersion) -> Result<()> {
        let output = self.output(tv, &self.get_platform_key()).await?;
        if !output.is_build() {
            roots::installation_root(&output, true)?;
        }
        Ok(())
    }

    #[cfg(nix_store)]
    fn lock_install_publication(
        &self,
        row: Option<&Arc<dyn crate::ui::progress_report::SingleReport>>,
    ) -> Result<Option<std::fs::File>> {
        let data = crate::dirs::DATA.canonicalize()?;
        let lock = || roots::lock_publication(&data).map(Some);
        match row {
            Some(row) => status::shown_in(row.clone(), lock),
            None => lock(),
        }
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
            if output.is_build() {
                let mut env = self.dependency_env(&_ctx.config).await?;
                // Go's settings can be here too. False unsets a variable, and to Go an empty
                // one is the same.
                for (name, value) in tv.install_env() {
                    env.insert(name, value.into_string().unwrap_or_default());
                }
                let is_reinstall = super::previous_install::is_set_aside(&path);
                let built = install::install_built(&output, &path, env, _ctx.pr.clone()).await;
                // As below. This also keeps the previous installation if the build is done.
                let built = built.and_then(|()| Ok(install::check_wanted()?));
                if let Err(err) = built {
                    // Don't report a failure that is only the end of mise. But mise only exits once
                    // a previous installation is back, which returning does.
                    if !is_reinstall {
                        mise_util::wind_down::wait_for_exit().await;
                    }
                    return Err(err);
                }
                tv.lock_platforms.insert(platform, lock);
                return Ok(tv);
            }
            // Ctrl+C, SIGTERM and SIGHUP wait until this has stopped and removed what it made.
            let guard = mise_util::wind_down::installation();
            // A detached blocking task would outlive the slot and publication
            // guards if the caller cancelled this future. Keep the write in
            // this poll while allowing Tokio to schedule other tasks.
            let installed = tokio::task::block_in_place(|| {
                install::check_wanted()?;
                status::shown_in(_ctx.pr.clone(), || install::install(&output, &path))?;
                // An interrupted reinstall keeps the previous installation, also if it is done.
                Ok(install::check_wanted()?)
            });
            if let Err(err) = installed {
                // With a previous installation, the caller puts that back instead.
                if install::check_wanted().is_err() && !super::previous_install::is_set_aside(&path)
                {
                    self.cleanup_install_dirs_on_error(&tv);
                    drop(guard);
                    // As above, this is no failure to report.
                    mise_util::wind_down::wait_for_exit().await;
                }
                let root = roots::installation_root(&output, true)
                    .unwrap_or_else(|_| crate::dirs::DATA.to_path_buf());
                let err = nixpkgs::explain_full_disk(err, &root);
                let err = catalog::explain_not_built(&output, may_build(&tv)?, err).await;
                return Err(hosted::explain_no_connection(err));
            }
            tv.lock_platforms.insert(platform, lock);
            Ok(tv)
        }
        #[cfg(not(nix_store))]
        jdx_err::bail!("cannot install {tv} on this host")
    }

    #[cfg(nix_store)]
    async fn verify_install(&self, _ctx: &InstallContext, tv: &ToolVersion) -> Result<()> {
        // Hooks run without the publication lock. In particular, an external
        // installs directory may have survived removal of the managed store.
        ensure!(
            self.is_install_path_healthy(&tv.install_path()),
            "the Nix installation for {tv} disappeared before completion"
        );
        // This also runs when a tool named by the user is already installed.
        // The programs work without the links, except those that need them.
        if let Err(err) = install::complete_slot(&tv.install_path()) {
            warn!("cannot complete the Nix installation for {tv}: {err:#}");
        }
        certificates::update();
        Ok(())
    }

    /// The private copy stays where it is, and the slot that is moved aside still links to it.
    #[cfg(nix_store)]
    fn prepare_set_aside(
        &self,
        tv: &ToolVersion,
        aside: &std::path::Path,
    ) -> Result<Option<Box<dyn std::any::Any + Send>>> {
        install::prepare_set_aside(&tv.install_path(), aside)?;
        // Installing blocks its thread, so mise would exit before the slot is back. SIGTERM
        // would even end it at once.
        Ok(Some(Box::new(mise_util::wind_down::replacement())))
    }

    #[cfg(nix_store)]
    fn cleanup_set_aside(&self, aside: &std::path::Path, slot: &std::path::Path) -> Result<()> {
        install::uninstall_aside(aside, slot)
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
        jdx_err::bail!(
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

    #[cfg(nix_store)]
    #[test]
    fn the_build_option_is_a_boolean() {
        assert!(!build_option(None).unwrap());
        for (value, build) in [
            (true.into(), true),
            (false.into(), false),
            ("true".into(), true),
            ("false".into(), false),
        ] {
            assert_eq!(build_option(Some(&value)).unwrap(), build, "{value}");
        }
        for value in [
            "yes".into(),
            "".into(),
            "1".into(),
            1.into(),
            toml::Value::Array(vec![]),
        ] {
            let err = build_option(Some(&value)).unwrap_err().to_string();
            assert!(
                err.contains("`build` option must be true or false"),
                "{err}"
            );
        }
    }

    #[cfg(any(
        all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ),
        all(target_os = "macos", target_arch = "aarch64")
    ))]
    #[tokio::test]
    async fn one_process_looks_up_the_versions_of_a_tool_once() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("source.nar");
        let module = r#"{ system, ... }: { listed-once = derivation {
          inherit system; name = "listed-once"; builder = "/unused";
        } // { version = "2.3"; meta.mainProgram = "listed-once"; }; }"#;
        let nar = jdix_store::source::nar_from_files([("default.nix", module.as_bytes(), false)])?;
        std::fs::write(&file, &nar)?;
        let mut env = mise_util::testing::EnvVarGuard::new();
        env.set("MISE_NIX_INDEX", "nixpkgs");
        env.set("MISE_NIXPKGS_NAR", &file);
        env.set("MISE_NIXPKGS_NAR_HASH", jdix_store::source::nar_hash(&nar));
        let backend = || NixBackend::from_arg("nix:listed-once".into());
        let report = mise_util::testing::RecordingReport::default();
        let first = backend();
        let versions = crate::ui::resolve_progress::scope(
            Some(Box::new(report.clone())),
            first.versions(false),
        );
        assert_eq!(versions.await?.versions, ["2.3"]);
        let steps = ["loading nixpkgs", "evaluating nixpkgs"];
        let steps = steps.map(|step| format!("resolving · {step}"));
        assert_eq!(*report.0.lock().unwrap(), steps);
        // Any further lookup would fail.
        std::fs::write(&file, b"bad")?;
        assert_eq!(backend().versions(false).await?.versions, ["2.3"]);
        assert!(backend().versions(true).await.is_err());
        let other = NixBackend::from_arg("nix:listed-never".into());
        assert!(other.versions(false).await.is_err());
        Ok(())
    }

    #[test]
    fn only_a_complete_entry_from_nixpkgs_is_kept_without_evaluation() {
        use confique::Layer;
        let _guard = crate::test::SettingsGuard::lock();
        // Another test sets the variables that choose the index and nixpkgs.
        let _env = mise_util::testing::EnvVarGuard::new();
        let mut settings = crate::config::settings::SettingsPartial::empty();
        settings.experimental = Some(true);
        Settings::reset(Some(settings));
        let backend = NixBackend::from_arg("nix:sample".into());
        let tv = |build: bool| {
            let mut options = crate::toolset::ToolVersionOptions::default();
            if build {
                options.opts.insert("build".into(), true.into());
            }
            let request = crate::toolset::ToolRequest::new_with_options(
                Arc::new("nix:sample".into()),
                "1.0",
                options,
                crate::toolset::ToolSource::Argument,
            )
            .unwrap();
            ToolVersion::new(request, "1.0".into())
        };
        let digest = "0".repeat(64);
        let source = nixpkgs::source_hash().unwrap();
        let checksum = hex::encode(nixpkgs::digest(&source).unwrap());
        let source = nixpkgs::locked_source(&source).unwrap();
        let entry = |prefix: &str| PlatformInfo {
            url: source.url(),
            checksum: Some(format!("sha256:{checksum}")),
            nix_record: Some(format!("{prefix}{digest}")),
            ..Default::default()
        };
        let kept = |build, info: &PlatformInfo| {
            (backend.kept_lock_info(&tv(build), "macos-arm64", info)).map(|kept| kept.nix_record)
        };
        let (signed, built) = (
            entry("nixpkgs-v1-sha256:"),
            entry("nixpkgs-build-v1-sha256:"),
        );
        assert_eq!(kept(false, &signed), Some(signed.nix_record.clone()));
        assert_eq!(kept(true, &built), Some(built.nix_record.clone()));
        // The `build` option changed.
        assert_eq!(kept(true, &signed), None);
        assert_eq!(kept(false, &built), None);
        // The signed catalog can have another record by now.
        assert_eq!(kept(false, &entry("v1-sha256:")), None);
        // An incomplete entry, or one that no install accepts.
        let changed = |change: fn(&mut PlatformInfo)| {
            let mut info = signed.clone();
            change(&mut info);
            kept(false, &info)
        };
        assert_eq!(changed(|info| info.nix_record = None), None);
        assert_eq!(changed(|info| info.checksum = None), None);
        assert_eq!(
            changed(|info| info.checksum = Some(format!("sha256:{}", "0".repeat(64)))),
            None
        );
        assert_eq!(
            changed(|info| info.url = Some("https://example.invalid/nixpkgs".into())),
            None
        );
        assert_eq!(changed(|info| info.nix_man = Some("wrong".into())), None);
        // There is no such package for this platform.
        assert!((backend.kept_lock_info(&tv(false), "windows-x64", &signed)).is_none());
    }

    #[test]
    fn only_accepts_the_indexed_narinfo() {
        let output = Output::lookup("jq", "linux-x64").unwrap();
        assert!(output.check_lock(None).is_err());
        let mut lock = output.lock();
        output.check_lock(Some(&lock)).unwrap();
        lock.url = None;
        output.check_lock(Some(&lock)).unwrap();
        for record in [None, Some(format!("v1-sha256:{}", "0".repeat(64)))] {
            lock.nix_record = record;
            let error = output.check_lock(Some(&lock)).unwrap_err().to_string();
            assert!(error.contains("run `mise lock nix:jq`"), "{error}");
        }
        lock = output.lock();
        lock.checksum = Some(format!("sha256:{}", "0".repeat(64)));
        let error = output.check_lock(Some(&lock)).unwrap_err().to_string();
        assert!(error.contains("run `mise lock nix:jq`"), "{error}");
        lock = output.lock();
        lock.url = Some("https://example.invalid/cache".into());
        assert!(output.check_lock(Some(&lock)).is_err());
    }
}
