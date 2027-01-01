use pretty_assertions::assert_eq;

use super::*;

#[test]
fn test_extraction_format_from_file_name() {
    assert_eq!(
        ExtractionFormat::from_file_name("foo.tar.gz"),
        ExtractionFormat::TarGz
    );
    assert_eq!(
        ExtractionFormat::from_file_name("foo.tgz"),
        ExtractionFormat::TarGz
    );
    assert_eq!(
        ExtractionFormat::from_file_name("foo.tar.xz"),
        ExtractionFormat::TarXz
    );
    assert_eq!(
        ExtractionFormat::from_file_name("foo.txz"),
        ExtractionFormat::TarXz
    );
    assert_eq!(
        ExtractionFormat::from_file_name("foo.tar.bz2"),
        ExtractionFormat::TarBz2
    );
    assert_eq!(
        ExtractionFormat::from_file_name("foo.tbz2"),
        ExtractionFormat::TarBz2
    );
    assert_eq!(
        ExtractionFormat::from_file_name("foo.tbz"),
        ExtractionFormat::TarBz2
    );
    assert_eq!(
        ExtractionFormat::from_ext("tbz"),
        Some(ExtractionFormat::TarBz2)
    );
    assert_eq!(
        ExtractionFormat::from_file_name("foo.tar.zst"),
        ExtractionFormat::TarZst
    );
    assert_eq!(
        ExtractionFormat::from_file_name("foo.tzst"),
        ExtractionFormat::TarZst
    );
    assert_eq!(
        ExtractionFormat::from_file_name("foo.tar"),
        ExtractionFormat::Tar
    );
    assert_eq!(
        ExtractionFormat::from_file_name("foo.zip"),
        ExtractionFormat::Zip
    );
    assert_eq!(
        ExtractionFormat::from_file_name("foo.vsix"),
        ExtractionFormat::Zip
    );
    assert_eq!(
        ExtractionFormat::from_file_name("foo.7z"),
        ExtractionFormat::SevenZip
    );
    assert_eq!(
        ExtractionFormat::from_file_name("foo.tar.br"),
        ExtractionFormat::TarBr
    );
    assert_eq!(
        ExtractionFormat::from_file_name("foo.tbr"),
        ExtractionFormat::TarBr
    );
    assert_eq!(
        ExtractionFormat::from_file_name("foo.br"),
        ExtractionFormat::Br
    );
    assert_eq!(
        ExtractionFormat::from_file_name("foo.tar.lz4"),
        ExtractionFormat::TarLz4
    );
    assert_eq!(
        ExtractionFormat::from_file_name("foo.tlz4"),
        ExtractionFormat::TarLz4
    );
    assert_eq!(
        ExtractionFormat::from_file_name("foo.lz4"),
        ExtractionFormat::Lz4
    );
    assert_eq!(
        ExtractionFormat::from_file_name("foo.tar.sz"),
        ExtractionFormat::TarSz
    );
    assert_eq!(
        ExtractionFormat::from_file_name("foo.tsz"),
        ExtractionFormat::TarSz
    );
    assert_eq!(
        ExtractionFormat::from_file_name("foo.sz"),
        ExtractionFormat::Sz
    );
    assert_eq!(
        ExtractionFormat::from_file_name("foo.rar"),
        ExtractionFormat::Rar
    );
    assert_eq!(
        ExtractionFormat::from_file_name("foo.gz"),
        ExtractionFormat::Gz
    );
    assert_eq!(
        ExtractionFormat::from_file_name("foo.xz"),
        ExtractionFormat::Xz
    );
    assert_eq!(
        ExtractionFormat::from_file_name("foo.bz2"),
        ExtractionFormat::Bz2
    );
    assert_eq!(
        ExtractionFormat::from_file_name("foo.zst"),
        ExtractionFormat::Zst
    );
    assert_eq!(
        ExtractionFormat::from_file_name("foo"),
        ExtractionFormat::Raw
    );
    assert_eq!(
        ExtractionFormat::from_file_name("foo.txt"),
        ExtractionFormat::Raw
    );
}

#[test]
fn test_unsupported_extraction_formats_are_classified() {
    for (ext, expected) in [
        ("tar.br", ExtractionFormat::TarBr),
        ("tbr", ExtractionFormat::TarBr),
        ("br", ExtractionFormat::Br),
        ("tar.lz4", ExtractionFormat::TarLz4),
        ("tlz4", ExtractionFormat::TarLz4),
        ("lz4", ExtractionFormat::Lz4),
        ("tar.sz", ExtractionFormat::TarSz),
        ("tsz", ExtractionFormat::TarSz),
        ("sz", ExtractionFormat::Sz),
        ("rar", ExtractionFormat::Rar),
    ] {
        assert_eq!(ExtractionFormat::from_ext(ext), Some(expected));
    }
    assert_eq!(ExtractionFormat::from_ext("unknown"), None);

    assert!(ExtractionFormat::TarBr.is_archive());
    assert!(ExtractionFormat::TarLz4.is_archive());
    assert!(ExtractionFormat::TarSz.is_archive());
    assert!(ExtractionFormat::Rar.is_archive());
    assert!(ExtractionFormat::Br.is_compressed_file());
    assert!(ExtractionFormat::Lz4.is_compressed_file());
    assert!(ExtractionFormat::Sz.is_compressed_file());
}

#[test]
fn test_extraction_format_extension_uses_canonical_display() {
    for (format, expected) in [
        (ExtractionFormat::TarGz, Some("tar.gz")),
        (ExtractionFormat::TarXz, Some("tar.xz")),
        (ExtractionFormat::TarBz2, Some("tar.bz2")),
        (ExtractionFormat::TarZst, Some("tar.zst")),
        (ExtractionFormat::TarBr, Some("tar.br")),
        (ExtractionFormat::TarLz4, Some("tar.lz4")),
        (ExtractionFormat::TarSz, Some("tar.sz")),
        (ExtractionFormat::Zip, Some("zip")),
        (ExtractionFormat::Raw, None),
    ] {
        assert_eq!(format.extension().as_deref(), expected);
    }
}

#[test]
fn test_decompress_file() {
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::Write;
    use tempfile::tempdir;

    let dir = tempdir().unwrap();
    let src_path = dir.path().join("test.gz");
    let dest_path = dir.path().join("test-out");

    let file = File::create(&src_path).unwrap();
    let mut encoder = GzEncoder::new(file, Compression::default());
    encoder.write_all(b"hello world").unwrap();
    encoder.finish().unwrap();

    decompress_file(&src_path, &dest_path, ExtractionFormat::Gz).unwrap();

    assert!(dest_path.exists());
    assert!(dest_path.is_file());
    let content = std::fs::read_to_string(&dest_path).unwrap();
    assert_eq!(content, "hello world");
}

#[test]
fn test_decompress_file_creates_parent_dir() {
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::Write;
    use tempfile::tempdir;

    let dir = tempdir().unwrap();
    let src_path = dir.path().join("test.gz");
    let dest_path = dir.path().join("missing").join("test-out");

    let file = File::create(&src_path).unwrap();
    let mut encoder = GzEncoder::new(file, Compression::default());
    encoder.write_all(b"hello world").unwrap();
    encoder.finish().unwrap();

    decompress_file(&src_path, &dest_path, ExtractionFormat::Gz).unwrap();

    assert!(dest_path.exists());
    assert!(dest_path.is_file());
    let content = std::fs::read_to_string(&dest_path).unwrap();
    assert_eq!(content, "hello world");
}

#[test]
fn test_extract_archive_zip() {
    use std::io::Write;
    use tempfile::tempdir;

    let dir = tempdir().unwrap();
    let src_path = dir.path().join("test.zip");
    let dest_dir = dir.path().join("out_dir");

    let file = File::create(&src_path).unwrap();
    let mut zip = zip::ZipWriter::new(file);
    zip.start_file("pkg/tool", zip::write::SimpleFileOptions::default())
        .unwrap();
    zip.write_all(b"hello world").unwrap();
    zip.finish().unwrap();

    extract_archive(
        &src_path,
        &dest_dir,
        ExtractionFormat::Zip,
        &ExtractOptions::default(),
    )
    .unwrap();

    let extracted_path = dest_dir.join("pkg").join("tool");
    assert!(extracted_path.exists());
    assert!(extracted_path.is_file());
    let content = std::fs::read_to_string(&extracted_path).unwrap();
    assert_eq!(content, "hello world");
}

