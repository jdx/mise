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
    extract_without_absolute_links(zip, dest)?;
    // And after, for `dest` if it was not there and for directories that
    // extracting made writable.
    #[cfg(unix)]
    {
        sample_default_modes(dest, &dirs, &mut defaults)?;
        set_default_dir_modes(dest, &dirs, &defaults)?;
    }
    Ok(())
}

/// Extracts `zip` into `dest` without the links that name an absolute path,
/// such as one to a system library, and warns about those.
///
/// `ZipArchive::extract` refuses an archive with such a link. mise does not
/// make the link: an installed tool may not link out of its directory, whatever
/// format it came in. The rest is still extracted with the checks of the zip
/// crate, which refuses a relative link that leads out of `dest`.
fn extract_without_absolute_links<R: std::io::Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    dest: &Path,
) -> zip::result::ZipResult<()> {
    /// How many of the links the warning names.
    const NAMED: usize = 5;

    let mut left_out = std::collections::HashSet::new();
    let mut named = vec![];
    for i in 0..zip.len() {
        if let Some(target) = absolute_link_target(zip, i)? {
            left_out.insert(i);
            if named.len() < NAMED {
                // Quoted, as both come from the archive.
                let name = zip.by_index_data(i)?.name()?.into_owned();
                named.push(format!("{name:?} -> {target:?}"));
            }
        }
    }
    if left_out.is_empty() {
        return zip.extract(dest);
    }
    // Entries that share their data would make the copy below larger than the
    // archive.
    if zip.has_overlapping_files()? {
        return Err(zip::result::ZipError::InvalidArchive(
            "links to an absolute path and has entries that overlap".into(),
        ));
    }
    let more = match left_out.len() - named.len() {
        0 => String::new(),
        more => format!(" and {more} more"),
    };
    warn!(
        "left out links to absolute paths when extracting a zip archive into {}: {}{more}",
        dest.display(),
        named.join(", "),
    );

    // The zip crate cannot skip single entries, so extract a copy of the archive
    // that does not have them. The others keep their order, names and modes.
    std::fs::create_dir_all(dest)?;
    let mut copy = zip::ZipWriter::new(tempfile::tempfile_in(dest)?);
    for i in (0..zip.len()).filter(|i| !left_out.contains(i)) {
        copy.raw_copy_file(zip.by_index_raw(i)?)?;
    }
    copy.finish_into_readable()?.extract(dest)
}

