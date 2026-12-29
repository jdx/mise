//! Pour a bottle: extract -> relocate -> codesign -> receipt -> etc/var -> link -> post-install.

use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use jdx_err::{WrapErr, bail};
use serde_json::json;

use super::api::BottleFile;
use super::prefix;
use super::relocate;
use super::resolve::ResolvedFormula;
use jdx_err::Result;
use mise_ui::progress_report::SingleReport;
use mise_util::file::{ExtractOptions, ExtractionFormat};

/// directories linked from a keg into the prefix (brew's Keg::KEG_LINK_DIRECTORIES,
/// minus etc/var, which brew copies from the bottle instead of linking; see
/// `post_install::install_bottle_config`)
pub(super) const LINK_DIRS: &[&str] = &["bin", "sbin", "include", "lib", "share", "Frameworks"];
const KEG_ONLY_MARKER: &str = ".mise-keg-only";

struct RecordRepair {
    version: String,
    keg: PathBuf,
    destination: PathBuf,
}

pub(super) fn keg_path(name: &str, pkg_version: &str) -> PathBuf {
    prefix::cellar().join(name).join(pkg_version)
}

/// is this keg fully poured and linked? Every pour ends by creating the
/// `opt/<name>` symlink (even for keg-only formulae), so a Cellar directory
/// without it is a remnant of a failed install and must not block a retry.
pub(super) fn keg_installed(name: &str, pkg_version: &str) -> bool {
    keg_path(name, pkg_version).exists() && linked_version(name).as_deref() == Some(pkg_version)
}

/// Whether the linked keg was built with exactly `options`. A formula with no
/// options declared accepts whatever is installed.
pub(super) fn built_with(name: &str, options: &[String]) -> bool {
    // a rebuild that has not committed, whether running or interrupted
    if has_set_aside_keg(name) {
        return false;
    }
    if options.is_empty() {
        return true;
    }
    let receipt = prefix::prefix()
        .join("opt")
        .join(name)
        .join("INSTALL_RECEIPT.json");
    let used = std::fs::read(receipt)
        .ok()
        .and_then(|data| serde_json::from_slice::<serde_json::Value>(&data).ok())
        .and_then(|receipt| receipt.get("used_options")?.as_array().cloned())
        .unwrap_or_default();
    let used: std::collections::BTreeSet<&str> = used
        .iter()
        .filter_map(|o| o.as_str())
        .map(|o| o.trim_start_matches('-'))
        .collect();
    used == options.iter().map(String::as_str).collect()
}

fn linked_receipt(name: &str) -> Option<serde_json::Value> {
    let receipt = prefix::prefix()
        .join("opt")
        .join(name)
        .join("INSTALL_RECEIPT.json");
    serde_json::from_slice(&std::fs::read(receipt).ok()?).ok()
}

/// The tap the linked keg's receipt says it was installed from.
pub(super) fn linked_tap(name: &str) -> Option<String> {
    let receipt = linked_receipt(name)?;
    Some(receipt.get("source")?.get("tap")?.as_str()?.to_string())
}

/// The name a receipt gives a dependency: Homebrew's short name for a core
/// formula and `user/repo/name` for a tap formula. When the resolved version
/// of `name` is linked, that keg's own tap decides (none in its receipt means
/// the short name, as prune reads it); otherwise `tap`, the resolved one.
fn installed_identity(name: &str, pkg_version: &str, tap: Option<&str>) -> String {
    let linked = keg_installed(name, pkg_version).then(|| linked_tap(name));
    let tap = match &linked {
        Some(linked) => linked.as_deref(),
        None => tap,
    };
    match tap {
        Some(tap) if tap != "homebrew/core" => format!("{tap}/{name}"),
        _ => name.to_string(),
    }
}

/// Name each runtime dependency in a staged keg's receipt after the keg that
/// is linked now. The receipt was written while the bottle was prepared, and
/// the same install can since have replaced a dependency's keg. The caller
/// holds the commit lock.
fn refresh_receipt_dependencies(keg: &Path) -> Result<()> {
    let path = keg.join("INSTALL_RECEIPT.json");
    let mut receipt: serde_json::Value =
        serde_json::from_str(&mise_util::file::read_to_string(&path)?)
            .wrap_err_with(|| format!("cannot parse {}", path.display()))?;
    let Some(deps) = receipt
        .get_mut("runtime_dependencies")
        .and_then(|d| d.as_array_mut())
    else {
        return Ok(());
    };
    let mut changed = false;
    for dep in deps {
        let (Some(full_name), Some(pkg_version)) = (
            dep.get("full_name").and_then(|v| v.as_str()),
            dep.get("pkg_version").and_then(|v| v.as_str()),
        ) else {
            continue;
        };
        let (tap, name) = match full_name.rsplit_once('/') {
            Some((tap, name)) => (Some(tap), name),
            None => (None, full_name),
        };
        let refreshed = installed_identity(name, pkg_version, tap);
        if refreshed != full_name {
            dep["full_name"] = serde_json::Value::from(refreshed);
            changed = true;
        }
    }
    if changed {
        write_keg_file(&path, serde_json::to_string(&receipt)?)?;
    }
    Ok(())
}

/// A keg moved out of its rack while it is rebuilt. Dropping it puts it back.
/// The prefix's links keep naming the rack path, so they work again with it.
pub(super) struct SetAsideKeg {
    name: String,
    pkg_version: String,
    restore: bool,
}

fn set_aside_root() -> PathBuf {
    prefix::prefix().join("var/homebrew/mise-rebuild")
}

fn has_set_aside_keg(name: &str) -> bool {
    std::fs::read_dir(set_aside_root().join(name)).is_ok_and(|mut dir| dir.next().is_some())
}

/// The record of one rebuild, kept until it commits or is fully undone, noting
/// whether the old keg was left unlinked.
fn set_aside_record(name: &str, pkg_version: &str) -> PathBuf {
    set_aside_root().join(name).join(pkg_version)
}

/// Where the old keg waits during a rebuild. It stays in its rack because the
/// Cellar may be on another filesystem than the records. Version listings skip
/// `.mise-` entries.
fn saved_keg_path(name: &str, pkg_version: &str) -> PathBuf {
    prefix::cellar()
        .join(name)
        .join(format!(".mise-rebuild-{pkg_version}"))
}

const SAVED_UNLINKED: &str = "unlinked";

/// Undo every rebuild that did not commit. The caller holds the commit lock.
pub(super) fn recover_set_aside_kegs() -> Result<()> {
    let root = set_aside_root();
    if !root.is_dir() {
        return Ok(());
    }
    for rack in mise_util::file::ls(&root)? {
        for record in mise_util::file::ls(&rack)? {
            let (Some(name), Some(version)) = (
                rack.file_name().and_then(|n| n.to_str()),
                record.file_name().and_then(|v| v.to_str()),
            ) else {
                continue;
            };
            restore_keg(name, version)?;
        }
    }
    Ok(())
}

/// Replace whatever a rebuild left in the rack with the set-aside keg, and
/// link it again: a failed link step removes links it had taken over. The
/// record goes last, so an interrupted or failed restore is retried.
fn restore_keg(name: &str, pkg_version: &str) -> Result<()> {
    let record = set_aside_record(name, pkg_version);
    let saved = saved_keg_path(name, pkg_version);
    let keg = keg_path(name, pkg_version);
    if saved.exists() {
        if keg.exists() {
            mise_util::file::remove_all(&keg)?;
        }
        std::fs::rename(&saved, &keg)
            .wrap_err_with(|| format!("failed to restore {}", keg.display()))?;
    }
    if keg.exists() {
        // the record decides, not the keg's marker, and restoring an unlinked
        // keg must not mark it keg-only
        let unlinked = record.join(SAVED_UNLINKED).exists();
        link_into_prefix(name, pkg_version, unlinked)?;
        if unlinked {
            // the replacement may have linked itself before it was undone
            super::maintenance::remove_public_links(name, &keg)?;
        } else {
            super::maintenance::remove_dangling_links(name, &keg)?;
        }
    }
    remove_record(&record)
}

/// Retire a rebuild record in one rename, so recovery never acts on a partly
/// deleted one: neither a partial keg nor a missing `unlinked` marker.
fn remove_record(record: &Path) -> Result<()> {
    let trash_root = prefix::prefix().join("var/homebrew/mise-rebuild-discard");
    mise_util::file::create_dir_all(&trash_root)?;
    let trash = tempfile::tempdir_in(&trash_root)?;
    std::fs::rename(record, trash.path().join("record"))
        .wrap_err_with(|| format!("failed to discard {}", record.display()))?;
    if let Err(err) = trash.close() {
        warn!("failed to delete a rebuild record: {err}");
    }
    Ok(())
}

impl SetAsideKeg {
    pub(super) fn new(name: &str, pkg_version: &str) -> Result<Self> {
        // never overwrite a keg an earlier run left behind
        recover_set_aside_kegs()?;
        let keg = keg_path(name, pkg_version);
        let record = set_aside_record(name, pkg_version);
        // With no record, a saved keg here is left over from a committed
        // rebuild. It has to go before a record exists, or recovery would
        // take it for this rebuild's.
        let saved = saved_keg_path(name, pkg_version);
        if saved.exists() {
            mise_util::file::remove_all(&saved)?;
        }
        mise_util::file::create_dir_all(set_aside_root().join(name))?;
        // Written outside the recovery scan and renamed into it, so recovery
        // never sees a record that lacks its marker.
        let staging_root = prefix::prefix().join("var/homebrew/mise-rebuild-discard");
        mise_util::file::create_dir_all(&staging_root)?;
        let staging = tempfile::tempdir_in(&staging_root)?;
        let staged = staging.path().join("record");
        mise_util::file::create_dir_all(&staged)?;
        // A keg Homebrew left unlinked, such as a keg-only one, carries no
        // marker; restoring it must not link it.
        if record_keg(name, &prefix::linked_keg_record(name)).is_none()
            && !has_public_link_into(&keg)
        {
            mise_util::file::write(staged.join(SAVED_UNLINKED), "")?;
        }
        std::fs::rename(&staged, &record)
            .wrap_err_with(|| format!("failed to create {}", record.display()))?;
        std::fs::rename(&keg, &saved)
            .wrap_err_with(|| format!("failed to set aside {}", keg.display()))?;
        Ok(Self {
            name: name.to_string(),
            pkg_version: pkg_version.to_string(),
            restore: true,
        })
    }

    /// The rebuild succeeded: delete the old keg.
    pub(super) fn discard(mut self) -> Result<()> {
        // if this fails, dropping `self` undoes the rebuild
        remove_record(&set_aside_record(&self.name, &self.pkg_version))?;
        self.restore = false;
        let saved = saved_keg_path(&self.name, &self.pkg_version);
        if let Err(err) = mise_util::file::remove_all(&saved) {
            warn!("failed to delete {}: {err}", saved.display());
        }
        Ok(())
    }
}

impl Drop for SetAsideKeg {
    fn drop(&mut self) {
        if !self.restore {
            return;
        }
        if let Err(err) = restore_keg(&self.name, &self.pkg_version) {
            warn!(
                "failed to restore {} {} from {}: {err:#}",
                self.name,
                self.pkg_version,
                set_aside_record(&self.name, &self.pkg_version).display()
            );
        }
    }
}

/// the version `opt/<name>` points at, if the symlink resolves to an
/// existing keg
pub(super) fn linked_version(name: &str) -> Option<String> {
    let opt = prefix::prefix().join("opt").join(name);
    record_keg(name, &opt).map(|(version, _)| version)
}

/// Return the absolute opt path only when its symlink resolves to a keg directly inside the formula rack.
/// Preserve the configured prefix spelling and report invalid records without repairing them.
pub(super) fn strict_package_root(name: &str) -> Result<PathBuf> {
    if let Some(prefix) = std::env::var_os("MISE_SYSTEM_BREW_PREFIX")
        && prefix.to_str().is_none()
    {
        bail!("the prefix cannot be printed as a single UTF-8 path; use a compatible prefix path");
    }
    let prefix = prefix::prefix();
    let prefix = if prefix.is_absolute() {
        prefix
    } else {
        std::env::current_dir()
            .wrap_err_with(|| {
                format!(
                    "cannot resolve relative Homebrew prefix {}",
                    prefix.display()
                )
            })?
            .join(prefix)
    };
    let opt = prefix.join("opt").join(name);
    let rack = prefix.join("Cellar").join(name);
    let metadata =
        std::fs::symlink_metadata(&opt).map_err(|err| package_root_io_error(name, &opt, err))?;
    if !metadata.is_symlink() {
        bail!(
            "invalid opt record for brew:{name} at {}: expected a symbolic link; inspect it and restore the formula's correct opt link",
            opt.display()
        );
    }
    let target =
        std::fs::canonicalize(&opt).map_err(|err| package_root_io_error(name, &opt, err))?;
    let canonical_rack =
        std::fs::canonicalize(&rack).map_err(|err| package_root_io_error(name, &rack, err))?;
    let metadata =
        std::fs::metadata(&target).map_err(|err| package_root_io_error(name, &target, err))?;
    if !metadata.is_dir() || target.parent() != Some(canonical_rack.as_path()) {
        bail!(
            "invalid opt record for brew:{name} at {}: target {} must be a directory directly inside {}; inspect it and restore the formula's correct opt link",
            opt.display(),
            target.display(),
            canonical_rack.display()
        );
    }
    Ok(opt)
}

/// Retain the filesystem error while adding lookup context and actionable recovery guidance.
fn package_root_io_error(name: &str, path: &Path, err: std::io::Error) -> jdx_err::Report {
    let context = if err.kind() == std::io::ErrorKind::NotFound {
        format!(
            "brew:{name} has no usable installed opt link: {}; install or reconcile it with `mise bootstrap packages apply brew:{name}`",
            path.display()
        )
    } else {
        format!(
            "cannot inspect brew:{name} at {}; check access or the reported filesystem condition",
            path.display()
        )
    };
    jdx_err::Report::new(err).wrap_err(context)
}

/// Return the active keg version and whether one of its active records can be repaired locally.
pub(super) fn linked_state(name: &str) -> Option<(String, bool)> {
    let opt = prefix::prefix().join("opt").join(name);
    let active = record_keg(name, &opt).or_else(|| {
        record_needs_replacement(name, &opt)
            .then(|| record_keg(name, &prefix::linked_keg_record(name)))?
    })?;
    Some((active.0, pending_record_repair(name).is_some()))
}

