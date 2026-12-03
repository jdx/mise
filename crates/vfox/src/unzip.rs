//! Zip extraction. `mise-util` has the same code for mise's own installs: this
//! crate does not depend on it.

use std::path::Path;

/// Extracts `zip` into `dest`, giving directories the archive has no mode for
/// the permissions of any new directory.
///
/// `ZipArchive::extract` creates a missing parent directory as 0700 and only
/// widens the ones that have an entry of their own, so without this other users
/// cannot reach what such a directory holds.
pub(crate) fn extract_zip<R: std::io::Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    dest: &Path,
) -> zip::result::ZipResult<()> {
    #[cfg(unix)]
    let dirs = new_dirs_without_mode(zip, dest)?;
    zip.extract(dest)?;
    #[cfg(unix)]
    set_default_dir_modes(dest, &dirs)?;
    Ok(())
}

/// The directories, relative to `dest`, that extracting `zip` will create
/// without a mode stored in the archive.
#[cfg(unix)]
fn new_dirs_without_mode<R: std::io::Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    dest: &Path,
) -> zip::result::ZipResult<std::collections::BTreeSet<std::path::PathBuf>> {
    use std::path::{Component, PathBuf};

    let mut dirs = std::collections::BTreeSet::new();
    let mut with_mode = std::collections::HashSet::new();
    for i in 0..zip.len() {
        let entry = zip.by_index_raw(i)?;
        // Where `extract` writes the entry: a leading `/` is dropped.
        let mut path = PathBuf::new();
        for component in Path::new(entry.name()?.as_ref()).components() {
            match component {
                Component::Normal(name) => path.push(name),
                Component::ParentDir => {
                    path.pop();
                }
                _ => {}
            }
        }
        let parents = path.ancestors().skip(1);
        dirs.extend(
            parents
                .filter(|p| !p.as_os_str().is_empty())
                .map(Path::to_path_buf),
        );
        if entry.is_dir() && !entry.is_symlink() && !path.as_os_str().is_empty() {
            if entry.unix_mode().is_some() {
                with_mode.insert(path);
            } else {
                dirs.insert(path);
            }
        }
    }
    // A directory that is already there keeps its permissions.
    dirs.retain(|dir| {
        !with_mode.contains(dir)
            && matches!(
                dest.join(dir).symlink_metadata(),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound
            )
    });
    Ok(dirs)
}

/// Gives each of `dirs` that `extract` left owner-only the permissions of a
/// directory created in `dest`: 0777 masked by the umask (or a default ACL).
#[cfg(unix)]
fn set_default_dir_modes(
    dest: &Path,
    dirs: &std::collections::BTreeSet<std::path::PathBuf>,
) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    if dirs.is_empty() {
        return Ok(());
    }
    // Read from a probe directory, because the umask cannot be read without
    // changing it for every thread.
    let default = {
        let probe = tempfile::Builder::new()
            .prefix(".zip-mode-")
            .permissions(std::fs::Permissions::from_mode(0o777))
            .tempdir_in(dest)?;
        probe.path().symlink_metadata()?.permissions().mode() & 0o777
    };
    // Children before parents.
    for dir in dirs.iter().rev() {
        let path = dest.join(dir);
        let metadata = match path.symlink_metadata() {
            Ok(metadata) => metadata,
            // Not created, or below a directory whose stored mode bars the way.
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
                ) =>
            {
                continue;
            }
            Err(err) => return Err(err),
        };
        let mode = metadata.permissions().mode() & 0o7777;
        if metadata.is_dir() && mode & 0o777 == 0o700 {
            // Keeps setgid inherited from the parent.
            let mode = (mode & 0o7000) | default | 0o700;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))?;
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use std::io::Cursor;
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn directories_without_entries_are_not_owner_only() {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        zip.start_file("share/doc/README", zip::write::SimpleFileOptions::default())
            .unwrap();
        let mut zip = zip::ZipArchive::new(zip.finish().unwrap()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("out");

        extract_zip(&mut zip, &dest).unwrap();

        let mode = |path: &Path| path.metadata().unwrap().permissions().mode() & 0o7777;
        let reference = dir.path().join("reference");
        std::fs::create_dir(&reference).unwrap();
        assert_eq!(mode(&dest.join("share")), mode(&reference));
        assert_eq!(mode(&dest.join("share/doc")), mode(&reference));
    }
}
