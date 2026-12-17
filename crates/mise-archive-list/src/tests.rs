use std::io::Write;

use super::*;

fn tar_with(build: impl FnOnce(&mut jdx_tar::Builder<Vec<u8>>)) -> Vec<u8> {
    let mut builder = jdx_tar::Builder::new(Vec::new());
    build(&mut builder);
    builder.into_inner().unwrap()
}

fn file(builder: &mut jdx_tar::Builder<Vec<u8>>, path: &str, mode: u32, contents: &[u8]) {
    let mut header = jdx_tar::Header::new_gnu(jdx_tar::EntryType::File);
    header.set_mode(mode);
    header.set_size(contents.len() as u64);
    builder.append_data(&mut header, path, contents).unwrap();
}

fn link(builder: &mut jdx_tar::Builder<Vec<u8>>, kind: jdx_tar::EntryType, path: &str, to: &str) {
    let mut header = jdx_tar::Header::new_gnu(kind);
    header.set_mode(0o777);
    builder.append_link(&mut header, path, to).unwrap();
}

fn sample_tar() -> Vec<u8> {
    tar_with(|b| {
        let mut dir = jdx_tar::Header::new_gnu(jdx_tar::EntryType::Directory);
        dir.set_mode(0o755);
        b.append_data(&mut dir, "tool-1.0/", std::io::empty())
            .unwrap();
        file(b, "tool-1.0/bin/tool", 0o755, b"#!/bin/sh\necho hi\n");
        file(b, "tool-1.0/README", 0o644, b"read me");
        link(b, jdx_tar::EntryType::Symlink, "tool-1.0/bin/alias", "tool");
        link(
            b,
            jdx_tar::EntryType::Hardlink,
            "tool-1.0/bin/copy",
            "tool-1.0/bin/tool",
        );
        let mut sidecar = APPLEDOUBLE_MAGIC.to_vec();
        sidecar.extend_from_slice(b"rest");
        file(b, "tool-1.0/._README", 0o644, &sidecar);
        file(b, "tool-1.0/._notes", 0o644, b"not appledouble");
        // Longer than a GNU header's name field.
        file(b, &format!("tool-1.0/{}", "n".repeat(150)), 0o644, b"long");
    })
}

fn gz(bytes: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(bytes).unwrap();
    encoder.finish().unwrap()
}

#[test]
fn a_tar_lists_its_entries_as_stored() {
    let list = list(Format::TarGz, &gz(&sample_tar())).unwrap();
    assert_eq!(list.v, VERSION);
    assert_eq!(list.format, "tar.gz");
    let summary: Vec<_> = list
        .entries
        .iter()
        .map(|e| (e.path.as_str(), e.kind, e.mode, e.target.as_deref()))
        .collect();
    let long = format!("tool-1.0/{}", "n".repeat(150));
    assert_eq!(
        summary,
        vec![
            ("tool-1.0/", Kind::Dir, Some(0o755), None),
            ("tool-1.0/bin/tool", Kind::File, Some(0o755), None),
            ("tool-1.0/README", Kind::File, Some(0o644), None),
            (
                "tool-1.0/bin/alias",
                Kind::Symlink,
                Some(0o777),
                Some("tool")
            ),
            (
                "tool-1.0/bin/copy",
                Kind::Hardlink,
                Some(0o777),
                Some("tool-1.0/bin/tool")
            ),
            ("tool-1.0/._README", Kind::File, Some(0o644), None),
            ("tool-1.0/._notes", Kind::File, Some(0o644), None),
            (long.as_str(), Kind::File, Some(0o644), None),
        ]
    );
    assert_eq!(
        list.entries[1].sha256.as_deref(),
        Some(sha256_hex(b"#!/bin/sh\necho hi\n").as_str())
    );
    let sidecars: Vec<_> = list.entries.iter().map(|e| e.appledouble).collect();
    assert_eq!(
        sidecars,
        [false, false, false, false, false, true, false, false]
    );
}

#[test]
fn every_tar_compression_reads_the_same() {
    let tar = sample_tar();
    let plain = list(Format::Tar, &tar).unwrap().entries;
    for format in [Format::TarGz, Format::TarXz, Format::TarBz2, Format::TarZst] {
        let compressed = compress_for_test(format, &tar);
        assert_eq!(
            list(format, &compressed).unwrap().entries,
            plain,
            "{format:?}"
        );
    }
}

