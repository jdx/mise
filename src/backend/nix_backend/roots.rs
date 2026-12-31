// Without `nix`, only the store safety checks in `removal` are used.
#![cfg_attr(not(nix_store), allow(dead_code))]
use crate::dirs;
use jdx_err::{Result, WrapErr, ensure};
use std::fs::{self, File};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};

fn open_directory(path: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW)
        .open(path)
}

fn short_root() -> io::Result<PathBuf> {
    Ok(dirs::HOME.canonicalize()?.join(".mpkg"))
}

pub(crate) fn private(path: &Path) -> Result<()> {
    let meta = path.symlink_metadata()?;
    ensure!(
        meta.is_dir() && meta.uid() == nix::unistd::geteuid().as_raw() && meta.mode() & 0o077 == 0,
        "expected a private directory owned by the current user at {}",
        path.display()
    );
    Ok(())
}

// ELF paths have a fixed byte budget. Keep the short prefix separate from
// the version slot and shared store, even with a long MISE_DATA_DIR.
// Two random bytes for the private directory plus "/r" for the
// relocation target. Its sibling ownership marker survives partial cleanup.
pub(super) const ID_LEN: usize = 2;
const PREFIX_LEN: usize = ID_LEN + "/r".len();

// An existing private directory is not by itself evidence that mise owns it.
// Bind the default root to the data directory so a second mise installation
// cannot delete the first one's store on implode.
pub(in crate::backend::nix_backend) fn owned_by_mise(root: &Path, data: &Path) -> bool {
    // A previous implode may have removed the data directory first.
    let data = match data.canonicalize() {
        Ok(path) => path,
        Err(e) if e.kind() == io::ErrorKind::NotFound => crate::file::desymlink_path(data),
        Err(_) => return false,
    };
    let marker = root.join(".mise-data");
    private(root).is_ok()
        && marker
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.len() == data.as_os_str().len() as u64)
        && fs::read(marker).is_ok_and(|bytes| bytes == data.as_os_str().as_bytes())
}

/// What to do about `root`, which [owned_by_mise] refuses. `rm -rf` on mise's data deletes the
/// marker but not the read-only packages. mise can't tell that apart from somebody's own
/// folder, so it never deletes or reuses such a folder itself.
fn leftover_hint(root: &Path, data: &Path) -> Option<String> {
    let marker = root.join(".mise-data").symlink_metadata();
    if !marker.is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
        return None;
    }
    // The data can be in it by way of a link. Without an answer there is no command.
    if data.starts_with(root)
        || data
            .canonicalize()
            .ok()?
            .starts_with(root.canonicalize().ok()?)
    {
        return None;
    }
    let path = shell_words::quote(root.to_str()?);
    Some(format!(
        "If it is what is left of mise data that you deleted, remove it with \
         `chmod -R u+w {path} && rm -rf {path}`"
    ))
}

// Another process can retire and recreate the path between open and lock.
pub(in crate::backend::nix_backend) fn check_locked_directory(
    directory: &File,
    path: &Path,
) -> Result<()> {
    let held = directory.metadata()?;
    let current = path.symlink_metadata()?;
    ensure!(
        (held.dev(), held.ino()) == (current.dev(), current.ino()),
        "the Nix store changed, leaving {} untouched",
        path.display()
    );
    Ok(())
}

/// Relocated store paths must fit below the root, so a long home directory
/// can leave too few bytes for the shortest store path in a closure.
pub(crate) fn hint_short_root(err: jdx_err::Report, root: &Path) -> jdx_err::Report {
    if format!("{err:#}").contains("prefix cannot fit") {
        err.wrap_err(format!(
            "the Nix root {} is too long for this closure. Set MISE_NIX_ROOT to a short private directory",
            root.display()
        ))
    } else {
        err
    }
}

#[cfg(nix_store)]
mod collection;
#[cfg(nix_store)]
pub(super) use collection::{automatic, lock_runtime};
mod removal;
#[cfg(nix_store)]
pub mod report;
pub(crate) mod slots;
pub use removal::NixStoreRemoval;

