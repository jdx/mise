//! Verified apps and development environments share immutable store objects.
//! Execution stays separate from cache publication and holds no writer lock.
use super::super::{gc, roots};
use jdx_err::{Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

mod boot;
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[cfg_attr(target_os = "macos", path = "runtime/interrupt_macos.rs")]
pub(super) mod interrupt;
mod lease;
#[cfg(target_os = "macos")]
mod sandboxed_macos;

pub(super) use lease::Lease;
pub(in super::super) use lease::check_no_markers;
#[cfg(target_os = "linux")]
pub(super) use lease::{Running, program_left};
pub use lease::{close_system_store, reopen_system_store, system_store_closed};
pub(super) use lease::{old_markers, remove_ended};

pub(super) use super::super::install::transport;

/// The host that only reviewed public Go module approvals may reach.
pub(super) const GO_PROXY_HOST: &str = "proxy.golang.org";

/// Whether `url` names the public Go module proxy, however its host is
/// spelled (case, default port, trailing dot).
pub(super) fn is_go_proxy(url: &reqwest::Url) -> bool {
    url.host_str().is_some_and(|host| {
        host.trim_end_matches('.')
            .eq_ignore_ascii_case(GO_PROXY_HOST)
    })
}

/// Whether a generic download may follow a redirect to `url` after `hops`
/// earlier ones. A redirect never reaches the Go proxy, whose requests
/// disclose module names and need an approval.
pub(super) fn redirect(url: &reqwest::Url, hops: usize) -> Result<(), &'static str> {
    if hops >= 5 {
        Err("too many redirects")
    } else if is_go_proxy(url) {
        Err("redirect to the Go module proxy needs a reviewed public Go module approval")
    } else {
        Ok(())
    }
}

/// HTTPS downloads for uncached fixed outputs, such as source tarballs.
/// mise-pkg checks every body against the derivation's pinned hash before a
/// builder can use it. No credentials are sent. Refused offline, and never
/// sent to the Go module proxy or a private network address, directly or by
/// redirect.
pub(super) fn download(url: &str) -> io::Result<Box<dyn Read>> {
    use crate::config::{Settings, SettingsExt};
    let parsed = reqwest::Url::parse(url).map_err(io::Error::other)?;
    if is_go_proxy(&parsed) {
        return Err(io::Error::other(format!(
            "{url} needs a reviewed public Go module approval"
        )));
    }
    if Settings::get().offline() {
        return Err(io::Error::other(format!(
            "downloading {url} for a local Nix build is disabled in offline mode"
        )));
    }
    super::super::install::check_wanted()?;
    Ok(Box::new(super::super::install::Wanted(
        super::fetches::guarded_get(parsed)?,
    )))
}

/// Like [download], for the Git requests of an uncached source, such as `fetchgit` or the
/// Git dependencies of a `Cargo.lock`. Only Git's two read-only endpoints get any.
pub(super) fn download_git(request: &jdix_nix_build::Request<'_>) -> io::Result<Box<dyn Read>> {
    use crate::config::{Settings, SettingsExt};
    if Settings::get().offline() {
        return Err(io::Error::other(
            "downloading Git sources for a local Nix build is disabled in offline mode",
        ));
    }
    super::super::install::check_wanted()?;
    Ok(Box::new(super::super::install::Wanted(
        super::fetches::guarded_git(request)?,
    )))
}

/// Whether `request` is one of Git's. All others are plain downloads.
pub(super) fn is_git(request: &jdix_nix_build::Request<'_>) -> bool {
    request.body.is_some() || !request.headers.is_empty()
}

/// Planning options for the local builds of a project: `fetched` is what its
/// evaluation fetched, and `inputs` comes from [super::inputs::for_plan]. What
/// jdix cannot download itself, such as uncached npm, pnpm, Yarn 2+ and
/// Composer dependencies, comes from the builder of the derivation, as in Nix.
/// That builder has network access, so it can send its inputs anywhere. Only a
/// trusted project may start one, which [super::evaluate_with_trees] ensures
/// before it evaluates any flake.
pub(super) fn plan_options<'a>(
    fetched: &'a super::fetches::Fetches<'a>,
    inputs: Option<&'a jdix_nix_build::FetchedSources>,
) -> jdix_nix_build::PlanOptions<'a> {
    let options = jdix_nix_build::PlanOptions::new()
        .with_fetches(fetched.sources())
        .with_fixed_builders();
    match inputs {
        Some(inputs) => options.with_inputs(inputs),
        None => options,
    }
}