/// Directories with no entry of their own get the mode of any new directory,
/// not the 0700 the zip crate creates them with.
#[test]
#[cfg(unix)]
fn test_unzip_directories_without_entries_are_not_owner_only() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("tool.zip");
    let mut zip = zip::ZipWriter::new(File::create(&archive).unwrap());
    let options = zip::write::SimpleFileOptions::default();
    zip.add_directory("lib/app/ebin", options.unix_permissions(0o750))
        .unwrap();
    zip.start_file("lib/app/ebin/mod.beam", options).unwrap();
    zip.start_file("share/doc/README", options).unwrap();
    zip.start_file("kept/file", options).unwrap();
    zip.start_file("win\\sub\\file", options).unwrap();
    zip.finish().unwrap();

    let dest = dir.path().join("out");
    let kept = dest.join("kept");
    std::fs::create_dir_all(&kept).unwrap();
    std::fs::set_permissions(&kept, std::fs::Permissions::from_mode(0o700)).unwrap();

    unzip(&archive, &dest, &ExtractOptions::default()).unwrap();

    let mode = |path: &Path| path.metadata().unwrap().permissions().mode() & 0o7777;
    let reference = dir.path().join("reference");
    std::fs::create_dir(&reference).unwrap();
    for implicit in ["lib", "lib/app", "share", "share/doc", "win", "win/sub"] {
        assert_eq!(mode(&dest.join(implicit)), mode(&reference), "{implicit}");
    }
    // Stored modes and directories that were already there are left alone.
    assert_eq!(mode(&dest.join("lib/app/ebin")), 0o750);
    assert_eq!(mode(&kept), 0o700);
    assert_eq!(
        ls(&dest).unwrap().len(),
        4,
        "the probe directory is removed"
    );
}

/// An existing directory that the archive makes read-only does not keep what is
/// created below it owner-only.
#[test]
#[cfg(unix)]
fn test_unzip_directories_below_one_the_archive_makes_read_only() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("tool.zip");
    let mut zip = zip::ZipWriter::new(File::create(&archive).unwrap());
    let options = zip::write::SimpleFileOptions::default();
    zip.add_directory("parent", options.unix_permissions(0o555))
        .unwrap();
    zip.start_file("parent/child/file", options).unwrap();
    zip.finish().unwrap();

    let dest = dir.path().join("out");
    let parent = dest.join("parent");
    std::fs::create_dir_all(&parent).unwrap();

    unzip(&archive, &dest, &ExtractOptions::default()).unwrap();

    let mode = |path: &Path| path.metadata().unwrap().permissions().mode() & 0o7777;
    let reference = dir.path().join("reference");
    std::fs::create_dir(&reference).unwrap();
    assert_eq!(mode(&parent.join("child")), mode(&reference));
    assert_eq!(mode(&parent), 0o555);
    // So the temporary directory can be removed.
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// A link to an absolute path, such as the one to a system library in V's macOS
/// archives, is left out on every platform, and the rest is unpacked.
#[test]
fn test_unzip_leaves_out_links_to_absolute_paths() {
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("v.zip");
    let mut zip = zip::ZipWriter::new(File::create(&archive).unwrap());
    let options = zip::write::SimpleFileOptions::default();
    zip.add_symlink(
        "v/lib/libc.dylib",
        "/System/DriverKit/usr/lib/libSystem.dylib",
        options,
    )
    .unwrap();
    // Windows may not allow making links.
    if cfg!(unix) {
        zip.add_symlink("v/lib/libgc.dylib", "libgc.1.dylib", options)
            .unwrap();
    }
    for file in ["v/lib/libgc.1.dylib", "v/v"] {
        zip.start_file(file, options).unwrap();
        zip.write_all(file.as_bytes()).unwrap();
    }
    zip.finish().unwrap();

    let dest = dir.path().join("out");
    let opts = ExtractOptions {
        strip_components: 1,
        ..Default::default()
    };
    unzip(&archive, &dest, &opts).unwrap();

    assert_eq!(std::fs::read_to_string(dest.join("v")).unwrap(), "v/v");
    let lib = dest.join("lib");
    assert!(lib.join("libc.dylib").symlink_metadata().is_err());
    assert!(lib.join("libgc.1.dylib").is_file());
    if cfg!(unix) {
        assert_eq!(
            std::fs::read_link(lib.join("libgc.dylib")).unwrap(),
            Path::new("libgc.1.dylib")
        );
    }
}

/// No order or spelling of entries lets an archive use a link to an absolute
/// path, or one it is left with, to write or chmod outside the destination.
#[cfg(unix)]
#[test]
fn test_unzip_links_to_absolute_paths_give_no_way_out() {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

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
        if unzip(&archive, &dest, &ExtractOptions::default()).is_ok() {
            ensure_symlinks_stay_within(&dest).unwrap();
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
#[cfg(unix)]
#[test]
fn test_unzip_leaving_out_a_link_keeps_the_rest_as_it_was() {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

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
    unzip(&archive, &dest, &ExtractOptions::default()).unwrap();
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
    assert!(unzip(&archive, &dest, &ExtractOptions::default()).is_err());
}

/// Entries that share their data would fill the disk when the archive is copied
/// without its links to absolute paths.
#[test]
fn test_unzip_refuses_shared_data_next_to_an_absolute_link() {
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
    assert!(unzip(&archive, &dest, &ExtractOptions::default()).is_err());
    assert!(!dest.exists());
}

/// A new directory takes the default ACL of the directory it is created under,
/// which can be stricter than the destination's.
#[test]
#[cfg(target_os = "linux")]
fn test_unzip_directories_follow_the_default_acl_of_their_parent() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("out");
    let private = dest.join("private");
    std::fs::create_dir_all(&private).unwrap();
    // Version 2, then `user::rwx`, `group::---` and `other::---`.
    let mut acl = 2u32.to_le_bytes().to_vec();
    for (tag, perm) in [(0x01u16, 7u16), (0x04, 0), (0x20, 0)] {
        acl.extend(tag.to_le_bytes());
        acl.extend(perm.to_le_bytes());
        acl.extend(u32::MAX.to_le_bytes());
    }
    if let Err(err) = xattr::set(&private, "system.posix_acl_default", &acl) {
        eprintln!("skipping: no default ACLs here: {err}");
        return;
    }

    let archive = dir.path().join("tool.zip");
    let mut zip = zip::ZipWriter::new(File::create(&archive).unwrap());
    zip.start_file(
        "private/new/deep/file",
        zip::write::SimpleFileOptions::default(),
    )
    .unwrap();
    zip.finish().unwrap();

    unzip(&archive, &dest, &ExtractOptions::default()).unwrap();

    for new in ["private/new", "private/new/deep"] {
        let mode = dest.join(new).metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "{new}");
    }
}

#[test]
fn test_extract_archive_7z_dest_with_parent_dir() {
    use tempfile::tempdir;

    let dir = tempdir().unwrap();
    let src_dir = dir.path().join("src");
    std::fs::create_dir_all(src_dir.join("pkg")).unwrap();
    std::fs::write(src_dir.join("pkg").join("tool"), "hello world").unwrap();
    let archive_path = dir.path().join("test.7z");
    sevenz_rust2::compress_to_path(&src_dir, &archive_path).unwrap();

    // a localized mise under a subdirectory has a data dir like `tools/../.mise`
    std::fs::create_dir_all(dir.path().join("tools")).unwrap();
    let dest_dir = dir.path().join("tools").join("..").join("out_dir");
    extract_archive(
        &archive_path,
        &dest_dir,
        ExtractionFormat::SevenZip,
        &ExtractOptions::default(),
    )
    .unwrap();

    let content = std::fs::read_to_string(dir.path().join("out_dir/pkg/tool")).unwrap();
    assert_eq!(content, "hello world");
}