/// The roots with flake builds that mise may clean, and the data directory. Never a
/// custom root, or one of another mise installation.
#[cfg(nix_store)]
pub(super) fn with_builds() -> Result<(PathBuf, Vec<PathBuf>)> {
    if std::env::var_os("MISE_NIX_ROOT").is_some() || !dirs::DATA.try_exists()? {
        return Ok(Default::default());
    }
    let data = dirs::DATA.canonicalize()?;
    let roots = [data.join("nix"), short_root()?];
    let roots = roots.into_iter().filter(|root| {
        // Not through a link, which could lead to files of the user.
        private(root).is_ok()
            && private(&root.join("runtime")).is_ok()
            && owned_by_mise(root, &data)
    });
    let roots = roots.collect();
    Ok((data, roots))
}

/// Lock the flake runtime store of `root` until the returned file is dropped. It is an
/// error if a command uses it, or if one that mise lost track of may still run.
#[cfg(nix_store)]
pub(super) fn lock_workloads(root: &Path) -> Result<Option<File>> {
    NixStoreRemoval::check_no_running_workloads(root)
}

fn validate_spelling(path: &Path) -> Result<()> {
    ensure!(
        path.is_absolute()
            && path.parent().is_some()
            && !path.starts_with("/nix")
            && path.components().all(|part| matches!(
                part,
                std::path::Component::RootDir | std::path::Component::Normal(_)
            ))
            && path
                .as_os_str()
                .as_bytes()
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || b"/._-+".contains(b)),
        "MISE_NIX_ROOT must be an absolute directory outside /nix with no spaces or special characters"
    );
    Ok(())
}

pub(super) fn validate_root(path: &Path) -> Result<()> {
    ensure!(
        resolve_root(path)? == path,
        "Nix store path must use resolved parents"
    );
    Ok(())
}

// Resolve only parent aliases. Check ownership even for links in sticky
// directories and check every intermediate path before following the next
// link. Use the resolved spelling for relocation, locking and cleanup.
fn resolve_root(path: &Path) -> Result<PathBuf> {
    let mut path: PathBuf = path.components().collect();
    for _ in 0..40 {
        validate_spelling(&path)?;
        let mut expanded = None;
        for parent in path
            .ancestors()
            .skip(1)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
        {
            let meta = parent.symlink_metadata().wrap_err_with(|| {
                format!(
                    "MISE_NIX_ROOT requires an existing parent directory at {}",
                    parent.display()
                )
            })?;
            ensure!(
                meta.uid() == nix::unistd::geteuid().as_raw() || meta.uid() == 0,
                "{} belongs to another user (uid {}), so a Nix store is not safe there. Use a \
                 folder whose parent folders all belong to you or root",
                parent.display(),
                meta.uid()
            );
            if meta.is_symlink() {
                expanded = Some(
                    parent
                        .parent()
                        .ok_or_else(|| jdx_err::err!("invalid root directory"))?
                        .join(parent.read_link()?)
                        .join(path.strip_prefix(parent)?),
                );
                break;
            }
            ensure!(meta.is_dir(), "{} is not a folder", parent.display());
            // validate_spelling left no character to quote in the command.
            let fix = if meta.uid() == nix::unistd::geteuid().as_raw() {
                format!(
                    "Run `chmod go-w {}`, or use another folder",
                    parent.display()
                )
            } else {
                "Use another folder".into()
            };
            ensure!(
                meta.mode() & 0o022 == 0 || meta.mode() & 0o1000 != 0,
                "other users can write to {}, so a Nix store is not safe there. {fix}",
                parent.display()
            );
        }
        match expanded {
            Some(next) => path = next,
            None => return Ok(path),
        }
    }
    jdx_err::bail!("too many symbolic links in MISE_NIX_ROOT")
}

// The data path is also the public location for the short store. Never take
// an arbitrary symlink target from that location as an installation root.
fn prefer_data_path(data: &Path, limit: usize) -> bool {
    let path = data.join("nix");
    path.as_os_str().len() <= limit && validate_root(&path).is_ok() && !path.is_symlink()
}