/// Restore one missing or dangling mise-owned active-keg record without relinking the keg.
pub(super) fn repair_link_record(name: &str, dry_run: bool) -> Result<bool> {
    let Some(repair) = pending_record_repair(name) else {
        return Ok(false);
    };
    prefix::refuse_foreign_as_root()?;
    let record = if repair.destination == prefix::linked_keg_record(name) {
        "linked-keg record"
    } else {
        "opt record"
    };
    if dry_run {
        miseprintln!("repair {name}/{}: {record}", repair.version);
        return Ok(true);
    }
    mise_util::file::create_dir_all(repair.destination.parent().unwrap())?;
    mise_util::file::make_symlink(
        &relative_target(&repair.keg, &repair.destination),
        &repair.destination,
    )
    .wrap_err_with(|| {
        format!(
            "failed to repair Homebrew {record}: {}",
            repair.destination.display()
        )
    })?;
    Ok(true)
}

/// Find a single active record that can be reconstructed from its valid counterpart.
fn pending_record_repair(name: &str) -> Option<RecordRepair> {
    let opt = prefix::prefix().join("opt").join(name);
    let linked = prefix::linked_keg_record(name);
    if let Some((version, keg)) = record_keg(name, &opt) {
        if keg.join(KEG_ONLY_MARKER).is_file() {
            return None;
        }
        if record_needs_replacement(name, &linked) && has_public_link_into(&keg) {
            return Some(RecordRepair {
                version,
                keg,
                destination: linked,
            });
        }
        return None;
    }
    if record_needs_replacement(name, &opt)
        && let Some((version, keg)) = record_keg(name, &linked)
    {
        return Some(RecordRepair {
            version,
            keg,
            destination: opt,
        });
    }
    None
}

/// Resolve a record only when it targets an existing direct child of the formula rack.
fn record_keg(name: &str, record: &Path) -> Option<(String, PathBuf)> {
    let target = record_target(name, record)?.canonicalize().ok()?;
    let rack = prefix::cellar().join(name).canonicalize().ok()?;
    if target.parent()? != rack || !target.is_dir() {
        return None;
    }
    let version = target.file_name()?.to_string_lossy().to_string();
    Some((version.clone(), keg_path(name, &version)))
}

/// Resolve a record target within the formula rack without requiring the keg to exist.
fn record_target(name: &str, record: &Path) -> Option<PathBuf> {
    let target = resolved_symlink_target(record)?;
    let rack = prefix::cellar().join(name).canonicalize().ok()?;
    (target.parent()? == rack).then_some(target)
}

/// Return true only for an absent path or a dangling symlink owned by this formula rack.
fn record_needs_replacement(name: &str, path: &Path) -> bool {
    match path.symlink_metadata() {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
        Ok(metadata) if metadata.file_type().is_symlink() => {
            record_target(name, path).is_some() && record_keg(name, path).is_none()
        }
        Err(_) | Ok(_) => false,
    }
}

/// Check for the standard public-link shape created from a non-keg-only keg.
fn has_public_link_into(keg: &Path) -> bool {
    LINK_DIRS.iter().any(|dir| {
        let root = keg.join(dir);
        root.exists()
            && walkdir::WalkDir::new(root)
                .follow_links(false)
                .into_iter()
                .filter_map(|entry| entry.ok())
                .any(|entry| {
                    entry
                        .path()
                        .strip_prefix(keg)
                        .ok()
                        .map(|relative| prefix::prefix().join(relative))
                        .is_some_and(|link| symlink_points_to(&link, entry.path()))
                })
    })
}

/// Compare a symlink's one-hop target with a destination using resolved parent paths.
fn symlink_points_to(link: &Path, target: &Path) -> bool {
    resolved_symlink_target(link).as_ref() == Some(&resolved_path(target))
}

/// installed versions of this formula; the active keg (per the `opt`
/// symlink, like brew) first, the rest name-sorted
pub(super) fn installed_versions(name: &str) -> Vec<String> {
    let dir = prefix::cellar().join(name);
    let mut versions: Vec<String> = mise_util::file::ls(&dir)
        .unwrap_or_default()
        .into_iter()
        .filter(|p| p.is_dir())
        .filter_map(|p| {
            let name = p.file_name()?.to_string_lossy().to_string();
            (!name.starts_with(".mise-")).then_some(name)
        })
        .collect();
    versions.sort();
    let opt_target = std::fs::read_link(prefix::prefix().join("opt").join(name))
        .ok()
        .and_then(|t| t.file_name().map(|f| f.to_string_lossy().to_string()));
    if let Some(active) = opt_target
        && let Some(pos) = versions.iter().position(|v| v == &active)
    {
        versions.swap(0, pos);
    }
    versions
}

pub(super) struct PreparedBottle {
    name: String,
    pkg_version: String,
    keg: PathBuf,
    staged_keg: PathBuf,
    // Fields drop in declaration order: unlock before TempDir removes the
    // lock file so cleanup also works on Windows filesystems.
    _staging_lock: fslock::LockFile,
    staging: tempfile::TempDir,
    keg_only: bool,
    post_install_steps: Vec<serde_json::Value>,
    stable: Option<String>,
}

fn create_staging_dir(
    rack: &Path,
    pkg_version: &str,
) -> Result<(tempfile::TempDir, fslock::LockFile)> {
    // Sweep before creating the rack: the sweep removes racks that only hold
    // an old lock file, and must not delete the one we are about to use.
    remove_legacy_rack_locks();
    // Serialize the short cleanup/create handshake within a formula rack. The
    // per-directory lock then protects active extraction after this lock is
    // released, including work owned by another mise process. The lock lives
    // outside the Cellar: Homebrew treats every rack directory as an installed
    // formula, so a leftover file there would outlive `brew uninstall`.
    let _rack_lock = mise_util::lock_file::LockFile::at(&rack_lock_path(rack)).lock()?;
    // Created under the lock, which the legacy sweep also takes before it
    // removes a rack, so the sweep cannot delete this rack in between.
    mise_util::file::create_dir_all(rack)?;
    remove_abandoned_staging_dirs(rack)?;
    let staging = tempfile::Builder::new()
        .prefix(&format!(".mise-extract-{pkg_version}-"))
        .tempdir_in(rack)?;
    let staging_lock =
        mise_util::lock_file::LockFile::at(&staging.path().join(".mise-lock")).lock()?;
    Ok((staging, staging_lock))
}

fn rack_lock_path(rack: &Path) -> PathBuf {
    let name = rack
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    prefix::prefix()
        .join("var/homebrew/locks")
        .join(format!("mise-staging-{name}.lock"))
}

/// Older mise versions kept the rack lock at `<rack>/.mise-staging.lock`,
/// which made `brew list` report uninstalled formulae. Delete those files and
/// the racks they left empty. Runs once per process; `remove_dir` skips racks
/// that still hold a keg. Temporary: guarded by `remove_by!` id
/// `legacy-brew-rack-locks` in src/migrate.rs.
pub(super) fn remove_legacy_rack_locks() {
    // Only a complete sweep counts: one that could not write to a root-owned
    // prefix yet is retried after the prefix has been set up.
    static DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    use std::sync::atomic::Ordering::Relaxed;
    // As root in a prefix another account controls, nothing is touched:
    // installing there is refused with the reason, and the sweep would
    // otherwise create and remove files in it first.
    if prefix::refuse_foreign_as_root().is_err() {
        return;
    }
    if !DONE.load(Relaxed) && remove_legacy_rack_locks_in(&prefix::cellar(), rack_lock_path) {
        DONE.store(true, Relaxed);
    }
}

/// Takes each rack's staging lock around the removal, so a process that is
/// creating that rack at the same moment is not left without it. Returns
/// whether every leftover lock file was removed.
fn remove_legacy_rack_locks_in(cellar: &Path, lock_path: impl Fn(&Path) -> PathBuf) -> bool {
    let racks = match cellar.read_dir() {
        Ok(racks) => racks,
        Err(err) => return err.kind() == ErrorKind::NotFound,
    };
    let mut complete = true;
    for rack in racks.flatten() {
        let path = rack.path();
        let legacy = path.join(".mise-staging.lock");
        // Only racks holding a legacy lock file are ours to touch: an empty
        // rack may belong to a source build, which writes into the Cellar
        // without this lock. Anything but NotFound means the check could not
        // be made, so the sweep stays retryable.
        match legacy.symlink_metadata() {
            Ok(_) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(_) => {
                complete = false;
                continue;
            }
        }
        let Ok(_lock) = mise_util::lock_file::LockFile::at(&lock_path(&path)).lock() else {
            complete = false;
            continue;
        };
        match std::fs::remove_file(&legacy) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(_) => {
                complete = false;
                continue;
            }
        }
        // A rack that still holds a keg is kept. Any other failure leaves an
        // empty rack that a later sweep no longer finds (its lock file is
        // gone); that needs a writable rack inside an unwritable Cellar, and
        // the rack is then removable by hand.
        match std::fs::remove_dir(&path) {
            Ok(()) => {}
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::NotFound | ErrorKind::DirectoryNotEmpty
                ) => {}
            Err(_) => complete = false,
        }
    }
    complete
}

fn remove_abandoned_staging_dirs(rack: &Path) -> Result<()> {
    for entry in rack.read_dir()? {
        let entry = entry?;
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !name.starts_with(".mise-extract-") && !name.starts_with(".mise-tmp-") {
            continue;
        }
        let metadata = match path.symlink_metadata() {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => return Err(err.into()),
        };
        if !metadata.is_dir() {
            continue;
        }
        // Older mise versions used lockless staging directories. They may
        // still belong to a running process, so only reclaim directories that
        // opt into this cleanup protocol with a regular lock file.
        let lock_path = path.join(".mise-lock");
        let lock_metadata = match lock_path.symlink_metadata() {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => return Err(err.into()),
        };
        if !lock_metadata.is_file() {
            continue;
        }
        // Open directly instead of LockFile::at(...).try_lock(), which creates
        // the parent and could resurrect a staging directory removed between
        // the metadata checks above.
        let mut lock = match fslock::LockFile::open(&lock_path) {
            Ok(lock) => lock,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => return Err(err.into()),
        };
        if !lock.try_lock()? {
            continue;
        }
        // The rack lock prevents a new owner from appearing after this check.
        // Drop the file handle first so cleanup also works on Windows filesystems.
        drop(lock);
        if let Err(err) = mise_util::file::remove_all(&path) {
            let disappeared = err.chain().any(|cause| {
                cause
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|err| err.kind() == ErrorKind::NotFound)
            });
            if !disappeared {
                return Err(err);
            }
        }
    }
    Ok(())
}

fn commit_lock_path() -> PathBuf {
    prefix::prefix()
        .join("var/homebrew/locks")
        .join("mise-bootstrap.lock")
}

/// Serialize Cellar and shared-prefix mutations even when operation history is
/// disabled. Bottle download and preparation happen before acquiring this lock;
/// source builds hold it while writing directly into the final Cellar.
pub(super) fn commit_lock(pr: &dyn SingleReport) -> Result<fslock::LockFile> {
    mise_util::lock_file::LockFile::at(&commit_lock_path()).lock_with_notice(&|_| {
        pr.set_message("waiting for another brew install".to_string());
    })
}

/// Extract, relocate, sign, and write the receipt into a formula-specific
/// staging directory. This does not change the active Homebrew prefix links,
/// so independent bottles can be prepared concurrently.
pub(super) fn prepare_bottle(
    rf: &ResolvedFormula,
    tag: &str,
    bottle: &BottleFile,
    tarball: &Path,
    closure: &[ResolvedFormula],
    pr: &dyn SingleReport,
) -> Result<PreparedBottle> {
    let name = &rf.formula.name;
    let pkg_version = rf.formula.pkg_version()?;
    let keg = keg_path(name, &pkg_version);
    let rack = keg.parent().unwrap().to_path_buf();
    let (staging, staging_lock) = create_staging_dir(&rack, &pkg_version)?;
    let staged_keg = staging.path().join(name).join(&pkg_version);
    let prepared = PreparedBottle {
        name: name.clone(),
        pkg_version,
        keg,
        staged_keg,
        _staging_lock: staging_lock,
        staging,
        keg_only: rf.formula.keg_only_for_target(),
        post_install_steps: rf.formula.post_install_steps.clone(),
        stable: rf.formula.versions.stable.clone(),
    };

    // bottle tarballs contain <name>/<pkg_version>/...
    pr.set_message("extract".to_string());
    mise_util::file::untar(
        tarball,
        prepared.staging.path(),
        ExtractionFormat::TarGz,
        &ExtractOptions {
            strip_components: 0,
            pr: Some(pr),
            preserve_mtime: true,
        },
    )
    .wrap_err_with(|| format!("failed to extract bottle for {name}"))?;
    check_unpacked_size(prepared.staging.path(), tarball, name)?;
    check_unpacked_keg(
        prepared.staging.path(),
        &prepared.staged_keg,
        &prepared.keg,
        name,
        &prepared.pkg_version,
    )?;

    // ":any_skip_relocation" skips binary linkage relocation, but Homebrew
    // still replaces placeholders in text files. On Linux, bottles built by
    // Homebrew < 5.1.15 are incorrectly tagged and still need ELF linkage
    // relocation (brew applies the same version check in
    // extend/os/linux/bottle_specification.rb).
    let skip_linkage = bottle.cellar == ":any_skip_relocation"
        && (cfg!(target_os = "macos")
            || bottled_by_homebrew_at_least(&prepared.staged_keg, (5, 1, 15)));
    let changed_files = bottle_changed_files(&prepared.staged_keg)
        .wrap_err_with(|| format!("failed to read the bottle receipt for {name}"))?;
    pr.set_message("relocate".to_string());
    let report = relocate::relocate_keg(
        &prepared.staged_keg,
        name,
        skip_linkage,
        changed_files.as_deref(),
    )?;
    // arm64 macOS kills binaries whose signature doesn't match; Linux ELF
    // files have no signatures to fix
    if cfg!(target_os = "macos") && !report.changed_machos.is_empty() {
        pr.set_message("codesign".to_string());
        relocate::codesign(&report.changed_machos)
            .wrap_err_with(|| format!("failed to re-sign relocated binaries for {name}"))?;
    }

    write_receipt(rf, tag, &prepared.staged_keg, &report, closure, true)?;
    Ok(prepared)
}