#[test]
fn test_extract_archive_7z() {
    use std::io::Cursor;
    use tempfile::tempdir;

    let dir = tempdir().unwrap();
    let src_dir = dir.path().join("src");
    let pkg_dir = src_dir.join("pkg");
    let archive_path = dir.path().join("test.7z");
    let dest_dir = dir.path().join("out_dir");
    let stripped_dest_dir = dir.path().join("stripped_out_dir");
    let backslash_archive_path = dir.path().join("backslash.7z");
    let backslash_dest_dir = dir.path().join("backslash_out_dir");
    let traversal_archive_path = dir.path().join("traversal.7z");
    let traversal_dest_dir = dir.path().join("traversal_out_dir");
    let traversal_target_path = dir.path().join("traversal_target");
    let absolute_archive_path = dir.path().join("absolute.7z");
    let absolute_dest_dir = dir.path().join("absolute_out_dir");
    let absolute_target_path = dir.path().join("absolute_target");

    std::fs::create_dir_all(&pkg_dir).unwrap();
    std::fs::write(pkg_dir.join("tool"), "hello world").unwrap();
    sevenz_rust2::compress_to_path(&src_dir, &archive_path).unwrap();

    let contents = inspect_7z_contents(&archive_path).unwrap();
    assert!(contents.contains(&("pkg".to_string(), true)));
    assert!(should_strip_components(&archive_path, ExtractionFormat::SevenZip).unwrap());

    extract_archive(
        &archive_path,
        &dest_dir,
        ExtractionFormat::SevenZip,
        &ExtractOptions::default(),
    )
    .unwrap();

    let extracted_path = dest_dir.join("pkg").join("tool");
    assert!(extracted_path.exists());
    assert!(extracted_path.is_file());
    let content = std::fs::read_to_string(&extracted_path).unwrap();
    assert_eq!(content, "hello world");

    extract_archive(
        &archive_path,
        &stripped_dest_dir,
        ExtractionFormat::SevenZip,
        &ExtractOptions {
            strip_components: 1,
            ..Default::default()
        },
    )
    .unwrap();

    let stripped_path = stripped_dest_dir.join("tool");
    assert!(stripped_path.exists());
    assert!(stripped_path.is_file());
    assert!(!stripped_dest_dir.join("pkg").exists());
    let content = std::fs::read_to_string(&stripped_path).unwrap();
    assert_eq!(content, "hello world");

    let mut backslash_archive =
        sevenz_rust2::ArchiveWriter::create(&backslash_archive_path).unwrap();
    backslash_archive
        .push_archive_entry(
            sevenz_rust2::ArchiveEntry::new_file("pkg\\tool"),
            Some(Cursor::new(b"hello world")),
        )
        .unwrap();
    backslash_archive.finish().unwrap();

    let contents = inspect_7z_contents(&backslash_archive_path).unwrap();
    assert!(contents.contains(&("pkg".to_string(), true)));
    assert!(should_strip_components(&backslash_archive_path, ExtractionFormat::SevenZip).unwrap());

    extract_archive(
        &backslash_archive_path,
        &backslash_dest_dir,
        ExtractionFormat::SevenZip,
        &ExtractOptions {
            strip_components: 1,
            ..Default::default()
        },
    )
    .unwrap();

    let backslash_stripped_path = backslash_dest_dir.join("tool");
    assert!(backslash_stripped_path.exists());
    assert!(backslash_stripped_path.is_file());
    assert!(!backslash_dest_dir.join("pkg").exists());
    let content = std::fs::read_to_string(&backslash_stripped_path).unwrap();
    assert_eq!(content, "hello world");

    let mut traversal_archive =
        sevenz_rust2::ArchiveWriter::create(&traversal_archive_path).unwrap();
    traversal_archive
        .push_archive_entry(
            sevenz_rust2::ArchiveEntry::new_file("../traversal_target"),
            Some(Cursor::new(b"malicious")),
        )
        .unwrap();
    traversal_archive.finish().unwrap();

    let err = extract_archive(
        &traversal_archive_path,
        &traversal_dest_dir,
        ExtractionFormat::SevenZip,
        &ExtractOptions::default(),
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("escapes"), "{err:#}");
    assert!(!traversal_target_path.exists());

    let mut absolute_archive = sevenz_rust2::ArchiveWriter::create(&absolute_archive_path).unwrap();
    absolute_archive
        .push_archive_entry(
            sevenz_rust2::ArchiveEntry::new_file(&absolute_target_path.to_string_lossy()),
            Some(Cursor::new(b"malicious")),
        )
        .unwrap();
    absolute_archive.finish().unwrap();

    let err = extract_archive(
        &absolute_archive_path,
        &absolute_dest_dir,
        ExtractionFormat::SevenZip,
        &ExtractOptions::default(),
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("escapes"), "{err:#}");
    assert!(!absolute_target_path.exists());
}

fn appledouble_tar(sidecar: &[u8]) -> Vec<u8> {
    let mut builder = jdx_tar::Builder::new(Vec::new());
    for (name, contents) in [("pkg/data.pak", &b"data"[..]), ("pkg/._data.pak", sidecar)] {
        let mut header = jdx_tar::Header::new_gnu(EntryType::File);
        header.set_size(contents.len() as u64);
        header.set_mode(0o644);
        builder.append_data(&mut header, name, contents).unwrap();
    }
    builder.into_inner().unwrap()
}

#[test]
fn test_is_appledouble_name() {
    for name in ["._a", "dir/._a.pak", "._.hidden", "._a b"] {
        assert!(is_appledouble_name(Path::new(name)), "{name}");
    }
    // `._.` and `._..` would make the merge target the directory itself or its parent.
    for name in ["a", ".a", "_a", "._", "._.", "dir/._..", "dir/._"] {
        assert!(!is_appledouble_name(Path::new(name)), "{name}");
    }
}

/// Archives `pkg/` with the system `tar`, which stores a file's xattrs as `._*` entries.
#[cfg(target_os = "macos")]
fn macos_tar_with_xattr(dir: &Path) -> PathBuf {
    use std::process::Command;

    let pkg = dir.join("src/pkg");
    std::fs::create_dir_all(&pkg).unwrap();
    std::fs::write(pkg.join("data.pak"), b"data").unwrap();
    let status = Command::new("/usr/bin/xattr")
        .args(["-w", "com.example.sig", "sealed"])
        .arg(pkg.join("data.pak"))
        .status()
        .unwrap();
    assert!(status.success());
    let archive_path = dir.join("bundle.tar");
    let status = Command::new("/usr/bin/tar")
        .env_remove("COPYFILE_DISABLE")
        .arg("-cf")
        .arg(&archive_path)
        .arg("-C")
        .arg(dir.join("src"))
        .arg("pkg")
        .status()
        .unwrap();
    assert!(status.success());
    // Not `tar -tf`: macOS tar folds AppleDouble entries into their files when listing.
    let has_sidecar = jdx_tar::Archive::new(File::open(&archive_path).unwrap())
        .entries()
        .unwrap()
        .any(|entry| entry.unwrap().path().unwrap().ends_with("pkg/._data.pak"));
    assert!(has_sidecar, "tar did not write an AppleDouble entry");
    archive_path
}