#[test]
fn every_zstd_frame_is_read() {
    // Two frames with a skippable one between, as `pzstd` and others write.
    let mut zst = compress_for_test(Format::Zst, b"first ");
    zst.extend([0x50, 0x2a, 0x4d, 0x18, 3, 0, 0, 0, b'x', b'y', b'z']);
    zst.extend(compress_for_test(Format::Zst, b"second"));
    let single = list(Format::Zst, &zst).unwrap();
    assert_eq!(
        single.entries[0].sha256.as_deref(),
        Some(sha256_hex(b"first second").as_str())
    );

    let tar = sample_tar();
    let (head, tail) = tar.split_at(700);
    let mut tar_zst = compress_for_test(Format::TarZst, head);
    tar_zst.extend(compress_for_test(Format::TarZst, tail));
    assert_eq!(
        list(Format::TarZst, &tar_zst).unwrap().entries,
        list(Format::Tar, &tar).unwrap().entries
    );

    // A cut-off skippable frame, or bytes after the last frame that are not
    // zstd, are refused rather than left out.
    let mut truncated = compress_for_test(Format::Zst, b"a");
    truncated.extend([0x50, 0x2a, 0x4d, 0x18, 9, 0, 0, 0, b'x']);
    assert!(matches!(
        list(Format::Zst, &truncated),
        Err(Error::Invalid(_))
    ));
    let mut trailing = compress_for_test(Format::Zst, b"a");
    trailing.extend(b"not zstd");
    assert!(matches!(
        list(Format::Zst, &trailing),
        Err(Error::Invalid(_))
    ));
}

#[test]
fn a_zip_link_target_past_the_limit_is_refused() {
    use zip::write::SimpleFileOptions;
    let zip_linking_to = |target: &str| {
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        writer
            .add_symlink("link", target, SimpleFileOptions::default())
            .unwrap();
        writer.finish().unwrap().into_inner()
    };
    let limit = usize::try_from(MAX_LINK_TARGET).unwrap();
    let longest = "a".repeat(limit);
    let listed = list(Format::Zip, &zip_linking_to(&longest)).unwrap();
    assert_eq!(listed.entries[0].target.as_deref(), Some(longest.as_str()));
    let longer = "a".repeat(limit + 1);
    assert!(matches!(
        list(Format::Zip, &zip_linking_to(&longer)),
        Err(Error::TooLarge(_))
    ));
}

#[test]
fn names_and_link_targets_count_against_what_a_list_keeps() {
    use zip::write::SimpleFileOptions;
    // Each target fits its own limit; together they are more than a list
    // may keep.
    let target = "a".repeat(usize::try_from(MAX_LINK_TARGET).unwrap());
    let count = usize::try_from(MAX_LISTED_TEXT / MAX_LINK_TARGET).unwrap() + 1;
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for index in 0..count {
        writer
            .add_symlink(
                format!("link-{index}"),
                &target,
                SimpleFileOptions::default(),
            )
            .unwrap();
    }
    let zip = writer.finish().unwrap().into_inner();
    assert!(matches!(list(Format::Zip, &zip), Err(Error::TooLarge(_))));

    // The same in a tar, through long link names.
    let tar = tar_with(|builder| {
        for index in 0..count {
            link(
                builder,
                jdx_tar::EntryType::Symlink,
                &format!("link-{index}"),
                &target,
            );
        }
    });
    assert!(matches!(list(Format::Tar, &tar), Err(Error::TooLarge(_))));
}

#[test]
fn tar_metadata_counts_against_the_budget() {
    // Empty files whose pax records are 64 KiB each: no file contents to
    // hash, but a megabyte and more of decoded stream.
    let mut tar = Vec::new();
    for index in 0..20 {
        // "<length> comment=<value>\n", the length counting itself.
        let body = format!(" comment={}\n", "c".repeat(64 * 1024));
        let mut length = body.len();
        while length != body.len() + length.to_string().len() {
            length = body.len() + length.to_string().len();
        }
        let record = format!("{length}{body}");
        tar.extend(ustar_entry(b'x', "pax", record.as_bytes()));
        tar.extend(ustar_entry(b'0', &format!("empty-{index}"), b""));
    }
    tar.extend([0; 1024]);
    let budget = |bytes| Budget {
        bytes,
        entries: MAX_ENTRIES,
        text: MAX_LISTED_TEXT,
    };
    assert!(matches!(
        list_within(Format::Tar, &tar, budget(1024 * 1024)),
        Err(Error::TooLarge(_))
    ));
    assert_eq!(
        list_within(Format::Tar, &tar, budget(2 * 1024 * 1024))
            .unwrap()
            .entries
            .len(),
        20
    );
}

