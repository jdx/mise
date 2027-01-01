use super::CACHE;
use crate::lockfile::PlatformInfo;
use jdix_lib::nix::catalog::{self, InstallRecord, Shard};
use jdx_err::{Result, ensure, err};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    Automatic,
    Hosted,
    #[cfg(nix_store)]
    Nixpkgs,
}

impl Source {
    fn configured() -> Result<Self> {
        Self::from_index(std::env::var_os("MISE_NIX_INDEX").as_deref())
    }

    fn from_index(index: Option<&std::ffi::OsStr>) -> Result<Self> {
        match index {
            None => Ok(Self::Automatic),
            Some(name) if name == "hosted" => Ok(Self::Hosted),
            #[cfg(nix_store)]
            Some(name) if name == "nixpkgs" => Ok(Self::Nixpkgs),
            #[cfg(not(nix_store))]
            Some(name) if name == "nixpkgs" => {
                jdx_err::bail!(
                    "MISE_NIX_INDEX=nixpkgs requires mise's Nix backend (Linux or macOS, built with the `nix` feature)"
                )
            }
            _ => jdx_err::bail!("MISE_NIX_INDEX must be hosted or nixpkgs"),
        }
    }

    // Only automatic, unlocked lookups can change sources.
    fn allows_fallback(self, locked: Option<&PlatformInfo>) -> bool {
        self == Self::Automatic && locked.is_none()
    }
}

#[cfg(nix_store)]
mod absence;
#[cfg(nix_store)]
mod native;
#[cfg(nix_store)]
pub(super) use absence::{Absence, Noted};
#[cfg(all(test, nix_store))]
pub(super) use native::fallback_error;
#[cfg(nix_store)]
pub(super) use native::{
    Immovable, explain_not_built, is_build, left_out, not_known, to_build, unfree,
};

enum Record {
    Indexed(Box<InstallRecord>),
    #[cfg(nix_store)]
    Native(std::sync::Arc<jdix_lib::nix::nixpkgs::Tool>),
}

#[cfg(nix_store)]
pub(super) enum Pin<'a> {
    Indexed(catalog::Output<'a>),
    Native(&'a jdix_lib::nix::nixpkgs::Tool),
}

pub(super) struct Output {
    record: Record,
    url: Option<String>,
    platform: &'static str,
    identity: String,
    /// The digest of the output with the man pages, if they are installed too. Always none
    /// for the hosted catalog, which has no rows for them.
    man: Option<String>,
    /// The cache did not have it when it was selected, so mise may build it.
    #[cfg(nix_store)]
    build: bool,
    /// The unfree packages that it needs, itself included. The record in the lockfile covers
    /// them, since its derivation can only be evaluated with the same ones.
    #[cfg(nix_store)]
    unfree: Vec<jdix_lib::nix::nixpkgs::Unfree>,
    /// The output that the name stands for, if this is another one and no lockfile entry
    /// decided. See [Output::or_named].
    #[cfg(nix_store)]
    named: Option<native::Named>,
    /// Why this is not the output that the name stands for, if mise could not find out.
    #[cfg(nix_store)]
    not_named: Option<String>,
}

/// What the cache's list of files says about each of `outputs`: whether it shows a program, or
/// none if there is no list. Asks only once for each in this run, also if that fails, so that all
/// platforms of a lockfile entry get the same answer.
#[cfg(nix_store)]
async fn shown_programs(outputs: &[Output]) -> Result<Vec<Option<bool>>> {
    use super::hosted::Failure;
    use std::collections::HashMap;
    type Answers = HashMap<String, Result<Option<bool>, Failure>>;
    static ANSWERS: std::sync::LazyLock<tokio::sync::Mutex<Answers>> =
        std::sync::LazyLock::new(Default::default);
    let mut answers = ANSWERS.lock().await;
    let mut shown = Vec::new();
    for tool in outputs.iter().filter_map(Output::tool) {
        let path = &tool.output().record().store_path;
        if !answers.contains_key(path) {
            let asked = path.clone();
            let list = look_up(move || super::install::lists_program(&asked));
            answers.insert(path.clone(), list.await.map_err(Failure::from));
        }
        shown.push(answers[path].clone()?);
    }
    Ok(shown)
}

/// Run `ask` on a thread that may block.
#[cfg(nix_store)]
async fn look_up<T: Send + 'static>(ask: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    let answer = answer(tokio::task::spawn_blocking(ask)).await;
    // While another tool is being installed, an interrupt also ends the downloads of this one,
    // and mise then only waits for that tool.
    if answer.is_err() {
        mise_util::wind_down::wait_for_exit().await;
    }
    answer
}

