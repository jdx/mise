//! Shared lock inspection for host-visible flake shell input slots.
//! Kept under `roots` (`#[cfg(nix_platform)]`) so `mise implode` refuses to
//! remove a Nix root while a command still holds a slot, even in a build
//! compiled without the `nix` feature.
use std::fs::File;
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

pub(crate) const SLOTS: &str = "runtime/l";

/// Lock every slot under the Nix root `root` exclusively, for removing the
/// root, and keep them locked until the returned locks are dropped. A slot
/// that a command, or a command it started, still holds is an error: its
/// inputs must stay in place for as long as that command runs.
pub(crate) fn lock_all(root: &Path) -> jdx_err::Result<Vec<File>> {
    let dir = root.join(SLOTS);
    let numbers = match slots(&dir) {
        Ok(numbers) => numbers,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.into()),
    };
    let mut locks = Vec::new();
    for n in numbers {
        let name = format!("{n:02}");
        let inputs = dir.join(&name);
        let lock_path = dir.join(format!("{name}.lock"));
        let lock = open_lock(&lock_path)?;
        jdx_err::ensure!(
            lock.try_lock().is_ok(),
            "a command started with a flake shell still uses {}. Stop it, then retry",
            inputs.display()
        );
        locks.push(lock);
    }
    Ok(locks)
}

/// The slots that exist, in order.
pub(crate) fn slots(dir: &Path) -> io::Result<Vec<usize>> {
    let mut found = Vec::new();
    for entry in dir.read_dir()? {
        let name = entry?.file_name();
        if let Some(n) = name
            .to_str()
            .and_then(|name| name.strip_suffix(".lock"))
            .filter(|n| n.len() == 2)
            .and_then(|n| n.parse::<usize>().ok())
        {
            found.push(n);
        }
    }
    found.sort_unstable();
    Ok(found)
}

/// Open or create a private lock file, refusing links and shared files.
pub(crate) fn open_lock(path: &Path) -> io::Result<File> {
    let lock = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)?;
    let meta = lock.metadata()?;
    if !(meta.is_file()
        && meta.nlink() == 1
        && meta.mode() & 0o077 == 0
        && meta.uid() == nix::unistd::geteuid().as_raw())
    {
        return Err(io::Error::other(format!(
            "invalid flake shell inputs lock {}",
            path.display()
        )));
    }
    Ok(lock)
}
