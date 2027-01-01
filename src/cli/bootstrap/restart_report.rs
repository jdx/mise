//! A pull owns a private directory for its child's restart result. The
//! machine-wide last-applied record can be replaced by another bootstrap.

use std::collections::BTreeSet;
use std::fs::File;
use std::path::Path;
use std::sync::{LazyLock, Mutex};

use jdx_err::Result;

pub(super) const DIR: &str = "__MISE_BOOTSTRAP_RESTART_DIR";
const FILE: &str = "restarts.json";

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct Report {
    pending: BTreeSet<String>,
    unchecked: BTreeSet<String>,
}

static REPORT: LazyLock<Mutex<Report>> = LazyLock::new(Default::default);

fn id(identity: &str) -> String {
    blake3::hash(identity.as_bytes()).to_hex().to_string()
}

pub(super) fn pending(identity: &str) {
    REPORT.lock().unwrap().pending.insert(id(identity));
}

pub(super) fn unchecked(identity: &str) {
    REPORT.lock().unwrap().unchecked.insert(id(identity));
}

/// Reserve the result before any hook or task can start another bootstrap
/// with the same environment. Self-update hands off before this point.
pub(super) fn claim() -> Result<Option<File>> {
    let Some(dir) = std::env::var_os(DIR) else {
        return Ok(None);
    };
    if crate::system::bootstrap_user::running_as_user()
        || crate::system::last_applied::run_id_from_env().is_none()
    {
        return Ok(None);
    }
    match File::create_new(Path::new(&dir).join(FILE)) {
        Ok(file) => Ok(Some(file)),
        // A hook can outlive pull and inherit a directory already removed.
        // The owning pull checks its directory again when reading the result.
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::NotFound
            ) =>
        {
            Ok(None)
        }
        Err(err) => Err(err.into()),
    }
}

pub(super) fn finish(result: Option<File>) -> Result<()> {
    let report = std::mem::take(&mut *REPORT.lock().unwrap());
    if crate::system::bootstrap_user::running_as_user() {
        // Only a status crosses from an account to root, never a file.
        if !report.pending.is_empty() {
            return Err(crate::request_exit(super::as_user::RESTART_PENDING));
        }
        if !report.unchecked.is_empty() {
            return Err(crate::request_exit(super::as_user::RESTART_UNCHECKED));
        }
    } else if let Some(file) = result {
        serde_json::to_writer(file, &report)?;
    }
    Ok(())
}

impl Report {
    pub(super) fn read(dir: &Path) -> Result<Option<Self>> {
        match File::open(dir.join(FILE)) {
            Ok(file) => Ok(Some(serde_json::from_reader(file)?)),
            // A pinned executable can predate restart reporting.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound && dir.is_dir() => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    pub(super) fn pending_after(mut self, previous: &[String]) -> Vec<String> {
        // An unavailable user manager says nothing about previously held
        // restarts. Don't start retrying every service on a headless host.
        self.pending.extend(
            previous
                .iter()
                .filter(|id| self.unchecked.contains(*id))
                .cloned(),
        );
        self.pending.into_iter().collect()
    }
}
