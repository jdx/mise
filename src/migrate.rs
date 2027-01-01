use std::path::Path;

use crate::dirs::*;
use crate::file;
use jdx_err::Result;

pub async fn run() {
    tokio::join!(task(migrate_trusted_configs), task(migrate_tracked_configs));
}

async fn task(job: impl FnOnce() -> Result<()> + Send + 'static) {
    if let Err(err) = job() {
        safe_eprintln!("[WARN] migrate: {err}");
    }
}

fn migrate_tracked_configs() -> Result<()> {
    move_dirs(&DATA.join("tracked_config_files"), &TRACKED_CONFIGS)?;
    move_dirs(&DATA.join("tracked-config-files"), &TRACKED_CONFIGS)?;
    Ok(())
}

fn migrate_trusted_configs() -> Result<()> {
    move_dirs(&CACHE.join("trusted-configs"), &TRUSTED_CONFIGS)?;
    move_dirs(&CONFIG.join("trusted-configs"), &TRUSTED_CONFIGS)?;
    move_dirs(&DATA.join("trusted-configs"), &TRUSTED_CONFIGS)?;
    Ok(())
}

// Guards `remove_legacy_rack_locks` in
// crates/mise-system-packages/src/brew/pour.rs, which deletes the
// `.mise-staging.lock` files that mise 2026.11.6 and earlier left in Cellar
// racks. That crate's version is not mise's, so the guard lives here. Remove
// both, and every other remove_by! with this id.
remove_by!("2027.11.0", "legacy-brew-rack-locks");

// Guards the bare-name fallback in `keep_receipt_dependencies` in
// crates/mise-system-packages/src/brew/maintenance.rs, which reads the tap
// formula names that mise 2026.11.10 and earlier wrote into install receipts
// as short names. That crate's version is not mise's, so the guard lives here.
// Remove both, and every other remove_by! with this id.
remove_by!("2027.11.0", "legacy-brew-receipt-tap-names");

// Guards `may_be_saved_as` in crates/mise-system/src/history/sync/origin.rs, which
// matches a setup repository that mise 2026.12.15 and earlier saved as a
// relative path. That crate's version is not mise's, so the guard lives here.
// Remove both, and every other remove_by! with this id.
remove_by!("2027.12.0", "relative-origin-path");

fn move_dirs(from: &Path, to: &Path) -> Result<bool> {
    if from.exists() && !to.exists() {
        safe_eprintln!(
            "migrating {} to {}",
            file::display_path(from),
            file::display_path(to)
        );
        file::create_dir_all(to.parent().unwrap())?;
        file::rename(from, to)?;
        Ok(true)
    } else {
        Ok(false)
    }
}