#[cfg(target_os = "macos")]
fn xattr_of(path: &Path, name: &str) -> String {
    let out = std::process::Command::new("/usr/bin/xattr")
        .args(["-p", name])
        .arg(path)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{name} is missing on {}",
        path.display()
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
#[cfg(target_os = "macos")]
fn test_extract_archive_folds_appledouble_sidecars_into_their_files() {
    let dir = tempfile::tempdir().unwrap();
    let archive_path = macos_tar_with_xattr(dir.path());
    let dest_dir = dir.path().join("out");

    extract_archive(
        &archive_path,
        &dest_dir,
        ExtractionFormat::Tar,
        &ExtractOptions::default(),
    )
    .unwrap();

    let data = dest_dir.join("pkg/data.pak");
    assert_eq!(std::fs::read(&data).unwrap(), b"data");
    assert_eq!(xattr_of(&data, "com.example.sig"), "sealed");
    assert!(!dest_dir.join("pkg/._data.pak").exists());
}

#[test]
#[cfg(target_os = "macos")]
fn test_extract_archive_folds_appledouble_sidecars_when_stripping() {
    let dir = tempfile::tempdir().unwrap();
    let archive_path = macos_tar_with_xattr(dir.path());
    let dest_dir = dir.path().join("out");

    extract_archive(
        &archive_path,
        &dest_dir,
        ExtractionFormat::Tar,
        &ExtractOptions {
            strip_components: 1,
            ..Default::default()
        },
    )
    .unwrap();

    let data = dest_dir.join("data.pak");
    assert_eq!(xattr_of(&data, "com.example.sig"), "sealed");
    assert!(!dest_dir.join("._data.pak").exists());
}

/// Off macOS a valid sidecar is removed, so that an unpack leaves the same files there as on
/// macOS, which folds it into its file.
#[test]
#[cfg(not(target_os = "macos"))]
fn test_extract_archive_removes_appledouble_sidecars() {
    let dir = tempfile::tempdir().unwrap();
    let archive_path = dir.path().join("bundle.tar");
    let dest_dir = dir.path().join("out");
    let mut sidecar = vec![0x00, 0x05, 0x16, 0x07];
    sidecar.extend(b"xattrs");
    std::fs::write(&archive_path, appledouble_tar(&sidecar)).unwrap();

    extract_archive(
        &archive_path,
        &dest_dir,
        ExtractionFormat::Tar,
        &ExtractOptions::default(),
    )
    .unwrap();

    assert_eq!(
        std::fs::read(dest_dir.join("pkg/data.pak")).unwrap(),
        b"data"
    );
    assert!(!dest_dir.join("pkg/._data.pak").exists());
}

/// A sidecar in a directory the archive makes read-only is removed too: directories get their
/// archived modes only after the sidecars are gone.
#[test]
#[cfg(unix)]
fn test_extract_archive_removes_appledouble_sidecars_in_read_only_dirs() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let archive_path = dir.path().join("bundle.tar");
    let dest_dir = dir.path().join("out");
    let mut builder = jdx_tar::Builder::new(Vec::new());
    let mut header = jdx_tar::Header::new_gnu(EntryType::Directory);
    header.set_size(0);
    header.set_mode(0o555);
    builder
        .append_data(&mut header, "pkg/", std::io::empty())
        .unwrap();
    let mut sidecar = vec![0x00, 0x05, 0x16, 0x07];
    sidecar.extend(b"xattrs");
    for (name, contents) in [("pkg/data.pak", &b"data"[..]), ("pkg/._data.pak", &sidecar)] {
        let mut header = jdx_tar::Header::new_gnu(EntryType::File);
        header.set_size(contents.len() as u64);
        header.set_mode(0o644);
        builder.append_data(&mut header, name, contents).unwrap();
    }
    std::fs::write(&archive_path, builder.into_inner().unwrap()).unwrap();

    extract_archive(
        &archive_path,
        &dest_dir,
        ExtractionFormat::Tar,
        &ExtractOptions::default(),
    )
    .unwrap();

    let pkg = dest_dir.join("pkg");
    let mode = std::fs::metadata(&pkg).unwrap().permissions().mode() & 0o777;
    // Writable again so that the temporary directory can be removed.
    std::fs::set_permissions(&pkg, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(mode, 0o555);
    assert_eq!(std::fs::read(pkg.join("data.pak")).unwrap(), b"data");
    assert!(!pkg.join("._data.pak").exists());
}

#[test]
fn test_extract_archive_keeps_files_that_are_not_appledouble() {
    let dir = tempfile::tempdir().unwrap();
    let archive_path = dir.path().join("bundle.tar");
    let dest_dir = dir.path().join("out");
    std::fs::write(&archive_path, appledouble_tar(b"not appledouble")).unwrap();

    extract_archive(
        &archive_path,
        &dest_dir,
        ExtractionFormat::Tar,
        &ExtractOptions::default(),
    )
    .unwrap();

    assert_eq!(
        std::fs::read(dest_dir.join("pkg/._data.pak")).unwrap(),
        b"not appledouble"
    );
}

#[test]
fn test_extract_archive_ignores_malformed_non_sparse_pax_metadata() {
    use tempfile::tempdir;

    let dir = tempdir().unwrap();
    let archive_path = dir.path().join("pax-xattr.tar");
    let dest_dir = dir.path().join("out");
    let mut builder = jdx_tar::Builder::new(Vec::new());

    let key = "LIBARCHIVE.xattr.com.apple.cs.CodeSignature";
    let value = b"signature\nmetadata";
    let rest_len = 3 + key.len() + value.len();
    let mut digits = 1;
    while (rest_len + digits).to_string().len() != digits {
        digits += 1;
    }
    let record_len = rest_len + digits;
    let mut pax = format!("{record_len} {key}=").into_bytes();
    pax.extend_from_slice(value);
    pax.push(b'\n');
    // Build the raw PAX record under a neutral extension flag, then rewrite
    // the type byte and checksum. jdx-tar's logical writer deliberately
    // rejects raw extension headers, while this test specifically needs a
    // malformed raw PAX fixture to exercise the reader.
    let mut pax_header = jdx_tar::Header::new_gnu(EntryType::Other(b'X'));
    pax_header.set_size(pax.len() as u64);
    builder
        .append_data(&mut pax_header, "pax-xattr", pax.as_slice())
        .unwrap();

    let contents = b"hello world";
    let mut header = jdx_tar::Header::new_gnu(EntryType::File);
    header.set_size(contents.len() as u64);
    header.set_mode(0o755);
    builder
        .append_data(&mut header, "tool", contents.as_slice())
        .unwrap();
    let mut archive = builder.into_inner().unwrap();

    archive[156] = b'x';
    archive[257..265].copy_from_slice(b"ustar\x0000");
    archive[148..156].fill(b' ');
    let checksum = archive[..512]
        .iter()
        .map(|byte| u64::from(*byte))
        .sum::<u64>();
    archive[148..156].copy_from_slice(format!("{checksum:06o}\0 ").as_bytes());
    std::fs::write(&archive_path, archive).unwrap();

    extract_archive(
        &archive_path,
        &dest_dir,
        ExtractionFormat::Tar,
        &ExtractOptions::default(),
    )
    .unwrap();

    assert_eq!(std::fs::read(dest_dir.join("tool")).unwrap(), contents);
}

#[test]
#[cfg(unix)]
fn test_extract_archive_handles_pax_sparse_tar() {
    use std::io::{Seek, SeekFrom, Write};
    use std::process::Command;
    use tempfile::tempdir;

    if Command::new("tar").arg("--version").output().is_err() {
        return;
    }

    let dir = tempdir().unwrap();
    let src_dir = dir.path().join("src").join("pkg");
    let archive_path = dir.path().join("sparse.tar");
    let dest_dir = dir.path().join("out");
    let disk_path = src_dir.join("disk.img");

    std::fs::create_dir_all(&src_dir).unwrap();
    let mut disk = File::create(&disk_path).unwrap();
    disk.write_all(b"begin").unwrap();
    disk.seek(SeekFrom::Start(10 * 1024 * 1024 - 3)).unwrap();
    disk.write_all(b"end").unwrap();
    disk.flush().unwrap();

    let status = Command::new("tar")
        .arg("--sparse")
        .arg("--format=posix")
        .arg("-cf")
        .arg(&archive_path)
        .arg("-C")
        .arg(dir.path().join("src"))
        .arg("pkg")
        .status()
        .unwrap();

    if !status.success() {
        return;
    }

    let archive_contents = std::fs::read(&archive_path).unwrap();
    if !archive_contents
        .windows(b"GNU.sparse.".len())
        .any(|window| window == b"GNU.sparse.")
    {
        return;
    }

    extract_archive(
        &archive_path,
        &dest_dir,
        ExtractionFormat::Tar,
        &ExtractOptions::default(),
    )
    .unwrap();

    let extracted_disk = dest_dir.join("pkg").join("disk.img");
    assert_eq!(
        std::fs::metadata(&extracted_disk).unwrap().len(),
        10 * 1024 * 1024
    );
    let mut extracted = File::open(&extracted_disk).unwrap();
    let mut buf = [0; 5];
    extracted.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"begin");
    extracted
        .seek(SeekFrom::Start(10 * 1024 * 1024 - 3))
        .unwrap();
    let mut buf = [0; 3];
    extracted.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"end");
    assert!(!WalkDir::new(&dest_dir).into_iter().any(|entry| {
        entry
            .ok()
            .and_then(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .map(|name| name.starts_with("GNUSparseFile."))
            })
            .is_some_and(|matches| matches)
    }));
}

#[test]
fn test_untar_rejects_single_file_compression() {
    use tempfile::tempdir;

    let dir = tempdir().unwrap();
    let src_path = dir.path().join("test.gz");
    let dest_path = dir.path().join("test-out");
    let err = untar(
        &src_path,
        &dest_path,
        ExtractionFormat::Gz,
        &ExtractOptions::default(),
    )
    .unwrap_err();

    assert!(
        format!("{err:#}").contains("untar only supports tar formats"),
        "{err:#}"
    );
}

#[test]
fn test_unsupported_extraction_formats_error_clearly() {
    use tempfile::NamedTempFile;
    use tempfile::tempdir;

    let archive = NamedTempFile::new().unwrap();
    let dest = tempdir().unwrap();

    let err = extract_archive(
        archive.path(),
        dest.path(),
        ExtractionFormat::TarBr,
        &ExtractOptions::default(),
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("tar.br format not supported"));

    let err = extract_archive(
        archive.path(),
        dest.path(),
        ExtractionFormat::Rar,
        &ExtractOptions::default(),
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("rar format not supported"));

    let err = decompress_file(
        archive.path(),
        dest.path().join("tool").as_path(),
        ExtractionFormat::Lz4,
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("lz4 format not supported"));
}

#[cfg(windows)]
#[test]
fn test_reset_dir_mtime_to_now_handles_read_only_files() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("commit-graph");
    fs::write(&file, "x").unwrap();
    let old_mtime = std::time::UNIX_EPOCH;
    set_times(&file, Some(old_mtime), Some(old_mtime)).unwrap();
    let mut permissions = file.metadata().unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&file, permissions).unwrap();

    reset_dir_mtime_to_now(dir.path()).unwrap();

    let metadata = file.metadata().unwrap();
    assert!(metadata.permissions().readonly());
    assert_ne!(metadata.modified().unwrap(), old_mtime);
}

#[test]
fn test_limited_reader_fails_past_its_limit() {
    let read = |len, limit| {
        let mut reader = LimitedReader::new(std::io::repeat(0).take(len), limit);
        std::io::copy(&mut reader, &mut std::io::sink())
    };

    assert_eq!(read(10, 10).unwrap(), 10);
    let err = read(11, 10).unwrap_err();
    assert!(err.to_string().contains("extract_max_ratio"), "{err}");
}