/// Hold what a bottle unpacked to the `extract_max_ratio` limit at its full
/// size. A sparse file in the tarball unpacks with holes, so it takes little
/// disk until relocation and codesigning read and rewrite it; its length is
/// what those steps write. Every hard link counts as a file of its own: a
/// link costs a tar header, but copying the keg's `etc` and `var` into the
/// prefix writes each name as a separate file, and so can codesign, which
/// re-signs each relocated Mach-O alias.
fn check_unpacked_size(staging: &Path, tarball: &Path, name: &str) -> Result<()> {
    let limit = mise_util::file::extract_limit(tarball)?;
    let mut total: u64 = 0;
    for entry in walkdir::WalkDir::new(staging).follow_links(false) {
        let entry = entry?;
        if !entry.file_type().is_file() {
            continue;
        }
        let meta = entry.metadata()?;
        total = total.saturating_add(meta.len());
        if total > limit {
            return Err(jdx_err::Report::new(mise_util::file::extract_limit_error(
                limit,
            )))
            .wrap_err_with(|| {
                format!(
                    "refusing to install the bottle for {name}: its files are larger than \
                         its tarball allows. Raise extract_max_ratio if the bottle is genuine, \
                         or install {name} with brew itself"
                )
            });
        }
    }
    Ok(())
}

/// Check what a bottle unpacked before anything reads or writes it. The keg
/// must be real directories `<name>/<pkg_version>` below `staging`: a
/// symlinked rack or keg would send relocation, the receipt and the move into
/// the Cellar somewhere else. And no symlink in the keg may point outside the
/// Homebrew prefix once the keg sits at `keg`, so writing through the keg's
/// links (by brew, a formula, or mise's own linking) stays in the prefix.
/// Links inside the keg and into the prefix (`../../../opt/<dep>/lib`) pass.
fn check_unpacked_keg(
    staging: &Path,
    staged_keg: &Path,
    keg: &Path,
    name: &str,
    pkg_version: &str,
) -> Result<()> {
    if !unpacked_as_directory(staging, staged_keg) {
        bail!(
            "unexpected bottle layout for {name}: missing directory {name}/{pkg_version} in archive"
        );
    }
    let rack = keg.parent().unwrap();
    let rack = rack.canonicalize().unwrap_or_else(|_| rack.to_path_buf());
    let final_keg = rack.join(pkg_version);
    let roots = link_roots();
    for entry in walkdir::WalkDir::new(staged_keg).follow_links(false) {
        let entry = entry?;
        if !entry.file_type().is_symlink() {
            continue;
        }
        let rel = entry.path().strip_prefix(staged_keg)?;
        let target = std::fs::read_link(entry.path())?;
        let link_dir = final_keg.join(rel);
        let link_dir = link_dir.parent().unwrap_or(&final_keg);
        if !link_stays_in(link_dir, &target, Some((&final_keg, staged_keg)), &roots) {
            bail!(
                "refusing to install the bottle for {name}: {name}/{pkg_version}/{} is a symlink \
                 to {}, which points outside the Homebrew prefix {}. Remove {name} from \
                 [bootstrap.packages], or install it with brew itself",
                rel.display(),
                target.display(),
                prefix::prefix().display()
            );
        }
    }
    Ok(())
}

/// Did the archive create `keg` below `staging` as real directories all the
/// way down? `exists()` is also true of a symlink to a directory elsewhere.
fn unpacked_as_directory(staging: &Path, keg: &Path) -> bool {
    keg.ancestors()
        .take_while(|dir| *dir != staging)
        .all(|dir| dir.symlink_metadata().is_ok_and(|m| m.is_dir()))
}

/// Where a symlink may point: the real Homebrew prefix, and the real Cellar
/// for a Cellar that is itself a link to another disk.
pub(super) fn link_roots() -> Vec<PathBuf> {
    [prefix::prefix(), prefix::cellar()]
        .into_iter()
        .map(|p| p.canonicalize().unwrap_or(p))
        .collect()
}

/// Does a symlink to `target` in `link_dir` lead below one of `roots`, now
/// and however the prefix changes later? A target that steps back with `..`
/// after a name (`dep/x/../..`) is refused: where it lands depends on what
/// that name is when it is followed, and a later install or upgrade can turn
/// a directory there into a link. Without such steps, each `..` leaves the
/// directory a link sits in, which its own check covers. Bottles ship
/// targets such as `../../../opt/<dep>/lib`, with `..` only at the start.
pub(super) fn link_stays_in(
    link_dir: &Path,
    target: &Path,
    keg: Option<(&Path, &Path)>,
    roots: &[PathBuf],
) -> bool {
    use std::path::Component;
    let mut named = false;
    for part in target.components() {
        match part {
            Component::ParentDir if named => return false,
            Component::Normal(_) => named = true,
            _ => {}
        }
    }
    lands_in(
        resolve_symlinks(&link_dir.join(target), keg).as_deref(),
        roots,
    )
}

/// Is a path from `resolve_symlinks` below one of `roots`? A loop is not, and
/// neither is a path whose answer could change as the prefix fills in.
fn lands_in(resolved: Option<&Path>, roots: &[PathBuf]) -> bool {
    resolved.is_some_and(|p| roots.iter().any(|root| p.starts_with(root)))
}

/// Resolve the symlinks in the absolute `path` the way the kernel does,
/// reading each component from the filesystem. With `keg` = (final, staged),
/// components below the final keg path are read from the staged copy, which
/// is where that keg is before it moves into the Cellar. A missing component
/// is taken as written, as are the ones after it, so a link to something that
/// is installed later resolves to where it will be. None for a symlink loop,
/// and None for a `..` after a missing component: where that lands depends on
/// what is created there later (a directory or a link elsewhere), so no answer
/// given now holds once the prefix changes. None as well for a path that goes
/// on (with a name or a `..`) past an existing file or other non-directory:
/// the kernel refuses that path, so it leads nowhere, while dropping the file
/// at a `..` would give a place the path never reaches.
pub(super) fn resolve_symlinks(path: &Path, keg: Option<(&Path, &Path)>) -> Option<PathBuf> {
    use std::path::Component;
    const MAX_LINK_HOPS: usize = 40;
    fn pending(path: &Path) -> impl Iterator<Item = PathBuf> + '_ {
        path.components()
            .rev()
            .map(|c| PathBuf::from(c.as_os_str()))
    }
    let mut todo: Vec<PathBuf> = pending(path).collect();
    let mut resolved = PathBuf::from("/");
    let mut hops = 0;
    let mut missing = false;
    // the last component read exists and is not a directory (or a link)
    let mut not_dir = false;
    while let Some(part) = todo.pop() {
        let next = part.components().next();
        if not_dir && !matches!(next, Some(Component::CurDir) | None) {
            return None;
        }
        match next {
            Some(Component::RootDir | Component::Prefix(_)) => {
                resolved = PathBuf::from("/");
                missing = false;
            }
            Some(Component::ParentDir) if missing => return None,
            Some(Component::ParentDir) => {
                resolved.pop();
            }
            Some(Component::Normal(name)) => {
                resolved.push(name);
                if missing {
                    continue;
                }
                let on_disk = match keg {
                    Some((final_keg, staged_keg)) => match resolved.strip_prefix(final_keg) {
                        Ok(rel) => staged_keg.join(rel),
                        Err(_) => resolved.clone(),
                    },
                    None => resolved.clone(),
                };
                if let Ok(target) = std::fs::read_link(&on_disk) {
                    hops += 1;
                    if hops > MAX_LINK_HOPS {
                        return None;
                    }
                    resolved.pop();
                    todo.extend(pending(&target));
                } else {
                    match on_disk.symlink_metadata() {
                        Ok(meta) => not_dir = !meta.is_dir(),
                        Err(_) => missing = true,
                    }
                }
            }
            Some(Component::CurDir) | None => {}
        }
    }
    Some(resolved)
}

/// Commit a prepared bottle into the Cellar and update shared prefix links.
/// Callers keep this step sequential and dependency ordered.
pub(super) fn install_prepared(prepared: PreparedBottle, pr: &dyn SingleReport) -> Result<()> {
    pr.set_message("link".to_string());
    let _commit_lock = commit_lock(pr)?;
    // or a later recovery would undo this install
    recover_set_aside_kegs()?;
    // Another mise process may have completed the same formula while this
    // process prepared its bottle outside the commit lock.
    if keg_installed(&prepared.name, &prepared.pkg_version) {
        return Ok(());
    }
    if prepared.keg.exists() {
        mise_util::file::remove_all(&prepared.keg)?;
    }
    // dependencies commit first, and one may have replaced the keg the
    // receipt was written against
    refresh_receipt_dependencies(&prepared.staged_keg)?;
    // copy the bottle's etc/var files first so a failure here leaves nothing
    // linked and the next install retries; they are rolled back with the keg
    let config = super::post_install::install_bottle_config(&prepared.staged_keg)?;
    if let Err(err) = mise_util::file::rename(&prepared.staged_keg, &prepared.keg) {
        super::post_install::remove_created(&config);
        return Err(err);
    }
    // never leave a half-installed keg: if linking fails (conflicts, IO),
    // remove the keg so the next install retries from scratch
    if let Err(err) = link_keg(&prepared.name, &prepared.pkg_version, prepared.keg_only) {
        super::post_install::remove_created(&config);
        if let Err(rm_err) = mise_util::file::remove_all(&prepared.keg) {
            // a keg left behind here is unlinked but looks installed, so
            // future installs would skip it — make that state visible
            warn!(
                "failed to remove {} after link failure: {rm_err}\n\
                 remove it manually, then re-run `mise bootstrap packages apply`",
                prepared.keg.display()
            );
        }
        return Err(err);
    }
    // Keep the commit lock through the steps: the keg counts as installed as
    // soon as it is linked, so a concurrent apply must not see a dependency
    // whose post-install has not finished (e.g. ca-certificates' bundle).
    if !prepared.post_install_steps.is_empty() {
        pr.set_message("post-install".to_string());
        // `run` steps wait on subprocesses; hand the runtime worker off meanwhile
        mise_util::file::run_blocking(|| {
            super::post_install::run_steps(
                &prepared.post_install_steps,
                &super::post_install::Context {
                    name: &prepared.name,
                    stable: prepared.stable.as_deref(),
                    keg: &prepared.keg,
                },
            )
        });
    }
    Ok(())
}

/// Was this bottle built by Homebrew >= `min`? Read from the receipt the
/// bottle ships with (brew calls it the tab), before we overwrite it with our
/// own. This mirrors brew's own `parsed_homebrew_version >= "5.1.15"` check —
/// brew's version format is dotted numerics, not an arbitrary tool version.
fn bottled_by_homebrew_at_least(keg: &Path, min: (u64, u64, u64)) -> bool {
    // only a regular file: a shipped link can name a device or a fifo
    let receipt = keg.join("INSTALL_RECEIPT.json");
    if !receipt.symlink_metadata().is_ok_and(|m| m.is_file()) {
        return false;
    }
    let Ok(receipt) = mise_util::file::read_to_string(receipt) else {
        return false;
    };
    let Ok(json) = serde_json::from_str::<serde_json::Value>(&receipt) else {
        return false;
    };
    let Some(version) = json.get("homebrew_version").and_then(|v| v.as_str()) else {
        return false;
    };
    // "5.1.16-31-ga1b2c3d" -> (5, 1, 16); unparseable -> (0, 0, 0) = old
    let mut parts = version
        .split(['.', '-', ' '])
        .map(|p| p.parse::<u64>().unwrap_or(0));
    let v = (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    );
    v >= min
}

/// The files the bottle's receipt (brew's tab) lists in `changed_files`: the
/// ones bottling put placeholders in, and so the only ones whose placeholders
/// brew replaces when it pours the bottle. `None` when the bottle ships no
/// receipt, a blank one, or one without the list; brew then replaces
/// placeholders in every text file. Like brew, a receipt that is not valid
/// JSON is an error. Only a regular file is read: a shipped link can name a
/// device or a fifo.
fn bottle_changed_files(keg: &Path) -> Result<Option<Vec<PathBuf>>> {
    #[derive(serde::Deserialize)]
    struct BottleReceipt {
        #[serde(default)]
        changed_files: Option<Vec<PathBuf>>,
    }
    let receipt = keg.join("INSTALL_RECEIPT.json");
    if !receipt.symlink_metadata().is_ok_and(|m| m.is_file()) {
        return Ok(None);
    }
    let content = mise_util::file::read_to_string(&receipt)?;
    if content.trim().is_empty() {
        return Ok(None);
    }
    let parsed: BottleReceipt = serde_json::from_str(&content)
        .wrap_err_with(|| format!("cannot parse {}", receipt.display()))?;
    Ok(parsed.changed_files)
}

/// The declared options that were (`used`) or were not selected, as flags.
fn option_flags(formula: &super::api::Formula, used: bool) -> Vec<String> {
    formula
        .declared_options()
        .filter(|d| formula.selected_options.iter().any(|s| s == d) == used)
        .map(|d| format!("--{d}"))
        .collect()
}

/// brew-compatible INSTALL_RECEIPT.json so a later-installed real Homebrew
/// adopts these kegs (brew list/upgrade/uninstall all work). Written for
/// both poured bottles and source-built kegs; `poured_from_bottle`
/// distinguishes them the same way brew's own tab does.
pub(super) fn write_receipt(
    rf: &ResolvedFormula,
    tag: &str,
    keg: &Path,
    report: &relocate::RelocationReport,
    closure: &[ResolvedFormula],
    poured_from_bottle: bool,
) -> Result<()> {
    let by_name = super::resolve::formulae_by_name(closure);
    // the formulae resolution chose, by identity: two taps can each have a
    // formula of the same name
    let declared: HashSet<String> = rf
        .formula
        .dependencies_for(tag)
        .iter()
        .filter_map(|d| super::resolve::dependency(&by_name, rf, d))
        .map(|dep| super::resolve::formula_identity(&dep.formula))
        .collect();
    let runtime_dependencies: Vec<serde_json::Value> = closure
        .iter()
        .filter(|other| declared.contains(&super::resolve::formula_identity(&other.formula)))
        .filter_map(|dep| {
            let pkg_version = dep.formula.pkg_version().ok()?;
            // Homebrew names a core formula by its short name and a tap
            // formula by `user/repo/name`. The keg this one links against is
            // the one linked now: an install keeps a keg of the resolved
            // version that another tap installed (one a tap has since moved),
            // and prune follows this name to the keg.
            let full_name =
                installed_identity(&dep.formula.name, &pkg_version, dep.formula.tap.as_deref());
            Some(json!({
                "full_name": full_name,
                "version": dep.formula.versions.stable,
                "revision": dep.formula.revision,
                "pkg_version": pkg_version,
                "declared_directly": true,
            }))
        })
        .collect();
    let changed_files: Vec<String> = report
        .changed_files
        .iter()
        .filter_map(|p| p.strip_prefix(keg).ok())
        .map(|p| p.to_string_lossy().to_string())
        .collect();
    let receipt = json!({
        // must stay >= 5.1.15: bottled_by_homebrew_at_least gates Linux ELF
        // relocation on the receipt's homebrew_version, and a poured keg's
        // linkage is already final
        "homebrew_version": "5.1.15 (mise)",
        "used_options": option_flags(&rf.formula, true),
        "unused_options": option_flags(&rf.formula, false),
        "built_as_bottle": poured_from_bottle,
        "poured_from_bottle": poured_from_bottle,
        "loaded_from_api": true,
        "installed_as_dependency": !rf.on_request,
        "installed_on_request": rf.on_request,
        "changed_files": changed_files,
        "time": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        "source_modified_time": 0,
        "compiler": "clang",
        "aliases": rf.formula.aliases,
        "runtime_dependencies": runtime_dependencies,
        "source": {
            "spec": "stable",
            "versions": {
                "stable": rf.formula.versions.stable,
                "head": null,
                "version_scheme": 0,
            },
            "path": null,
            "tap": rf.formula.tap.as_deref().unwrap_or("homebrew/core"),
            "tap_git_head": null,
        },
        "arch": if cfg!(target_arch = "aarch64") { "arm64" } else { "x86_64" },
        "built_on": {},
    });
    write_keg_file(
        &keg.join("INSTALL_RECEIPT.json"),
        serde_json::to_string(&receipt)?,
    )
}