/// So many downloads are too many to show without `--verbose`.
const MANY_DOWNLOADS: usize = 20;
/// So many builds can take hours.
const MANY_BUILDS: usize = 100;

/// Say what a local plan downloads and builds before anything runs, so a
/// long build is no surprise. `ignored` is what mise doesn't use of the flake's `nixConfig`.
pub(super) fn announce(plan: &jdix_nix_build::ClosurePlan, ignored: &[&str]) {
    let work = LocalWork {
        fetches: plan.fetches(),
        builds: plan.builds(),
        network: plan.network_builds(),
    };
    let Some(summary) = work.summary() else {
        return;
    };
    info!("{summary}");
    let (shown, verbose) = work.lines();
    for line in shown {
        info!("  {line}");
    }
    for line in verbose {
        debug!("  {line}");
    }
    if let Some(warning) = work.warning(super::names_caches(ignored)) {
        warn!("{warning}");
    }
}

/// The derivations of a plan that mise runs or downloads here.
struct LocalWork<'a> {
    fetches: &'a [String],
    builds: &'a [String],
    /// Those of `builds` with network access.
    network: &'a [String],
}

impl LocalWork<'_> {
    fn summary(&self) -> Option<String> {
        let mut work = Vec::new();
        if !self.fetches.is_empty() {
            let count = with_commas(self.fetches.len());
            work.push(format!("downloading {count} by pinned hash"));
        }
        if !self.builds.is_empty() {
            let count = with_commas(self.builds.len());
            work.push(format!("building {count} in the sandbox"));
        }
        if work.is_empty() {
            return None;
        }
        let hint = if self.has_many_downloads() {
            ". `--verbose` lists them"
        } else {
            ""
        };
        Some(format!(
            "not in the signed Nix cache: {}{hint}",
            work.join(" and ")
        ))
    }

    /// The lines to show, and those that only `--verbose` shows.
    fn lines(&self) -> (Vec<String>, Vec<String>) {
        let (mut shown, mut verbose) = (Vec::new(), Vec::new());
        let downloads = self.fetches.iter().map(|drv| format!("download {drv}"));
        if self.has_many_downloads() {
            verbose.extend(downloads);
        } else {
            shown.extend(downloads);
        }
        for drv in self.builds {
            if self.network.contains(drv) {
                // Always shown: nothing else says that this one isn't cut off from the network.
                shown.push(format!(
                    "build {drv} with network access, to download by pinned hash"
                ));
            } else {
                // Each says so when it starts.
                verbose.push(format!("build {drv}"));
            }
        }
        (shown, verbose)
    }

    fn has_many_downloads(&self) -> bool {
        self.fetches.len() >= MANY_DOWNLOADS
    }

    fn warning(&self, names_caches: bool) -> Option<String> {
        if self.builds.len() < MANY_BUILDS {
            return None;
        }
        let count = with_commas(self.builds.len());
        let reason = if names_caches {
            "mise only uses cache.nixos.org, which doesn't have them, and no other cache that the flake may name"
        } else {
            "cache.nixos.org doesn't have them"
        };
        Some(format!(
            "{count} builds have to run on this machine, which can take hours. {reason}. \
             Ctrl+C stops them, but mise doesn't keep what was built until then"
        ))
    }
}