/// The result of `task`. Nothing cancels it but the end of mise, for example after Ctrl+C. That
/// is no failure to report, so then this never returns.
#[cfg(nix_store)]
async fn answer<T>(
    task: impl Future<Output = Result<Result<T>, tokio::task::JoinError>>,
) -> Result<T> {
    match task.await {
        Err(err) if err.is_cancelled() => std::future::pending().await,
        answer => answer?,
    }
}

#[derive(Debug, Clone)]
pub(super) struct CatalogVersions {
    pub(super) versions: Vec<String>,
    pub(super) preferred: Option<String>,
}

fn target(name: &str, platform: &str) -> Result<(&'static str, &'static str)> {
    match platform {
        "linux-x64" | "linux-x64-musl" => Ok(("linux-x64", "x86_64-linux")),
        // The hosted catalog has no rows for this system yet, so its tools come
        // from the pinned nixpkgs.
        "linux-arm64" | "linux-arm64-musl" => Ok(("linux-arm64", "aarch64-linux")),
        "macos-arm64" => Ok(("macos-arm64", "aarch64-darwin")),
        _ => Err(unsupported(name, platform)),
    }
}

pub(super) fn unsupported(name: &str, platform: &str) -> jdx_err::Report {
    crate::errors::Error::UnsupportedTarget(format!(
        "no indexed Nix output for nix:{name} on {platform}"
    ))
    .into()
}

// Latest is a publisher decision. A concrete version must select the same
// output on replay, including when a newer version has become preferred.
fn preferred<'a>(name: &str, record: Option<&'a InstallRecord>) -> Result<(&'a str, &'a str)> {
    let r = &record
        .ok_or_else(|| err!("ambiguous Nix version preference for {name}"))?
        .resolution;
    ensure!(
        r.tool == name && r.attr == name && matches!(r.output.as_str(), "bin" | "out"),
        "invalid preferred Nix output for {name}"
    );
    ensure!(
        r.version != "latest",
        "expected a concrete Nix version for {name}"
    );
    Ok((&r.version, &r.output))
}

fn identity(record: &InstallRecord) -> Result<String> {
    // Hash the v2 catalog row, including the flake, output and prefix budget.
    // Keep the narinfo checksum available for normal artifact verification.
    Ok(format!(
        "v1-sha256:{}",
        hex::encode(Sha256::digest(serde_json::to_vec(record)?))
    ))
}

/// `mise lock --check` runs offline, including on a fresh checkout. The
/// hosted catalog is authenticated during install preparation and the
/// selected record is checked again under the publication lock.
pub(super) fn check_entry(name: &str, platform: &str, info: Option<&PlatformInfo>) -> Result<()> {
    let source = Source::configured()?;
    #[cfg(nix_store)]
    if info.is_some() && native::replay(source, info)? {
        target(name, platform)?;
        return Ok(());
    }
    match source {
        #[cfg(nix_store)]
        Source::Nixpkgs => jdx_err::bail!("missing nixpkgs lock"),
        Source::Automatic | Source::Hosted => {
            target(name, platform)?;
            check_hosted_pin(info)
        }
    }
}

/// Whether the user chose the hosted index, so that nothing else is looked up unless its own
/// lock entry says so.
pub(super) fn only_hosted() -> bool {
    matches!(Source::configured(), Ok(Source::Hosted))
}