#[test]
fn test_extract_limit_follows_the_input_size_and_the_setting() {
    use confique::Layer;

    let _lock = crate::testing::lock_ignoring_poison(&crate::testing::SETTINGS_LOCK);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tool.gz");
    let file = File::create(&path).unwrap();

    assert_eq!(extract_limit(&path).unwrap(), EXTRACT_MIN_LIMIT);
    file.set_len(EXTRACT_MIN_LIMIT).unwrap();
    assert_eq!(extract_limit(&path).unwrap(), 100 * EXTRACT_MIN_LIMIT);

    let mut settings = mise_settings::SettingsPartial::empty();
    settings.extract_max_ratio = Some(0);
    crate::testing::reset_settings(Some(settings));
    let limit = extract_limit(&path);
    crate::testing::reset_settings(None);
    assert_eq!(limit.unwrap(), u64::MAX);
}

#[test]
fn test_extract_limit_is_shared_by_its_readers() {
    let read = |limit: &mut ExtractLimit, len| {
        std::io::copy(
            &mut limit.reader(std::io::repeat(0).take(len)),
            &mut std::io::sink(),
        )
    };

    let mut limit = ExtractLimit::of(10);
    assert_eq!(read(&mut limit, 6).unwrap(), 6);
    assert_eq!(read(&mut limit, 4).unwrap(), 4);
    // Neither reader is over the limit alone.
    let err = read(&mut limit, 1).unwrap_err();
    assert_eq!(
        err.to_string(),
        "unpacked size exceeds 10 bytes, the limit set by the extract_max_ratio setting"
    );

    // Bytes counted without a reader draw on the same limit.
    let mut limit = ExtractLimit::of(10);
    limit.take(4).unwrap();
    assert_eq!(read(&mut limit, 6).unwrap(), 6);
    let err = limit.take(1).unwrap_err();
    assert!(err.to_string().contains("exceeds 10 bytes"), "{err}");
}

#[test]
fn test_extract_limit_for_inputs_is_that_of_their_combined_size() {
    let _lock = crate::testing::lock_ignoring_poison(&crate::testing::SETTINGS_LOCK);
    let dir = tempfile::tempdir().unwrap();
    let paths = ["a.tar.gz", "b.tar.gz"].map(|name| dir.path().join(name));
    for path in &paths {
        File::create(path)
            .unwrap()
            .set_len(EXTRACT_MIN_LIMIT)
            .unwrap();
    }
    let read = |limit: &mut ExtractLimit, len| {
        std::io::copy(
            &mut limit.reader(std::io::repeat(0).take(len)),
            &mut std::io::sink(),
        )
    };

    let mut limit = ExtractLimit::for_inputs(&paths).unwrap();
    read(&mut limit, 200 * EXTRACT_MIN_LIMIT).unwrap();
    assert!(read(&mut limit, 1).is_err());

    // Small archives share one minimum, however many there are.
    for path in &paths {
        File::create(path).unwrap();
    }
    let mut limit = ExtractLimit::for_inputs(&paths).unwrap();
    read(&mut limit, EXTRACT_MIN_LIMIT).unwrap();
    assert!(read(&mut limit, 1).is_err());
}

/// One byte more of zeroes than a small download may unpack to.
fn bomb_payload() -> impl Read {
    std::io::repeat(0).take(EXTRACT_MIN_LIMIT + 1)
}

#[test]
fn test_decompress_file_refuses_a_bomb() {
    let _lock = crate::testing::lock_ignoring_poison(&crate::testing::SETTINGS_LOCK);
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("tool");
    let create = |name: &str| File::create(dir.path().join(name)).unwrap();

    let mut gz = flate2::write::GzEncoder::new(create("tool.gz"), flate2::Compression::fast());
    std::io::copy(&mut bomb_payload(), &mut gz).unwrap();
    gz.finish().unwrap();
    let mut xz = xz2::write::XzEncoder::new(create("tool.xz"), 0);
    std::io::copy(&mut bomb_payload(), &mut xz).unwrap();
    xz.finish().unwrap();
    zstd::stream::copy_encode(bomb_payload(), create("tool.zst"), 1).unwrap();
    let mut bz2 = bzip2::write::BzEncoder::new(create("tool.bz2"), bzip2::Compression::fast());
    std::io::copy(&mut bomb_payload(), &mut bz2).unwrap();
    bz2.finish().unwrap();

    for format in [
        ExtractionFormat::Gz,
        ExtractionFormat::Xz,
        ExtractionFormat::Zst,
        ExtractionFormat::Bz2,
    ] {
        let src = dir.path().join(format!("tool.{format}"));
        let err = decompress_file(&src, &dest, format).unwrap_err();
        assert!(format!("{err:#}").contains("extract_max_ratio"), "{err:#}");
        assert!(dest.metadata().unwrap().len() <= EXTRACT_MIN_LIMIT);
    }
}

#[test]
fn test_extract_archive_refuses_a_bomb() {
    use confique::Layer;

    let _lock = crate::testing::lock_ignoring_poison(&crate::testing::SETTINGS_LOCK);
    let dir = tempfile::tempdir().unwrap();

    let tar_path = dir.path().join("tool.tar.zst");
    let encoder = zstd::Encoder::new(File::create(&tar_path).unwrap(), 1).unwrap();
    let mut builder = jdx_tar::Builder::new(encoder);
    let mut header = jdx_tar::Header::new_gnu(EntryType::File);
    header.set_size(EXTRACT_MIN_LIMIT + 1);
    header.set_mode(0o755);
    builder
        .append_data(&mut header, "tool", bomb_payload())
        .unwrap();
    builder.into_inner().unwrap().finish().unwrap();

    let zip_path = dir.path().join("tool.zip");
    let mut zip = zip::ZipWriter::new(File::create(&zip_path).unwrap());
    zip.start_file("tool", zip::write::SimpleFileOptions::default())
        .unwrap();
    std::io::copy(&mut bomb_payload(), &mut zip).unwrap();
    zip.finish().unwrap();

    // Three central directory records that all point at one member, each well
    // under the limit on its own.
    let overlapping_zip_path = dir.path().join("overlapping.zip");
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for name in ["a", "b", "c"] {
        zip.start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        std::io::copy(
            &mut std::io::repeat(0).take(EXTRACT_MIN_LIMIT / 2),
            &mut zip,
        )
        .unwrap();
    }
    let mut bytes = zip.finish().unwrap().into_inner();
    for i in 0..bytes.len() - 46 {
        if bytes[i..].starts_with(b"PK\x01\x02") {
            bytes[i + 42..i + 46].fill(0);
        }
    }
    std::fs::write(&overlapping_zip_path, bytes).unwrap();

    let sevenz_path = dir.path().join("tool.7z");
    let src_dir = dir.path().join("src");
    std::fs::create_dir(&src_dir).unwrap();
    let file = File::create(src_dir.join("tool")).unwrap();
    file.set_len(EXTRACT_MIN_LIMIT + 1).unwrap();
    sevenz_rust2::compress_to_path(&src_dir, &sevenz_path).unwrap();

    for (archive, format) in [
        (&tar_path, ExtractionFormat::TarZst),
        (&zip_path, ExtractionFormat::Zip),
        (&overlapping_zip_path, ExtractionFormat::Zip),
        (&sevenz_path, ExtractionFormat::SevenZip),
    ] {
        let dest = dir.path().join("out");
        let err = extract_archive(archive, &dest, format, &ExtractOptions::default()).unwrap_err();
        assert!(
            format!("{err:#}").contains("extract_max_ratio"),
            "{}: {err:#}",
            archive.display()
        );
        let _ = std::fs::remove_dir_all(&dest);
    }

    // Unlimited, the same tar unpacks.
    let mut settings = mise_settings::SettingsPartial::empty();
    settings.extract_max_ratio = Some(0);
    crate::testing::reset_settings(Some(settings));
    let dest = dir.path().join("unlimited");
    let result = extract_archive(
        &tar_path,
        &dest,
        ExtractionFormat::TarZst,
        &ExtractOptions::default(),
    );
    crate::testing::reset_settings(None);
    result.unwrap();
    assert_eq!(
        dest.join("tool").metadata().unwrap().len(),
        EXTRACT_MIN_LIMIT + 1
    );
}

