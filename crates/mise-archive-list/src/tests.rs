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
    fix_checksum(&mut entry);
    entry
}

/// Recomputes the checksum of the header at the start of `tar`.
fn fix_checksum(tar: &mut [u8]) {
    tar[148..156].fill(b' ');
    let sum: u32 = tar[..512].iter().map(|&byte| u32::from(byte)).sum();
    tar[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
}

pub(crate) fn compress_for_test(format: Format, bytes: &[u8]) -> Vec<u8> {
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

// Listing as the artifact streams in (`Lister`).

/// Feeds `artifact` to a `Lister` `chunk` bytes at a time.
fn push_list(
    format: Format,
    artifact: &[u8],
    chunk: usize,
    size: Option<u64>,
) -> Result<ArchiveList, Error> {
    let mut lister = Lister::new(format, &sha256_hex(artifact), size);
    for piece in artifact.chunks(chunk.max(1)) {
        lister.feed(piece);
    }
    lister.finish()
}

/// The list, or the kind of error, `Lister` gives for `artifact` however it
/// is cut, checked against `list`'s.
fn assert_push_matches(format: Format, artifact: &[u8]) {
    let whole = list(format, artifact).map_err(|err| err.kind());
    // Byte by byte only where that stays quick.
    let mut cuts = if artifact.len() < 64 * 1024 {
        vec![1, 3]
    } else {
        vec![]
    };
    cuts.extend([511, 4096, 65536, artifact.len()]);
    let size = Some(artifact.len() as u64);
    // An unknown size changes only the decoding budget.
    let cuts = cuts.into_iter().map(|chunk| (chunk, size));
    for (chunk, size) in cuts.chain([(4096, None)]) {
        assert_eq!(
            push_list(format, artifact, chunk, size).map_err(|err| err.kind()),
            whole,
            "{format:?} in chunks of {chunk}, size {size:?}"
        );
    }
}

fn sample_zip() -> Vec<u8> {
    use zip::write::SimpleFileOptions;
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let exec = SimpleFileOptions::default()
        .unix_permissions(0o755)
        .system(zip::System::Unix);
    writer.add_directory("tool/", exec).unwrap();
    writer.start_file("tool/tool", exec).unwrap();
    writer.write_all(&b"binary".repeat(10_000)).unwrap();
    writer
        .add_symlink("tool/alias", "tool", SimpleFileOptions::default())
        .unwrap();
    writer
        .start_file("tool/._doc", SimpleFileOptions::default())
        .unwrap();
    writer.write_all(&APPLEDOUBLE_MAGIC).unwrap();
    writer.finish().unwrap().into_inner()
}

/// The tar the streaming fixtures hold: more than one decoder buffer and one
/// zstd block, and padding after the end-of-archive marker, as `tar` writes.
fn streaming_tar() -> Vec<u8> {
    let mut tar = sample_tar();
    tar.truncate(tar.len() - 1024);
    tar.extend(tar_with(|b| {
        file(b, "tool-1.0/bulky", 0o644, &bulky());
        file(b, "tool-1.0/zeros", 0o644, &vec![0; 200_000]);
    }));
    tar.extend([0; 4096]);
    tar
}

/// 80 KB that compresses poorly.
fn bulky() -> Vec<u8> {
    (0..20_000u32)
        .flat_map(|n| n.wrapping_mul(2_654_435_761).to_le_bytes())
        .collect()
}

/// `streaming_tar` and `bulky` read as each of `formats`.
fn assert_streaming_matches(formats: &[Format]) {
    let tar = streaming_tar();
    for &format in formats {
        let artifact = if format == Format::Zip {
            sample_zip()
        } else if format.is_tar() {
            compress_for_test(format, &tar)
        } else {
            compress_for_test(format, &bulky())
        };
        assert!(!list(format, &artifact).unwrap().entries.is_empty());
        assert_push_matches(format, &artifact);
    }
}

/// The first block's header is in the first chunk however large it is, so a
/// chunk that takes the input past the kept head still falls back.
#[test]
fn streaming_reads_a_large_xz_with_chained_filters_fed_in_large_chunks() {
    let mut state = 0x2545_f491_4f6c_dd1du64;
    let noise: Vec<u8> = (0..300_000)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect();
    let artifact = xz_with_chained_filters(&noise);
    assert!(artifact.len() > 200 * 1024, "{}", artifact.len());
    let expected = list(Format::Xz, &artifact).unwrap();
    for chunk in [artifact.len(), 100 * 1024, 64 * 1024 + 1] {
        assert_eq!(
            push_list(Format::Xz, &artifact, chunk, Some(artifact.len() as u64)).unwrap(),
            expected,
            "{chunk}"
        );
    }
}

#[test]
fn streaming_lists_what_list_lists_uncompressed() {
    assert_streaming_matches(&[Format::Tar, Format::Raw, Format::Zip]);
    // pax records, and long link names.
    let mut pax = Vec::new();
    let record = "30 comment=a pax comment here\n";
    pax.extend(ustar_entry(b'x', "pax", record.as_bytes()));
    pax.extend(ustar_entry(b'0', "after-pax", b"contents"));
    pax.extend(tar_with(|b| {
        link(b, jdx_tar::EntryType::Symlink, "deep", &"t/".repeat(200));
    }));
    assert_eq!(list(Format::Tar, &pax).unwrap().entries.len(), 2);
    assert_push_matches(Format::Tar, &pax);
}

#[test]
fn streaming_lists_what_list_lists_gz() {
    assert_streaming_matches(&[Format::TarGz, Format::Gz]);
}

#[test]
fn streaming_lists_what_list_lists_xz() {
    assert_streaming_matches(&[Format::TarXz, Format::Xz]);
}

#[test]
fn streaming_lists_what_list_lists_bz2() {
    assert_streaming_matches(&[Format::TarBz2, Format::Bz2]);
}

#[test]
fn streaming_lists_what_list_lists_zst() {
    assert_streaming_matches(&[Format::TarZst, Format::Zst]);
    // Several frames, with a skippable one between.
    let tar = sample_tar();
    let (head, tail) = tar.split_at(700);
    let mut frames = compress_for_test(Format::TarZst, head);
    frames.extend([0x50, 0x2a, 0x4d, 0x18, 3, 0, 0, 0, b'x', b'y', b'z']);
    frames.extend(compress_for_test(Format::TarZst, tail));
    assert_push_matches(Format::TarZst, &frames);
}

#[test]
fn streaming_refuses_what_list_refuses() {
    let tar = sample_tar();
    let fifo = tar_with(|b| {
        let mut header = jdx_tar::Header::new_gnu(jdx_tar::EntryType::Fifo);
        header.set_mode(0o644);
        b.append_data(&mut header, "pipe", std::io::empty())
            .unwrap();
    });
    let mut cases = vec![
        (Format::Tar, fifo),
        (Format::TarGz, b"not gzip".to_vec()),
        (Format::Zip, b"not zip".to_vec()),
        (Format::Tar, tar[..1000].to_vec()),
        (Format::Zst, b"not zstd".to_vec()),
    ];
    for format in Format::ALL {
        cases.push((format, Vec::new()));
    }
    for format in [Format::TarGz, Format::TarXz, Format::TarBz2, Format::TarZst] {
        let compressed = compress_for_test(format, &tar);
        // Cut short inside the tar, and inside the compressed stream only.
        cases.push((format, compressed[..compressed.len() / 2].to_vec()));
        cases.push((format, compressed[..compressed.len() - 2].to_vec()));
        // A corrupted stream.
        let mut corrupt = compressed.clone();
        let middle = corrupt.len() / 2;
        corrupt[middle] ^= 0xff;
        cases.push((format, corrupt));
        // Bytes after the stream.
        let mut trailing = compressed;
        trailing.extend(b"trailing bytes");
        cases.push((format, trailing));
    }
    for format in [Format::Gz, Format::Xz, Format::Bz2, Format::Zst] {
        let compressed = compress_for_test(format, b"#!/bin/sh\n");
        cases.push((format, compressed[..compressed.len() - 1].to_vec()));
        let mut trailing = compressed;
        trailing.extend(b"trailing bytes");
        cases.push((format, trailing));
    }
    let mut skippable = compress_for_test(Format::Zst, b"a");
    skippable.extend([0x50, 0x2a, 0x4d, 0x18, 9, 0, 0, 0, b'x']);
    cases.push((Format::Zst, skippable));
    for (format, artifact) in cases {
        assert_push_matches(format, &artifact);
    }
}

#[test]
fn streaming_checks_the_checksum_before_anything_else() {
    let tar = sample_tar();
    let mut lister = Lister::new(Format::Tar, &sha256_hex(&tar).to_uppercase(), None);
    lister.feed(&tar);
    assert_eq!(lister.finish().unwrap(), list(Format::Tar, &tar).unwrap());

    // Bytes that do not read as the format are the wrong bytes first.
    let mut lister = Lister::new(Format::TarGz, &"0".repeat(64), None);
    lister.feed(b"not gzip");
    assert_eq!(lister.finish().unwrap_err().kind(), "checksum_mismatch");

    // A declared size the artifact does not have.
    for size in [tar.len() as u64 - 1, tar.len() as u64 + 1] {
        assert_eq!(
            push_list(Format::Tar, &tar, 512, Some(size))
                .unwrap_err()
                .kind(),
            "invalid"
        );
    }
}

#[test]
fn streaming_holds_tar_metadata_to_the_budget() {
    // As `tar_metadata_counts_against_the_budget`.
    let mut tar = Vec::new();
    for index in 0..20 {
        let body = format!(" comment={}\n", "c".repeat(64 * 1024));
        let mut length = body.len();
        while length != body.len() + length.to_string().len() {
            length = body.len() + length.to_string().len();
        }
        tar.extend(ustar_entry(
            b'x',
            "pax",
            format!("{length}{body}").as_bytes(),
        ));
        tar.extend(ustar_entry(b'0', &format!("empty-{index}"), b""));
    }
    tar.extend([0; 1024]);
    let budget = |bytes| Budget {
        bytes,
        entries: MAX_ENTRIES,
        text: MAX_LISTED_TEXT,
    };
    let streamed = |bytes| {
        let mut lister = Lister::within(Format::Tar, &sha256_hex(&tar), budget(bytes));
        for chunk in tar.chunks(4096) {
            lister.feed(chunk);
        }
        lister.finish()
    };
    assert!(matches!(streamed(1024 * 1024), Err(Error::TooLarge(_))));
    assert_eq!(streamed(2 * 1024 * 1024).unwrap().entries.len(), 20);

    // A file's contents count too.
    let big = tar_with(|b| file(b, "big", 0o644, &vec![0; 300_000]));
    let mut lister = Lister::within(Format::Tar, &sha256_hex(&big), budget(200_000));
    lister.feed(&big);
    assert!(matches!(lister.finish(), Err(Error::TooLarge(_))));
}

#[test]
fn streaming_names_and_link_targets_count_against_what_a_list_keeps() {
    let target = "a".repeat(usize::try_from(MAX_LINK_TARGET).unwrap());
    let count = usize::try_from(MAX_LISTED_TEXT / MAX_LINK_TARGET).unwrap() + 1;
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
    assert!(matches!(
        push_list(Format::Tar, &tar, 1 << 20, None),
        Err(Error::TooLarge(_))
    ));
}

#[test]
fn streaming_holds_a_zip_up_to_a_limit() {
    assert_push_matches(Format::Zip, &sample_zip());
    let mut buffer = push::ZipBuffer::default();
    buffer
        .push(&vec![1; usize::try_from(MAX_ZIP_BYTES).unwrap()])
        .unwrap();
    assert!(matches!(buffer.push(b"x"), Err(Error::TooLarge(_))));
}

/// A tar far larger than the chunks it arrives in, built as it is fed so the
/// test never holds it either.
#[test]
fn a_large_tar_streams_through_in_small_chunks() {
    const FILES: usize = 2_000;
    const BIG: u64 = 4 * 1024 * 1024;
    /// Hands what the tar builder writes on in 1000-byte pieces.
    struct Feed<F: FnMut(&[u8])>(F);
    impl<F: FnMut(&[u8])> Write for Feed<F> {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            for piece in buf.chunks(1000) {
                (self.0)(piece);
            }
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    fn build(out: impl Write) {
        let mut builder = jdx_tar::Builder::new(out);
        for index in 0..FILES {
            let contents = format!("file {index}\n");
            let mut header = jdx_tar::Header::new_gnu(jdx_tar::EntryType::File);
            header.set_mode(0o644);
            header.set_size(contents.len() as u64);
            builder
                .append_data(&mut header, format!("many/{index}"), contents.as_bytes())
                .unwrap();
        }
        let mut header = jdx_tar::Header::new_gnu(jdx_tar::EntryType::File);
        header.set_mode(0o755);
        header.set_size(BIG);
        builder
            .append_data(
                &mut header,
                "big",
                std::io::Read::take(std::io::repeat(b'z'), BIG),
            )
            .unwrap();
        builder.finish().unwrap();
    }

    let mut hasher = Sha256::new();
    let mut len = 0u64;
    build(Feed(|piece: &[u8]| {
        hasher.update(piece);
        len += piece.len() as u64;
    }));
    let sha256 = hex::encode(hasher.finalize());

    let mut lister = Lister::new(Format::Tar, &sha256, Some(len));
    build(Feed(|piece: &[u8]| lister.feed(piece)));
    let listed = lister.finish().unwrap();
    assert_eq!(listed.sha256, sha256);
    assert_eq!(listed.entries.len(), FILES + 1);
    assert_eq!(listed.entries[7].path, "many/7");
    assert_eq!(
        listed.entries[7].sha256.as_deref(),
        Some(sha256_hex(b"file 7\n").as_str())
    );
    let big = &listed.entries[FILES];
    assert_eq!((big.path.as_str(), big.mode), ("big", Some(0o755)));
    let mut contents = Sha256::new();
    let block = vec![b'z'; 1 << 20];
    for _ in 0..BIG / (1 << 20) {
        contents.update(&block);
    }
    assert_eq!(
        big.sha256.as_deref(),
        Some(hex::encode(contents.finalize()).as_str())
    );
}

#[test]
fn streaming_does_not_charge_padding_after_the_end_of_a_tar() {
    // An empty file and the end-of-archive marker fill the budget exactly;
    // one more block of padding follows, however the input is cut.
    let mut tar = tar_with(|b| file(b, "empty", 0o644, b""));
    assert_eq!(tar.len(), 1536);
    tar.extend([0; 512]);
    let budget = || Budget {
        bytes: 1536,
        entries: MAX_ENTRIES,
        text: MAX_LISTED_TEXT,
    };
    for chunk in [512, 1536, tar.len()] {
        let mut lister = Lister::within(Format::Tar, &sha256_hex(&tar), budget());
        for piece in tar.chunks(chunk) {
            lister.feed(piece);
        }
        assert_eq!(
            lister.finish().unwrap().entries.len(),
            1,
            "chunks of {chunk}"
        );
    }
}

/// A GNU sparse file of `logical` bytes whose stored data is 512 bytes of 1s.
fn sparse_tar(logical: u64) -> Vec<u8> {
    let mut tar = tar_with(|b| file(b, "sparse", 0o644, &[1; 512]));
    let octal = |value: u64| format!("{value:011o}\0");
    tar[156] = b'S';
    // The first sparse segment: offset 0, 512 bytes; then the real size.
    tar[386..398].copy_from_slice(octal(0).as_bytes());
    tar[398..410].copy_from_slice(octal(512).as_bytes());
    tar[483..495].copy_from_slice(octal(logical).as_bytes());
    fix_checksum(&mut tar);
    tar
}

#[test]
fn file_contents_count_apart_from_the_tar_stream() {
    // About 2 KB of tar that holds 300,000 bytes of contents.
    let tar = sparse_tar(300_000);
    let budget = |bytes| Budget {
        bytes,
        entries: MAX_ENTRIES,
        text: MAX_LISTED_TEXT,
    };
    let streamed = |bytes| {
        let mut lister = Lister::within(Format::Tar, &sha256_hex(&tar), budget(bytes));
        lister.feed(&tar);
        lister.finish()
    };
    assert!(matches!(
        list_within(Format::Tar, &tar, budget(200_000)),
        Err(Error::TooLarge(_))
    ));
    assert!(matches!(streamed(200_000), Err(Error::TooLarge(_))));

    let mut contents = vec![1; 512];
    contents.resize(300_000, 0);
    let listed = list_within(Format::Tar, &tar, budget(400_000)).unwrap();
    assert_eq!(listed.entries[0].sha256, Some(sha256_hex(&contents)));
    assert_eq!(streamed(400_000).unwrap(), listed);
}

#[test]
fn names_that_are_not_utf8_are_refused() {
    let mut bad_path = tar_with(|b| file(b, "bad-name", 0o644, b"x"));
    bad_path[3] = 0xff;
    fix_checksum(&mut bad_path);
    let mut bad_target = tar_with(|b| link(b, jdx_tar::EntryType::Symlink, "link", "to-x"));
    bad_target[157 + 3] = 0xff;
    fix_checksum(&mut bad_target);
    for tar in [&bad_path, &bad_target] {
        assert_eq!(list(Format::Tar, tar).unwrap_err().kind(), "unsupported");
        assert_eq!(
            push_list(Format::Tar, tar, 512, None).unwrap_err().kind(),
            "unsupported"
        );
    }

    // U+FFFD written as UTF-8 is a name like any other. (Off Unix a link
    // target holding it is refused, since jdx-tar decodes targets lossily
    // there; these tests run on Unix.)
    let replacement = tar_with(|b| file(b, "a\u{FFFD}b", 0o644, b"x"));
    let listed = list(Format::Tar, &replacement).unwrap();
    assert_eq!(listed.entries[0].path, "a\u{FFFD}b");
    assert_eq!(
        push_list(Format::Tar, &replacement, 512, None).unwrap(),
        listed
    );
}

/// `bytes` as xz whose block chains BCJ and delta filters before LZMA2.
fn xz_with_chained_filters(bytes: &[u8]) -> Vec<u8> {
    use lzma_rust2::{FilterType, XzOptions, XzWriter};
    let mut options = XzOptions::with_preset(0);
    options.prepend_pre_filter(FilterType::Delta, 4);
    options.prepend_pre_filter(FilterType::BcjX86, 0);
    let mut writer = XzWriter::new(Vec::new(), options).unwrap();
    writer.write_all(bytes).unwrap();
    writer.finish().unwrap()
}

#[test]
fn streaming_reads_an_xz_with_chained_filters_whole() {
    let tar = streaming_tar();
    for (format, artifact) in [
        (Format::TarXz, xz_with_chained_filters(&tar)),
        (Format::Xz, xz_with_chained_filters(&bulky())),
    ] {
        assert!(!list(format, &artifact).unwrap().entries.is_empty());
        assert_push_matches(format, &artifact);
    }
}

/// The 32-bit CRC xz uses.
fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

fn xz_varint(out: &mut Vec<u8>, mut n: u64) {
    while n >= 0x80 {
        out.push(n as u8 | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
}

/// The blocks of a one-block xz stream, and its index record (unpadded and
/// uncompressed size).
fn xz_block(stream: &[u8]) -> (&[u8], (u64, u64)) {
    let footer = &stream[stream.len() - 12..];
    let index_len = (u32::from_le_bytes(footer[4..8].try_into().unwrap()) as usize + 1) * 4;
    let index = &stream[stream.len() - 12 - index_len..stream.len() - 12];
    let mut at = 2; // the indicator, and a count of 1
    let mut varint = || {
        let mut n = 0u64;
        let mut shift = 0;
        loop {
            let byte = index[at];
            at += 1;
            n |= u64::from(byte & 0x7f) << shift;
            shift += 7;
            if byte < 0x80 {
                return n;
            }
        }
    };
    let record = (varint(), varint());
    (&stream[12..stream.len() - 12 - index_len], record)
}

/// One xz stream holding the block of each of `streams`, all with the same
/// check.
fn xz_joined(streams: &[Vec<u8>]) -> Vec<u8> {
    let mut out = streams[0][..12].to_vec();
    let mut index = vec![0, streams.len() as u8];
    for stream in streams {
        let (block, (unpadded, uncompressed)) = xz_block(stream);
        out.extend_from_slice(block);
        xz_varint(&mut index, unpadded);
        xz_varint(&mut index, uncompressed);
    }
    while index.len() % 4 != 0 {
        index.push(0);
    }
    index.extend_from_slice(&crc32(&index).to_le_bytes());
    let mut footer = (index.len() as u32 / 4 - 1).to_le_bytes().to_vec();
    footer.extend_from_slice(&out[6..8]);
    out.extend_from_slice(&index);
    out.extend_from_slice(&crc32(&footer).to_le_bytes());
    out.extend_from_slice(&footer);
    out.extend_from_slice(b"YZ");
    out
}

/// Too late to read the xz whole: the reader's limit, which the caller can
/// tell from the artifact's.
#[test]
fn a_later_xz_block_with_chained_filters_is_unstreamable() {
    use lzma_rust2::{XzOptions, XzWriter};
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let noise: Vec<u8> = (0..100_000)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect();
    let mut writer = XzWriter::new(Vec::new(), XzOptions::with_preset(0)).unwrap();
    writer.write_all(&noise).unwrap();
    let plain = writer.finish().unwrap();
    let artifact = xz_joined(&[plain, xz_with_chained_filters(b"the second block")]);
    assert!(artifact.len() > 64 * 1024 + 4096);
    let whole = list(Format::Xz, &artifact).unwrap();
    assert_eq!(whole.entries.len(), 1);
    // The head is dropped once a chunk takes it past 64 KiB, before the
    // chunk that holds the second block.
    for chunk in [4096, 30_000] {
        let err = push_list(Format::Xz, &artifact, chunk, Some(artifact.len() as u64)).unwrap_err();
        assert_eq!(err.kind(), "unstreamable", "{chunk}: {err}");
    }
    // While the head holds all of the input before the chunk with the second
    // block, the xz is still read whole.
    for chunk in [65536, artifact.len()] {
        assert_eq!(
            push_list(Format::Xz, &artifact, chunk, None).unwrap(),
            whole,
            "{chunk}"
        );
    }
}

/// A gzip whose deflate data is one stored block of `zeros` zero bytes, then
/// a block of the reserved type, which no decoder reads.
fn gzip_broken_after(zeros: u16) -> Vec<u8> {
    let mut gz = hex::decode("1f8b08000000000000ff00").unwrap();
    gz.extend(zeros.to_le_bytes());
    gz.extend((!zeros).to_le_bytes());
    gz.extend(std::iter::repeat_n(0u8, zeros.into()));
    gz.push(0x07);
    gz
}

/// The pull reader stops at the end of the tar, so a gzip broken after it
/// still lists however it is cut, and one broken before it never does.
#[test]
fn a_gzip_broken_after_the_end_of_its_tar_lists_however_it_is_cut() {
    let after = gzip_broken_after(1536);
    assert!(list(Format::TarGz, &after).unwrap().entries.is_empty());
    assert_push_matches(Format::TarGz, &after);
    let before = gzip_broken_after(512);
    assert_eq!(list(Format::TarGz, &before).unwrap_err().kind(), "invalid");
    assert_push_matches(Format::TarGz, &before);
}