/// Write one of mise's own files into a keg. The keg's contents come from a
/// bottle, which can ship an entry of the same name (brew's receipt, always)
/// as a symlink, so replace that entry instead of writing through it.
fn write_keg_file(path: &Path, contents: impl AsRef<[u8]>) -> Result<()> {
    mise_util::file::remove_all(path)?;
    mise_util::file::write(path, contents)
}

/// relative symlink target from `link` to `dest`
fn relative_target(dest: &Path, link: &Path) -> PathBuf {
    let link_dir = link.parent().unwrap();
    let mut common = 0;
    let dest_parts: Vec<_> = dest.components().collect();
    let link_parts: Vec<_> = link_dir.components().collect();
    while common < dest_parts.len()
        && common < link_parts.len()
        && dest_parts[common] == link_parts[common]
    {
        common += 1;
    }
    let mut out = PathBuf::new();
    for _ in common..link_parts.len() {
        out.push("..");
    }
    for part in &dest_parts[common..] {
        out.push(part);
    }
    out
}

/// May we overwrite `dest`? Only if it's a symlink pointing into our Cellar
/// or opt (i.e. something brew/mise created and can re-create), or anything
/// underneath a directory symlink brew created — brew links a directory it
/// owns entirely as a single symlink, so the regular files and the keg's own
/// symlinks inside are still brew's.
fn can_overwrite(dest: &Path) -> bool {
    let Ok(meta) = dest.symlink_metadata() else {
        return true; // doesn't exist
    };
    if brew_owned_ancestor(dest).is_some() {
        return true;
    }
    if !meta.is_symlink() {
        return false;
    }
    points_into_cellar(dest)
}

/// Does this symlink point into our Cellar or opt? Resolve the link itself once,
/// then canonicalize its parent so nested relative links retain their final
/// component while using the Cellar's filesystem spelling.
fn points_into_cellar(link: &Path) -> bool {
    let Some(target) = resolved_symlink_target(link) else {
        return false;
    };
    let cellar = prefix::cellar()
        .canonicalize()
        .unwrap_or_else(|_| prefix::cellar());
    let opt = prefix::prefix()
        .join("opt")
        .canonicalize()
        .unwrap_or_else(|_| prefix::prefix().join("opt"));
    target.starts_with(cellar) || target.starts_with(opt)
}

/// Resolve one symlink hop relative to its parent without chasing the final component.
fn resolved_symlink_target(link: &Path) -> Option<PathBuf> {
    let target = std::fs::read_link(link).ok()?;
    let target = if target.is_absolute() {
        target
    } else {
        link.parent()?.join(target)
    };
    Some(resolved_path(&target))
}

/// Canonicalize the parent of a lexically normalized path while preserving its final component.
fn resolved_path(path: &Path) -> PathBuf {
    let target = lexical_normalize(path);
    match (target.parent(), target.file_name()) {
        (Some(parent), Some(name)) => parent
            .canonicalize()
            .unwrap_or_else(|_| parent.to_path_buf())
            .join(name),
        _ => target,
    }
}

/// Normalize `.` and `..` components without touching the filesystem.
pub(super) fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// The outermost ancestor of `dest` (strictly below the prefix) that is a
/// symlink pointing into the Cellar — i.e. a directory brew linked wholesale.
fn brew_owned_ancestor(dest: &Path) -> Option<PathBuf> {
    let prefix_path = prefix::prefix();
    let mut ancestors: Vec<&Path> = dest
        .ancestors()
        .skip(1)
        .take_while(|p| *p != prefix_path && p.starts_with(&prefix_path))
        .collect();
    ancestors.reverse(); // outermost first
    for anc in ancestors {
        if anc
            .symlink_metadata()
            .map(|m| m.is_symlink())
            .unwrap_or(false)
        {
            return points_into_cellar(anc).then(|| anc.to_path_buf());
        }
    }
    None
}

/// Replace brew-created directory symlinks on the way to `dest` with real
/// directories of symlinks to their old contents — the same expansion brew
/// performs when another keg needs to place files inside a wholesale-linked
/// directory (resolve_any_conflicts). The replacement is fully staged before
/// the symlink is swapped out, so a failure leaves the tree unchanged.
fn materialize_brew_dirs(dest: &Path) -> Result<()> {
    while let Some(link_dir) = brew_owned_ancestor(dest) {
        let raw_target = std::fs::read_link(&link_dir)?;
        let staging = link_dir.parent().unwrap().join(format!(
            ".mise-materialize-{}",
            link_dir.file_name().unwrap().to_string_lossy()
        ));
        let staged = (|| -> Result<()> {
            if staging.exists() {
                mise_util::file::remove_all(&staging)?;
            }
            mise_util::file::create_dir_all(&staging)?;
            // a dangling dir symlink (keg already pruned) has nothing to preserve
            let target = lexical_normalize(&link_dir.parent().unwrap().join(&raw_target));
            if target.is_dir() {
                for entry in std::fs::read_dir(&target)? {
                    let entry = entry?;
                    // targets are relative to the link's final location
                    let child_link = link_dir.join(entry.file_name());
                    mise_util::file::make_symlink(
                        &relative_target(&entry.path(), &child_link),
                        &staging.join(entry.file_name()),
                    )?;
                }
            }
            Ok(())
        })();
        if let Err(err) = staged {
            let _ = mise_util::file::remove_all(&staging);
            return Err(err);
        }
        // swap: a directory cannot be renamed over a symlink, so remove the
        // link first; if the rename then fails, put the symlink back
        if let Err(err) = mise_util::file::remove_file(&link_dir) {
            let _ = mise_util::file::remove_all(&staging);
            return Err(err);
        }
        if let Err(err) = mise_util::file::rename(&staging, &link_dir) {
            let _ = mise_util::file::make_symlink(&raw_target, &link_dir);
            let _ = mise_util::file::remove_all(&staging);
            return Err(err);
        }
    }
    Ok(())
}

/// Create the opt symlink and (unless keg-only) link the keg's public dirs
/// into the prefix. Conflicts are detected before anything is touched, and a
/// failure partway through removes the links already created — the caller
/// rolls the keg back on error, and nothing may be left dangling into it.
pub(super) fn link_keg(name: &str, pkg_version: &str, keg_only: bool) -> Result<()> {
    if keg_only {
        write_keg_file(&keg_path(name, pkg_version).join(KEG_ONLY_MARKER), "")?;
    }
    link_into_prefix(name, pkg_version, keg_only)
}