fn with_commas(number: usize) -> String {
    let digits = number.to_string();
    let mut text = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

#[cfg(test)]
mod announce_tests {
    use super::{LocalWork, with_commas};

    fn drvs(count: usize) -> Vec<String> {
        (0..count).map(|i| format!("{i}.drv")).collect()
    }

    /// The summary, how many lines are shown, and the warning.
    fn said(fetches: usize, builds: usize, network: usize) -> (String, usize, Option<String>) {
        let (fetches, builds) = (drvs(fetches), drvs(builds));
        let work = LocalWork {
            fetches: &fetches,
            builds: &builds,
            network: &builds[..network],
        };
        let (shown, verbose) = work.lines();
        assert_eq!(shown.len() + verbose.len(), fetches.len() + builds.len());
        let named = shown.iter().filter(|line| line.contains("network access"));
        assert_eq!(named.count(), network);
        (
            work.summary().unwrap_or_default(),
            shown.len(),
            work.warning(false),
        )
    }

    #[test]
    fn a_long_list_becomes_two_numbers() {
        assert_eq!(said(0, 0, 0), (String::new(), 0, None));
        let short = "not in the signed Nix cache: downloading 19 by pinned hash and building 99 in the sandbox";
        assert_eq!(said(19, 99, 0), (short.into(), 19, None));
        let long =
            "not in the signed Nix cache: downloading 20 by pinned hash. `--verbose` lists them";
        assert_eq!(said(20, 0, 0), (long.into(), 0, None));
        // Builds with network access stay, however many there are.
        assert_eq!(said(10, 10, 10).1, 20);
        assert_eq!(said(20, 30, 25).1, 25);
        let (summary, _, warning) = said(975, 1876, 0);
        assert!(
            summary.contains("downloading 975 by pinned hash and building 1,876 in the sandbox")
        );
        assert!(warning.unwrap().starts_with("1,876 builds have to run"));
    }

    #[test]
    fn many_builds_get_a_warning_with_the_reason() {
        let builds = drvs(100);
        let mut work = LocalWork {
            fetches: &[],
            builds: &builds,
            network: &[],
        };
        assert!(
            work.warning(false)
                .unwrap()
                .contains("cache.nixos.org doesn't have them")
        );
        assert!(work.warning(true).unwrap().contains("no other cache"));
        work.builds = &builds[1..];
        assert_eq!(work.warning(true), None);
    }

    #[test]
    fn large_numbers_have_commas() {
        let texts = [0, 999, 1000, 1_234_567].map(with_commas);
        assert_eq!(texts, ["0", "999", "1,000", "1,234,567"]);
    }
}

/// Failures that confirm execution has stopped, so the running marker can be
/// cleared. Wait/IO failures remain ambiguous and keep the marker.
pub(super) fn confirms_stopped(err: &jdix_nix_build::BuildError) -> bool {
    use jdix_nix_build::BuildError;
    matches!(
        err,
        BuildError::Fetch { .. }
            | BuildError::Cache(_)
            | BuildError::Invalid(_)
            | BuildError::Unsupported(_)
            | BuildError::Failed(_)
            | BuildError::Fixed { .. }
    )
}

pub(super) fn private_dir(path: &Path) -> Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => (),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => (),
        Err(err) => return Err(err.into()),
    }
    roots::private(path)
}

const MAX_RECEIPT_BYTES: u64 = 32 << 20;

/// Whether to use the user's own /nix/store: `nix.system_store` is on and
/// the store is set up for this user. On but unusable is an error, never a
/// silent fallback to the private store.
pub(crate) fn system_store() -> Result<bool> {
    use jdix_store::system::{self, Status};
    if !crate::config::Settings::get().nix.system_store {
        return Ok(false);
    }
    match system::status() {
        Status::Healthy => Ok(true),
        status => jdx_err::bail!(
            "nix.system_store is on, but {status}. Run `mise nix store setup`, or `mise settings unset nix.system_store`"
        ),
    }
}

impl Runtime {
    /// Whether this runtime's store is the user's own /nix/store.
    pub(super) fn in_system_store(&self) -> bool {
        jdix_store::system::is_system_store(&self.store)
    }
}

pub(super) struct Runtime {
    _guard: File,
    pub(super) lease: Arc<Lease>,
    pub(super) store: PathBuf,
    metadata: PathBuf,
}

impl Runtime {
    /// Over the store that `nix.system_store` selects.
    pub(super) fn open(root: &Path, identity: &str) -> Result<Self> {
        Self::open_in(root, identity, system_store()?)
    }

    /// Over mise's private store, whatever `nix.system_store` says.
    pub(super) fn open_private(root: &Path, identity: &str) -> Result<Self> {
        Self::open_in(root, identity, false)
    }