/// The data directory that the store at `path` belongs to, if it is another one than `data` and
/// still there.
fn other_owner(path: &Path, data: &Path) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let marker = path.join(".mise-data");
    if !marker.symlink_metadata().ok()?.is_file() || owned_by_mise(path, data) {
        return None;
    }
    let owner = PathBuf::from(std::ffi::OsString::from_vec(fs::read(marker).ok()?));
    (owner.is_absolute() && owner.is_dir()).then_some(owner)
}

fn check_existing(path: &Path, data: &Path, custom: bool) -> Result<()> {
    private(path)?;
    let marked = match path.join(".mise-data").symlink_metadata() {
        Ok(_) => true,
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => return Err(e.into()),
    };
    if let Some(owner) = other_owner(path, data) {
        jdx_err::bail!(
            "{} belongs to the mise data in {}. Set MISE_NIX_ROOT to another private directory \
             for the data in {}",
            path.display(),
            owner.display(),
            data.display()
        );
    }
    ensure!(
        (custom && !marked) || owned_by_mise(path, data),
        "{} is not owned by this mise installation. {}",
        path.display(),
        match leftover_hint(path, data) {
            Some(hint) =>
                format!("{hint}. Otherwise set MISE_NIX_ROOT to a dedicated private directory"),
            None => "Set MISE_NIX_ROOT to a dedicated private directory".into(),
        }
    );
    Ok(())
}

pub(super) fn prepare_data() -> Result<()> {
    create_data(*dirs::DATA)
}

fn create_data(data: &Path) -> Result<()> {
    // Prepare the same data directory mise uses for the install slot.
    // A restrictive mode also keeps fresh parent directories usable under umask 002.
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(data)
        .map_err(|error| match no_permission(data, &error) {
            Some(message) => jdx_err::err!(message),
            None => error.into(),
        })
}

/// Which folder is not writable, if `error` says that `path` can't be created for that reason.
pub(super) fn no_permission(path: &Path, error: &io::Error) -> Option<String> {
    let folder = path.ancestors().skip(1).find(|folder| folder.is_dir());
    (error.kind() == io::ErrorKind::PermissionDenied).then(|| {
        format!(
            "cannot create {}: no permission to write in {}",
            crate::file::display_path(path),
            crate::file::display_path(folder.unwrap_or(path))
        )
    })
}

// prepare_data creates missing directories with mode 0700. In a dry run,
// check the existing parents and budget the entire resolved store path.
// A dangling link must fail canonicalization, not count as a new directory.
fn planned_data_root(data: &Path, limit: usize) -> Result<Option<PathBuf>> {
    // A missing first component of a relative DATA otherwise has an empty parent.
    let data = std::path::absolute(data)?;
    let mut existing = data.as_path();
    loop {
        match existing.symlink_metadata() {
            Ok(_) => break,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                existing = existing.parent().ok_or(e)?;
            }
            Err(e) => return Err(e.into()),
        }
    }
    let resolved = existing.canonicalize()?;
    ensure!(
        resolved.is_dir(),
        "expected a directory at {}",
        resolved.display()
    );
    let suffix = data.strip_prefix(existing)?.join("nix");
    let path = resolved.join(&suffix);
    let first = resolved.join(suffix.components().next().expect("suffix ends in nix"));
    Ok((path.as_os_str().len() <= limit
        && validate_spelling(&path).is_ok()
        && validate_root(&first).is_ok())
    .then_some(path))
}

fn check_cleanup_paths(path: &Path) -> Result<()> {
    // Even automatic placement must survive cache clear and download cleanup.
    // Whole-cache clear also removes these two state subdirectories.
    let mut caches = crate::cache::cache_dirs()?;
    caches.push(crate::toolset::env_cache::CachedEnv::cache_dir());
    caches.push(dirs::STATE.join("task-artifacts"));
    for directory in caches {
        ensure!(
            !NixStoreRemoval::contains(&directory, path)?,
            "Nix store must be outside the mise cache directory {}",
            directory.display()
        );
    }
    ensure!(
        !NixStoreRemoval::contains(&dirs::DOWNLOADS, path)?,
        "Nix store must be outside the mise downloads directory"
    );
    Ok(())
}