/// [`link_keg`] without recording that the formula is keg-only.
fn link_into_prefix(name: &str, pkg_version: &str, keg_only: bool) -> Result<()> {
    let prefix_path = prefix::prefix();
    let keg = keg_path(name, pkg_version);
    // <prefix>/opt/<name> -> ../Cellar/<name>/<version> (always, even keg-only)
    let opt_link = prefix_path.join("opt").join(name);

    let mut conflicts: Vec<PathBuf> = vec![];
    let mut links: Vec<(PathBuf, PathBuf)> = vec![];
    if keg_only {
        debug!(
            "{name} is keg-only, not linking into {}",
            prefix_path.display()
        );
    } else {
        for dir in LINK_DIRS {
            let src_root = keg.join(dir);
            if !src_root.exists() {
                continue;
            }
            for entry in walkdir::WalkDir::new(&src_root).follow_links(false) {
                let entry = entry?;
                if entry.file_type().is_dir() {
                    continue;
                }
                let rel = entry.path().strip_prefix(&keg)?;
                let dest = prefix_path.join(rel);
                if !can_overwrite(&dest) {
                    conflicts.push(dest);
                } else {
                    links.push((dest, entry.path().to_path_buf()));
                }
            }
        }
        let linked = prefix::linked_keg_record(name);
        if can_overwrite(&linked) {
            links.push((linked, keg.clone()));
        } else {
            conflicts.push(linked);
        }
    }
    if can_overwrite(&opt_link) {
        // Create opt last: keg_installed uses it as the completion marker, so a
        // process killed during public linking cannot make a partial pour look
        // complete to another process waiting on the commit lock.
        links.push((opt_link.clone(), keg.clone()));
    } else {
        conflicts.push(opt_link);
    }
    if !conflicts.is_empty() {
        // nothing has been linked yet, and the caller rolls the keg back on
        // this error — so don't claim it remains usable
        bail!(
            "cannot link {name}: these files already exist and were not created by mise or brew:\n{}\n\
             Remove or rename them, then re-run `mise bootstrap packages apply`",
            conflicts
                .iter()
                .map(|p| format!("  {}", p.display()))
                .collect::<Vec<_>>()
                .join("\n"),
        );
    }
    // remember every symlink we overwrite (upgrades replace the previous
    // version's links, opt included) so a failed link restores all of them
    let mut created: Vec<PathBuf> = vec![];
    let mut replaced: Vec<(PathBuf, PathBuf)> = vec![];
    let mut failure: Option<jdx_err::Report> = None;
    for (dest, target) in &links {
        let made = (|| -> Result<()> {
            // a parent that is a brew directory symlink must become a real
            // directory first — otherwise the link below would be created
            // inside (and delete files from) the old keg it points to
            materialize_brew_dirs(dest)?;
            mise_util::file::create_dir_all(dest.parent().unwrap())?;
            if dest.symlink_metadata().is_ok() {
                if let Ok(prev) = std::fs::read_link(dest) {
                    replaced.push((dest.clone(), prev));
                }
                mise_util::file::remove_file(dest)?;
            }
            mise_util::file::make_symlink(&relative_target(target, dest), dest)?;
            Ok(())
        })();
        if let Err(err) = made {
            failure = Some(err);
            break;
        }
        created.push(dest.clone());
    }
    if let Some(err) = failure {
        for dest in created {
            let _ = mise_util::file::remove_file(&dest);
        }
        for (dest, prev) in replaced {
            let _ = mise_util::file::make_symlink(&prev, &dest);
        }
        return Err(err);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::brew::package_root;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use tokio::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::const_new(());

    struct BrewPrefixGuard {
        previous: Option<String>,
    }

    impl BrewPrefixGuard {
        fn set(prefix: &Path) -> Self {
            let previous = mise_util::env::var("MISE_SYSTEM_BREW_PREFIX").ok();
            mise_util::env::set_var("MISE_SYSTEM_BREW_PREFIX", prefix);
            Self { previous }
        }
    }

    impl Drop for BrewPrefixGuard {
        fn drop(&mut self) {
            match &self.previous {
                Some(previous) => mise_util::env::set_var("MISE_SYSTEM_BREW_PREFIX", previous),
                None => mise_util::env::remove_var("MISE_SYSTEM_BREW_PREFIX"),
            }
        }
    }

    /// Status names the tap a keg was installed from, which its receipt
    /// records.
    #[test]
    fn reads_the_tap_a_linked_keg_was_installed_from() -> Result<()> {
        let _lock = ENV_LOCK.blocking_lock();
        let tmp = tempfile::tempdir()?;
        let _guard = BrewPrefixGuard::set(tmp.path());
        let rf = ResolvedFormula {
            formula: serde_json::from_value(json!({
                "name": "tart",
                "tap": "openai/tools",
                "versions": {"stable": "1.0"},
            }))
            .unwrap(),
            tap_raw_base: None,
            tap_inferred: false,
            on_request: true,
            moved_from: vec!["cirruslabs/cli/tart".to_string()],
            dependencies: Default::default(),
        };
        let keg = tmp.path().join("opt/tart");
        mise_util::file::create_dir_all(&keg)?;
        write_receipt(
            &rf,
            "arm64_sequoia",
            &keg,
            &relocate::RelocationReport::default(),
            std::slice::from_ref(&rf),
            true,
        )?;
        assert_eq!(linked_tap("tart").as_deref(), Some("openai/tools"));
        assert_eq!(linked_tap("softnet"), None);
        Ok(())
    }

    /// a dependency kept from another tap is recorded as the keg linked
    #[test]
    fn a_receipt_names_the_dependency_keg_that_is_linked() -> Result<()> {
        let _lock = ENV_LOCK.blocking_lock();
        let (_tmp, prefix) = canonical_tempdir()?;
        let _guard = BrewPrefixGuard::set(&prefix);
        let helper_keg = prefix.join("Cellar/helper/1.0");
        mise_util::file::create_dir_all(&helper_keg)?;
        mise_util::file::create_dir_all(prefix.join("opt"))?;
        symlink(&helper_keg, prefix.join("opt/helper"))?;
        mise_util::file::write(
            helper_keg.join("INSTALL_RECEIPT.json"),
            json!({"source": {"tap": "old/tools"}}).to_string(),
        )?;
        let resolved = |value: serde_json::Value| ResolvedFormula {
            formula: serde_json::from_value(value).unwrap(),
            tap_raw_base: None,
            tap_inferred: false,
            on_request: false,
            moved_from: vec![],
            dependencies: Default::default(),
        };
        let helper = resolved(json!({
            "name": "helper", "tap": "new/tools", "versions": {"stable": "1.0"},
        }));
        let app = resolved(json!({
            "name": "app", "tap": "new/tools", "versions": {"stable": "2.0"},
            "dependencies": ["helper"],
        }));
        let app_keg = prefix.join("Cellar/app/2.0");
        mise_util::file::create_dir_all(&app_keg)?;
        let closure = [helper, app.clone()];
        write_receipt(
            &app,
            "arm64_sequoia",
            &app_keg,
            &relocate::RelocationReport::default(),
            &closure,
            true,
        )?;
        let receipt: serde_json::Value = serde_json::from_str(&mise_util::file::read_to_string(
            app_keg.join("INSTALL_RECEIPT.json"),
        )?)?;
        assert_eq!(
            receipt["runtime_dependencies"][0]["full_name"],
            "old/tools/helper"
        );

        // the same install replaced the dependency's keg after the receipt
        // was written: committing names the keg linked then
        mise_util::file::write(
            helper_keg.join("INSTALL_RECEIPT.json"),
            json!({"source": {"tap": "new/tools"}}).to_string(),
        )?;
        refresh_receipt_dependencies(&app_keg)?;
        let receipt: serde_json::Value = serde_json::from_str(&mise_util::file::read_to_string(
            app_keg.join("INSTALL_RECEIPT.json"),
        )?)?;
        assert_eq!(
            receipt["runtime_dependencies"][0]["full_name"],
            "new/tools/helper"
        );

        // a linked keg whose receipt names no tap is the short name
        mise_util::file::write(helper_keg.join("INSTALL_RECEIPT.json"), "{}")?;
        assert_eq!(
            installed_identity("helper", "1.0", Some("new/tools")),
            "helper"
        );
        // nothing linked: the resolved tap
        assert_eq!(
            installed_identity("other", "1.0", Some("new/tools")),
            "new/tools/other"
        );
        Ok(())
    }

    /// every consumer of a relative prefix sees it from the working directory
    #[test]
    fn failed_rebuild_keeps_files_behind_a_directory_link() -> Result<()> {
        let _lock = ENV_LOCK.blocking_lock();
        let tmp = tempfile::tempdir()?;
        let _guard = BrewPrefixGuard::set(tmp.path());
        let keg = keg_path("widget", "1.0");
        let headers = keg.join("include/widget");
        mise_util::file::create_dir_all(&headers)?;
        mise_util::file::write(headers.join("common.h"), "")?;
        mise_util::file::write(headers.join("old.h"), "")?;
        // linked wholesale, as brew does
        link_keg("widget", "1.0", true)?;
        mise_util::file::create_dir_all(tmp.path().join("include"))?;
        symlink(&headers, tmp.path().join("include/widget"))?;

        let aside = SetAsideKeg::new("widget", "1.0")?;
        mise_util::file::create_dir_all(&headers)?;
        mise_util::file::write(headers.join("common.h"), "")?;
        mise_util::file::create_dir_all(keg.join("share/late"))?;
        mise_util::file::write(keg.join("share/late/file"), "")?;
        // linking fails after the directory link has been replaced
        mise_util::file::create_dir_all(tmp.path().join("share"))?;
        mise_util::file::write(tmp.path().join("share/late"), "")?;
        assert!(link_keg("widget", "1.0", false).is_err());
        assert!(!tmp.path().join("include/widget/old.h").exists());
        drop(aside);

        assert!(tmp.path().join("include/widget/common.h").exists());
        assert!(tmp.path().join("include/widget/old.h").exists());
        Ok(())
    }

    #[test]
    fn set_aside_keg_returns_unless_discarded() -> Result<()> {
        let _lock = ENV_LOCK.blocking_lock();
        let tmp = tempfile::tempdir()?;
        let _guard = BrewPrefixGuard::set(tmp.path());
        let keg = keg_path("widget", "1.0");
        mise_util::file::create_dir_all(keg.join("bin"))?;
        mise_util::file::write(keg.join("old"), "")?;
        mise_util::file::write(keg.join("bin/widget"), "")?;
        link_keg("widget", "1.0", false)?;
        let command = tmp.path().join("bin/widget");

        let aside = SetAsideKeg::new("widget", "1.0")?;
        // beside the keg, so a Cellar on another disk is renamed within
        assert!(saved_keg_path("widget", "1.0").join("old").exists());
        assert!(installed_versions("widget").is_empty());
        assert!(!keg.exists());
        // a partial build
        mise_util::file::create_dir_all(&keg)?;
        mise_util::file::write(keg.join("new"), "")?;
        std::fs::remove_file(&command)?;
        drop(aside);
        assert!(command.exists(), "the restored keg is linked again");
        assert!(keg.join("old").exists());
        assert!(!keg.join("new").exists());

        // interrupted mid-build: the partial keg gives way to the saved one
        std::mem::forget(SetAsideKeg::new("widget", "1.0")?);
        mise_util::file::create_dir_all(&keg)?;
        mise_util::file::write(keg.join("new"), "")?;
        recover_set_aside_kegs()?;
        assert!(keg.join("old").exists());
        assert!(!keg.join("new").exists());

        // a receipt does not commit a rebuild: linking may not have happened
        let options = ["with-extras".to_string()];
        std::mem::forget(SetAsideKeg::new("widget", "1.0")?);
        mise_util::file::create_dir_all(&keg)?;
        mise_util::file::write(
            keg.join("INSTALL_RECEIPT.json"),
            r#"{"used_options":["--with-extras"]}"#,
        )?;
        assert!(!built_with("widget", &options));
        recover_set_aside_kegs()?;
        assert!(keg.join("old").exists());
        assert!(!keg.join("INSTALL_RECEIPT.json").exists());

        // a keg that was never linked publicly stays that way
        std::fs::remove_file(&command)?;
        std::fs::remove_file(tmp.path().join("var/homebrew/linked/widget"))?;
        std::fs::remove_file(keg.join(KEG_ONLY_MARKER)).ok();
        drop(SetAsideKeg::new("widget", "1.0")?);
        assert!(!command.exists());
        assert!(
            !keg.join(KEG_ONLY_MARKER).exists(),
            "unlinked is not keg-only"
        );

        // a leftover from a committed rebuild is never restored
        let saved = saved_keg_path("widget", "1.0");
        mise_util::file::create_dir_all(&saved)?;
        mise_util::file::write(saved.join("stale"), "")?;
        drop(SetAsideKeg::new("widget", "1.0")?);
        assert!(keg.join("old").exists() && !keg.join("stale").exists());

        // also when the replacement linked itself before it was undone
        let aside = SetAsideKeg::new("widget", "1.0")?;
        mise_util::file::create_dir_all(keg.join("bin"))?;
        mise_util::file::write(keg.join("bin/widget"), "")?;
        link_keg("widget", "1.0", false)?;
        drop(aside);
        assert!(!command.is_symlink());
        assert!(!prefix::linked_keg_record("widget").is_symlink());
        assert_eq!(linked_version("widget").as_deref(), Some("1.0"));

        // a failed relink keeps the record, and the next recovery finishes it
        link_keg("widget", "1.0", false)?;
        let aside = SetAsideKeg::new("widget", "1.0")?;
        std::fs::remove_file(&command)?;
        mise_util::file::write(&command, "someone else's")?;
        drop(aside);
        assert!(keg.join("old").exists());
        assert!(!built_with("widget", &[]));
        std::fs::remove_file(&command)?;
        recover_set_aside_kegs()?;
        assert!(command.is_symlink());

        SetAsideKeg::new("widget", "1.0")?.discard()?;
        assert!(!keg.exists());
        assert!(!saved_keg_path("widget", "1.0").exists());
        Ok(())
    }

    #[test]
    fn a_relative_prefix_is_made_absolute() {
        let _lock = ENV_LOCK.blocking_lock();
        let _guard = BrewPrefixGuard::set(Path::new("brew"));
        let expected = std::env::current_dir().unwrap().join("brew");
        assert_eq!(prefix::prefix(), expected);
        assert_eq!(prefix::cellar(), expected.join("Cellar"));
    }

    #[test]
    fn removes_abandoned_locking_staging_directories() {
        let rack = tempfile::tempdir().unwrap();
        let extract = rack.path().join(".mise-extract-1.0-abandoned");
        mise_util::file::create_dir_all(&extract).unwrap();
        drop(
            mise_util::lock_file::LockFile::at(&extract.join(".mise-lock"))
                .lock()
                .unwrap(),
        );

        remove_abandoned_staging_dirs(rack.path()).unwrap();

        assert!(!extract.exists());
    }

    #[test]
    fn removes_legacy_rack_locks_and_empty_racks() {
        let cellar = tempfile::tempdir().unwrap();
        let locks = tempfile::tempdir().unwrap();
        let empty = cellar.path().join("qpdf");
        let installed = cellar.path().join("git");
        mise_util::file::create_dir_all(&empty).unwrap();
        mise_util::file::create_dir_all(installed.join("2.56.0")).unwrap();
        mise_util::file::write(empty.join(".mise-staging.lock"), "").unwrap();
        mise_util::file::write(installed.join(".mise-staging.lock"), "").unwrap();

        assert!(remove_legacy_rack_locks_in(cellar.path(), |rack| {
            locks.path().join(rack.file_name().unwrap())
        }));

        assert!(!empty.exists());
        assert!(!installed.join(".mise-staging.lock").exists());
        assert!(installed.join("2.56.0").exists());
    }

    #[test]
    fn rack_lock_lives_outside_the_rack() {
        let rack = Path::new("/opt/homebrew/Cellar/git");
        let lock = rack_lock_path(rack);
        assert!(!lock.starts_with(rack));
        assert!(lock.ends_with("var/homebrew/locks/mise-staging-git.lock"));
    }

    #[test]
    fn preserves_legacy_lockless_staging_directories() {
        let rack = tempfile::tempdir().unwrap();
        let extract = rack.path().join(".mise-extract-1.0-legacy");
        let legacy_tmp = rack.path().join(".mise-tmp-1.0");
        mise_util::file::create_dir_all(&extract).unwrap();
        mise_util::file::create_dir_all(&legacy_tmp).unwrap();

        remove_abandoned_staging_dirs(rack.path()).unwrap();

        assert!(extract.exists());
        assert!(legacy_tmp.exists());
    }

    #[test]
    fn preserves_locked_staging_until_its_owner_finishes() {
        let rack = tempfile::tempdir().unwrap();
        let active = rack.path().join(".mise-extract-1.0-active");
        mise_util::file::create_dir_all(&active).unwrap();
        let held = mise_util::lock_file::LockFile::at(&active.join(".mise-lock"))
            .lock()
            .unwrap();

        remove_abandoned_staging_dirs(rack.path()).unwrap();
        assert!(active.exists());

        drop(held);
        remove_abandoned_staging_dirs(rack.path()).unwrap();
        assert!(!active.exists());
    }

    /// keg with a versioned dylib and its unversioned alias (the relative
    /// symlink chain every brew library bottle ships), plus a header dir
    fn write_lib_keg(prefix: &Path, name: &str, version: &str) -> Result<PathBuf> {
        let keg = prefix.join("Cellar").join(name).join(version);
        mise_util::file::create_dir_all(keg.join("lib"))?;
        mise_util::file::write(keg.join("lib").join(format!("lib{name}.1.dylib")), version)?;
        mise_util::file::make_symlink(
            Path::new(&format!("lib{name}.1.dylib")),
            &keg.join("lib").join(format!("lib{name}.dylib")),
        )?;
        mise_util::file::create_dir_all(keg.join("include").join(name))?;
        mise_util::file::write(keg.join("include").join(name).join("header.h"), version)?;
        // keg-internal relative symlink inside the dir brew links wholesale
        mise_util::file::make_symlink(
            Path::new("header.h"),
            &keg.join("include").join(name).join("alias.h"),
        )?;
        Ok(keg)
    }

    /// link a keg the way real brew does: file symlinks for files whose
    /// parent dir is shared, one directory symlink for a dir the keg owns
    fn brew_style_link(prefix: &Path, name: &str, version: &str) -> Result<()> {
        let cellar_rel = Path::new("../Cellar").join(name).join(version);
        mise_util::file::create_dir_all(prefix.join("opt"))?;
        mise_util::file::make_symlink(
            &Path::new("../Cellar").join(name).join(version),
            &prefix.join("opt").join(name),
        )?;
        mise_util::file::create_dir_all(prefix.join("lib"))?;
        for lib in [format!("lib{name}.dylib"), format!("lib{name}.1.dylib")] {
            mise_util::file::make_symlink(
                &cellar_rel.join("lib").join(&lib),
                &prefix.join("lib").join(&lib),
            )?;
        }
        mise_util::file::create_dir_all(prefix.join("include"))?;
        mise_util::file::make_symlink(
            &cellar_rel.join("include").join(name),
            &prefix.join("include").join(name),
        )?;
        Ok(())
    }

    fn canonical_tempdir() -> Result<(tempfile::TempDir, PathBuf)> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().canonicalize()?;
        Ok((tmp, path))
    }

    /// unpack a bottle for foo 1.0 holding a file and the given symlinks
    /// into a fresh staging dir of the prefix, then check it
    fn check_bottle_links(prefix: &Path, links: &[(&str, &str)]) -> Result<()> {
        let rack = prefix.join("Cellar/foo");
        mise_util::file::create_dir_all(&rack)?;
        let staging = tempfile::Builder::new()
            .prefix(".mise-extract-1.0-")
            .tempdir_in(&rack)?;
        let staged_keg = staging.path().join("foo/1.0");
        mise_util::file::create_dir_all(staged_keg.join("lib"))?;
        mise_util::file::write(staged_keg.join("lib/libfoo.1.dylib"), "1.0")?;
        for (link, target) in links {
            let link = staged_keg.join(link);
            mise_util::file::create_dir_all(link.parent().unwrap())?;
            symlink(target, &link)?;
        }
        check_unpacked_keg(staging.path(), &staged_keg, &rack.join("1.0"), "foo", "1.0")
    }

    /// only the keg `opt/<name>` points at counts as installed: an unlinked
    /// keg (a failed pour) and an older linked one both still need installing
    #[test]
    fn keg_installed_requires_the_linked_version() -> Result<()> {
        let _lock = ENV_LOCK.blocking_lock();
        let (_tmp, prefix) = canonical_tempdir()?;
        let _guard = BrewPrefixGuard::set(&prefix);
        let rack = prefix.join("Cellar").join("qmk");
        mise_util::file::create_dir_all(rack.join("1.1.7"))?;
        mise_util::file::create_dir_all(rack.join("1.1.8"))?;
        assert!(!keg_installed("qmk", "1.1.8"), "unlinked keg");

        mise_util::file::create_dir_all(prefix.join("opt"))?;
        symlink(rack.join("1.1.7"), prefix.join("opt").join("qmk"))?;
        assert!(!keg_installed("qmk", "1.1.8"), "older version linked");
        assert!(keg_installed("qmk", "1.1.7"));

        std::fs::remove_file(prefix.join("opt").join("qmk"))?;
        symlink(rack.join("1.1.8"), prefix.join("opt").join("qmk"))?;
        assert!(keg_installed("qmk", "1.1.8"));
        Ok(())
    }

    /// a bottle can ship INSTALL_RECEIPT.json, or the keg-only marker, as a
    /// symlink; mise replaces the link and leaves its target alone
    #[test]
    fn test_keg_files_replace_symlinks_from_the_bottle() -> Result<()> {
        let _lock = ENV_LOCK.blocking_lock();
        let (_tmp, prefix) = canonical_tempdir()?;
        let _guard = BrewPrefixGuard::set(&prefix);
        let outside = prefix.join("outside");
        mise_util::file::write(&outside, "untouched")?;
        let keg = write_lib_keg(&prefix, "foo", "1.0")?;
        let receipt = keg.join("INSTALL_RECEIPT.json");
        let marker = keg.join(KEG_ONLY_MARKER);
        symlink(&outside, &receipt)?;
        symlink(&outside, &marker)?;

        write_keg_file(&receipt, "{}")?;
        link_keg("foo", "1.0", true)?;

        assert_eq!(mise_util::file::read_to_string(&outside)?, "untouched");
        assert!(receipt.symlink_metadata()?.is_file());
        assert_eq!(mise_util::file::read_to_string(&receipt)?, "{}");
        assert!(marker.symlink_metadata()?.is_file());

        // a link to nothing must not create its target either
        let missing = prefix.join("missing");
        mise_util::file::remove_all(&receipt)?;
        symlink(&missing, &receipt)?;
        write_keg_file(&receipt, "{}")?;
        assert!(missing.symlink_metadata().is_err());
        assert!(receipt.symlink_metadata()?.is_file());
        Ok(())
    }

    /// a shipped receipt that is a symlink is not read for the brew version
    #[test]
    fn test_bottled_by_reads_only_a_regular_receipt() -> Result<()> {
        let (_tmp, root) = canonical_tempdir()?;
        let real = root.join("real.json");
        mise_util::file::write(&real, r#"{"homebrew_version":"5.2.0"}"#)?;
        let keg = root.join("keg");
        mise_util::file::create_dir_all(&keg)?;
        symlink(&real, keg.join("INSTALL_RECEIPT.json"))?;
        assert!(!bottled_by_homebrew_at_least(&keg, (5, 1, 15)));
        mise_util::file::remove_all(keg.join("INSTALL_RECEIPT.json"))?;
        mise_util::file::copy(&real, keg.join("INSTALL_RECEIPT.json"))?;
        assert!(bottled_by_homebrew_at_least(&keg, (5, 1, 15)));
        Ok(())
    }

    /// the receipt's `changed_files` decides what relocation touches; like
    /// brew's tab, no receipt, a blank one, or a null or absent list means
    /// none, and a receipt that is not JSON is an error
    #[test]
    fn test_bottle_changed_files() -> Result<()> {
        let (_tmp, root) = canonical_tempdir()?;
        let keg = root.join("keg");
        mise_util::file::create_dir_all(&keg)?;
        let receipt = keg.join("INSTALL_RECEIPT.json");
        assert_eq!(bottle_changed_files(&keg)?, None);
        for (content, expected) in [
            ("", None),
            (" \n", None),
            ("{}", None),
            (r#"{"changed_files":null}"#, None),
            (r#"{"changed_files":[]}"#, Some(vec![])),
            (
                r#"{"homebrew_version":"5.1.15","changed_files":["share/fish/vendor_conf.d/mise-activate.fish","share/man/man1/mise.1"]}"#,
                Some(vec![
                    PathBuf::from("share/fish/vendor_conf.d/mise-activate.fish"),
                    PathBuf::from("share/man/man1/mise.1"),
                ]),
            ),
        ] {
            mise_util::file::write(&receipt, content)?;
            assert_eq!(bottle_changed_files(&keg)?, expected, "{content}");
        }
        mise_util::file::write(&receipt, "not json")?;
        assert!(bottle_changed_files(&keg).is_err());

        // a shipped link is not followed
        let real = root.join("real.json");
        mise_util::file::write(&real, r#"{"changed_files":[]}"#)?;
        mise_util::file::remove_all(&receipt)?;
        symlink(&real, &receipt)?;
        assert_eq!(bottle_changed_files(&keg)?, None);
        Ok(())
    }

    /// sparse files count at their full size against the unpack limit, and
    /// so does each hard link to one
    #[test]
    fn test_unpacked_size_counts_sparse_files_at_full_size() -> Result<()> {
        let (_tmp, root) = canonical_tempdir()?;
        let tarball = root.join("bottle.tar.gz");
        mise_util::file::write(&tarball, "x")?;
        let limit = mise_util::file::extract_limit(&tarball)?;
        let staging = root.join("staging");
        let keg = staging.join("foo").join("1.0").join("bin");
        mise_util::file::create_dir_all(&keg)?;
        let file = std::fs::File::create(keg.join("big"))?;
        file.set_len(limit)?;
        check_unpacked_size(&staging, &tarball, "foo")?;
        file.set_len(limit + 1)?;
        let err = check_unpacked_size(&staging, &tarball, "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("foo"), "{msg}");
        assert!(msg.contains("extract_max_ratio"), "{msg}");
        // copying or re-signing can write each name of a hard-linked file
        file.set_len(limit / 2 + 1)?;
        std::fs::hard_link(keg.join("big"), keg.join("big-link"))?;
        let err = check_unpacked_size(&staging, &tarball, "foo").unwrap_err();
        assert!(format!("{err:#}").contains("extract_max_ratio"), "{err:#}");
        Ok(())
    }

    /// a bottle can ship <name> or <name>/<pkg_version> as a symlink
    #[test]
    fn test_staged_keg_must_be_unpacked_as_directory() -> Result<()> {
        let (_tmp, root) = canonical_tempdir()?;
        let outside = root.join("outside");
        mise_util::file::create_dir_all(outside.join("1.0"))?;

        let staging = root.join("real");
        mise_util::file::create_dir_all(staging.join("foo/1.0"))?;
        assert!(unpacked_as_directory(&staging, &staging.join("foo/1.0")));
        assert!(!unpacked_as_directory(&staging, &staging.join("foo/2.0")));

        let staging = root.join("linked-keg");
        mise_util::file::create_dir_all(staging.join("foo"))?;
        symlink(outside.join("1.0"), staging.join("foo/1.0"))?;
        assert!(!unpacked_as_directory(&staging, &staging.join("foo/1.0")));

        let staging = root.join("linked-rack");
        mise_util::file::create_dir_all(&staging)?;
        symlink(&outside, staging.join("foo"))?;
        assert!(!unpacked_as_directory(&staging, &staging.join("foo/1.0")));
        Ok(())
    }

    /// links inside the keg and into the prefix are what real bottles ship
    #[test]
    fn test_bottle_links_inside_the_prefix_are_accepted() -> Result<()> {
        let _lock = ENV_LOCK.blocking_lock();
        let (_tmp, root) = canonical_tempdir()?;
        let prefix = root.join("prefix");
        let _guard = BrewPrefixGuard::set(&prefix);
        mise_util::file::create_dir_all(prefix.join("opt"))?;
        symlink("../Cellar/dep/2.0", prefix.join("opt/dep"))?;
        let opt_abs = prefix.join("opt/dep/lib/libdep.dylib");
        check_bottle_links(
            &prefix,
            &[
                ("lib/libfoo.dylib", "libfoo.1.dylib"),
                ("lib/libdep.dylib", "../../../../opt/dep/lib/libdep.dylib"),
                ("share/foo", "../lib"),
                ("libexec/missing", "not-there-yet"),
                ("bin/dep", opt_abs.to_str().unwrap()),
                ("INSTALL_RECEIPT.json", "lib/libfoo.1.dylib"),
            ],
        )
    }

    /// a link that leaves the prefix is refused before mise reads or
    /// writes the keg, however the path to the outside is spelled
    #[test]
    fn test_bottle_links_leaving_the_prefix_are_refused() -> Result<()> {
        let _lock = ENV_LOCK.blocking_lock();
        let (_tmp, root) = canonical_tempdir()?;
        let prefix = root.join("prefix");
        let _guard = BrewPrefixGuard::set(&prefix);
        let outside = root.join("outside");
        mise_util::file::create_dir_all(&outside)?;
        // an existing link of the prefix that leads out
        mise_util::file::create_dir_all(prefix.join("opt"))?;
        symlink(&outside, prefix.join("opt/away"))?;
        mise_util::file::create_dir_all(prefix.join("opt/real/x"))?;
        let outside_abs = outside.join("victim");
        let cases: &[&[(&str, &str)]] = &[
            &[("INSTALL_RECEIPT.json", outside_abs.to_str().unwrap())],
            &[("INSTALL_RECEIPT.json", "../../../../outside/victim")],
            &[("lib/up", "../../../../../outside")],
            // lexically keg/../outside, but `b` is the prefix itself
            &[("b", "../../.."), ("a", "b/../outside/victim")],
            &[("etc/x", "../../../../opt/away/victim")],
            &[("loop", "loop")],
            // `..` after a path that does not exist yet: once opt/later is
            // installed, the steps back can lead anywhere it points
            &[("lib/later", "../../../../opt/later/x/../../bin")],
            // steps back through a directory another formula owns, which an
            // upgrade of that formula can turn into a link
            &[("lib/dep", "../../../../opt/real/x/../../bin")],
        ];
        for links in cases {
            let err = check_bottle_links(&prefix, links).unwrap_err().to_string();
            assert!(
                err.contains("points outside the Homebrew prefix"),
                "{links:?}: {err}"
            );
        }
        Ok(())
    }

    /// the unversioned dylib alias resolves through a relative symlink chain
    /// inside the Cellar and must still be recognized as brew's
    #[test]
    fn test_upgrade_over_brew_file_links() -> Result<()> {
        let _lock = ENV_LOCK.blocking_lock();
        let (_tmp, prefix) = canonical_tempdir()?;
        let _guard = BrewPrefixGuard::set(&prefix);
        write_lib_keg(&prefix, "foo", "1.0")?;
        brew_style_link(&prefix, "foo", "1.0")?;
        write_lib_keg(&prefix, "foo", "2.0")?;

        link_keg("foo", "2.0", false)?;

        let lib_link = prefix.join("lib").join("libfoo.dylib");
        assert!(lib_link.symlink_metadata()?.is_symlink());
        assert_eq!(std::fs::read_to_string(&lib_link)?, "2.0");
        Ok(())
    }

    /// everything under a brew directory-level symlink is brew's and must
    /// relink without conflicts or modifying the old keg
    #[test]
    fn test_upgrade_over_brew_dir_symlink() -> Result<()> {
        let _lock = ENV_LOCK.blocking_lock();
        let (_tmp, prefix) = canonical_tempdir()?;
        let _guard = BrewPrefixGuard::set(&prefix);
        let old_keg = write_lib_keg(&prefix, "foo", "1.0")?;
        brew_style_link(&prefix, "foo", "1.0")?;
        write_lib_keg(&prefix, "foo", "2.0")?;

        link_keg("foo", "2.0", false)?;

        let header = prefix.join("include").join("foo").join("header.h");
        assert_eq!(std::fs::read_to_string(&header)?, "2.0");
        // a keg-internal relative symlink under the dir symlink is brew's too
        assert_eq!(
            std::fs::read_to_string(prefix.join("include").join("foo").join("alias.h"))?,
            "2.0"
        );
        // the old keg's own files survive untouched
        assert_eq!(
            std::fs::read_to_string(old_keg.join("include").join("foo").join("header.h"))?,
            "1.0"
        );
        Ok(())
    }

    /// a link into the Cellar whose target continues outside it (bottles
    /// ship symlinks to system libraries) is still brew's own link
    #[test]
    fn test_upgrade_over_link_whose_cellar_target_leaves_the_cellar() -> Result<()> {
        let _lock = ENV_LOCK.blocking_lock();
        let (_tmp, prefix) = canonical_tempdir()?;
        let _guard = BrewPrefixGuard::set(&prefix);
        for version in ["1.0", "2.0"] {
            let keg = prefix.join("Cellar").join("foo").join(version);
            mise_util::file::create_dir_all(keg.join("lib"))?;
            mise_util::file::make_symlink(
                Path::new("/usr/lib/libSystem.B.dylib"),
                &keg.join("lib").join("libsys.dylib"),
            )?;
        }
        mise_util::file::create_dir_all(prefix.join("opt"))?;
        mise_util::file::make_symlink(
            Path::new("../Cellar/foo/1.0"),
            &prefix.join("opt").join("foo"),
        )?;
        mise_util::file::create_dir_all(prefix.join("lib"))?;
        mise_util::file::make_symlink(
            Path::new("../Cellar/foo/1.0/lib/libsys.dylib"),
            &prefix.join("lib").join("libsys.dylib"),
        )?;

        link_keg("foo", "2.0", false)?;

        assert_eq!(
            std::fs::read_link(prefix.join("lib").join("libsys.dylib"))?,
            PathBuf::from("../Cellar/foo/2.0/lib/libsys.dylib")
        );
        Ok(())
    }

    /// a regular file that is NOT under a brew directory symlink is foreign
    /// and must still be reported as a conflict
    #[test]
    fn test_foreign_regular_file_still_conflicts() -> Result<()> {
        let _lock = ENV_LOCK.blocking_lock();
        let (_tmp, prefix) = canonical_tempdir()?;
        let _guard = BrewPrefixGuard::set(&prefix);
        write_lib_keg(&prefix, "foo", "2.0")?;
        mise_util::file::create_dir_all(prefix.join("include").join("foo"))?;
        mise_util::file::write(prefix.join("include").join("foo").join("header.h"), "mine")?;

        let err = link_keg("foo", "2.0", false).unwrap_err();
        assert!(err.to_string().contains("not created by mise or brew"));
        assert_eq!(
            std::fs::read_to_string(prefix.join("include").join("foo").join("header.h"))?,
            "mine"
        );
        Ok(())
    }

    /// a shared dir linked wholesale to another keg is expanded into a real
    /// directory keeping that keg's entries visible, like brew does
    #[test]
    fn test_materialize_shared_dir_owned_by_other_keg() -> Result<()> {
        let _lock = ENV_LOCK.blocking_lock();
        let (_tmp, prefix) = canonical_tempdir()?;
        let _guard = BrewPrefixGuard::set(&prefix);
        // other keg owns share/xml via a dir symlink
        let other = prefix.join("Cellar").join("other").join("1.0");
        mise_util::file::create_dir_all(other.join("share").join("xml"))?;
        mise_util::file::write(other.join("share").join("xml").join("other.dtd"), "other")?;
        mise_util::file::create_dir_all(prefix.join("share"))?;
        mise_util::file::make_symlink(
            Path::new("../Cellar/other/1.0/share/xml"),
            &prefix.join("share").join("xml"),
        )?;
        // new keg wants a file inside share/xml
        let keg = prefix.join("Cellar").join("foo").join("2.0");
        mise_util::file::create_dir_all(keg.join("share").join("xml"))?;
        mise_util::file::write(keg.join("share").join("xml").join("foo.dtd"), "foo")?;

        link_keg("foo", "2.0", false)?;

        let xml = prefix.join("share").join("xml");
        assert!(!xml.symlink_metadata()?.is_symlink());
        assert_eq!(std::fs::read_to_string(xml.join("other.dtd"))?, "other");
        assert_eq!(std::fs::read_to_string(xml.join("foo.dtd"))?, "foo");
        // the other keg must not have been polluted
        assert!(!other.join("share").join("xml").join("foo.dtd").exists());
        Ok(())
    }

    #[test]
    fn test_nested_relative_link_is_brew_owned() -> Result<()> {
        let _lock = ENV_LOCK.blocking_lock();
        let (_tmp, prefix) = canonical_tempdir()?;
        let _guard = BrewPrefixGuard::set(&prefix);
        let keg = prefix.join("Cellar/foo/1.0/lib");
        mise_util::file::create_dir_all(&keg)?;
        mise_util::file::write(keg.join("libfoo.1.dylib"), "")?;
        let lib = prefix.join("lib");
        mise_util::file::create_dir_all(&lib)?;
        mise_util::file::make_symlink(Path::new("../Cellar/foo/1.0/lib"), &lib.join("foo"))?;
        let nested = lib.join("libfoo.dylib");
        mise_util::file::make_symlink(Path::new("foo/libfoo.1.dylib"), &nested)?;

        assert!(can_overwrite(&nested));
        Ok(())
    }

    #[test]
    fn test_link_keg_maintains_homebrew_linked_record() -> Result<()> {
        let _lock = ENV_LOCK.blocking_lock();
        let (_tmp, prefix) = canonical_tempdir()?;
        let _guard = BrewPrefixGuard::set(&prefix);
        write_lib_keg(&prefix, "foo", "1.0")?;
        link_keg("foo", "1.0", false)?;
        let linked = prefix::linked_keg_record("foo");
        assert_eq!(
            std::fs::read_link(&linked)?,
            PathBuf::from("../../../Cellar/foo/1.0")
        );

        write_lib_keg(&prefix, "foo", "2.0")?;
        link_keg("foo", "2.0", false)?;
        assert_eq!(
            std::fs::read_link(&linked)?,
            PathBuf::from("../../../Cellar/foo/2.0")
        );

        let bar_keg = write_lib_keg(&prefix, "bar", "1.0")?;
        link_keg("bar", "1.0", true)?;
        assert!(prefix.join("opt/bar").is_symlink());
        assert!(prefix::linked_keg_record("bar").symlink_metadata().is_err());
        assert_eq!(linked_state("bar"), Some(("1.0".to_string(), false)));
        mise_util::file::make_symlink(
            &bar_keg.join("lib/libbar.1.dylib"),
            &prefix.join("lib/libbar.1.dylib"),
        )?;
        assert!(!repair_link_record("bar", false)?);
        assert!(prefix::linked_keg_record("bar").symlink_metadata().is_err());

        let linked = prefix::linked_keg_record("bar");
        mise_util::file::create_dir_all(linked.parent().unwrap())?;
        mise_util::file::make_symlink(Path::new("../../../Cellar/bar/1.0"), &linked)?;
        std::fs::remove_file(prefix.join("opt/bar"))?;
        assert_eq!(linked_state("bar"), Some(("1.0".to_string(), true)));
        assert!(repair_link_record("bar", false)?);
        assert_eq!(
            std::fs::read_link(prefix.join("opt/bar"))?,
            PathBuf::from("../Cellar/bar/1.0")
        );
        Ok(())
    }

    #[test]
    fn test_repairs_active_records_without_relinking_the_keg() -> Result<()> {
        let _lock = ENV_LOCK.blocking_lock();
        let (_tmp, prefix) = canonical_tempdir()?;
        let _guard = BrewPrefixGuard::set(&prefix);
        write_lib_keg(&prefix, "foo", "1.0")?;
        brew_style_link(&prefix, "foo", "1.0")?;
        let public = prefix.join("lib/libfoo.dylib");
        let public_target = std::fs::read_link(&public)?;

        assert_eq!(linked_state("foo"), Some(("1.0".to_string(), true)));
        assert!(repair_link_record("foo", false)?);
        assert_eq!(std::fs::read_link(&public)?, public_target);
        assert_eq!(
            std::fs::read_link(prefix::linked_keg_record("foo"))?,
            PathBuf::from("../../../Cellar/foo/1.0")
        );

        mise_util::file::remove_file(prefix.join("opt/foo"))?;
        assert_eq!(linked_state("foo"), Some(("1.0".to_string(), true)));
        assert!(repair_link_record("foo", false)?);
        assert_eq!(
            std::fs::read_link(prefix.join("opt/foo"))?,
            PathBuf::from("../Cellar/foo/1.0")
        );
        assert_eq!(std::fs::read_link(&public)?, public_target);
        Ok(())
    }

    #[test]
    fn test_repairs_dangling_owned_records_but_not_foreign_records() -> Result<()> {
        let _lock = ENV_LOCK.blocking_lock();
        let (_tmp, prefix) = canonical_tempdir()?;
        let _guard = BrewPrefixGuard::set(&prefix);
        write_lib_keg(&prefix, "foo", "1.0")?;
        brew_style_link(&prefix, "foo", "1.0")?;
        let linked = prefix::linked_keg_record("foo");
        mise_util::file::create_dir_all(linked.parent().unwrap())?;
        mise_util::file::make_symlink(Path::new("../../../Cellar/foo/0.9"), &linked)?;

        assert_eq!(linked_state("foo"), Some(("1.0".to_string(), true)));
        assert!(repair_link_record("foo", false)?);
        assert_eq!(
            std::fs::read_link(&linked)?,
            PathBuf::from("../../../Cellar/foo/1.0")
        );

        let opt = prefix.join("opt/foo");
        mise_util::file::make_symlink(Path::new("../Cellar/foo/0.9"), &opt)?;
        assert_eq!(linked_state("foo"), Some(("1.0".to_string(), true)));
        assert!(repair_link_record("foo", false)?);
        assert_eq!(
            std::fs::read_link(&opt)?,
            PathBuf::from("../Cellar/foo/1.0")
        );

        mise_util::file::make_symlink(Path::new("/custom/missing-foo"), &linked)?;
        assert_eq!(linked_state("foo"), Some(("1.0".to_string(), false)));
        assert!(!repair_link_record("foo", false)?);
        assert_eq!(
            std::fs::read_link(&linked)?,
            PathBuf::from("/custom/missing-foo")
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_manager_repairs_linked_record_without_repouring() -> Result<()> {
        use std::os::unix::fs::MetadataExt;

        use crate::{InstallOpts, PackageRequest, PackageState, SystemPackageManager};

        let _lock = ENV_LOCK.lock().await;
        let (_tmp, prefix) = canonical_tempdir()?;
        let _guard = BrewPrefixGuard::set(&prefix);
        let keg = write_lib_keg(&prefix, "foo", "1.0")?;
        mise_util::file::write(keg.join("INSTALL_RECEIPT.json"), "{}")?;
        brew_style_link(&prefix, "foo", "1.0")?;
        let public = prefix.join("lib/libfoo.dylib");
        let request = PackageRequest {
            name: "foo".to_string(),
            version: None,
            tap_url: None,
            desired: crate::PackageDesiredState::Present,
        };
        let keg_inode = keg.metadata()?.ino();
        let receipt_modified = keg.join("INSTALL_RECEIPT.json").metadata()?.modified()?;
        let public_inode = public.symlink_metadata()?.ino();

        let manager = super::super::BrewManager::new();
        let mismatched = PackageRequest {
            version: Some("2.0".to_string()),
            ..request.clone()
        };
        let err = manager
            .install(std::slice::from_ref(&mismatched), &InstallOpts::default())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("pin via the formula name"));
        assert!(prefix::linked_keg_record("foo").symlink_metadata().is_err());

        let status = manager.installed(std::slice::from_ref(&request)).await?;
        assert_eq!(
            status[0].state,
            PackageState::NeedsRepair {
                installed: "1.0".to_string()
            }
        );

        manager
            .install(std::slice::from_ref(&request), &InstallOpts::default())
            .await?;

        assert_eq!(keg.metadata()?.ino(), keg_inode);
        assert_eq!(
            keg.join("INSTALL_RECEIPT.json").metadata()?.modified()?,
            receipt_modified
        );
        assert_eq!(public.symlink_metadata()?.ino(), public_inode);
        assert_eq!(
            std::fs::read_link(prefix::linked_keg_record("foo"))?,
            PathBuf::from("../../../Cellar/foo/1.0")
        );
        assert_eq!(
            manager.installed(std::slice::from_ref(&request)).await?[0].state,
            PackageState::Installed {
                version: "1.0".to_string()
            }
        );
        Ok(())
    }

    #[test]
    fn test_does_not_infer_a_linked_record_without_public_links() -> Result<()> {
        let _lock = ENV_LOCK.blocking_lock();
        let (_tmp, prefix) = canonical_tempdir()?;
        let _guard = BrewPrefixGuard::set(&prefix);
        write_lib_keg(&prefix, "foo", "1.0")?;
        mise_util::file::create_dir_all(prefix.join("opt"))?;
        mise_util::file::make_symlink(Path::new("../Cellar/foo/1.0"), &prefix.join("opt/foo"))?;

        assert_eq!(linked_state("foo"), Some(("1.0".to_string(), false)));
        assert!(!repair_link_record("foo", false)?);
        assert!(prefix::linked_keg_record("foo").symlink_metadata().is_err());
        Ok(())
    }

    #[test]
    fn test_runtime_loader_does_not_make_glibc_look_linked() -> Result<()> {
        let _lock = ENV_LOCK.blocking_lock();
        let (_tmp, prefix) = canonical_tempdir()?;
        let _guard = BrewPrefixGuard::set(&prefix);
        let keg = prefix.join("Cellar/glibc/1.0");
        mise_util::file::create_dir_all(keg.join("lib"))?;
        mise_util::file::write(keg.join("lib/ld-linux-x86-64.so.2"), "")?;
        mise_util::file::create_dir_all(prefix.join("opt"))?;
        mise_util::file::make_symlink(Path::new("../Cellar/glibc/1.0"), &prefix.join("opt/glibc"))?;
        mise_util::file::create_dir_all(prefix.join("lib"))?;
        mise_util::file::make_symlink(
            &keg.join("lib/ld-linux-x86-64.so.2"),
            &prefix.join("lib/ld.so"),
        )?;

        assert_eq!(linked_state("glibc"), Some(("1.0".to_string(), false)));
        assert!(!repair_link_record("glibc", false)?);
        assert!(
            prefix::linked_keg_record("glibc")
                .symlink_metadata()
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn test_foreign_linked_record_blocks_linking_before_changes() -> Result<()> {
        let _lock = ENV_LOCK.blocking_lock();
        let (_tmp, prefix) = canonical_tempdir()?;
        let _guard = BrewPrefixGuard::set(&prefix);
        write_lib_keg(&prefix, "foo", "1.0")?;
        let linked = prefix::linked_keg_record("foo");
        mise_util::file::create_dir_all(linked.parent().unwrap())?;
        mise_util::file::write(&linked, "foreign")?;

        let err = link_keg("foo", "1.0", false).unwrap_err();

        assert!(err.to_string().contains("not created by mise or brew"));
        assert_eq!(mise_util::file::read_to_string(&linked)?, "foreign");
        assert!(prefix.join("opt/foo").symlink_metadata().is_err());
        Ok(())
    }

    #[test]
    fn test_foreign_opt_file_blocks_linking_before_changes() -> Result<()> {
        let _lock = ENV_LOCK.blocking_lock();
        let (_tmp, prefix) = canonical_tempdir()?;
        let _guard = BrewPrefixGuard::set(&prefix);
        write_lib_keg(&prefix, "foo", "1.0")?;
        let opt = prefix.join("opt/foo");
        mise_util::file::create_dir_all(opt.parent().unwrap())?;
        mise_util::file::write(&opt, "foreign")?;

        let err = link_keg("foo", "1.0", false).unwrap_err();

        assert!(err.to_string().contains("not created by mise or brew"));
        assert_eq!(mise_util::file::read_to_string(&opt)?, "foreign");
        assert!(prefix.join("lib/libfoo.dylib").symlink_metadata().is_err());
        Ok(())
    }

    #[test]
    fn test_relative_target() {
        assert_eq!(
            relative_target(
                Path::new("/opt/homebrew/Cellar/jq/1.7/bin/jq"),
                Path::new("/opt/homebrew/bin/jq"),
            ),
            PathBuf::from("../Cellar/jq/1.7/bin/jq")
        );
        assert_eq!(
            relative_target(
                Path::new("/opt/homebrew/Cellar/jq/1.7"),
                Path::new("/opt/homebrew/opt/jq"),
            ),
            PathBuf::from("../Cellar/jq/1.7")
        );
    }

    /// Create the minimal rack layout needed to test lookup independently of installation metadata.
    fn query_keg(prefix: &Path, name: &str, version: &str) -> Result<PathBuf> {
        let keg = prefix.join("Cellar").join(name).join(version);
        std::fs::create_dir_all(&keg)?;
        std::fs::create_dir_all(prefix.join("opt"))?;
        Ok(keg)
    }

    /// Require stable absolute opt output and verify that it resolves to the expected keg.
    fn assert_query_target(name: &str, opt: &Path, keg: &Path) -> Result<()> {
        let root = package_root(name)?;
        assert_eq!(root, opt);
        assert!(root.is_absolute());
        assert_eq!(root.canonicalize()?, keg.canonicalize()?);
        Ok(())
    }

    #[test]
    /// Treat version suffixes literally and qualified requests as names for the same local rack.
    fn package_root_normalizes_plain_versioned_and_qualified_names() -> Result<()> {
        let _lock = ENV_LOCK.blocking_lock();
        let (_tmp, prefix) = canonical_tempdir()?;
        let _guard = BrewPrefixGuard::set(&prefix);
        for name in ["widget", "openssl@3", "widget@latest", "widget@1.2"] {
            let keg = query_keg(&prefix, name, "opaque-active")?;
            let opt = prefix.join("opt").join(name);
            symlink(&keg, &opt)?;
            for request in [
                name.to_string(),
                format!("homebrew/core/{name}"),
                format!("owner/tap/{name}"),
                format!("another/tap/{name}"),
            ] {
                assert_query_target(&request, &opt, &keg)?;
            }
        }
        Ok(())
    }

    #[test]
    /// Validate names before touching the prefix so malformed requests receive identifier diagnostics.
    fn package_root_rejects_invalid_identifiers_before_filesystem_lookup() -> Result<()> {
        let _lock = ENV_LOCK.blocking_lock();
        let (_tmp, prefix) = canonical_tempdir()?;
        let _guard = BrewPrefixGuard::set(&prefix.join("missing-prefix"));
        for name in [
            "",
            ".",
            "..",
            "/widget",
            "../widget",
            "owner/widget",
            "a/b/c/d",
            "a//widget",
            "a/b/widget/",
            "a/./widget",
            "../b/widget",
            "a/../widget",
            "a/b/..",
            "a/b/.",
            "widget:name",
            "a:b/c/widget",
            "a/b/widget:name",
            "widget\\name",
            "a\\b/c/widget",
            " widget",
            "wid get",
            "a/ b/widget",
            "widget\n",
            "widget\r",
            "wid\tget",
            "a/b/wid\0get",
            "a/b/wid\u{7f}get",
            "wid\u{a0}get",
        ] {
            let error = format!("{:#}", package_root(name).unwrap_err());
            assert!(error.contains("brew:"), "{name:?}: {error}");
            assert!(!error.contains("missing-prefix"), "{name:?}: {error}");
        }
        Ok(())
    }

    #[test]
    /// Keep cask requests separate even when a same-named formula is installed.
    fn package_root_rejects_the_cask_namespace() -> Result<()> {
        let _lock = ENV_LOCK.blocking_lock();
        let (_tmp, prefix) = canonical_tempdir()?;
        let _guard = BrewPrefixGuard::set(&prefix);
        let keg = query_keg(&prefix, "widget", "active")?;
        symlink(keg, prefix.join("opt/widget"))?;
        let error = format!("{:#}", package_root("homebrew/cask/widget").unwrap_err());
        assert!(error.contains("cask"), "{error}");
        Ok(())
    }

    #[test]
    /// Allow minimal keg-only installations whose only active record is a relative opt symlink.
    fn package_root_accepts_relative_opt_without_receipts_or_public_links() -> Result<()> {
        let _lock = ENV_LOCK.blocking_lock();
        let (_tmp, prefix) = canonical_tempdir()?;
        let _guard = BrewPrefixGuard::set(&prefix);
        let keg = query_keg(&prefix, "widget", "active")?;
        let opt = prefix.join("opt/widget");
        symlink("../Cellar/widget/active", &opt)?;
        assert_query_target("widget", &opt, &keg)?;
        assert!(!prefix.join("bin").exists());
        assert!(!prefix.join("var/homebrew/linked/widget").exists());
        assert_eq!(std::fs::read_dir(keg)?.count(), 0);
        Ok(())
    }

    #[test]
    /// Use the active opt target instead of version ordering, leaving both keg payloads unchanged.
    fn package_root_follows_only_the_active_opaque_version_and_preserves_records() -> Result<()> {
        let _lock = ENV_LOCK.blocking_lock();
        let (_tmp, prefix) = canonical_tempdir()?;
        let _guard = BrewPrefixGuard::set(&prefix);
        let old = query_keg(&prefix, "widget", "old-channel")?;
        let new = query_keg(&prefix, "widget", "2099.12.31")?;
        let opt = prefix.join("opt/widget");
        std::fs::write(old.join("payload"), "old")?;
        std::fs::write(new.join("payload"), "new")?;
        symlink(&old, &opt)?;
        assert_query_target("widget", &opt, &old)?;
        assert_eq!(std::fs::read_link(&opt)?, old);
        std::fs::remove_file(&opt)?;
        symlink(&new, &opt)?;
        assert_query_target("widget", &opt, &new)?;
        assert_eq!(std::fs::read_link(&opt)?, new);
        assert_eq!(std::fs::read_to_string(old.join("payload"))?, "old");
        assert_eq!(std::fs::read_to_string(new.join("payload"))?, "new");
        Ok(())
    }

    #[test]
    /// Return the user-facing prefix spelling while validating its canonical filesystem target.
    fn package_root_preserves_symlinked_prefix_and_spaces() -> Result<()> {
        let _lock = ENV_LOCK.blocking_lock();
        let (_tmp, base) = canonical_tempdir()?;
        let prefix = base.join("prefix with spaces");
        let alias = base.join("prefix alias");
        let keg = query_keg(&prefix, "widget", "active")?;
        symlink(&prefix, &alias)?;
        symlink(&keg, prefix.join("opt/widget"))?;
        let _guard = BrewPrefixGuard::set(&alias);
        assert_query_target("widget", &alias.join("opt/widget"), &keg)
    }

    #[test]
    /// Anchor relative prefix settings to the current directory before returning a usable path.
    fn package_root_makes_relative_prefix_absolute() -> Result<()> {
        let _lock = ENV_LOCK.blocking_lock();
        let cwd = std::env::current_dir()?;
        let tmp = tempfile::tempdir_in(&cwd)?;
        let relative = tmp.path().strip_prefix(&cwd)?;
        let _guard = BrewPrefixGuard::set(relative);
        let keg = query_keg(tmp.path(), "widget", "active")?;
        symlink("../Cellar/widget/active", tmp.path().join("opt/widget"))?;
        assert_query_target("widget", &cwd.join(relative).join("opt/widget"), &keg)
    }

    #[test]
    /// Require an active opt record rather than inferring one from Cellar or linked-keg entries.
    fn package_root_requires_opt_even_with_cellar_or_linked_keg() -> Result<()> {
        let _lock = ENV_LOCK.blocking_lock();
        let (_tmp, base) = canonical_tempdir()?;
        for state in [
            "missing-prefix",
            "empty-prefix",
            "cellar-only",
            "linked-only",
        ] {
            let prefix = base.join(state);
            let _guard = BrewPrefixGuard::set(&prefix);
            if state != "missing-prefix" {
                std::fs::create_dir_all(&prefix)?;
            }
            if matches!(state, "cellar-only" | "linked-only") {
                let keg = query_keg(&prefix, "widget", "active")?;
                if state == "linked-only" {
                    std::fs::create_dir_all(prefix.join("var/homebrew/linked"))?;
                    symlink(keg, prefix.join("var/homebrew/linked/widget"))?;
                }
            }
            let error = format!("{:#}", package_root("widget").unwrap_err());
            assert!(error.contains("widget"), "{state}: {error}");
            assert!(
                error.contains(&prefix.display().to_string()),
                "{state}: {error}"
            );
            assert!(error.contains("apply brew:widget"), "{state}: {error}");
            assert!(!prefix.join("opt/widget").exists());
        }
        Ok(())
    }

    #[test]
    /// Report a missing target with installation guidance while preserving the link for inspection.
    fn package_root_rejects_dangling_opt_without_repairing_it() -> Result<()> {
        let _lock = ENV_LOCK.blocking_lock();
        let (_tmp, prefix) = canonical_tempdir()?;
        let _guard = BrewPrefixGuard::set(&prefix);
        std::fs::create_dir_all(prefix.join("opt"))?;
        let opt = prefix.join("opt/widget");
        let target = Path::new("../Cellar/widget/missing");
        symlink(target, &opt)?;
        let error = format!("{:#}", package_root("widget").unwrap_err());
        assert!(error.contains(&opt.display().to_string()), "{error}");
        assert!(error.contains("apply brew:widget"), "{error}");
        assert_eq!(std::fs::read_link(opt)?, target);
        Ok(())
    }

    #[test]
    /// Require opt symlinks and preserve invalid entries for explicit user repair.
    fn package_root_rejects_regular_directory_and_file_opt_records() -> Result<()> {
        let _lock = ENV_LOCK.blocking_lock();
        let (_tmp, base) = canonical_tempdir()?;
        for directory in [true, false] {
            let prefix = base.join(directory.to_string());
            let _guard = BrewPrefixGuard::set(&prefix);
            query_keg(&prefix, "widget", "active")?;
            let opt = prefix.join("opt/widget");
            if directory {
                std::fs::create_dir(&opt)?;
            } else {
                std::fs::write(&opt, "untouched")?;
            }
            let error = format!("{:#}", package_root("widget").unwrap_err());
            assert!(error.contains(&opt.display().to_string()), "{error}");
            assert!(!opt.symlink_metadata()?.is_symlink());
            if !directory {
                assert_eq!(std::fs::read_to_string(opt)?, "untouched");
            }
        }
        Ok(())
    }

    #[test]
    /// Accept only a direct keg directory in the requested rack, preserving rejected link targets.
    fn package_root_rejects_foreign_nested_rack_and_file_targets() -> Result<()> {
        let _lock = ENV_LOCK.blocking_lock();
        let (_tmp, prefix) = canonical_tempdir()?;
        let _guard = BrewPrefixGuard::set(&prefix);
        let keg = query_keg(&prefix, "widget", "active")?;
        let foreign = query_keg(&prefix, "foreign", "active")?;
        std::fs::create_dir(keg.join("nested"))?;
        let file = prefix.join("Cellar/widget/file");
        std::fs::write(&file, "untouched")?;
        let opt = prefix.join("opt/widget");
        for target in [
            foreign,
            keg.join("nested"),
            prefix.join("Cellar/widget"),
            file,
        ] {
            symlink(&target, &opt)?;
            let error = format!("{:#}", package_root("widget").unwrap_err());
            assert!(error.contains(&opt.display().to_string()), "{error}");
            assert_eq!(std::fs::read_link(&opt)?, target);
            std::fs::remove_file(&opt)?;
        }
        Ok(())
    }

    #[test]
    /// Validate the final canonical target rather than rejecting a legitimate intermediary symlink.
    fn package_root_accepts_outside_intermediary_resolving_to_its_keg() -> Result<()> {
        let _lock = ENV_LOCK.blocking_lock();
        let (_tmp, prefix) = canonical_tempdir()?;
        let _guard = BrewPrefixGuard::set(&prefix);
        let keg = query_keg(&prefix, "widget", "active")?;
        let intermediary = prefix.join("intermediary");
        symlink(&keg, &intermediary)?;
        let opt = prefix.join("opt/widget");
        symlink(intermediary, &opt)?;
        assert_query_target("widget", &opt, &keg)
    }

    #[test]
    /// Resolve symlinks before parent traversal so lexical normalization cannot disguise a foreign keg.
    fn package_root_uses_filesystem_dotdot_semantics_to_reject_foreign_target() -> Result<()> {
        let _lock = ENV_LOCK.blocking_lock();
        let (_tmp, prefix) = canonical_tempdir()?;
        let _guard = BrewPrefixGuard::set(&prefix);
        let keg = query_keg(&prefix, "widget", "active")?;
        let outside = prefix.join("outside");
        std::fs::create_dir_all(outside.join("child"))?;
        std::fs::create_dir(outside.join("active"))?;
        symlink(outside.join("child"), prefix.join("Cellar/widget/jump"))?;
        let opt = prefix.join("opt/widget");
        symlink("../Cellar/widget/jump/../active", &opt)?;
        assert_ne!(opt.canonicalize()?, keg);
        assert!(package_root("widget").is_err());
        Ok(())
    }

    #[test]
    /// Accept a valid keg reached through symlinks and parent traversal under filesystem semantics.
    fn package_root_uses_filesystem_dotdot_semantics_to_accept_local_target() -> Result<()> {
        let _lock = ENV_LOCK.blocking_lock();
        let (_tmp, prefix) = canonical_tempdir()?;
        let _guard = BrewPrefixGuard::set(&prefix);
        let keg = query_keg(&prefix, "widget", "active")?;
        std::fs::create_dir(prefix.join("outside"))?;
        std::fs::create_dir(prefix.join("Cellar/widget/child"))?;
        symlink(
            prefix.join("Cellar/widget/child"),
            prefix.join("outside/jump"),
        )?;
        let opt = prefix.join("opt/widget");
        symlink("../outside/jump/../active", &opt)?;
        assert_query_target("widget", &opt, &keg)
    }

    #[test]
    /// Preserve the OS loop error and failing opt path for filesystem diagnosis.
    fn package_root_preserves_symlink_loop_io_error_and_path() -> Result<()> {
        let _lock = ENV_LOCK.blocking_lock();
        let (_tmp, prefix) = canonical_tempdir()?;
        let _guard = BrewPrefixGuard::set(&prefix);
        query_keg(&prefix, "widget", "active")?;
        let opt = prefix.join("opt/widget");
        symlink("widget", &opt)?;
        let expected = opt.canonicalize().unwrap_err();
        let error = package_root("widget").unwrap_err();
        assert!(format!("{error:#}").contains(&opt.display().to_string()));
        let io = error
            .chain()
            .find_map(|cause| cause.downcast_ref::<std::io::Error>());
        assert_eq!(
            io.expect("retain underlying filesystem error")
                .raw_os_error(),
            expected.raw_os_error()
        );
        assert_eq!(std::fs::read_link(opt)?, Path::new("widget"));
        Ok(())
    }

    #[test]
    /// Retain permission diagnostics on non-root hosts and restore fixture access for cleanup.
    fn package_root_preserves_permission_denial_and_path() -> Result<()> {
        if nix::unistd::geteuid().is_root() {
            return Ok(());
        }
        let _lock = ENV_LOCK.blocking_lock();
        let (_tmp, prefix) = canonical_tempdir()?;
        let _guard = BrewPrefixGuard::set(&prefix);
        let keg = query_keg(&prefix, "widget", "active")?;
        let opt = prefix.join("opt/widget");
        symlink(&keg, &opt)?;
        let rack = prefix.join("Cellar/widget");
        let permissions = rack.metadata()?.permissions();
        std::fs::set_permissions(&rack, std::fs::Permissions::from_mode(0o0))?;
        let result = package_root("widget");
        std::fs::set_permissions(&rack, permissions)?;
        let error = result.unwrap_err();
        assert!(format!("{error:#}").contains(&opt.display().to_string()));
        let io = error
            .chain()
            .find_map(|cause| cause.downcast_ref::<std::io::Error>());
        assert_eq!(
            io.expect("retain underlying filesystem error").kind(),
            std::io::ErrorKind::PermissionDenied
        );
        Ok(())
    }
}