/// What an entry from nixpkgs says, to write it again without evaluating it. Only what
/// [Output::lock] writes: locking downloads any other artifact without a strong checksum, and
/// in safe mode nobody has reviewed the URLs of the entry.
pub(super) fn unevaluated(info: &PlatformInfo) -> Option<PlatformInfo> {
    ["nixpkgs-v1-sha256:", "nixpkgs-build-v1-sha256:"]
        .into_iter()
        .find(|prefix| check_pin(Some(info), prefix).is_ok())?;
    Some(PlatformInfo {
        url: info.url.clone(),
        checksum: info.checksum.clone(),
        nix_record: info.nix_record.clone(),
        nix_man: info.nix_man.clone(),
        ..Default::default()
    })
}

// The record digest covers the evaluated selection. Keep its independently
// checked source checksum alongside it, so switching both the configured
// source and the lock checksum cannot reuse an earlier installation.
pub(super) fn receipt(info: &PlatformInfo) -> Result<String> {
    let identity = info
        .nix_record
        .as_deref()
        .ok_or_else(|| err!("missing Nix record"))?;
    #[cfg(nix_store)]
    if identity.starts_with(native::PREFIX) || is_build(Some(info)) {
        let checksum = info
            .checksum
            .as_deref()
            .ok_or_else(|| err!("missing nixpkgs checksum"))?;
        return Ok(format!("{identity}\n{checksum}"));
    }
    Ok(identity.to_owned())
}

fn check_hosted_pin(info: Option<&PlatformInfo>) -> Result<()> {
    check_pin(info, "v1-sha256:")?;
    if let Some(url) = info.and_then(|i| i.url.as_ref()) {
        let hash = url
            .strip_prefix(CACHE)
            .and_then(|s| s.strip_prefix('/'))
            .and_then(|s| s.strip_suffix(".narinfo"));
        ensure!(
            hash.is_some_and(|h| h.len() == 32
                && h.bytes()
                    .all(|b| b"0123456789abcdfghijklmnpqrsvwxyz".contains(&b))),
            "invalid Nix cache URL in mise.lock"
        );
    }
    Ok(())
}

fn check_pin(info: Option<&PlatformInfo>, record_prefix: &str) -> Result<()> {
    fn digest(value: Option<&str>, prefix: &str) -> bool {
        value.and_then(|s| s.strip_prefix(prefix)).is_some_and(|s| {
            s.len() == 64
                && s.bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        })
    }
    let info = info.ok_or_else(|| jdx_err::err!("missing Nix lock entry"))?;
    ensure!(
        digest(info.nix_record.as_deref(), record_prefix),
        "missing or invalid Nix record in mise.lock"
    );
    ensure!(
        digest(info.checksum.as_deref(), "sha256:"),
        "missing or invalid Nix catalog checksum in mise.lock"
    );
    #[cfg(nix_store)]
    ensure!(
        record_prefix != native::PREFIX
            || info.nix_man.is_none()
            || digest(info.nix_man.as_deref(), record_prefix),
        "invalid Nix man page record in mise.lock"
    );
    Ok(())
}

impl Output {
    /// With `_suggest`, an error about the version can name another package that has it.
    pub(super) async fn fetch(
        name: &str,
        platform: &str,
        version: &str,
        locked: Option<&PlatformInfo>,
        _suggest: bool,
    ) -> Result<Self> {
        Self::fetch_unless(name, platform, version, locked, _suggest, None).await
    }