    fn open_in(root: &Path, identity: &str, system: bool) -> Result<Self> {
        let cache = root.join("runtime");
        private_dir(&cache)?;
        let guard = File::options()
            .read(true)
            .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW)
            .open(&cache)?;
        guard.lock()?;
        // The private store always exists, so cleanup finds the layout it
        // expects whichever store is in use.
        let private = cache.join("store");
        private_dir(&private)?;
        // With nix.system_store, shared objects live verbatim at their
        // original paths in the user's own /nix/store instead. Receipts are
        // kept per store: one recorded for the other store would replay
        // objects this one lacks.
        let (store, key) = if system {
            let key = format!("system-store:{identity}");
            (PathBuf::from(jdix_store::system::STORE), key)
        } else {
            (private, identity.to_owned())
        };
        Ok(Self {
            _guard: guard,
            lease: Arc::new(Lease::acquire(&store)?),
            store,
            metadata: receipt_file(&cache, &key),
        })
    }

    /// Release the writer lock and keep only the shared store lease.
    pub(super) fn into_lease(self) -> Arc<Lease> {
        self.lease
    }

    pub(super) fn read<T: DeserializeOwned>(&self) -> Result<Option<T>> {
        let receipt = read_receipt(&self.metadata)?;
        if receipt.is_some() {
            note_use(&self.metadata);
        }
        Ok(receipt)
    }

    pub(super) fn publish(&self, receipt: &impl Serialize) -> Result<()> {
        let temp = tempfile::NamedTempFile::new_in(self.metadata.parent().unwrap())?;
        serde_json::to_writer(&temp, receipt)?;
        ensure!(
            temp.as_file().metadata()?.len() <= MAX_RECEIPT_BYTES,
            "Nix runtime receipt is too large"
        );
        temp.as_file().sync_all()?;
        temp.persist(&self.metadata)?;
        gc::sync_dir(self.metadata.parent().unwrap())
    }
}

fn read_receipt<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    let file = match File::options()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.len() <= MAX_RECEIPT_BYTES,
        "invalid Nix runtime receipt"
    );
    Ok(Some(serde_json::from_reader(file.take(MAX_RECEIPT_BYTES))?))
}

pub(super) fn receipt_file(cache: &Path, key: &str) -> PathBuf {
    let digest = hex::encode(Sha256::digest(key));
    cache.join(format!("{digest}.json"))
}

/// Note that the receipt at `path` is used, if there is one, so that its packages stay. At most
/// once a day.
fn note_use(path: &Path) {
    const DAY: Duration = Duration::from_secs(24 * 60 * 60);
    let note = || -> io::Result<()> {
        let age = path.symlink_metadata()?.modified()?.elapsed();
        if age.is_ok_and(|age| age > DAY) {
            File::options()
                .write(true)
                .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
                .open(path)?
                .set_modified(SystemTime::now())?;
        }
        Ok(())
    };
    match note() {
        Err(err) if err.kind() != io::ErrorKind::NotFound => {
            debug!("could not note the use of {}: {err}", path.display());
        }
        _ => {}
    }
}

/// [note_use] for the receipts of what `closure` is, before a cleanup that comes first.
pub(super) fn note_uses(root: &Path, closure: &jdix_nix_build::FlakeClosure) {
    let outputs = closure.outputs().values();
    let outputs = outputs.map(|path| format!("output:{path}"));
    for key in outputs.chain([format!("shell:{}", closure.drv_path)]) {
        note_use(&receipt_file(&root.join("runtime"), &key));
    }
}

/// Note that the shell `drv_path` was used at `used`, for its receipt in `cache` if there is one
/// and it says nothing newer. A shell that is used as it was last prepared doesn't read that.
pub(super) fn note_shell(cache: &Path, drv_path: &str, used: SystemTime) {
    let path = receipt_file(cache, &format!("shell:{drv_path}"));
    let note = || -> io::Result<()> {
        if path.symlink_metadata()?.modified()? < used {
            File::options()
                .write(true)
                .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
                .open(&path)?
                .set_modified(used)?;
        }
        Ok(())
    };
    if let Err(err) = note()
        && err.kind() != io::ErrorKind::NotFound
    {
        debug!("could not note the use of {}: {err}", path.display());
    }
}