#[test]
fn a_list_from_elsewhere_is_held_to_the_same_limits() {
    let entry = |path: String| Entry {
        path,
        kind: Kind::Dir,
        mode: None,
        target: None,
        sha256: None,
        appledouble: false,
    };
    let with = |entries| ArchiveList {
        v: VERSION,
        format: "tar".into(),
        sha256: String::new(),
        entries,
    };
    assert!(with(vec![entry("a/".into())]).check_limits().is_ok());
    // A file's sha256 is 64 hex digits, and only a file has one.
    let file = |sha256: Option<String>| Entry {
        kind: Kind::File,
        sha256,
        ..entry("f".into())
    };
    assert!(
        with(vec![file(Some("ab".repeat(32)))])
            .check_limits()
            .is_ok()
    );
    for bad in [
        None,
        Some("ab".repeat(33)),
        Some("zz".repeat(32)),
        // `list` writes lowercase, and the digest hashes the text.
        Some("AB".repeat(32)),
        Some("a".repeat(1 << 20)),
    ] {
        assert!(matches!(
            with(vec![file(bad)]).check_limits(),
            Err(Error::Invalid(_))
        ));
    }
    let hashed_dir = Entry {
        sha256: Some("ab".repeat(32)),
        ..entry("d/".into())
    };
    assert!(with(vec![hashed_dir]).check_limits().is_err());
    let long = usize::try_from(MAX_LISTED_TEXT).unwrap() + 1;
    assert!(matches!(
        with(vec![entry("a".repeat(long))]).check_limits(),
        Err(Error::TooLarge(_))
    ));
    assert!(matches!(
        with(vec![entry(String::new()); MAX_ENTRIES + 1]).check_limits(),
        Err(Error::TooLarge(_))
    ));
}