    /// Like [Self::fetch], but fail with [Noted] instead of evaluating nixpkgs if `_absent` is
    /// the message that it does not have the tool. The hosted index is asked as usual.
    pub(super) async fn fetch_unless(
        name: &str,
        platform: &str,
        version: &str,
        locked: Option<&PlatformInfo>,
        _suggest: bool,
        _absent: Option<String>,
    ) -> Result<Self> {
        let source = Source::configured()?;
        #[cfg(nix_store)]
        if native::replay(source, locked)? {
            if let Some(message) = _absent {
                return Err(Noted(message).into());
            }
            let output = native::evaluate(name, platform, Some(version), locked, _suggest).await?;
            return Ok(output.with_build(is_build(locked)));
        }
        let automatic = source.allows_fallback(locked);
        let exact = version.to_owned();
        let locked = locked.is_some();
        let select = move |name: &str, platform: &'static str, shard: &Shard| {
            #[cfg(nix_store)]
            if automatic && Self::missing_version(name, platform, &exact, shard)? {
                return Err(native::MissingVersion.into());
            }
            Self::select(name, platform, Some(&exact), shard)
        };
        let result = Self::fetch_with(name, platform, automatic, locked, select).await;
        #[cfg(nix_store)]
        if automatic && native::fallback(&result) {
            if let Some(message) = _absent
                && !(result.as_ref()).is_err_and(|e| e.is::<super::hosted::Unavailable>())
            {
                return Err(Noted(message).into());
            }
            let output = native::evaluate(name, platform, Some(version), None, _suggest)
                .await
                .map_err(native::fallback_error);
            // The index may have the version once it is reachable again.
            return match result {
                Err(outage) if outage.is::<super::hosted::Unavailable>() => {
                    output.map_err(|error| error.wrap_err(super::hosted::Unavailable))
                }
                _ => output,
            };
        }
        result
    }

    pub(super) async fn versions(name: &str, platform: &str) -> Result<CatalogVersions> {
        let source = Source::configured()?;
        #[cfg(nix_store)]
        if source == Source::Nixpkgs {
            return native::versions(name, platform).await;
        }
        let automatic = source.allows_fallback(None);
        let result = Self::fetch_with(name, platform, automatic, false, Self::listing).await;
        #[cfg(nix_store)]
        if automatic && native::fallback(&result) {
            return native::versions(name, platform)
                .await
                .map_err(native::fallback_error);
        }
        result
    }

    // Refresh and read once so all candidates and the preference come from
    // the same authenticated shard, even if another process updates it.
    async fn fetch_with<T: Send + 'static>(
        name: &str,
        platform: &str,
        _automatic: bool,
        _locked: bool,
        read: impl FnOnce(&str, &'static str, &Shard) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let (platform, system) = target(name, platform)?;
        #[cfg(nix_store)]
        {
            use super::hosted::Request;
            let request = match (_automatic, _locked) {
                (true, _) => Request::Automatic,
                (false, true) => Request::Locked,
                (false, false) => Request::Exact,
            };
            let name = name.to_owned();
            look_up(move || {
                super::hosted::lookup(&name, system, request, |shard| read(&name, platform, shard))
            })
            .await
        }
        #[cfg(not(nix_store))]
        {
            let _ = (platform, system, read);
            jdx_err::bail!(
                "the hosted Nix index requires mise's Nix backend (Linux or macOS, built with the `nix` feature)"
            )
        }
    }

    // A verified shard can establish absence only for a tool it actually
    // serves. A version with unsupported outputs is not absent. Keep exact
    // hits independent of the preference and avoid scanning on that path.
    #[cfg(nix_store)]
    fn missing_version(
        name: &str,
        platform: &'static str,
        version: &str,
        shard: &Shard,
    ) -> Result<bool> {
        if version == "latest"
            || shard.lookup(name, version, "bin").is_some()
            || shard.lookup(name, version, "out").is_some()
            || shard.versions(name).any(|v| v == version)
        {
            return Ok(false);
        }
        let listing = Self::listing(name, platform, shard)?;
        Ok(!listing.versions.is_empty())
    }

    // A shard can serve exact versions without authorizing a preference.
    // Keep the signed preference separate from the listing order.
    fn listing(name: &str, platform: &'static str, shard: &Shard) -> Result<CatalogVersions> {
        let preferred = if shard.preferred_install().is_some() {
            Some(
                Self::select(name, platform, None, shard)?
                    .version()
                    .to_owned(),
            )
        } else {
            None
        };
        let versions = shard
            .versions(name)
            .filter(|&version| version != "latest" && Some(version) != preferred.as_deref())
            .filter(|version| {
                ["bin", "out"]
                    .iter()
                    .any(|output| shard.lookup(name, version, output).is_some())
            })
            .chain(preferred.as_deref())
            .map(str::to_owned)
            .collect();
        Ok(CatalogVersions {
            versions,
            preferred,
        })
    }

    #[cfg(nix_store)]
    pub(super) async fn cached(
        name: &str,
        platform: &str,
        version: &str,
        locked: Option<&PlatformInfo>,
    ) -> Result<Self> {
        let output = if native::replay(Source::configured()?, locked)? {
            native::evaluate(name, platform, Some(version), locked, false)
                .await?
                .with_build(is_build(locked))
        } else {
            let (platform, system) = target(name, platform)?;
            super::hosted::with_cached(name, system, |shard| {
                Self::select(name, platform, Some(version), shard)
            })?
        };
        let output = match locked {
            Some(info) => output.keep_man(info),
            None => output,
        };
        output.check_lock(locked)?;
        Ok(output)
    }

    fn select(
        name: &str,
        platform: &'static str,
        version: Option<&str>,
        shard: &Shard,
    ) -> Result<Self> {
        let (_, system) = target(name, platform)?;
        let (version, expected) = if let Some(version) = version {
            (version, None)
        } else {
            let (version, output) = preferred(name, shard.preferred_install())?;
            (version, Some(output))
        };
        let output = if shard.lookup(name, version, "bin").is_some() {
            "bin"
        } else {
            "out"
        };
        ensure!(
            expected.is_none_or(|expected| expected == output),
            "preferred Nix output for {name} disagrees with its concrete selection"
        );
        let pin =
            catalog::select(shard, name, system, name, [version], output).map_err(|e| match e {
                catalog::SelectError::NoMatch => unsupported(name, platform),
                _ => e.into(),
            })?;
        let record = pin.record().clone();
        let key = jdix_lib::narinfo_path(&record.resolution.store_path)
            .ok_or_else(|| err!("invalid Nix output path for {name}"))?;
        Ok(Self {
            identity: identity(&record)?,
            record: Record::Indexed(Box::new(record)),
            url: Some(format!("{CACHE}/{key}")),
            platform,
            man: None,
            #[cfg(nix_store)]
            build: false,
            #[cfg(nix_store)]
            unfree: Vec::new(),
            #[cfg(nix_store)]
            named: None,
            #[cfg(nix_store)]
            not_named: None,
        })
    }

    /// Install man pages only if `locked` names them. An existing entry never gains them, so
    /// installs don't change it.
    #[cfg(nix_store)]
    pub(super) fn keep_man(mut self, locked: &PlatformInfo) -> Self {
        self.man = (locked.nix_man.as_ref()).and_then(|_| self.available_man());
        self
    }

    /// For a new selection: install the man pages too, unless the cache has no build of them.
    /// Any other answer of the cache is an error. In offline mode, which asks nobody, install
    /// them only if they are in the store. `root` is where this output is installed.
    #[cfg(nix_store)]
    pub(super) async fn choose_man(mut self, root: Option<&std::path::Path>) -> Result<Self> {
        self.man = self.available_man();
        let Some(man) = self.man_output() else {
            return Ok(self);
        };
        let path = man.record().store_path.clone();
        let metadata = root.map(|root| super::install::metadata(root, &self));
        let available = look_up(move || super::install::is_available(&path, metadata))
            .await
            .map_err(|error| {
                error.wrap_err(format!(
                    "cannot find out whether nix:{} has man pages to install",
                    self.name()
                ))
            })?;
        if !available {
            debug!(
                "nix:{} is installed without man pages: {}",
                self.name(),
                if super::install::is_offline() {
                    "mise is offline and they are not in the store"
                } else {
                    "the cache has no build of them"
                }
            );
            self.man = None;
        }
        Ok(self)
    }

    /// The digest of the man pages of this selection, whether or not they are installed. None for
    /// a build, which has only the output with the programs.
    #[cfg(nix_store)]
    fn available_man(&self) -> Option<String> {
        match &self.record {
            Record::Indexed(_) => None,
            Record::Native(_) if self.build => None,
            Record::Native(tool) => native::man_identity(tool, self.url.as_deref()),
        }
    }

    /// The output with the man pages, if they are installed too.
    #[cfg(nix_store)]
    pub(super) fn man_output(&self) -> Option<&jdix_lib::nix::nixpkgs::Output> {
        self.man.as_ref()?;
        match &self.record {
            Record::Indexed(_) => None,
            Record::Native(tool) => tool.man_output(),
        }
    }

    #[cfg(nix_store)]
    pub(super) fn with_pin<T>(&self, consume: impl FnOnce(Pin<'_>) -> Result<T>) -> Result<T> {
        let record = match &self.record {
            Record::Indexed(record) => record,
            Record::Native(tool) => return consume(Pin::Native(tool)),
        };
        let r = &record.resolution;
        super::hosted::with_cached(&r.tool, &r.system, |shard| {
            consume(Pin::Indexed(catalog::select_locked(
                shard, &r.tool, &r.system, &r.attr, &r.version, &r.output, record,
            )?))
        })
    }

    /// Whether mise builds it if the cache still does not have it.
    #[cfg(nix_store)]
    pub(super) fn is_build(&self) -> bool {
        self.build
    }

    /// What the hosted index has, the cache has, so only a package from nixpkgs changes.
    #[cfg(nix_store)]
    pub(super) fn with_build(mut self, build: bool) -> Self {
        if let Record::Native(_) = self.record {
            let prefix = if build {
                native::BUILD_PREFIX
            } else {
                native::PREFIX
            };
            self.identity = format!("{prefix}{}", self.metadata_key());
            self.build = build;
            if build {
                self.man = None;
            }
        }
        self
    }

    /// Ask the cache for the package, and select a build if it surely has none. Any other
    /// answer than that is no reason to build.
    #[cfg(nix_store)]
    pub(super) async fn or_build(self) -> Result<Self> {
        let Some(tool) = self.tool() else {
            return Ok(self);
        };
        let path = tool.output().record().store_path.clone();
        let fetch = super::install::transport();
        let missing = look_up(move || super::install::is_missing(fetch, &path)).await?;
        Ok(self.with_build(missing))
    }

    /// The names of the unfree packages that it needs, itself included.
    #[cfg(nix_store)]
    pub(super) fn unfree_names(&self) -> Vec<String> {
        self.unfree.iter().map(|p| p.name.clone()).collect()
    }

    /// Whether the name stands for another output than this one, and no lockfile entry decided.
    #[cfg(nix_store)]
    pub(super) fn has_choice(&self) -> bool {
        self.named.is_some()
    }

    /// Select the output that the name stands for, as `nc` of libressl for netcat, if the cache
    /// shows a program in it for each platform that has the package and can be in the lockfile
    /// entry. So one entry has the same output for all, whatever the order they are locked in.
    /// With `build`, an output that the cache does not have is fine, too, since mise can build it.
    /// Only for a new selection: a lockfile entry keeps the output it has.
    #[cfg(nix_store)]
    pub(super) async fn or_named(mut self, build: bool) -> Result<Self> {
        let Some(named) = self.named.take() else {
            return Ok(self);
        };
        let select = |tool: &std::sync::Arc<jdix_lib::nix::nixpkgs::Tool>, platform| {
            native::from_tool(tool.clone(), platform, None, self.url.clone(), None)
        };
        let mut own = select(&named.own, self.platform)?;
        own.unfree.clone_from(&self.unfree);
        let deciding = named.deciding(build);
        let everywhere = (deciding.iter())
            .map(|on| select(&on.named, on.platform))
            .collect::<Result<Vec<_>>>()?;
        let defaults = (deciding.iter())
            .map(|on| select(&on.default, on.platform))
            .collect::<Result<Vec<_>>>()?;
        let was_installed = |output: &Self| {
            super::roots::installation_root(output, true)
                .is_ok_and(|root| super::install::metadata(&root, output).is_file())
        };
        let record = named.own.output().record();
        let default = |mut output: Self, reason: String| {
            // [Self::warn_ignored_output] says it for a name with an output in it.
            if let Some(tool) = output.tool()
                && tool.ignored_output().is_none()
            {
                warn_once!(
                    "nix:{} stands for the output `{}` of its package. {reason}, so it uses the \
                     default output `{}` on every platform",
                    record.attr,
                    record.output,
                    tool.output().record().output
                );
            }
            output.not_named = Some(reason);
            output
        };
        if super::install::is_offline() {
            // It was installed before, so it has a program.
            if everywhere.iter().any(was_installed) {
                return Ok(own);
            }
            let reason = "mise cannot check offline whether that has a program";
            return Ok(default(self, reason.into()));
        }
        let shown = match shown_programs(&everywhere).await {
            Ok(shown) => shown,
            // These may need no download, so they can go on working without the cache.
            Err(_) if everywhere.iter().any(was_installed) => return Ok(own),
            Err(error) if defaults.iter().any(was_installed) => {
                let reason = format!("mise cannot find out whether that has a program ({error:#})");
                return Ok(default(self, reason));
            }
            Err(error) => return Err(error),
        };
        let is_confirmed = |shown: &Option<bool>| *shown == Some(true) || build && shown.is_none();
        if named.unknown.is_empty() && shown.iter().all(is_confirmed) {
            return Ok(own);
        }
        if named.unknown.is_empty() && shown.iter().all(|shown| *shown == Some(false)) {
            debug!(
                "nix:{}: the output {} has no program",
                record.attr, record.output
            );
        } else {
            let unconfirmed: Vec<_> = (everywhere.iter().zip(&shown))
                .filter(|(_, shown)| !is_confirmed(shown))
                .map(|(output, _)| output.platform)
                .chain(named.unknown.iter().copied())
                .collect();
            let platforms = unconfirmed.join(", ");
            let reason = format!("mise cannot see a program in that for {platforms}");
            return Ok(default(self, reason));
        }
        Ok(self)
    }

    /// The package, if it was selected by evaluating nixpkgs.
    #[cfg(nix_store)]
    pub(super) fn tool(&self) -> Option<&jdix_lib::nix::nixpkgs::Tool> {
        match &self.record {
            Record::Native(tool) => Some(tool),
            Record::Indexed(_) => None,
        }
    }

    pub(super) fn version(&self) -> &str {
        match &self.record {
            Record::Indexed(record) => &record.resolution.version,
            #[cfg(nix_store)]
            Record::Native(tool) => &tool.output().record().version,
        }
    }

    pub(super) fn name(&self) -> &str {
        match &self.record {
            Record::Indexed(record) => &record.resolution.tool,
            #[cfg(nix_store)]
            Record::Native(tool) => &tool.output().record().attr,
        }
    }

    #[cfg(nix_store)]
    pub(super) fn max_prefix_bytes(&self) -> usize {
        match &self.record {
            Record::Indexed(record) => record.max_prefix_bytes,
            // Shortest store path minus room for '/' and a one-byte alias.
            // The relocator checks the actual closure before publication.
            Record::Native(_) => "/nix/store/".len() + 32 + "-x".len() - 2,
        }
    }

    #[cfg(nix_store)]
    pub(super) fn metadata_key(&self) -> &str {
        match &self.record {
            Record::Indexed(record) => &record.narinfo_sha256,
            Record::Native(_) => self.identity.rsplit(':').next().unwrap(),
        }
    }

    pub(super) fn ensure_native(&self) -> Result<()> {
        ensure!(
            (self.platform == "linux-x64"
                && cfg!(all(target_os = "linux", target_arch = "x86_64")))
                || (self.platform == "linux-arm64"
                    && cfg!(all(target_os = "linux", target_arch = "aarch64")))
                || (self.platform == "macos-arm64"
                    && cfg!(all(target_os = "macos", target_arch = "aarch64"))),
            "Nix installation for {} requires a matching native host",
            self.platform
        );
        Ok(())
    }

    /// Say that the name of a new selection asks for another output than the one that mise
    /// installs, as `openssl.dev` does, or that the user surely means another package.
    #[cfg(nix_store)]
    pub(super) fn warn_ignored_output(&self, dry_run: bool) {
        if let Some(message) = native::unlikely(self.name()) {
            warn_once!("{message}");
        }
        if let Some(message) = self.ignored_output(dry_run) {
            match &self.not_named {
                Some(reason) => warn_once!("{message}: {reason}"),
                None => warn_once!("{message}"),
            }
        }
    }

    /// Whether the name asks for the output with the man pages, which mise installs if it can.
    #[cfg(nix_store)]
    pub(super) fn asks_for_man(&self) -> bool {
        let Record::Native(tool) = &self.record else {
            return false;
        };
        (tool.man_output())
            .is_some_and(|man| tool.ignored_output() == Some(man.record().output.as_str()))
    }

    #[cfg(nix_store)]
    fn ignored_output(&self, dry_run: bool) -> Option<String> {
        let Record::Native(tool) = &self.record else {
            return None;
        };
        // Man pages are installed too if the cache has them, which a dry run doesn't ask.
        let man = match dry_run {
            true => self.available_man().is_some(),
            false => self.man_output().is_some(),
        };
        if man && self.asks_for_man() {
            return None;
        }
        native::ignored_output(tool)
    }

    pub(super) fn lock(&self) -> PlatformInfo {
        PlatformInfo {
            url: self.url.clone(),
            checksum: Some(match &self.record {
                Record::Indexed(record) => format!("sha256:{}", record.narinfo_sha256),
                #[cfg(nix_store)]
                Record::Native(tool) => {
                    native::checksum(&tool.output().record().source_nar_hash).expect("verified SRI")
                }
            }),
            nix_record: Some(self.identity.clone()),
            nix_man: self.man.clone(),
            ..Default::default()
        }
    }

    pub(super) fn check_lock(&self, info: Option<&PlatformInfo>) -> Result<()> {
        let expected = self.lock();
        ensure!(
            info.is_some_and(
                |p| p.checksum == expected.checksum && (p.url.is_none() || p.url == expected.url)
            ),
            "mise.lock must match the Nix catalog checksum and any supplied cache URL for \
             nix:{name}@{} on {}. To correct it, run `mise lock nix:{name}`",
            self.version(),
            self.platform,
            name = self.name()
        );
        ensure!(
            info.and_then(|p| p.nix_record.as_deref()) == Some(self.identity.as_str()),
            "mise.lock Nix record is missing or differs from the verified selection for \
             nix:{name}@{} on {}. To correct it, run `mise lock nix:{name}`",
            self.version(),
            self.platform,
            name = self.name()
        );
        // The catalog has no man pages. A later mise may lock them for its rows, so ignore
        // that there, as earlier versions do.
        #[cfg(nix_store)]
        ensure!(
            matches!(self.record, Record::Indexed(_))
                || info.and_then(|p| p.nix_man.as_ref()) == self.man.as_ref(),
            "the man pages in mise.lock differ from the verified selection for nix:{name}@{} on {}. \
             To correct it, run `mise lock nix:{name}`",
            self.version(),
            self.platform,
            name = self.name()
        );
        Ok(())
    }
}

// The fixtures sign rows with jdix-index, a dependency only where the
// hosted Nix catalog is used.
#[cfg(all(test, nix_store))]
mod tests;