#[cfg(nix_store)]
pub(super) fn installation_root(output: &super::Output, dry_run: bool) -> Result<PathBuf> {
    let limit = output
        .max_prefix_bytes()
        .checked_sub(1 + PREFIX_LEN)
        .ok_or_else(|| {
            jdx_err::err!("Nix catalog prefix limit is too short for a private installation")
        })?;
    or_again(&dirs::DATA, || {
        select_root(Some((output.name(), limit)), dry_run)
    })
}

// Evaluated outputs have no catalog prefix budget. Always use the short
// location for them, including before DATA exists or gains a nix symlink.
fn select_root(catalog: Option<(&str, usize)>, dry_run: bool) -> Result<PathBuf> {
    let custom = std::env::var_os("MISE_NIX_ROOT");
    let path = if let Some(root) = &custom {
        let root = resolve_root(Path::new(root))?;
        for (name, directory) in [
            ("data", *dirs::DATA),
            ("installs", *dirs::INSTALLS),
            ("install store", *dirs::INSTALL_STORE),
            ("state", *dirs::STATE),
            ("config", *dirs::CONFIG),
            ("system data", crate::env::MISE_SYSTEM_DATA_DIR.as_path()),
        ] {
            ensure!(
                !NixStoreRemoval::contains(directory, &root)?,
                "MISE_NIX_ROOT must be outside the mise {name} directory"
            );
        }
        root
    } else if let Some((_, limit)) = catalog {
        if dry_run && !dirs::DATA.try_exists()? {
            if let Some(path) = planned_data_root(&dirs::DATA, limit)? {
                check_cleanup_paths(&path)?;
                return Ok(path);
            }
            short_root()?
        } else {
            let data = dirs::DATA.canonicalize()?;
            if prefer_data_path(&data, limit) {
                data.join("nix")
            } else {
                short_root()?
            }
        }
    } else {
        short_root()?
    };
    check_cleanup_paths(&path)?;
    validate_root(&path).wrap_err_with(|| format!(
        "cannot use Nix root {}. Set MISE_NIX_ROOT to a short private directory with an existing trusted parent", path.display()
    ))?;
    if let Some((tool, limit)) = catalog {
        ensure!(
            path.as_os_str().len() <= limit,
            "the Nix output for {} needs a shorter path. Set MISE_NIX_ROOT to a dedicated private directory you own (at most {limit} bytes), such as /mise on a single-user machine or /mise/alex if an administrator has already prepared /mise",
            tool
        );
    }
    match path.symlink_metadata() {
        Ok(_) => check_existing(&path, &dirs::DATA, custom.is_some())?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    Ok(path)
}

/// Say what to do if `path` can't be created, instead of naming a temporary folder beside it.
fn not_created(path: &Path, custom: bool, error: io::Error) -> jdx_err::Report {
    let no_permission = no_permission(path, &error);
    if !custom {
        return no_permission.map_or_else(|| error.into(), |message| jdx_err::err!(message));
    }
    match no_permission {
        Some(message) => jdx_err::err!(
            "cannot use MISE_NIX_ROOT: {message}. Create the folder first, for example with \
             `sudo install -d -m 700 -o {} {}`, or set MISE_NIX_ROOT to a folder that you can create",
            nix::unistd::geteuid(),
            shell_words::quote(&path.to_string_lossy())
        ),
        None => {
            // tempfile adds the path of its folder to the reason.
            let reason = error.to_string();
            let reason = reason.split(" at path ").next().unwrap_or_default();
            jdx_err::err!(
                "cannot use MISE_NIX_ROOT: cannot create {}: {reason}. Set it to another folder",
                crate::file::display_path(path)
            )
        }
    }
}

fn create_root(path: &Path, data: &Path, custom: bool) -> Result<()> {
    if !path.try_exists()? {
        // Publish a complete marker with the root. If interrupted, the
        // next attempt never sees an unmarked default store.
        let parent = path
            .parent()
            .ok_or_else(|| jdx_err::err!("invalid Nix root"))?;
        let pending = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(parent)
            .map_err(|error| not_created(path, custom, error))?;
        if !custom {
            fs::write(
                pending.path().join(".mise-data"),
                data.canonicalize()?.as_os_str().as_bytes(),
            )?;
        }
        // A cooperating recursive removal holds its target exclusively
        // from the marker scan through deletion. Only first publication
        // needs to bridge the gap before the marker becomes visible.
        // Never wait while holding DATA (an ancestor may alias it).
        let mut publication = Vec::new();
        if !custom {
            for directory in parent.ancestors().filter(|p| p.parent().is_some()) {
                let guard = match open_directory(directory) {
                    Ok(guard) => guard,
                    // A search-only ancestor is valid (e.g. /home at 0711).
                    // This user cannot open it for recursive cleanup either.
                    Err(err) if err.kind() == io::ErrorKind::PermissionDenied => continue,
                    Err(err) => return Err(err.into()),
                };
                guard.try_lock_shared()?;
                check_locked_directory(&guard, directory)?;
                publication.push(guard);
            }
        }
        // Publish without replacing even an empty custom store.
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        match renameat_with(CWD, pending.path(), CWD, path, RenameFlags::NOREPLACE) {
            Ok(()) | Err(rustix::io::Errno::EXIST) => (),
            Err(err) => return Err(io::Error::from(err).into()),
        }
    }
    check_existing(path, data, custom)
}

fn link_short_root(data: &Path, root: &Path) -> Result<()> {
    let link = data.join("nix");
    match symlink(root, &link) {
        Ok(()) => Ok(()),
        // Never overwrite an existing store, file or user-created symlink.
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Lock a directory that other installations can use at the same time. A removal can't, so say so
/// if one is going on.
fn share(directory: &File) -> io::Result<()> {
    match directory.try_lock_shared() {
        #[cfg(nix_store)]
        Err(std::fs::TryLockError::WouldBlock) => {
            super::status::waiting_for_other_mise(|| directory.lock_shared())
        }
        #[cfg(not(nix_store))]
        Err(std::fs::TryLockError::WouldBlock) => directory.lock_shared(),
        locked => Ok(locked?),
    }
}

// Acquire in the same order as implode (data, then store). Only the data
// lock protects slots when the store is outside the default locations.
pub(super) fn lock_publication(data: &Path) -> Result<File> {
    let publication = open_directory(data)?;
    share(&publication)?;
    check_locked_directory(&publication, data)?;
    Ok(publication)
}

#[cfg(nix_store)]
pub(super) fn prepare(output: &super::Output) -> Result<(PathBuf, File)> {
    let data = dirs::DATA.canonicalize()?;
    let (root, guard) = open_selected(&data, || installation_root(output, false))?;
    // Only publish the short-store link for a catalog install. Evaluated
    // outputs always use the short root, but a later catalog output may
    // fit only under DATA/nix and must be free to create that directory.
    if std::env::var_os("MISE_NIX_ROOT").is_none() && root != data.join("nix") {
        link_short_root(&data, &root)?;
    }
    Ok((root, guard))
}

/// Open the root that `select` returns, and create it if it is missing.
#[cfg(nix_store)]
fn open_selected(data: &Path, select: impl Fn() -> Result<PathBuf>) -> Result<(PathBuf, File)> {
    or_again(data, || {
        let root = select()?;
        let guard = open_root(&root, data, true)?;
        Ok((root, guard))
    })
}

/// Run `choose`, which chooses a root and checks it.
///
/// Another first install can need the short root at the same time, and make DATA/nix a link to
/// it after `choose` found that path free for a directory. Then choose once more, as an install
/// that starts now would. The link itself is never followed, and the other root gets every check.
#[cfg(nix_store)]
fn or_again<T>(data: &Path, choose: impl Fn() -> Result<T>) -> Result<T> {
    match choose() {
        Err(err) if data.join("nix").is_symlink() => {
            debug!("choosing the Nix root again: {err:#}");
            choose()
        }
        chosen => chosen,
    }
}

fn open_root(root: &Path, data: &Path, create: bool) -> Result<File> {
    let custom = std::env::var_os("MISE_NIX_ROOT").is_some();
    if create {
        create_root(root, data, custom)?;
    }
    let guard = open_directory(root)?;
    share(&guard)?;
    check_locked_directory(&guard, root)?;
    check_existing(root, data, custom)?;
    Ok(guard)
}

#[cfg(nix_store)]
/// A private root for evaluated outputs. Keep this alive for the entire
/// operation. Shared locks exclude removal, not other installs. Callers
/// reserve their own prefixes and serialize updates to their own receipts.
pub struct NixRoot {
    path: PathBuf,
    _root: File,
    _publication: File,
}

// A missing directory followed by ".." can turn recursive creation into
// a write inside the checkout even when the final path is elsewhere.
pub(super) fn outside_project(project: &Path, path: &Path) -> Result<bool> {
    // Resolve through the last ".." before allowing a missing suffix.
    // The OS must follow symlinks here, not a lexical path normalizer.
    if let Some(parent) = path
        .ancestors()
        .find(|ancestor| ancestor.components().next_back() == Some(std::path::Component::ParentDir))
        && !parent.try_exists()?
    {
        return Ok(false);
    }
    Ok(!NixStoreRemoval::contains(project, path)?)
}

#[cfg(nix_store)]
impl NixRoot {
    // Duplicate both existing shared locks for a deferred Linux cleanup.
    // Reopening by name after exec would race with a waiting implode.
    #[cfg(target_os = "linux")]
    pub(super) fn removal_locks(&self) -> io::Result<[std::os::fd::OwnedFd; 2]> {
        use rustix::io::fcntl_dupfd_cloexec;

        // Keep out of the helper's stdio slots even if the caller closed one.
        Ok([
            fcntl_dupfd_cloexec(&self._publication, 3)?,
            fcntl_dupfd_cloexec(&self._root, 3)?,
        ])
    }

    #[cfg(test)]
    pub(super) fn test_guard(data: &Path, root: &Path) -> Result<Self> {
        let publication = lock_publication(data)?;
        Ok(Self {
            path: root.to_owned(),
            _root: lock_publication(root)?,
            _publication: publication,
        })
    }

    /// Create the data directory and configured or managed short root as needed.
    pub fn prepare() -> Result<Self> {
        Self::prepare_checked(None)
    }

    pub(super) fn for_project(project: &Path) -> Result<Self> {
        ensure!(
            outside_project(project, &dirs::DATA)?,
            "the mise data directory must be outside the flake project"
        );
        Self::prepare_checked(Some(project))
    }

    fn prepare_checked(project: Option<&Path>) -> Result<Self> {
        prepare_data()?;
        let data = dirs::DATA.canonicalize()?;
        let publication = lock_publication(&data)?;
        let path = select_root(None, false)?;
        if let Some(project) = project {
            ensure!(
                outside_project(project, &path)? && !NixStoreRemoval::contains(&path, project)?,
                "the Nix store and flake project must be separate"
            );
        }
        let guard = open_root(&path, &data, true)?;
        Ok(Self {
            path,
            _root: guard,
            _publication: publication,
        })
    }

    /// Look up an existing root without creating directories, markers or links.
    pub fn existing() -> Result<Option<Self>> {
        if !dirs::DATA.try_exists()? {
            return Ok(None);
        }
        let data = dirs::DATA.canonicalize()?;
        let publication = lock_publication(&data)?;
        let path = select_root(None, true)?;
        if !path.try_exists()? {
            return Ok(None);
        }
        let guard = open_root(&path, &data, false)?;
        Ok(Some(Self {
            path,
            _root: guard,
            _publication: publication,
        }))
    }

    /// Where the root is, or would be, for a look at the prompt that must not
    /// wait for a removal. Nothing there is certain to stay.
    pub(super) fn peek() -> Result<PathBuf> {
        select_root(None, true)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn store(&self) -> PathBuf {
        self.path.join("store")
    }
}

// Use the recorded prefix even when a different location would be selected
// today. A link from a slot cannot authorize deleting an arbitrary path.
pub(super) fn is_configured(root: &Path) -> bool {
    std::env::var_os("MISE_NIX_ROOT")
        .is_some_and(|value| resolve_root(Path::new(&value)).is_ok_and(|path| path == root))
        || crate::file::desymlink_path(&dirs::DATA).join("nix") == root
        || short_root().is_ok_and(|short| short == root)
}

#[cfg(all(test, nix_store))]
mod tests;