/// A 7z archive of one stored file `tool`, whose header is packed with bzip2
/// and has `padding` zero bytes after its end marker, which readers ignore.
fn sevenz_with_padded_packed_header(padding: usize) -> Vec<u8> {
    const COPY: &[u8] = &[0x00];
    const BZIP2: &[u8] = &[0x04, 0x02, 0x02];
    fn number(n: usize) -> Vec<u8> {
        let mut number = vec![0xff];
        number.extend((n as u64).to_le_bytes());
        number
    }
    fn crc(bytes: &[u8]) -> [u8; 4] {
        let mut crc = flate2::Crc::new();
        crc.update(bytes);
        crc.sum().to_le_bytes()
    }
    // One packed stream of `sizes.0` bytes at `pack_pos`, and one folder whose
    // one coder unpacks it to `sizes.1` bytes.
    fn streams_info(pack_pos: usize, coder: &[u8], sizes: (usize, usize)) -> Vec<u8> {
        let mut info = vec![0x06];
        info.extend(number(pack_pos));
        info.extend([1, 0x09]);
        info.extend(number(sizes.0));
        info.extend([0x00, 0x07, 0x0b, 1, 0x00, 1, coder.len() as u8]);
        info.extend(coder);
        info.push(0x0c);
        info.extend(number(sizes.1));
        info.push(0x00);
        info
    }

    let tool = b"#!/bin/sh\necho tool\n";
    let name = "tool\0".encode_utf16().flat_map(u16::to_le_bytes);
    let mut header = vec![0x01, 0x04];
    header.extend(streams_info(0, COPY, (tool.len(), tool.len())));
    header.extend([0x08, 0x00, 0x00]); // empty sub-streams info, end of streams info
    header.extend([0x05, 1, 0x11, 11, 0x00]); // one file, and its name
    header.extend(name);
    header.extend([0x00, 0x00]); // end of files info, end of header
    let unpack_size = header.len() + padding;
    header.resize(unpack_size, 0);
    let mut packed_header = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::best());
    packed_header.write_all(&header).unwrap();
    let packed_header = packed_header.finish().unwrap();

    let packed_sizes = (packed_header.len(), unpack_size);
    let mut encoded_header = vec![0x17];
    encoded_header.extend(streams_info(tool.len(), BZIP2, packed_sizes));
    encoded_header.push(0x00);
    let mut start_header = Vec::new();
    start_header.extend(((tool.len() + packed_header.len()) as u64).to_le_bytes());
    start_header.extend((encoded_header.len() as u64).to_le_bytes());
    start_header.extend(crc(&encoded_header));

    let mut archive = b"7z\xbc\xaf\x27\x1c\x00\x04".to_vec();
    archive.extend(crc(&start_header));
    archive.extend(start_header);
    archive.extend(tool);
    archive.extend(packed_header);
    archive.extend(encoded_header);
    archive
}

/// sevenz-rust2 unpacks a packed header into memory before it yields an entry,
/// so the limit has to hold for the size the archive declares for it.
#[test]
fn test_7z_refuses_a_packed_header_bomb() {
    use confique::Layer;

    let _lock = crate::testing::lock_ignoring_poison(&crate::testing::SETTINGS_LOCK);
    let dir = tempfile::tempdir().unwrap();
    let extract = |archive: &Path, dest: &str| {
        extract_archive(
            archive,
            &dir.path().join(dest),
            ExtractionFormat::SevenZip,
            &ExtractOptions::default(),
        )
    };

    let plain_path = dir.path().join("plain.7z");
    std::fs::write(&plain_path, sevenz_with_padded_packed_header(0)).unwrap();
    assert_eq!(
        inspect_7z_contents(&plain_path).unwrap(),
        vec![("tool".to_string(), false)]
    );
    extract(&plain_path, "plain").unwrap();
    assert!(dir.path().join("plain/tool").exists());

    // An archive of many files, whose header sevenz-rust2 packs as 7-Zip does.
    let src_dir = dir.path().join("src");
    std::fs::create_dir(&src_dir).unwrap();
    for i in 0..32 {
        std::fs::write(src_dir.join(format!("tool-{i}")), "hello world").unwrap();
    }
    let written_path = dir.path().join("written.7z");
    sevenz_rust2::compress_to_path(&src_dir, &written_path).unwrap();
    let written = std::fs::read(&written_path).unwrap();
    let header_at = 32 + u64::from_le_bytes(written[12..20].try_into().unwrap()) as usize;
    assert_eq!(written[header_at], 0x17);
    assert_eq!(inspect_7z_contents(&written_path).unwrap().len(), 2);
    extract(&written_path, "written").unwrap();
    assert!(dir.path().join("written/tool-31").exists());

    let bomb_path = dir.path().join("bomb.7z");
    let bomb = sevenz_with_padded_packed_header(EXTRACT_MIN_LIMIT as usize);
    assert!(bomb.len() < 1024);
    std::fs::write(&bomb_path, &bomb).unwrap();
    for result in [
        inspect_7z_contents(&bomb_path).map(drop),
        extract(&bomb_path, "bomb"),
    ] {
        let err = result.unwrap_err();
        assert!(format!("{err:#}").contains("extract_max_ratio"), "{err:#}");
    }

    // Without a start header sevenz-rust2 looks for a header itself.
    let headless_path = dir.path().join("headless.7z");
    let mut headless = bomb;
    headless[8..32].fill(0);
    std::fs::write(&headless_path, headless).unwrap();
    for result in [
        inspect_7z_contents(&headless_path).map(drop),
        extract(&headless_path, "headless"),
    ] {
        let err = result.unwrap_err();
        assert!(format!("{err:#}").contains("no start header"), "{err:#}");
    }

    // Unlimited, the padded header is read and ignored.
    let mut settings = mise_settings::SettingsPartial::empty();
    settings.extract_max_ratio = Some(0);
    crate::testing::reset_settings(Some(settings));
    let result = extract(&bomb_path, "unlimited");
    crate::testing::reset_settings(None);
    result.unwrap();
    assert!(dir.path().join("unlimited/tool").exists());
}

#[test]
fn test_extract_budget_is_one_limit_for_all_its_archives() {
    use confique::Layer;

    let _lock = crate::testing::lock_ignoring_poison(&crate::testing::SETTINGS_LOCK);
    let dir = tempfile::tempdir().unwrap();
    // Two archives that each unpack to a bit over half the limit: each one
    // is within its own limit, and the two together are not.
    let unpack = |name: &str| {
        let archive = dir.path().join(format!("{name}.tar.zst"));
        let encoder = zstd::Encoder::new(File::create(&archive).unwrap(), 1).unwrap();
        let mut builder = jdx_tar::Builder::new(encoder);
        let mut header = jdx_tar::Header::new_gnu(EntryType::File);
        header.set_size(EXTRACT_MIN_LIMIT / 2 + 1);
        header.set_mode(0o755);
        builder
            .append_data(
                &mut header,
                name,
                std::io::repeat(0).take(EXTRACT_MIN_LIMIT / 2 + 1),
            )
            .unwrap();
        builder.into_inner().unwrap().finish().unwrap();
        let unpacked = dir.path().join(format!("{name}-tree"));
        extract_archive(
            &archive,
            &unpacked,
            ExtractionFormat::TarZst,
            &ExtractOptions::default(),
        )
        .unwrap();
        (archive, unpacked)
    };
    let (a, a_tree) = unpack("a");
    let (b, b_tree) = unpack("b");

    let mut budget = ExtractBudget::default();
    budget.add(&a, &a_tree).unwrap();
    let err = budget.add(&b, &b_tree).unwrap_err();
    assert!(format!("{err:#}").contains("extract_max_ratio"), "{err:#}");

    // Unlimited, the two fit.
    let mut settings = mise_settings::SettingsPartial::empty();
    settings.extract_max_ratio = Some(0);
    crate::testing::reset_settings(Some(settings));
    let mut budget = ExtractBudget::default();
    let result = budget
        .add(&a, &a_tree)
        .and_then(|()| budget.add(&b, &b_tree));
    crate::testing::reset_settings(None);
    result.unwrap();
}

/// `unzip` relies on the zip crate holding each entry to the size its central
/// directory record declares; summing those sizes is its whole bound.
#[test]
fn test_unzip_fails_an_entry_larger_than_it_declares() {
    let _lock = crate::testing::lock_ignoring_poison(&crate::testing::SETTINGS_LOCK);
    let dir = tempfile::tempdir().unwrap();
    let zip_path = dir.path().join("lying.zip");
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    zip.start_file("tool", zip::write::SimpleFileOptions::default())
        .unwrap();
    std::io::copy(&mut bomb_payload(), &mut zip).unwrap();
    let mut bytes = zip.finish().unwrap().into_inner();
    // Claim one byte in both the local and the central header.
    let central = bytes.windows(4).rposition(|w| w == b"PK\x01\x02").unwrap();
    for size_field in [22, central + 24] {
        bytes[size_field..size_field + 4].copy_from_slice(&1u32.to_le_bytes());
    }
    std::fs::write(&zip_path, bytes).unwrap();

    let dest = dir.path().join("out");
    assert!(
        extract_archive(
            &zip_path,
            &dest,
            ExtractionFormat::Zip,
            &ExtractOptions::default()
        )
        .is_err()
    );
    assert!(dest.join("tool").metadata().map_or(0, |m| m.len()) <= 1);
}

