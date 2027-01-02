//! A pull owns a private directory for its child's restart result. The
//! machine-wide last-applied record can be replaced by another bootstrap.

use std::collections::BTreeSet;
use std::fs::File;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};

use jdx_err::Result;

pub(super) const DIR: &str = "__MISE_BOOTSTRAP_RESTART_DIR";
const FILE: &str = "restarts.json";

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct Report {
    pending: BTreeSet<String>,
    unchecked: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    unavailable: BTreeSet<String>,
}

/// Whether a pull reads what this run reports.
static CLAIMED: AtomicBool = AtomicBool::new(false);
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
    if !crate::system::bootstrap_user::running_as_user()
        && crate::system::last_applied::run_id_from_env().is_none()
    {
        return Ok(None);
    }
    match File::create_new(Path::new(&dir).join(FILE)) {
        Ok(file) => {
            CLAIMED.store(true, Ordering::Relaxed);
            Ok(Some(file))
        }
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

/// What to tell the person who ran this bootstrap when it left services
/// waiting on a host in pull mode, unless it was a pull that ran it. Pull
/// retries only what its own runs skip: this run may have applied another
/// commit, other environments or files that are in no commit, which applying
/// pull's commit again could undo.
pub(super) fn not_retried_by_pull() -> Option<&'static str> {
    (!CLAIMED.load(Ordering::Relaxed) && pull_installed()).then_some(
        "pull mode on this host does not retry what this run left waiting; \
         run this bootstrap again once the services can restart",
    )
}

/// Whether this host is in pull mode, as far as this account can see.
fn pull_installed() -> bool {
    use crate::system::pull;
    // every user can see the service, whatever `--dir` it was installed with
    #[cfg(unix)]
    if !pull::installed_service_files().is_empty() {
        return true;
    }
    // only administrators can look into the directory on Windows, so a pin
    // that cannot be checked is one
    pull::Paths::new(pull::default_dir())
        .pin()
        .try_exists()
        .unwrap_or(true)
}

pub(super) fn finish(result: Option<File>) -> Result<()> {
    let report = std::mem::take(&mut *REPORT.lock().unwrap());
    if let Some(file) = result {
        serde_json::to_writer(file, &report)?;
    }
    Ok(())
}

pub(super) fn unavailable(account_part: &str) {
    REPORT.lock().unwrap().unavailable.insert(id(account_part));
}

/// Only read the anonymous file root created, never a path supplied by the
/// account. Bound the input and namespace every ID, so a child cannot claim
/// another account's or a system service's restart.
pub(super) fn receive(account_part: &str, mut file: File) -> Result<()> {
    use std::io::{Read, Seek};
    file.rewind()?;
    let child: Report = serde_json::from_reader(file.take(1024 * 1024))?;
    let mut report = REPORT.lock().unwrap();
    report.merge(account_part, child);
    Ok(())
}

impl Report {
    fn merge(&mut self, account_part: &str, child: Self) {
        let prefix = id(account_part);
        let scope = |key: String| format!("{prefix}:{}", id(&key));
        self.pending.extend(child.pending.into_iter().map(scope));
        self.unchecked
            .extend(child.unchecked.into_iter().map(scope));
    }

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
                .filter(|id| {
                    self.unchecked.contains(*id)
                        || id
                            .split_once(':')
                            .is_some_and(|(part, _)| self.unavailable.contains(part))
                })
                .cloned(),
        );
        self.pending.into_iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unchecked_neighbor_does_not_keep_a_completed_restart_pending() {
        let mut first = Report::default();
        let mut busy = Report::default();
        busy.pending.insert(id("worker"));
        first.merge("user ops: services", busy);
        let previous = first.pending_after(&[]);
        assert_eq!(previous.len(), 1);

        let mut offline = Report::default();
        offline.unavailable.insert(id("user ops: services"));
        assert_eq!(offline.pending_after(&previous), previous);

        let mut next = Report::default();
        let mut partial = Report::default();
        partial.unchecked.insert(id("other"));
        next.merge("user ops: services", partial);
        assert!(next.pending_after(&previous).is_empty());
    }
}