/// What a receipt is for, and what it needs from the store.
pub(super) struct Needs {
    pub(super) drv_path: Option<String>,
    pub(super) root: Option<String>,
    pub(super) build_id: Option<String>,
    pub(super) in_system_store: bool,
    /// The names of the packages in the store.
    pub(super) packages: BTreeSet<String>,
}

impl std::fmt::Display for Needs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (&self.drv_path, &self.root) {
            (Some(drv), _) => write!(f, "the shell {drv}"),
            (_, Some(root)) => write!(f, "{root}"),
            _ => write!(f, "a flake"),
        }
    }
}

impl Needs {
    fn read(cache: &Path, path: &Path) -> Result<Option<Self>> {
        #[derive(Deserialize)]
        struct Receipt {
            drv_path: Option<String>,
            root: Option<String>,
            build_id: Option<String>,
            narinfos: BTreeMap<String, String>,
        }
        let Some(receipt) = read_receipt::<Receipt>(path)? else {
            return Ok(None);
        };
        ensure!(
            receipt.drv_path.is_some() || receipt.root.is_some(),
            "unknown Nix runtime receipt"
        );
        let mut packages = BTreeSet::new();
        for text in receipt.narinfos.values() {
            let name = (text.lines())
                .find_map(|line| line.strip_prefix("StorePath: /nix/store/"))
                .ok_or_else(|| jdx_err::err!("a package in it has no store path"))?;
            packages.insert(name.trim_end().to_owned());
        }
        Ok(Some(Self {
            drv_path: receipt.drv_path,
            root: receipt.root,
            build_id: receipt.build_id,
            in_system_store: is_system_receipt(cache, path),
            packages,
        }))
    }
}

/// All receipts in `cache`, each with its path. The caller keeps other commands out.
pub(super) fn receipts(cache: &Path) -> Result<Vec<(PathBuf, Result<Needs>)>> {
    let mut receipts = Vec::new();
    for entry in fs::read_dir(cache)? {
        let path = entry?.path();
        let name = path.file_name().and_then(|name| name.to_str());
        let is_receipt = name
            .and_then(|name| name.strip_suffix(".json"))
            .is_some_and(|key| key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit()));
        if is_receipt && let Some(needs) = Needs::read(cache, &path).transpose() {
            receipts.push((path, needs));
        }
    }
    receipts.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(receipts)
}

fn receipt_keys(selection: &str) -> Result<Vec<String>> {
    ensure!(
        !selection.is_empty(),
        "Nix receipt selection cannot be empty; expected `shell:/nix/store/...drv`, `output:/nix/store/...`, or `/nix/store/...`"
    );
    let (system_only, rest) = match selection.strip_prefix("system-store:") {
        Some(rest) => (true, rest),
        None => (false, selection),
    };
    let identity = if let Some(drv) = rest.strip_prefix("shell:") {
        ensure!(
            jdix_lib::narinfo_path(drv).is_some() && drv.ends_with(".drv"),
            "invalid Nix shell receipt selection `{selection}`; expected `shell:/nix/store/...drv`"
        );
        format!("shell:{drv}")
    } else if let Some(path) = rest.strip_prefix("output:") {
        ensure!(
            jdix_lib::narinfo_path(path).is_some(),
            "invalid Nix output receipt selection `{selection}`; expected `output:/nix/store/...`"
        );
        format!("output:{path}")
    } else if rest.starts_with("/nix/store/") {
        ensure!(
            jdix_lib::narinfo_path(rest).is_some(),
            "invalid Nix store path `{selection}`"
        );
        if rest.ends_with(".drv") {
            format!("shell:{rest}")
        } else {
            format!("output:{rest}")
        }
    } else {
        jdx_err::bail!(
            "invalid Nix receipt selection `{selection}`; expected `shell:/nix/store/...drv`, `output:/nix/store/...`, or `/nix/store/...`"
        );
    };
    if system_only {
        Ok(vec![format!("system-store:{identity}")])
    } else {
        Ok(vec![identity.clone(), format!("system-store:{identity}")])
    }
}

/// The directory with the receipts of `root` and its writer lock, if it exists.
fn lock_receipts(root: &Path) -> Result<Option<(PathBuf, File)>> {
    let cache = root.join("runtime");
    let guard = match File::options()
        .read(true)
        .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW)
        .open(&cache)
    {
        Ok(guard) => guard,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    roots::private(&cache)?;
    guard.lock()?;
    Ok(Some((cache, guard)))
}