/// The target of entry `i` of `zip` if it is a link that is resolved from a root
/// and not from where the link is. On Windows that includes `\dir` and `C:dir`.
fn absolute_link_target<R: std::io::Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    i: usize,
) -> zip::result::ZipResult<Option<String>> {
    use std::io::Read;
    use std::path::Component;

    if !zip.by_index_data(i)?.is_symlink() {
        return Ok(None);
    }
    // `ZipArchive::extract` refuses a target that is longer.
    let mut target = vec![];
    zip.by_index(i)?.take(4096).read_to_end(&mut target)?;
    let target = String::from_utf8_lossy(&target).into_owned();
    let absolute = matches!(
        Path::new(&target).components().next(),
        Some(Component::Prefix(_) | Component::RootDir)
    );
    Ok(absolute.then_some(target))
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

    /// No order or spelling of entries lets an archive use a link to an absolute
    /// path, or one it is left with, to write or chmod outside the destination.
    #[test]
    fn links_to_absolute_paths_give_no_way_out() {
        use std::io::Write;

        // `/` at the end makes a directory, and a target makes a link. OUT is the
        // absolute path of a directory next to the destination. A zip holds no hard
        // links.
        type Entries = &'static [(&'static str, Option<&'static str>)];
        let cases: &[(&str, Entries)] = &[
            (
                "file below the link",
                &[("x", Some("OUT")), ("x/new", None)],
            ),
            (
                "file below the link first",
                &[("x/new", None), ("x", Some("OUT"))],
            ),
            (
                "file in the link's place",
                &[("x", Some("OUT/secret")), ("./x", None)],
            ),
            (
                "directory in the link's place",
                &[("x", Some("OUT")), ("./x/", None)],
            ),
            (
                "link in a directory's place",
                &[("x/", None), ("./x", Some("OUT")), ("x/new", None)],
            ),
            (
                "two links in one place",
                &[("x", Some("OUT")), ("./x", Some("sub")), ("x/new", None)],
            ),
            (
                "names that differ in case",
                &[("X", Some("OUT")), ("x/new", None)],
            ),
            (
                "chain",
                &[("a", Some("OUT")), ("b", Some("a")), ("b/new", None)],
            ),
            (
                "chain in reverse",
                &[("b", Some("a")), ("b/new", None), ("a", Some("OUT"))],
            ),
            (
                "link made through a link",
                &[("a", Some("OUT")), ("b", Some("a")), ("b/l", Some("x"))],
            ),
            (
                "relative link out",
                &[
                    ("a", Some("OUT")),
                    ("b", Some("../outside")),
                    ("b/new", None),
                ],
            ),
            (
                "relative chain out",
                &[
                    ("a", Some("OUT")),
                    ("d/up", Some("..")),
                    ("b", Some("d/up/../outside")),
                    ("b/new", None),
                ],
            ),
        ];
        for (case, entries) in cases {
            let dir = tempfile::tempdir().unwrap();
            let outside = dir.path().join("outside");
            std::fs::create_dir(&outside).unwrap();
            let secret = outside.join("secret");
            std::fs::write(&secret, "secret").unwrap();
            std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
            std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o710)).unwrap();

            let archive = dir.path().join("tool.zip");
            let mut zip = zip::ZipWriter::new(std::fs::File::create(&archive).unwrap());
            let options = zip::write::SimpleFileOptions::default().unix_permissions(0o777);
            for (name, target) in *entries {
                if let Some(target) = target {
                    let target = target.replace("OUT", outside.to_str().unwrap());
                    zip.add_symlink(name, target, options).unwrap();
                } else if name.ends_with('/') {
                    zip.add_directory(*name, options).unwrap();
                } else {
                    zip.start_file(*name, options).unwrap();
                    zip.write_all(b"new").unwrap();
                }
            }
            zip.finish().unwrap();

            // Refusing the archive is fine too.
            let dest = dir.path().join("out");
            let mut zip = zip::ZipArchive::new(std::fs::File::open(&archive).unwrap()).unwrap();
            if extract_zip(&mut zip, &dest, u64::MAX).is_ok() {
                crate::vfox::ensure_symlinks_stay_within(&dest).unwrap();
            }
            // Removing what was unpacked does not follow a link either.
            std::fs::remove_dir_all(&dest).unwrap();

            let mode = |path: &Path| path.metadata().unwrap().permissions().mode() & 0o7777;
            assert_eq!(
                std::fs::read_to_string(&secret).unwrap(),
                "secret",
                "{case}"
            );
            assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 1, "{case}");
            assert_eq!(mode(&secret), 0o600, "{case}");
            assert_eq!(mode(&outside), 0o710, "{case}");
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2, "{case}");
        }
    }

    /// Leaving out a link to an absolute path does not change how the rest is
    /// unpacked: a later entry still replaces a link, a directory keeps the mode the
    /// archive gives it, and a target that is too long is still refused.
    #[test]
    fn leaving_out_a_link_keeps_the_rest_as_it_was() {
        use std::io::Write;

        let dir = tempfile::tempdir().unwrap();
        let options = zip::write::SimpleFileOptions::default().unix_permissions(0o755);
        let write_zip = |name: &str, target: &str| {
            let archive = dir.path().join(name);
            let mut zip = zip::ZipWriter::new(std::fs::File::create(&archive).unwrap());
            zip.add_symlink("abs", "/usr/lib/libc.so", options).unwrap();
            zip.add_directory("sealed", options.unix_permissions(0o555))
                .unwrap();
            zip.add_symlink("sealed/link", target, options).unwrap();
            zip.add_symlink("replaced", "sealed", options).unwrap();
            zip.start_file("./replaced", options).unwrap();
            zip.write_all(b"file").unwrap();
            zip.finish().unwrap();
            archive
        };

        let archive = write_zip("ok.zip", "../replaced");
        let dest = dir.path().join("ok");
        extract_file(&archive, &dest).unwrap();
        assert!(dest.join("abs").symlink_metadata().is_err());
        let sealed = dest.join("sealed");
        let mode = sealed.metadata().unwrap().permissions().mode() & 0o7777;
        // So the temporary directory can be removed.
        std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(mode, 0o555);
        assert!(sealed.join("link").is_symlink());
        assert!(!dest.join("replaced").is_symlink());
        assert_eq!(
            std::fs::read_to_string(dest.join("replaced")).unwrap(),
            "file"
        );
        assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 2);

        let archive = write_zip("long.zip", &"a/".repeat(2049));
        let dest = dir.path().join("long");
        assert!(extract_file(&archive, &dest).is_err());
    }

    /// Entries that share their data would fill the disk when the archive is copied
    /// without its links to absolute paths.
    #[test]
    fn entries_that_share_data_are_refused_next_to_an_absolute_link() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("tool.zip");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&archive).unwrap());
        let options = zip::write::SimpleFileOptions::default();
        zip.add_symlink("abs", "/usr/lib/libc.so", options).unwrap();
        zip.start_file("file", options).unwrap();
        std::io::Write::write_all(&mut zip, b"shared").unwrap();
        zip.shallow_copy_file("file", "again").unwrap();
        zip.finish().unwrap();
        let dest = dir.path().join("out");
        assert!(extract_file(&archive, &dest).is_err());
        assert!(!dest.exists());
    }

    fn extract_file(archive: &Path, dest: &Path) -> zip::result::ZipResult<()> {
        let mut zip = zip::ZipArchive::new(std::fs::File::open(archive)?)?;
        extract_zip(&mut zip, dest, u64::MAX)
    }
}