/// A tar of `pkg/bin/tool` and a hard link to `target` at `pkg/libexec/tool`, the shape of
/// the hard links in the pnpm release tarball.
fn hard_link_tar(target: &str) -> Vec<u8> {
    let mut builder = jdx_tar::Builder::new(Vec::new());
    let contents = b"#!/bin/sh\necho tool\n";
    let mut header = jdx_tar::Header::new_gnu(EntryType::File);
    header.set_size(contents.len() as u64);
    header.set_mode(0o755);
    builder
        .append_data(&mut header, "pkg/bin/tool", &contents[..])
        .unwrap();
    let mut header = jdx_tar::Header::new_gnu(EntryType::Hardlink);
    header.set_mode(0o755);
    builder
        .append_link(&mut header, "pkg/libexec/tool", target)
        .unwrap();
    builder.into_inner().unwrap()
}

#[test]
fn test_extract_archive_makes_hard_links() {
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("pkg.tar");
    let dest = dir.path().join("out");
    std::fs::write(&archive, hard_link_tar("pkg/bin/tool")).unwrap();
    // Where the filesystem refuses hard links (Android), extraction copies instead.
    let links_allowed = std::fs::hard_link(&archive, dir.path().join("probe")).is_ok();

    extract_archive(
        &archive,
        &dest,
        ExtractionFormat::Tar,
        &ExtractOptions::default(),
    )
    .unwrap();

    let tool = std::fs::read(dest.join("pkg/bin/tool")).unwrap();
    assert_eq!(std::fs::read(dest.join("pkg/libexec/tool")).unwrap(), tool);
    #[cfg(unix)]
    if links_allowed {
        assert_eq!(
            std::fs::metadata(dest.join("pkg/bin/tool")).unwrap().ino(),
            std::fs::metadata(dest.join("pkg/libexec/tool"))
                .unwrap()
                .ino()
        );
    }
    #[cfg(not(unix))]
    let _ = links_allowed;
}

/// The output of a hard link may already be a symlink, dangling or pointing at the target;
/// the copy fallback replaces it rather than following it.
#[cfg(unix)]
#[test]
fn test_untar_hard_link_copy_replaces_a_symlink_in_the_way() {
    for link in ["../bin/missing", "../bin/tool"] {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("out");
        std::fs::create_dir_all(dest.join("pkg/libexec")).unwrap();
        std::os::unix::fs::symlink(link, dest.join("pkg/libexec/tool")).unwrap();

        unpack_tar(
            hard_link_tar("pkg/bin/tool").as_slice(),
            &dest,
            true,
            false,
            u64::MAX,
        )
        .unwrap();

        let output = dest.join("pkg/libexec/tool");
        assert!(
            !std::fs::symlink_metadata(&output)
                .unwrap()
                .file_type()
                .is_symlink(),
            "{link}"
        );
        assert_eq!(
            std::fs::read(&output).unwrap(),
            std::fs::read(dest.join("pkg/bin/tool")).unwrap(),
            "{link}"
        );
    }
}

#[test]
fn test_untar_copies_a_hard_link_the_filesystem_refuses() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("out");
    std::fs::create_dir(&dest).unwrap();

    unpack_tar(
        hard_link_tar("pkg/bin/tool").as_slice(),
        &dest,
        true,
        false,
        u64::MAX,
    )
    .unwrap();

    let target = dest.join("pkg/bin/tool");
    let copy = dest.join("pkg/libexec/tool");
    assert_eq!(
        std::fs::read(&copy).unwrap(),
        std::fs::read(&target).unwrap()
    );
    let (target, copy) = (
        std::fs::metadata(target).unwrap(),
        std::fs::metadata(copy).unwrap(),
    );
    assert_eq!(copy.modified().unwrap(), target.modified().unwrap());
    #[cfg(unix)]
    {
        assert_ne!(copy.ino(), target.ino());
        assert_eq!(copy.mode() & 0o777, 0o755);
    }
}

#[test]
fn test_untar_hard_link_copy_stays_inside_the_destination() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("secret"), "secret").unwrap();
    let dest = dir.path().join("out");
    std::fs::create_dir(&dest).unwrap();

    let err = unpack_tar(
        hard_link_tar("../secret").as_slice(),
        &dest,
        true,
        false,
        u64::MAX,
    )
    .unwrap_err();

    assert!(
        format!("{err:#}").contains("hard link pkg/libexec/tool -> ../secret"),
        "{err:#}"
    );
    assert!(!dest.join("pkg/libexec/tool").exists());
}

#[test]
fn test_untar_hard_link_copies_count_against_the_extract_limit() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("out");
    std::fs::create_dir(&dest).unwrap();

    let err = unpack_tar(
        hard_link_tar("pkg/bin/tool").as_slice(),
        &dest,
        true,
        false,
        4,
    )
    .unwrap_err();

    assert!(format!("{err:#}").contains("extract_max_ratio"), "{err:#}");
}

#[test]
fn test_untar_error_names_the_hard_link_that_failed() {
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("pkg.tar");
    let dest = dir.path().join("out");
    std::fs::write(&archive, hard_link_tar("pkg/bin/missing")).unwrap();

    let err = extract_archive(
        &archive,
        &dest,
        ExtractionFormat::Tar,
        &ExtractOptions::default(),
    )
    .unwrap_err();

    let err = format!("{err:#}");
    assert!(err.contains("failed to extract tar"), "{err}");
    assert!(
        err.contains("hard link pkg/libexec/tool -> pkg/bin/missing"),
        "{err}"
    );
}

fn unavailable(links: &[(&str, &str)]) -> UnavailableSymlinks {
    links
        .iter()
        .map(|(path, target)| {
            let key = windows_name_key(Path::new(path)).unwrap();
            (key, (PathBuf::from(path), PathBuf::from(target)))
        })
        .collect()
}

/// A symlink Windows refuses to make becomes a copy of the file it names when that is a file
/// in the archive, and is left out otherwise.
#[test]
fn test_unavailable_symlinks_are_copied_from_files_in_the_archive() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    fs::create_dir_all(root.join("bin")).unwrap();
    fs::write(root.join("bin/real.exe"), "program").unwrap();
    fs::write(tmp.path().join("outside"), "secret").unwrap();
    let links = unavailable(&[
        ("bin/foo.exe", "real.exe"),
        ("bin/sub/bar.exe", "../real.exe"),
        ("alias.exe", "bin/./real.exe"),
        ("bin/dir", "."),
        ("bin/missing", "nothing.exe"),
        ("bin/up", "../../outside"),
        ("bin/abs", "/etc/passwd"),
        ("loop-a", "loop-b"),
        ("loop-b", "loop-a"),
    ]);
    copy_unavailable_symlinks(&root, &links, u64::MAX).unwrap();
    for copy in ["bin/foo.exe", "bin/sub/bar.exe", "alias.exe"] {
        assert_eq!(
            fs::read_to_string(root.join(copy)).unwrap(),
            "program",
            "{copy}"
        );
    }
    for missing in [
        "bin/dir",
        "bin/missing",
        "bin/up",
        "bin/abs",
        "loop-a",
        "loop-b",
    ] {
        assert!(
            fs::symlink_metadata(root.join(missing)).is_err(),
            "{missing}"
        );
    }
}

/// A link to another unavailable link is copied from the file that one names, in either
/// order, and not from a file the other link replaces.
#[test]
fn test_unavailable_symlink_chains_are_copied_from_their_last_target() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("real.exe"), "new").unwrap();
    // An earlier entry left a file at `b.exe`, which the link at `b.exe` replaces.
    fs::write(root.join("b.exe"), "old").unwrap();
    let links = unavailable(&[
        ("a.exe", "b.exe"),
        ("b.exe", "c.exe"),
        ("c.exe", "real.exe"),
    ]);
    copy_unavailable_symlinks(root, &links, u64::MAX).unwrap();
    for copy in ["a.exe", "b.exe", "c.exe"] {
        assert_eq!(
            fs::read_to_string(root.join(copy)).unwrap(),
            "new",
            "{copy}"
        );
    }
}

/// A long chain is followed once, not once per link.
#[test]
fn test_a_long_unavailable_symlink_chain_is_followed_once() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("end"), "").unwrap();
    let names: Vec<(String, String)> = (0..2000)
        .map(|i| {
            (
                format!("l{i}"),
                if i == 1999 {
                    "end".into()
                } else {
                    format!("l{}", i + 1)
                },
            )
        })
        .collect();
    let pairs: Vec<(&str, &str)> = names
        .iter()
        .map(|(p, t)| (p.as_str(), t.as_str()))
        .collect();
    let links = unavailable(&pairs);
    let mut sources = HashMap::new();
    for key in links.keys() {
        assert_eq!(
            link_source(&links, key, &mut sources),
            Some(PathBuf::from("end"))
        );
    }
    assert_eq!(sources.len(), 2000);
}