fn remove_receipts(cache: &Path, paths: impl IntoIterator<Item = PathBuf>) -> Result<bool> {
    let mut removed = false;
    for path in paths {
        match fs::remove_file(&path) {
            Ok(()) => removed = true,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }
    if removed {
        gc::sync_dir(cache)?;
    }
    Ok(removed)
}

fn forget_receipt_keys(root: &Path, keys: &[String]) -> Result<bool> {
    let Some((cache, _guard)) = lock_receipts(root)? else {
        return Ok(false);
    };
    remove_receipts(&cache, keys.iter().map(|key| receipt_file(&cache, key)))
}

/// In `mise nix store teardown`, once the user's own /nix/store is closed: forget its receipts.
/// If its removal stops halfway and setup reopens it, a receipt could miss objects.
pub fn forget_system_receipts() -> Result<()> {
    let Some(root) = roots::NixRoot::existing()? else {
        return Ok(());
    };
    forget_system_receipts_in(root.path())
}

fn forget_system_receipts_in(root: &Path) -> Result<()> {
    let Some((cache, _guard)) = lock_receipts(root)? else {
        return Ok(());
    };
    remove_system_receipts(&cache)
}

/// After `mise nix store setup`: forget the receipts for the user's own /nix/store if it has
/// no objects, as after a teardown by an older mise. Each of them would only stop its command.
pub fn forget_lost_receipts() -> Result<()> {
    let Some(root) = roots::NixRoot::existing()? else {
        return Ok(());
    };
    forget_lost_receipts_in(root.path(), Path::new(jdix_store::system::STORE))
}

fn forget_lost_receipts_in(root: &Path, store: &Path) -> Result<()> {
    // Commands add objects and their receipt under this lock.
    let Some((cache, _guard)) = lock_receipts(root)? else {
        return Ok(());
    };
    for entry in fs::read_dir(store)? {
        // Locks, markers and what macOS leaves on a volume start with a dot.
        if !entry?.file_name().as_encoded_bytes().starts_with(b".") {
            return Ok(());
        }
    }
    remove_system_receipts(&cache)
}

/// Only while the caller holds the lock of [lock_receipts].
fn remove_system_receipts(cache: &Path) -> Result<()> {
    let mut receipts = Vec::new();
    for entry in fs::read_dir(cache)? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "json") && is_system_receipt(cache, &path) {
            receipts.push(path);
        }
    }
    remove_receipts(cache, receipts)?;
    Ok(())
}

/// Whether the receipt at `path` is for the user's own /nix/store. Only its name tells the
/// store, as a digest of the key that [Runtime::open_in] makes from what it holds.
fn is_system_receipt(cache: &Path, path: &Path) -> bool {
    /// What a `DevShellReceipt` or a `SubstitutionReceipt` is for.
    #[derive(Deserialize)]
    struct Selected {
        drv_path: Option<String>,
        root: Option<String>,
    }
    let selected = match read_receipt::<Selected>(path) {
        Ok(Some(selected)) => selected,
        Ok(None) => return false,
        Err(err) => {
            debug!("can't read {}: {err:#}", path.display());
            return false;
        }
    };
    let shell = selected.drv_path.map(|drv| format!("shell:{drv}"));
    let output = selected.root.map(|root| format!("output:{root}"));
    [shell, output]
        .into_iter()
        .flatten()
        .any(|identity| receipt_file(cache, &format!("system-store:{identity}")) == path)
}

#[cfg(test)]
pub(super) fn forget_receipt_in(root: &Path, selection: &str) -> Result<bool> {
    let keys = receipt_keys(selection)?;
    forget_receipt_keys(root, &keys)
}

/// Remove a cached flake runtime receipt from the existing Nix root, if present.
pub fn forget_receipt(selection: &str) -> Result<bool> {
    crate::config::Settings::get().ensure_experimental(mise_config::experimental::NIX.what)?;
    let keys = receipt_keys(selection)?;
    let Some(root) = roots::NixRoot::existing()? else {
        return Ok(false);
    };
    forget_receipt_keys(root.path(), &keys)
}