/// One USTAR entry of type `flag`, with no end-of-archive blocks. jdx-tar's
/// builder writes GNU headers and no pax headers, so a file entry is patched.
fn ustar_entry(flag: u8, path: &str, contents: &[u8]) -> Vec<u8> {
    let mut entry = tar_with(|b| file(b, path, 0o644, contents));
    entry.truncate(entry.len() - 1024);
    entry[156] = flag;
    entry[257..265].copy_from_slice(b"ustar\x0000");
    entry[148..156].fill(b' ');
    let sum: u32 = entry[..512].iter().map(|&byte| u32::from(byte)).sum();
    entry[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    entry
}

fn compress_for_test(format: Format, bytes: &[u8]) -> Vec<u8> {
    stand_in::compress_bytes(format, bytes.to_vec()).unwrap()
}

#[test]
fn a_zip_lists_modes_links_and_names() {
    use zip::write::SimpleFileOptions;
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let exec = SimpleFileOptions::default()
        .unix_permissions(0o755)
        .system(zip::System::Unix);
    writer.add_directory("tool/", exec).unwrap();
    writer.start_file("tool/tool", exec).unwrap();
    writer.write_all(b"binary").unwrap();
    writer
        .add_symlink("tool/alias", "tool", SimpleFileOptions::default())
        .unwrap();
    writer
        .start_file("tool/doc.txt", SimpleFileOptions::default())
        .unwrap();
    writer.write_all(b"doc").unwrap();
    let zip = writer.finish().unwrap().into_inner();

    let list = list(Format::Zip, &zip).unwrap();
    let summary: Vec<_> = list
        .entries
        .iter()
        .map(|e| (e.path.as_str(), e.kind, e.target.as_deref()))
        .collect();
    assert_eq!(
        summary,
        vec![
            ("tool/", Kind::Dir, None),
            ("tool/tool", Kind::File, None),
            ("tool/alias", Kind::Symlink, Some("tool")),
            ("tool/doc.txt", Kind::File, None),
        ]
    );
    // zip stores a Unix mode only when the writer runs on Unix; elsewhere it
    // marks entries as DOS and the reader reports a default mode.
    #[cfg(unix)]
    assert_eq!(list.entries[1].mode.map(|m| m & 0o777), Some(0o755));
    assert_eq!(
        list.entries[3].sha256.as_deref(),
        Some(sha256_hex(b"doc").as_str())
    );
}

#[test]
fn a_single_file_is_one_nameless_entry() {
    let raw = list(Format::Raw, b"#!/bin/sh\n").unwrap();
    assert_eq!(raw.entries.len(), 1);
    assert_eq!(raw.entries[0].path, "");
    assert_eq!(
        raw.entries[0].sha256.as_deref(),
        Some(sha256_hex(b"#!/bin/sh\n").as_str())
    );
    let gzipped = list(Format::Gz, &gz(b"#!/bin/sh\n")).unwrap();
    assert_eq!(gzipped.entries, raw.entries);
    assert_ne!(gzipped.sha256, raw.sha256);
}

#[test]
fn the_checksum_must_match() {
    let tar = sample_tar();
    let sha = sha256_hex(&tar);
    assert!(list_checked(Format::Tar, &tar, &sha.to_uppercase()).is_ok());
    let err = list_checked(Format::Tar, &tar, &"0".repeat(64)).unwrap_err();
    assert_eq!(err.kind(), "checksum_mismatch");
}

#[test]
fn devices_and_garbage_are_refused() {
    let fifo = tar_with(|b| {
        let mut header = jdx_tar::Header::new_gnu(jdx_tar::EntryType::Fifo);
        header.set_mode(0o644);
        b.append_data(&mut header, "pipe", std::io::empty())
            .unwrap();
    });
    assert_eq!(list(Format::Tar, &fifo).unwrap_err().kind(), "unsupported");
    assert_eq!(
        list(Format::TarGz, b"not gzip").unwrap_err().kind(),
        "invalid"
    );
    assert_eq!(list(Format::Zip, b"not zip").unwrap_err().kind(), "invalid");
}

#[test]
fn format_names_are_minses() {
    for name in [
        "tar", "tar.gz", "tar.xz", "tar.bz2", "tar.zst", "zip", "gz", "xz", "bz2", "zst", "raw",
    ] {
        assert_eq!(Format::from_name(name).unwrap().name(), name);
    }
    assert_eq!(Format::from_name("Raw"), Some(Format::Raw));
    assert_eq!(Format::from_name("7z"), None);
}

#[test]
fn appledouble_names() {
    assert!(is_appledouble_name("a/._b"));
    assert!(is_appledouble_name("._b"));
    assert!(!is_appledouble_name("a/._"));
    assert!(!is_appledouble_name("a/._.."));
    assert!(!is_appledouble_name("a/b._c"));
}

/// A stand-in has the entries of its list, with placeholders for contents.
#[test]
fn a_stand_in_reads_back_as_its_list() {
    let tar = sample_tar();
    let cases = [
        (Format::Tar, tar.clone()),
        (Format::TarGz, gz(&tar)),
        (Format::TarXz, compress_for_test(Format::TarXz, &tar)),
        (Format::TarBz2, compress_for_test(Format::TarBz2, &tar)),
        (Format::TarZst, compress_for_test(Format::TarZst, &tar)),
        (Format::Raw, b"binary".to_vec()),
        (Format::Gz, gz(b"binary")),
        (Format::Xz, compress_for_test(Format::Xz, b"binary")),
    ];
    for (format, artifact) in cases {
        let original = list(format, &artifact).unwrap();
        let rebuilt = list(format, &stand_in(0, &original).unwrap()).unwrap();
        assert_eq!(rebuilt.entries.len(), original.entries.len(), "{format:?}");
        for (index, (old, new)) in original.entries.iter().zip(&rebuilt.entries).enumerate() {
            assert_eq!(
                (&old.path, old.kind, old.mode, &old.target, old.appledouble),
                (&new.path, new.kind, new.mode, &new.target, new.appledouble),
                "{format:?} entry {index}"
            );
            if old.kind == Kind::File {
                assert_ne!(old.sha256, new.sha256);
            }
        }
    }
}

#[test]
fn a_zip_stand_in_keeps_names_kinds_and_exec_bits() {
    use zip::write::SimpleFileOptions;
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    writer
        .start_file(
            "tool",
            SimpleFileOptions::default()
                .unix_permissions(0o755)
                .system(zip::System::Unix),
        )
        .unwrap();
    writer.write_all(b"binary").unwrap();
    writer
        .add_symlink("alias", "tool", SimpleFileOptions::default())
        .unwrap();
    let original = list(Format::Zip, &writer.finish().unwrap().into_inner()).unwrap();
    let rebuilt = list(Format::Zip, &stand_in(0, &original).unwrap()).unwrap();
    for (old, new) in original.entries.iter().zip(&rebuilt.entries) {
        assert_eq!(
            (&old.path, old.kind, &old.target),
            (&new.path, new.kind, &new.target)
        );
        assert_eq!(old.mode.map(|m| m & 0o111), new.mode.map(|m| m & 0o111));
    }
}

#[test]
fn placeholders_name_their_entry() {
    let entry = |appledouble| Entry {
        path: "x".into(),
        kind: Kind::File,
        mode: None,
        target: None,
        sha256: None,
        appledouble,
    };
    for appledouble in [false, true] {
        let contents = stand_in::placeholder(2, 7, &entry(appledouble));
        assert!(contents.len() <= PLACEHOLDER_MAX_LEN);
        assert_eq!(placeholder_index(&contents), Some((2, 7)));
    }
    assert_eq!(placeholder_index(b"#!/bin/sh\n"), None);
}

#[test]
fn a_list_round_trips_through_json() {
    let list = list(Format::TarGz, &gz(&sample_tar())).unwrap();
    let json = serde_json::to_string(&list).unwrap();
    assert!(!json.contains("\"appledouble\":false"), "{json}");
    let back: ArchiveList = serde_json::from_str(&json).unwrap();
    assert_eq!(back, list);
}

#[test]
fn only_known_https_hosts_are_allowed() {
    let registry = r#"
packages:
  - type: http
    url: https://dl.k8s.io/release/{{.Version}}/bin/{{.OS}}/{{.Arch}}/kubectl
  - type: http
    url: "https://Releases.HashiCorp.com/terraform/{{.Version}}/terraform.zip"
    overrides:
      - goos: windows
        url: 'https://releases.hashicorp.com/terraform/{{.Version}}/terraform.exe'
  - type: http
    url: https://{{.Version}}.example.com/x.tar.gz
  - type: http
    url: http://insecure.example.com/x.tar.gz
"#;
    let hosts = registry_hosts(registry);
    assert_eq!(hosts, ["dl.k8s.io", "releases.hashicorp.com"]);
    for url in [
        "https://github.com/jdx/mise/releases/download/v1/mise.tar.gz",
        "https://GitHub.com/a/b/releases/download/v1/x.zip",
        "https://dl.k8s.io/release/v1.30.0/bin/linux/amd64/kubectl",
        "https://releases.hashicorp.com/terraform/1.9.0/terraform_1.9.0_linux_amd64.zip",
        "https://release-assets.githubusercontent.com/github-production-release-asset/1",
        "https://gitlab.com/gitlab-org/cli/-/releases/v1.50.0/downloads/glab_1.50.0_linux_amd64.tar.gz",
        "https://codeberg.org/mergiraf/mergiraf/releases/download/v0.20.0/mergiraf_x86_64-unknown-linux-gnu.tar.gz",
        "https://code.forgejo.org/forgejo/runner/releases/download/v12.13.3/forgejo-runner-12.13.3-linux-amd64",
    ] {
        assert!(allowed_url(url, &hosts), "{url}");
    }
    for url in [
        "http://github.com/a/b/releases/download/v1/x.zip",
        "https://user:token@github.com/a/b/releases/download/v1/x.zip",
        "https://github.com:8443/a/b/releases/download/v1/x.zip",
        "https://insecure.example.com/x.tar.gz",
        "https://github.com.evil.example/x.tar.gz",
        "https://gitlab.example.com/o/r/-/releases/v1/downloads/tool.tar.gz",
        "https://codeberg.org.evil.example/x.tar.gz",
        "github.com/a/b",
        "https://",
    ] {
        assert!(!allowed_url(url, &hosts), "{url}");
    }
}
