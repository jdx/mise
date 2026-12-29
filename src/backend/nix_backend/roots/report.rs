//! What `mise doctor` says about the Nix store. It only looks: it creates
//! nothing and waits for no lock, so all of it can change a moment later.
use super::{ID_LEN, collection::can_clean_up, prefer_data_path, private, select_root, short_root};
use crate::dirs;
use jdx_err::{Result, ensure};
use nix::unistd::{AccessFlags, access};
use rustix::fs::statvfs;
use serde::Serialize;
use std::fs;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

/// Less than this fails many installs, and a full disk is hard to tell from
/// other problems later.
const LOW_SPACE: u64 = 1 << 30;

/// The longest root that every package fits below, see `max_prefix_bytes`.
/// mise only knows the exact limit once it has resolved a package.
const ALWAYS_FITS: usize = "/nix/store/".len() + 32 - super::PREFIX_LEN - 1;

/// What the config needs a store for.
#[derive(Debug, Clone, Copy)]
pub struct Uses {
    pub tools: bool,
    /// Flakes and `nix:` packages.
    pub flakes: bool,
}

#[derive(Debug, Serialize)]
pub struct StoreReport {
    path: PathBuf,
    /// False until the first install or flake command creates it.
    exists: bool,
    usable: bool,
    problem: Option<String>,
    file_system: Option<String>,
    free_bytes: Option<u64>,
    /// Installed versions of `nix:` tools, from any project.
    tools: usize,
    /// Whether mise removes unused packages from it.
    cleanup: bool,
    /// mise never does that in this store, on any file system.
    #[serde(skip)]
    uncollected: bool,
}

/// The folders that hold, or will hold, what `uses` needs.
pub fn report(uses: Uses) -> Vec<StoreReport> {
    let mut stores = Vec::new();
    let custom = std::env::var_os("MISE_NIX_ROOT");
    if let Some(root) = &custom {
        let (path, problem) = match select_root(None, true) {
            Ok(path) => (path, None),
            Err(err) => (PathBuf::from(root), Some(err)),
        };
        stores.push(inspect(path, problem, true));
    } else {
        let data = dirs::DATA
            .canonicalize()
            .unwrap_or_else(|_| crate::file::desymlink_path(&dirs::DATA));
        let own = data.join("nix");
        // A link leads to the short root. Anything else that is not a folder is
        // in the way.
        let own_exists = own
            .symlink_metadata()
            .is_ok_and(|entry| !entry.is_symlink());
        let own_fits = if own_exists {
            prefer_data_path(&data, ALWAYS_FITS)
        } else {
            !own.is_symlink()
                && super::planned_data_root(&dirs::DATA, ALWAYS_FITS)
                    .is_ok_and(|root| root.is_some())
        };
        let own_needed = uses.tools && own_fits;
        if own_exists || own_needed {
            let problem = super::check_cleanup_paths(&own).and_then(|()| {
                // Otherwise `own_fits` has checked the place.
                if own_exists {
                    super::validate_root(&own)?;
                    super::check_existing(&own, &data, false)?;
                }
                Ok(())
            });
            let store = inspect(own, problem.err(), false);
            stores.extend((own_needed || store.tools > 0).then_some(store));
        }
        match short_root() {
            Ok(short) => {
                let needed = uses.flakes || (uses.tools && !own_fits);
                let store = inspect(short, select_root(None, true).err(), false);
                stores.extend((needed || store.tools > 0).then_some(store));
            }
            Err(err) => debug!("cannot find the home directory for the Nix store: {err}"),
        }
    }
    if uses.flakes && crate::config::Settings::get().nix.system_store {
        stores.push(inspect(
            jdix_store::system::STORE.into(),
            system_store_problem().err(),
            true,
        ));
    }
    stores
}

fn system_store_problem() -> Result<()> {
    super::super::flake::system_store()?;
    ensure!(
        !super::super::flake::system_store_closed()?,
        "an unfinished teardown closed it. Run `mise nix store setup` to reopen it"
    );
    Ok(())
}

/// `uncollected`: mise never cleans up this store, on any file system.
fn inspect(path: PathBuf, problem: Option<jdx_err::Report>, uncollected: bool) -> StoreReport {
    let exists = path.is_dir();
    // What it would be created in tells the same about the disk.
    let place = path.ancestors().find(|p| p.is_dir()).unwrap_or(&path);
    let volume = statvfs(place).ok();
    let problem = problem
        .map(|err| format!("{err:#}"))
        .or_else(|| unusable(place));
    StoreReport {
        exists,
        usable: problem.is_none(),
        problem,
        file_system: file_system(place),
        free_bytes: volume.map(|v| v.f_bavail.saturating_mul(v.f_frsize)),
        tools: tools(&path),
        cleanup: !uncollected
            && nix::sys::statfs::statfs(place).map_or(true, |volume| can_clean_up(&volume)),
        uncollected,
        path,
    }
}

/// Why nothing can be added to `place`, or programs in it cannot run.
fn unusable(place: &Path) -> Option<String> {
    if let Err(err) = access(place, AccessFlags::W_OK | AccessFlags::X_OK) {
        return Some(format!(
            "cannot write to {}: {}",
            place.display(),
            err.desc()
        ));
    }
    #[cfg(target_os = "linux")]
    let noexec =
        statvfs(place).is_ok_and(|v| v.f_flag.contains(rustix::fs::StatVfsMountFlags::NOEXEC));
    #[cfg(target_os = "macos")]
    let noexec =
        rustix::fs::statfs(place).is_ok_and(|v| v.f_flags & (nix::libc::MNT_NOEXEC as u32) != 0);
    if noexec {
        return Some(format!(
            "{} is mounted with `noexec`, so programs in it cannot run",
            place.display()
        ));
    }
    None
}