/// Copies past the limit fail the extraction rather than leave a program out.
#[test]
fn test_unavailable_symlink_copies_past_the_limit_fail() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("real.exe"), "0123456789").unwrap();
    let links = unavailable(&[("a.exe", "real.exe"), ("b.exe", "real.exe")]);
    assert!(copy_unavailable_symlinks(root, &links, 15).is_err());
}

/// A later entry drops a queued link at its path, in any case, or at a directory above it.
#[test]
fn test_later_entries_replace_unavailable_symlinks() {
    let mut links = unavailable(&[
        ("bin/tool.exe", "old.exe"),
        ("lib", "other"),
        ("bin/other.exe", "old.exe"),
    ]);
    forget_replaced_symlinks(&mut links, Path::new("./bin/Tool.exe"));
    forget_replaced_symlinks(&mut links, Path::new("lib/x.dll"));
    let left: Vec<&PathBuf> = links.values().map(|(path, _)| path).collect();
    assert_eq!(left, vec![&PathBuf::from("bin/other.exe")]);
}

/// Names are compared as NTFS compares them.
#[test]
fn test_windows_name_key() {
    let key = |path: &str| windows_name_key(Path::new(path));
    assert_eq!(key("./bin/Tool.exe"), key("bin/tool.exe"));
    assert_eq!(key("bin/ς.exe"), key("bin/σ.exe"));
    assert_ne!(key("ß"), key("SS"));
    assert_eq!(key("../x"), None);
}

#[test]
fn test_resolve_in_archive() {
    let resolve = |dir: &str, target: &str| resolve_in_archive(Path::new(dir), Path::new(target));
    assert_eq!(resolve("a/b", "../c"), Some(PathBuf::from("a/c")));
    assert_eq!(resolve("", "./c"), Some(PathBuf::from("c")));
    assert_eq!(resolve("a", "../../c"), None);
    assert_eq!(resolve("a", "/c"), None);
}

#[test]
fn test_macos_package_formats() -> Result<()> {
    for (name, format) in [
        ("tool-macos.dmg", ExtractionFormat::Dmg),
        ("Tool.PKG", ExtractionFormat::Pkg),
    ] {
        assert_eq!(ExtractionFormat::from_file_name(name), format);
        assert!(format.is_archive());
        assert!(format.is_macos_package());
        // Neither is inspected, so a lone `.app` is never stripped away.
        assert!(!should_strip_components(Path::new(name), format)?);
    }
    Ok(())
}

#[test]
fn test_extract_archive_refuses_macos_packages_it_cannot_unpack() {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("dest");
    for format in [ExtractionFormat::Dmg, ExtractionFormat::Pkg] {
        let archive = tmp.path().join(format!("tool.{format}"));
        let strip = ExtractOptions {
            strip_components: 1,
            ..Default::default()
        };
        let err = extract_archive(&archive, &dest, format, &strip).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("strip_components is not supported for .{format} files")
        );
        if cfg!(not(target_os = "macos")) {
            let err =
                extract_archive(&archive, &dest, format, &ExtractOptions::default()).unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("a .{format} file can only be unpacked on macOS")
            );
        }
    }
    assert!(!dest.exists());
}

#[test]
fn test_tree_extract_limit_counts_files_outside_the_skipped_entries() {
    // Another test turns the limit off for a moment.
    let _lock = crate::testing::lock_ignoring_poison(&crate::testing::SETTINGS_LOCK);
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("tool.dmg");
    fs::write(&archive, b"x").unwrap();
    let tree = dir.path().join("volume");
    fs::create_dir_all(tree.join(".Trashes")).unwrap();
    // One byte over `EXTRACT_MIN_LIMIT` in tests.
    let big = vec![0; 256 * 1024 + 1];
    fs::write(tree.join(".Trashes").join("big"), &big).unwrap();
    ensure_tree_within_extract_limit(&archive, &tree, &[".Trashes"]).unwrap();
    fs::write(tree.join("tool"), &big).unwrap();
    let err = ensure_tree_within_extract_limit(&archive, &tree, &[".Trashes"]).unwrap_err();
    assert!(err.to_string().contains("extract_max_ratio"), "{err:#}");
}

/// Packs `root` into the installer package `pkg`.
#[cfg(target_os = "macos")]
fn pkgbuild(root: &Path, pkg: &Path) {
    let status = std::process::Command::new("pkgbuild")
        .args([
            "--quiet",
            "--identifier",
            "dev.jdx.mise.test",
            "--version",
            "1",
        ])
        .arg("--root")
        .arg(root)
        .arg(pkg)
        .status()
        .unwrap();
    assert!(status.success());
}

/// A package holding one file, `Payload/tool`, built with `pkgbuild`.
#[cfg(target_os = "macos")]
fn build_test_pkg(dir: &Path) -> std::path::PathBuf {
    let root = dir.join("root");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("tool"), "tool").unwrap();
    let epoch = std::time::UNIX_EPOCH;
    set_times(&root.join("tool"), Some(epoch), Some(epoch)).unwrap();
    let pkg = dir.join("tool.pkg");
    pkgbuild(&root, &pkg);
    pkg
}

#[cfg(target_os = "macos")]
fn unpack_test_pkg(pkg: &Path, dest: &Path, preserve_mtime: bool) {
    let opts = ExtractOptions {
        preserve_mtime,
        ..Default::default()
    };
    extract_archive(pkg, dest, ExtractionFormat::Pkg, &opts).unwrap();
    assert_eq!(
        fs::read_to_string(dest.join("Payload").join("tool")).unwrap(),
        "tool"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn test_pkg_unpacks_into_a_missing_or_empty_directory() {
    let dir = tempfile::tempdir().unwrap();
    let pkg = build_test_pkg(dir.path());
    unpack_test_pkg(&pkg, &dir.path().join("missing"), true);
    let empty = dir.path().join("empty");
    fs::create_dir(&empty).unwrap();
    unpack_test_pkg(&pkg, &empty, true);
}

#[cfg(target_os = "macos")]
#[test]
fn test_pkg_unpacks_over_files_and_resets_their_mtime() {
    let dir = tempfile::tempdir().unwrap();
    let pkg = build_test_pkg(dir.path());
    let dest = dir.path().join("populated");
    fs::create_dir(&dest).unwrap();
    fs::write(dest.join("kept"), "kept").unwrap();
    unpack_test_pkg(&pkg, &dest, false);
    assert_eq!(fs::read_to_string(dest.join("kept")).unwrap(), "kept");
    let modified = fs::metadata(dest.join("Payload").join("tool"))
        .unwrap()
        .modified()
        .unwrap();
    assert!(modified > std::time::UNIX_EPOCH + std::time::Duration::from_secs(86_400));
}

#[cfg(unix)]
#[test]
fn test_contained_copy_does_not_write_through_links() {
    let dir = tempfile::tempdir().unwrap();
    let outside = dir.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("file"), "outside").unwrap();
    let from = dir.path().join("from");
    fs::create_dir(&from).unwrap();
    fs::write(from.join("tool"), "tool").unwrap();
    let to = dir.path().join("to");
    fs::create_dir(&to).unwrap();
    std::os::unix::fs::symlink(outside.join("file"), to.join("tool")).unwrap();
    let copy = || copy_dir_all_preserve_symlinks_skipping(&from, &to, &[], false, None, true);

    copy().unwrap();
    assert!(!to.join("tool").is_symlink());
    assert_eq!(fs::read_to_string(to.join("tool")).unwrap(), "tool");

    fs::create_dir(from.join("lib")).unwrap();
    fs::write(from.join("lib").join("file"), "tool").unwrap();
    std::os::unix::fs::symlink(&outside, to.join("lib")).unwrap();
    let err = copy().unwrap_err();
    assert!(err.to_string().contains("refusing to write"), "{err:#}");
    assert_eq!(fs::read_to_string(outside.join("file")).unwrap(), "outside");
}

#[cfg(target_os = "macos")]
#[test]
fn test_pkg_over_the_size_limit_fails() {
    let _lock = crate::testing::lock_ignoring_poison(&crate::testing::SETTINGS_LOCK);
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    fs::create_dir(&root).unwrap();
    // Zeroes pack to almost nothing, so the limit stays near its minimum.
    fs::write(root.join("big"), vec![0; 16 * 1024 * 1024]).unwrap();
    let pkg = dir.path().join("big.pkg");
    pkgbuild(&root, &pkg);
    let opts = ExtractOptions::default();
    let err =
        extract_archive(&pkg, &dir.path().join("out"), ExtractionFormat::Pkg, &opts).unwrap_err();
    assert!(err.to_string().contains("extract_max_ratio"), "{err:#}");
}