/// Wrap a failed receipt replay so the user learns which selection failed,
/// that its receipt was left unchanged, and how to forget it explicitly.
pub(super) fn replay_error(err: impl Into<jdx_err::Report>, selection: &str) -> jdx_err::Report {
    err.into().wrap_err(format!(
        "replaying cached Nix receipt for {selection} failed; the receipt was left unchanged. \
         If you want to substitute and record a fresh receipt, run `mise nix store forget-receipt {selection}`"
    ))
}

#[cfg(test)]
mod tests {
    use super::{
        forget_lost_receipts_in, forget_receipt_in, forget_system_receipts_in, is_go_proxy,
        receipt_file, redirect, replay_error,
    };
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    const SHELL_DRV: &str = "/nix/store/00000000000000000000000000000000-dev.drv";
    const OUTPUT_A: &str = "/nix/store/11111111111111111111111111111111-pkg-a";
    const OUTPUT_B: &str = "/nix/store/22222222222222222222222222222222-pkg-b";

    #[test]
    fn the_go_proxy_is_matched_by_host() {
        for url in [
            "https://proxy.golang.org/x/@v/list",
            "https://PROXY.golang.org/x/@v/list",
            "https://proxy.golang.org:443/x/@v/list",
            "https://proxy.golang.org./x/@v/list",
            "http://proxy.golang.org/x",
        ] {
            let url = reqwest::Url::parse(url).unwrap();
            assert!(is_go_proxy(&url), "{url}");
            assert!(redirect(&url, 0).is_err(), "{url}");
        }
        for url in [
            "https://proxy.golang.org.example.com/x",
            "https://example.com/proxy.golang.org/x",
        ] {
            let url = reqwest::Url::parse(url).unwrap();
            assert!(!is_go_proxy(&url), "{url}");
            assert!(redirect(&url, 4).is_ok(), "{url}");
            assert!(redirect(&url, 5).is_err(), "{url}");
        }
    }

    #[test]
    fn forget_receipt_removes_only_targeted_receipt() {
        let root = tempfile::tempdir().unwrap();
        let shell_sel = format!("shell:{SHELL_DRV}");
        let out_a_sel = format!("output:{OUTPUT_A}");
        let out_b_sel = format!("output:{OUTPUT_B}");

        // Absent runtime/ returns Ok(false) without creating it.
        assert!(!forget_receipt_in(root.path(), &shell_sel).unwrap());
        assert!(!root.path().join("runtime").exists());

        let runtime = root.path().join("runtime");
        fs::create_dir(&runtime).unwrap();
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();

        let shell_priv = receipt_file(&runtime, &shell_sel);
        let shell_sys = receipt_file(&runtime, &format!("system-store:{shell_sel}"));
        let out_a_priv = receipt_file(&runtime, &out_a_sel);
        let out_a_sys = receipt_file(&runtime, &format!("system-store:{out_a_sel}"));
        let out_b_priv = receipt_file(&runtime, &out_b_sel);

        for file in [
            &shell_priv,
            &shell_sys,
            &out_a_priv,
            &out_a_sys,
            &out_b_priv,
        ] {
            fs::write(file, b"{}").unwrap();
        }

        // Removing a shell selection removes both private and system-store receipts for it only.
        assert!(forget_receipt_in(root.path(), &shell_sel).unwrap());
        assert!(!shell_priv.exists());
        assert!(!shell_sys.exists());
        assert!(out_a_priv.exists());
        assert!(out_a_sys.exists());
        assert!(out_b_priv.exists());
        assert!(!forget_receipt_in(root.path(), &shell_sel).unwrap());

        // Explicit system-store: prefix removes only the system-store receipt.
        assert!(forget_receipt_in(root.path(), &format!("system-store:{out_a_sel}")).unwrap());
        assert!(out_a_priv.exists());
        assert!(!out_a_sys.exists());
        assert!(out_b_priv.exists());

        // Bare /nix/store/... output path removes the matching output receipt.
        assert!(forget_receipt_in(root.path(), OUTPUT_A).unwrap());
        assert!(!out_a_priv.exists());
        assert!(out_b_priv.exists());

        // Bare /nix/store/...drv path removes the matching shell receipt.
        fs::write(&shell_priv, b"{}").unwrap();
        assert!(forget_receipt_in(root.path(), SHELL_DRV).unwrap());
        assert!(!shell_priv.exists());
        assert!(out_b_priv.exists());
    }