#[cfg(target_os = "linux")]
fn file_system(place: &Path) -> Option<String> {
    let place = place.canonicalize().ok()?;
    let mounts = fs::read("/proc/self/mountinfo").ok()?;
    crate::linux_mounts::visible(&mounts)
        .into_iter()
        .filter(|mount| place.starts_with(&mount.mount_point))
        .max_by_key(|mount| mount.mount_point.as_os_str().len())
        .map(|mount| mount.fstype.to_string_lossy().into_owned())
}

#[cfg(target_os = "macos")]
fn file_system(place: &Path) -> Option<String> {
    let volume = nix::sys::statfs::statfs(place).ok()?;
    Some(volume.filesystem_type_name().to_string())
}

/// Each installed version has a prefix in the root, whose `.owner` names the
/// install folder that links back to it. An unfinished removal leaves one
/// without the other, and an unfinished install has no `bin` yet.
fn tools(root: &Path) -> usize {
    let Ok(entries) = root.read_dir() else {
        return 0;
    };
    entries
        .flatten()
        .filter(|entry| entry.file_name().len() == ID_LEN)
        .map(|entry| entry.path())
        .filter(|prefix| {
            private(prefix).is_ok()
                && fs::read(prefix.join(".owner")).is_ok_and(|owner| {
                    let slot = PathBuf::from(std::ffi::OsString::from_vec(owner));
                    slot.join("bin").is_dir()
                        && fs::read_link(slot.join(".mise-nix")).is_ok_and(|link| link == *prefix)
                })
        })
        .count()
}

impl StoreReport {
    /// The line for this store in `mise doctor`.
    pub fn line(&self) -> String {
        let mut facts = vec![match self.tools {
            1 => "1 installed tool version".to_string(),
            n => format!("{n} installed tool versions"),
        }];
        if !self.usable {
            facts.insert(0, "not usable".into());
        } else if !self.exists {
            facts = vec!["not created yet".into()];
        }
        let on = self.file_system.as_deref().unwrap_or("its file system");
        if let Some(free) = self.free_bytes {
            facts.push(format!("{} free on {on}", size(free)));
        }
        if !self.cleanup && !self.uncollected {
            facts.push("no cleanup of unused packages on this file system".into());
        }
        format!("{}: {}", self.path.display(), facts.join(", "))
    }

    /// What the user should do something about.
    pub fn warning(&self) -> Option<String> {
        let path = self.path.display();
        if let Some(problem) = &self.problem {
            return Some(format!("mise cannot use the Nix store {path}: {problem}"));
        }
        let free = self.free_bytes.filter(|free| *free < LOW_SPACE)?;
        Some(format!(
            "the disk of the Nix store {path} has only {} free, so installs can fail",
            size(free)
        ))
    }
}

fn size(bytes: u64) -> String {
    bytesize::ByteSize::b(bytes).display().iec().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(free: u64) -> StoreReport {
        StoreReport {
            path: "/s".into(),
            exists: true,
            usable: true,
            problem: None,
            file_system: Some("ext4".into()),
            free_bytes: Some(free),
            tools: 2,
            cleanup: true,
            uncollected: false,
        }
    }

    #[test]
    fn a_store_says_what_it_holds_and_what_is_wrong() {
        let mut report = store(3 << 30);
        assert_eq!(
            report.line(),
            "/s: 2 installed tool versions, 3.0 GiB free on ext4"
        );
        assert_eq!(report.warning(), None);
        report.tools = 0;
        report.exists = false;
        assert_eq!(report.line(), "/s: not created yet, 3.0 GiB free on ext4");
        report.exists = true;
        report.usable = false;
        report.problem = Some("why".into());
        assert_eq!(
            report.warning().unwrap(),
            "mise cannot use the Nix store /s: why"
        );
        assert!(report.line().starts_with("/s: not usable, 0 installed"));
        report.cleanup = false;
        assert!(report.line().contains("no cleanup"));
        report.uncollected = true;
        assert!(!report.line().contains("no cleanup"));
        assert!(store(5 << 20).warning().unwrap().contains("only 5.0 MiB"));
    }

    #[test]
    fn only_prefixes_that_an_install_links_to_count() -> Result<()> {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let prefix = |name: &str, linked: bool, finished: bool| -> Result<()> {
            let prefix = root.join(name);
            let slot = root.join(format!("slot-{name}"));
            fs::create_dir_all(&slot)?;
            if finished {
                fs::create_dir(slot.join("bin"))?;
            }
            fs::create_dir(&prefix)?;
            fs::set_permissions(&prefix, fs::Permissions::from_mode(0o700))?;
            fs::write(prefix.join(".owner"), slot.to_str().unwrap())?;
            if linked {
                symlink(&prefix, slot.join(".mise-nix"))?;
            }
            Ok(())
        };
        prefix("ab", true, true)?;
        prefix("cd", false, true)?;
        prefix("ef", true, false)?;
        fs::create_dir(root.join("store"))?;
        assert_eq!(tools(&root), 1);
        assert_eq!(tools(&root.join("none")), 0);
        Ok(())
    }
}
