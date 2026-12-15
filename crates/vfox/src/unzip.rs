//! Zip extraction. `mise-util` has the same code for mise's own installs: this
//! crate does not depend on it.

use std::path::Path;

/// Extracts `zip` into `dest`, giving directories the archive has no mode for
/// the permissions of any new directory. Nothing is written when the archive
/// would unpack to more than `limit` bytes; see [`crate::extract`].
///
/// `ZipArchive::extract` creates a missing parent directory as 0700 and only
/// widens the ones that have an entry of their own, so without this other users
/// cannot reach what such a directory holds.
pub(crate) fn extract_zip<R: std::io::Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    dest: &Path,
    limit: u64,
) -> zip::result::ZipResult<()> {
    // The zip crate fails an entry that unpacks to more than the size its
    // central directory record declares, so those sizes bound what `extract`
    // writes, even when several records share one member.
    let mut declared = 0u64;
    for i in 0..zip.len() {
        declared = declared.saturating_add(zip.by_index_raw(i)?.size());
        if declared > limit {
            return Err(crate::extract::limit_error(limit).into());
        }
    }
    #[cfg(unix)]
    let dirs = new_dirs_without_mode(zip, dest)?;
    // Asked before extracting, while the archive has not yet made any existing
    // directory read-only.
    #[cfg(unix)]
    let mut defaults = std::collections::HashMap::new();
    #[cfg(unix)]
    sample_default_modes(dest, &dirs, &mut defaults)?;
    zip.extract(dest)?;
    // And after, for `dest` if it was not there and for directories that
    // extracting made writable.
    #[cfg(unix)]
    {
        sample_default_modes(dest, &dirs, &mut defaults)?;
        set_default_dir_modes(dest, &dirs, &defaults)?;
    }
    Ok(())
}

/// The directories, relative to `dest`, that extracting `zip` will create
/// without a mode stored in the archive, each with its nearest ancestor that is
/// already there (empty for `dest` itself).
#[cfg(unix)]
fn new_dirs_without_mode<R: std::io::Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    dest: &Path,
) -> zip::result::ZipResult<std::collections::BTreeMap<std::path::PathBuf, std::path::PathBuf>> {
    let mut dirs = std::collections::BTreeSet::new();
    let mut with_mode = std::collections::HashSet::new();
    for i in 0..zip.len() {
        let entry = zip.by_index_raw(i)?;
        // Where `extract` writes the entry. It reads names with Windows rules
        // on every host, so `\` separates directories too.
        let Some(path) = entry.enclosed_name() else {
            continue;
        };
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
    let missing = |dir: &Path| {
        matches!(
            dest.join(dir).symlink_metadata(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound
        )
    };
    // A directory that is already there keeps its permissions.
    Ok(dirs
        .into_iter()
        .filter(|dir| !with_mode.contains(dir) && missing(dir))
        .map(|dir| {
            let existing = dir
                .ancestors()
                .skip(1)
                .find(|a| a.as_os_str().is_empty() || !missing(a))
                .map(Path::to_path_buf)
                .unwrap_or_default();
            (dir, existing)
        })
        .collect())
}

/// Adds the permissions of a new directory under each of the existing
/// directories in `dirs` that `defaults` lacks: 0777 masked by the umask, or by
/// the default ACL, which differs from directory to directory and is inherited
/// by everything created below. One that cannot be written to is left out.
#[cfg(unix)]
fn sample_default_modes(
    dest: &Path,
    dirs: &std::collections::BTreeMap<std::path::PathBuf, std::path::PathBuf>,
    defaults: &mut std::collections::HashMap<std::path::PathBuf, u32>,
) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    for existing in dirs.values() {
        // Not there yet, or behind a link that could lead out of `dest`.
        let below_dest = existing
            .ancestors()
            .filter(|a| !a.as_os_str().is_empty())
            .all(|a| dest.join(a).symlink_metadata().is_ok_and(|m| m.is_dir()));
        if defaults.contains_key(existing) || !dest.is_dir() || !below_dest {
            continue;
        }
        // Read from a probe directory, because the umask cannot be read without
        // changing it for every thread.
        let probe = tempfile::Builder::new()
            .prefix(".zip-mode-")
            .permissions(std::fs::Permissions::from_mode(0o777))
            .tempdir_in(dest.join(existing));
        match probe {
            Ok(probe) => {
                let mode = probe.path().symlink_metadata()?.permissions().mode();
                defaults.insert(existing.clone(), mode & 0o777);
            }
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Gives each of `dirs` that `extract` left owner-only the mode `defaults` has
/// for the existing directory above it.
#[cfg(unix)]
fn set_default_dir_modes(
    dest: &Path,
    dirs: &std::collections::BTreeMap<std::path::PathBuf, std::path::PathBuf>,
    defaults: &std::collections::HashMap<std::path::PathBuf, u32>,
) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    // Children before parents.
    for (dir, existing) in dirs.iter().rev() {
        let Some(default) = defaults.get(existing) else {
            continue;
        };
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

        extract_zip(&mut zip, &dest, u64::MAX).unwrap();

        let mode = |path: &Path| path.metadata().unwrap().permissions().mode() & 0o7777;
        let reference = dir.path().join("reference");
        std::fs::create_dir(&reference).unwrap();
        assert_eq!(mode(&dest.join("share")), mode(&reference));
        assert_eq!(mode(&dest.join("share/doc")), mode(&reference));
    }

    /// A zip of `members` deflated files of `len` zeroes each.
    fn zip_of_zeroes(members: usize, len: usize) -> zip::ZipArchive<Cursor<Vec<u8>>> {
        use std::io::Write;
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for i in 0..members {
            zip.start_file(format!("tool/padding-{i}"), options)
                .unwrap();
            zip.write_all(&vec![0; len]).unwrap();
        }
        zip::ZipArchive::new(zip.finish().unwrap()).unwrap()
    }

    #[test]
    fn nothing_is_written_when_the_members_add_up_to_more_than_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        // Each member fits; together they do not.
        let mut zip = zip_of_zeroes(4, 1024);
        let dest = dir.path().join("over");
        let err = extract_zip(&mut zip, &dest, 4 * 1024 - 1).unwrap_err();
        assert!(
            err.to_string().contains(
                "unpacked size exceeds 4095 bytes, the limit set by the extract_max_ratio setting"
            ),
            "{err}"
        );
        assert!(!dest.exists());

        let dest = dir.path().join("fits");
        extract_zip(&mut zip, &dest, 4 * 1024).unwrap();
        assert_eq!(dest.join("tool/padding-3").metadata().unwrap().len(), 1024);
    }
}