    #[test]
    fn forget_receipt_rejects_invalid_selections() {
        let root = tempfile::tempdir().unwrap();
        for invalid in [
            "",
            "   ",
            "shell:",
            "output:",
            "shell:/tmp/foo.drv",
            "shell:/nix/store/not-a-hash-foo.drv",
            &format!("shell:{OUTPUT_A}"),
            "output:/nix/store/not-a-hash-pkg",
            "/tmp/not-nix",
            "/nix/store/not-a-hash-pkg",
            "system-store:",
            "system-store:invalid",
        ] {
            assert!(
                forget_receipt_in(root.path(), invalid).is_err(),
                "expected `{invalid}` to be rejected"
            );
        }
        assert!(!root.path().join("runtime").exists());
    }

    #[test]
    fn a_removed_system_store_loses_only_its_own_receipts() {
        let root = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        // Nothing to do without a runtime directory.
        forget_system_receipts_in(root.path()).unwrap();
        forget_lost_receipts_in(root.path(), store.path()).unwrap();
        let runtime = root.path().join("runtime");
        fs::create_dir(&runtime).unwrap();
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
        let shell = format!(r#"{{"drv_path":"{SHELL_DRV}","narinfos":{{}}}}"#);
        let output = format!(r#"{{"root":"{OUTPUT_A}","narinfos":{{}},"transform_version":0}}"#);
        let receipt = |key: String, text: &str| {
            let path = receipt_file(&runtime, &key);
            fs::write(&path, text).unwrap();
            path
        };
        let system = [
            receipt(format!("system-store:shell:{SHELL_DRV}"), &shell),
            receipt(format!("system-store:output:{OUTPUT_A}"), &output),
        ];
        let others = [
            receipt(format!("shell:{SHELL_DRV}"), &shell),
            receipt(format!("output:{OUTPUT_A}"), &output),
            receipt(format!("output:{OUTPUT_B}"), "{truncated"),
        ];

        let object = store.path().join(&OUTPUT_A["/nix/store/".len()..]);
        fs::write(&object, "").unwrap();
        forget_lost_receipts_in(root.path(), store.path()).unwrap();
        assert!(system.iter().chain(&others).all(|path| path.exists()));

        fs::remove_file(&object).unwrap();
        fs::write(store.path().join(".lock"), "").unwrap();
        forget_lost_receipts_in(root.path(), store.path()).unwrap();
        assert!(system.iter().all(|path| !path.exists()));
        assert!(others.iter().all(|path| path.exists()));

        // Teardown forgets them whatever the store holds.
        fs::write(&system[0], &shell).unwrap();
        fs::write(&system[1], &output).unwrap();
        forget_system_receipts_in(root.path()).unwrap();
        assert!(system.iter().all(|path| !path.exists()));
        assert!(others.iter().all(|path| path.exists()));
    }

    #[test]
    fn replay_error_names_selection_and_forget_command() {
        let selection = format!("output:{OUTPUT_A}");
        let err = replay_error(jdx_err::err!("hash mismatch"), &selection);
        let msg = format!("{err:#}");
        assert!(msg.contains(&selection), "{msg}");
        assert!(msg.contains("left unchanged"), "{msg}");
        assert!(
            msg.contains(&format!("mise nix store forget-receipt {selection}")),
            "{msg}"
        );
        assert!(msg.contains("hash mismatch"), "{msg}");
    }

    #[test]
    fn damaged_receipt_read_reports_forget_receipt_hint() {
        let root = tempfile::tempdir().unwrap();
        let selection = format!("output:{OUTPUT_A}");
        let cache = super::Runtime::open(root.path(), &selection).unwrap();
        std::fs::write(&cache.metadata, b"{truncated json").unwrap();
        let err = cache
            .read::<serde_json::Value>()
            .map_err(|err| replay_error(err, &selection))
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains(&selection), "{msg}");
        assert!(
            msg.contains(&format!("mise nix store forget-receipt {selection}")),
            "{msg}"
        );
    }
}
