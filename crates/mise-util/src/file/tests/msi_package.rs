use super::*;
use std::io::Cursor;

/// A file of a test package: its File table key, directory, `FileName` and data.
struct TestFile {
    key: &'static str,
    dir: &'static str,
    name: &'static str,
    data: Vec<u8>,
}

fn test_file(key: &'static str, dir: &'static str, name: &'static str, data: &[u8]) -> TestFile {
    TestFile {
        key,
        dir,
        name,
        data: data.to_vec(),
    }
}

/// Directories of a test package as `(id, parent, DefaultDir)`, laid out like
/// a package that installs to `Program Files\Vendor\App`.
const DIRECTORIES: &[(&str, Option<&str>, &str)] = &[
    ("TARGETDIR", None, "SourceDir"),
    // Unnamed in the source image, as WiX writes standard directories.
    ("ProgramFiles64Folder", Some("TARGETDIR"), "."),
    ("VendorDir", Some("ProgramFiles64Folder"), "vendor~1|Vendor"),
    ("APPDIR", Some("VendorDir"), "AppTarget:App"),
    ("BinDir", Some("APPDIR"), "bin"),
];

/// A package whose files are in an MSZIP folder and an uncompressed one of an
/// embedded cabinet, with the given Media table cabinet name.
fn build_package(path: &Path, directories: &[(&str, Option<&str>, &str)], files: &[TestFile]) {
    build_package_with_cabinet(path, directories, files, "#data.cab", |_| {});
}

/// The time every file of a test cabinet is stamped with: 2020-03-04 05:06:08.
const CAB_FILE_TIME: u64 = 1_583_298_368;

/// [`build_package`], with `cabinet` as the Media table's cabinet name and
/// `tamper` applied to the cabinet's bytes before they are embedded.
fn build_package_with_cabinet(
    path: &Path,
    directories: &[(&str, Option<&str>, &str)],
    files: &[TestFile],
    cabinet: &str,
    tamper: fn(&mut Vec<u8>),
) {
    let datetime = time::PrimitiveDateTime::new(
        time::Date::from_calendar_date(2020, time::Month::March, 4).unwrap(),
        time::Time::from_hms(5, 6, 8).unwrap(),
    );
    let mut builder = ::cab::CabinetBuilder::new();
    let (compressed, stored) = files.split_at(files.len().div_ceil(2));
    let folder = builder.add_folder(::cab::CompressionType::MsZip);
    for file in compressed {
        folder.add_file(file.key).set_datetime(datetime);
    }
    if !stored.is_empty() {
        let folder = builder.add_folder(::cab::CompressionType::None);
        for file in stored {
            folder.add_file(file.key).set_datetime(datetime);
        }
    }
    let mut writer = builder.build(Cursor::new(Vec::new())).unwrap();
    while let Some(mut entry) = writer.next_file().unwrap() {
        let file = files.iter().find(|f| f.key == entry.file_name()).unwrap();
        entry.write_all(&file.data).unwrap();
    }
    let mut cab = writer.finish().unwrap().into_inner();
    tamper(&mut cab);

    let mut package =
        msi::Package::create(msi::PackageType::Installer, Cursor::new(Vec::new())).unwrap();
    package.summary_info_mut().set_word_count(2);
    let id = |name: &str| msi::Column::build(name).id_string(72);
    package
        .create_table(
            "Directory",
            vec![
                msi::Column::build("Directory").primary_key().id_string(72),
                msi::Column::build("Directory_Parent")
                    .nullable()
                    .id_string(72),
                msi::Column::build("DefaultDir").string(255),
            ],
        )
        .unwrap();
    package
        .create_table(
            "Component",
            vec![
                msi::Column::build("Component").primary_key().id_string(72),
                id("Directory_"),
            ],
        )
        .unwrap();
    package
        .create_table(
            "File",
            vec![
                msi::Column::build("File").primary_key().id_string(72),
                id("Component_"),
                msi::Column::build("FileName").string(255),
                msi::Column::build("FileSize").int32(),
                msi::Column::build("Attributes").nullable().int16(),
                msi::Column::build("Sequence").int32(),
            ],
        )
        .unwrap();
    package
        .create_table(
            "Media",
            vec![
                msi::Column::build("DiskId").primary_key().int16(),
                msi::Column::build("LastSequence").int32(),
                msi::Column::build("Cabinet").nullable().string(255),
            ],
        )
        .unwrap();

    let rows = directories
        .iter()
        .map(|(dir, parent, default_dir)| {
            vec![
                msi::Value::from(*dir),
                parent.map_or(msi::Value::Null, msi::Value::from),
                msi::Value::from(*default_dir),
            ]
        })
        .collect();
    package
        .insert_rows(msi::Insert::into("Directory").rows(rows))
        .unwrap();
    let mut components = Vec::new();
    let mut file_rows = Vec::new();
    for (sequence, file) in files.iter().enumerate() {
        let component = format!("C_{}", file.key);
        components.push(vec![
            msi::Value::from(component.as_str()),
            msi::Value::from(file.dir),
        ]);
        file_rows.push(vec![
            msi::Value::from(file.key),
            msi::Value::from(component.as_str()),
            msi::Value::from(file.name),
            msi::Value::from(file.data.len() as i32),
            msi::Value::Null,
            msi::Value::from(sequence as i32 + 1),
        ]);
    }
    package
        .insert_rows(msi::Insert::into("Component").rows(components))
        .unwrap();
    package
        .insert_rows(msi::Insert::into("File").rows(file_rows))
        .unwrap();
    package
        .insert_rows(msi::Insert::into("Media").row(vec![
            msi::Value::from(1i16),
            msi::Value::from(files.len() as i32),
            msi::Value::from(cabinet),
        ]))
        .unwrap();
    package
        .write_stream("data.cab")
        .unwrap()
        .write_all(&cab)
        .unwrap();
    let bytes = package.into_inner().unwrap().into_inner();
    std::fs::write(path, bytes).unwrap();
}

/// Data that spans several 32 KiB cabinet blocks and compresses well, with
/// repeats far enough apart that deflate matches reach into earlier blocks.
fn multi_block_data() -> Vec<u8> {
    let line: Vec<u8> = (0..=255u8).collect();
    let mut data = Vec::new();
    for i in 0..400u32 {
        data.extend_from_slice(&line);
        data.extend_from_slice(&i.to_le_bytes());
    }
    data
}

fn app_files() -> Vec<TestFile> {
    vec![
        test_file("tool.exe", "APPDIR", "tool.exe", b"tool binary"),
        test_file("big.dll", "BinDir", "big.dll", &multi_block_data()),
        test_file("readme", "APPDIR", "README~1.TXT|README.txt", b"read me"),
        test_file("empty", "BinDir", "empty.txt", b""),
    ]
}

#[test]
fn test_msi_format_from_file_name() {
    assert_eq!(
        ExtractionFormat::from_file_name("AWSCLIV2-2.43.3.msi"),
        ExtractionFormat::Msi
    );
    assert_eq!(
        ExtractionFormat::from_ext("MSI"),
        Some(ExtractionFormat::Msi)
    );
    assert!(ExtractionFormat::Msi.is_archive());
}

#[test]
fn test_extract_msi() {
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("app.msi");
    let files = app_files();
    build_package(&archive, DIRECTORIES, &files);

    assert_eq!(
        crate::file::msi_package::inspect_msi_contents(&archive).unwrap(),
        vec![("Vendor".to_string(), true)]
    );
    assert!(should_strip_components(&archive, ExtractionFormat::Msi).unwrap());

    let dest = dir.path().join("out");
    extract_archive(
        &archive,
        &dest,
        ExtractionFormat::Msi,
        &ExtractOptions::default(),
    )
    .unwrap();
    // Long names, the source part of `target:source`, and no directory for `.`.
    let app = dest.join("Vendor").join("App");
    assert_eq!(std::fs::read(app.join("tool.exe")).unwrap(), b"tool binary");
    assert_eq!(std::fs::read(app.join("README.txt")).unwrap(), b"read me");
    assert_eq!(
        std::fs::read(app.join("bin").join("big.dll")).unwrap(),
        multi_block_data()
    );
    assert_eq!(
        std::fs::read(app.join("bin").join("empty.txt")).unwrap(),
        b""
    );
    let mut entries: Vec<_> = WalkDir::new(&dest)
        .into_iter()
        .map(|e| {
            e.unwrap()
                .path()
                .strip_prefix(&dest)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect();
    entries.sort();
    assert_eq!(
        entries,
        [
            "",
            "Vendor",
            "Vendor/App",
            "Vendor/App/README.txt",
            "Vendor/App/bin",
            "Vendor/App/bin/big.dll",
            "Vendor/App/bin/empty.txt",
            "Vendor/App/tool.exe",
        ]
    );
}

#[test]
fn test_extract_msi_strip_components() {
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("app.msi");
    build_package(&archive, DIRECTORIES, &app_files());

    let dest = dir.path().join("out");
    extract_archive(
        &archive,
        &dest,
        ExtractionFormat::Msi,
        &ExtractOptions {
            strip_components: 2,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        std::fs::read(dest.join("tool.exe")).unwrap(),
        b"tool binary"
    );
    assert_eq!(
        std::fs::read(dest.join("bin").join("big.dll")).unwrap(),
        multi_block_data()
    );
    assert!(!dest.join("Vendor").exists());

    // Files with no more directories than are stripped are left out, as tar does.
    let dest = dir.path().join("out3");
    extract_archive(
        &archive,
        &dest,
        ExtractionFormat::Msi,
        &ExtractOptions {
            strip_components: 3,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        std::fs::read(dest.join("big.dll")).unwrap(),
        multi_block_data()
    );
    assert!(!dest.join("tool.exe").exists());
}

#[test]
fn test_extract_msi_short_names() {
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("app.msi");
    build_package(&archive, DIRECTORIES, &app_files());
    // Mark the package as one that uses short file names.
    let mut package = msi::open_rw(&archive).unwrap();
    package.summary_info_mut().set_word_count(3);
    package.flush().unwrap();
    drop(package);

    let dest = dir.path().join("out");
    extract_archive(
        &archive,
        &dest,
        ExtractionFormat::Msi,
        &ExtractOptions::default(),
    )
    .unwrap();
    let app = dest.join("vendor~1").join("App");
    assert_eq!(std::fs::read(app.join("README~1.TXT")).unwrap(), b"read me");
}

#[test]
fn test_extract_msi_preserves_mtime() {
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("app.msi");
    build_package(&archive, DIRECTORIES, &app_files());

    let dest = dir.path().join("out");
    extract_archive(
        &archive,
        &dest,
        ExtractionFormat::Msi,
        &ExtractOptions::default(),
    )
    .unwrap();
    // The cabinet's MS-DOS time, read as UTC.
    let mtime = |path: &str| {
        dest.join(path)
            .metadata()
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    };
    assert_eq!(mtime("Vendor/App/tool.exe"), CAB_FILE_TIME);
    assert_eq!(mtime("Vendor/App/README.txt"), CAB_FILE_TIME);

    let dest = dir.path().join("now");
    extract_archive(
        &archive,
        &dest,
        ExtractionFormat::Msi,
        &ExtractOptions {
            preserve_mtime: false,
            ..Default::default()
        },
    )
    .unwrap();
    let mtime = dest
        .join("Vendor/App/tool.exe")
        .metadata()
        .unwrap()
        .modified()
        .unwrap();
    assert!(mtime > SystemTime::UNIX_EPOCH + Duration::from_secs(CAB_FILE_TIME + 1));
}

#[test]
fn test_extract_msi_case_variant_paths_are_one_file() {
    // Different folders, so without merging them two threads would write the
    // same file on Windows.
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("app.msi");
    build_package(
        &archive,
        DIRECTORIES,
        &[
            test_file("tool_old", "APPDIR", "Tool.exe", b"old"),
            test_file("tool_new", "APPDIR", "tool.exe", b"new"),
        ],
    );

    let dest = dir.path().join("out");
    extract_archive(
        &archive,
        &dest,
        ExtractionFormat::Msi,
        &ExtractOptions::default(),
    )
    .unwrap();
    let app = dest.join("Vendor/App");
    let names: Vec<_> = std::fs::read_dir(&app)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, ["tool.exe"]);
    assert_eq!(std::fs::read(app.join("tool.exe")).unwrap(), b"new");
}

#[test]
fn test_windows_path_key() {
    use crate::file::msi_package::windows_path_key;
    assert_eq!(
        windows_path_key("App/Tool.exe"),
        windows_path_key("app/tool.EXE")
    );
    // Windows keeps these apart: its upcase table maps one character to one.
    assert_ne!(
        windows_path_key("\u{130}.txt"),
        windows_path_key("i\u{307}.txt")
    );
    assert_ne!(windows_path_key("stra\u{df}e"), windows_path_key("strasse"));
    // NTFS maps U+1F80 to U+1F88, though the full upper case of each is two
    // characters.
    assert_eq!(
        windows_path_key("\u{1f80}.txt"),
        windows_path_key("\u{1f88}.txt")
    );
}

#[test]
fn test_windows_device_names() {
    use crate::file::msi_package::is_windows_device_name;
    for name in [
        "nul",
        "NUL.txt",
        "con",
        "Com1.exe",
        "lpt9",
        "COM\u{b9}",
        "aux .dll",
        "CONIN$",
    ] {
        assert!(is_windows_device_name(name), "{name}");
    }
    // Not reserved, whatever older documentation said about `COM0` and `LPT0`.
    for name in [
        "COM0.dll",
        "LPT0",
        "COM10",
        "console.exe",
        "nul_",
        "tool.exe",
    ] {
        assert!(!is_windows_device_name(name), "{name}");
    }
}

#[test]
fn test_extract_msi_cabinet_named_by_several_media_rows() {
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("app.msi");
    build_package(&archive, DIRECTORIES, &app_files());
    let mut package = msi::open_rw(&archive).unwrap();
    package
        .insert_rows(msi::Insert::into("Media").row(vec![
            msi::Value::from(2i16),
            msi::Value::from(100),
            msi::Value::from("#data.cab"),
        ]))
        .unwrap();
    package.flush().unwrap();
    drop(package);

    let dest = dir.path().join("out");
    extract_archive(
        &archive,
        &dest,
        ExtractionFormat::Msi,
        &ExtractOptions::default(),
    )
    .unwrap();
    assert_eq!(
        std::fs::read(dest.join("Vendor/App/tool.exe")).unwrap(),
        b"tool binary"
    );
}

#[test]
fn test_extract_msi_rejects_a_damaged_block() {
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("app.msi");
    // README.txt is in the uncompressed folder, so its bytes appear as they are.
    build_package_with_cabinet(&archive, DIRECTORIES, &app_files(), "#data.cab", |cab| {
        let at = cab.windows(7).position(|w| w == b"read me").unwrap();
        cab[at] = b'R';
    });
    let err = extract_archive(
        &archive,
        &dir.path().join("out"),
        ExtractionFormat::Msi,
        &ExtractOptions::default(),
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("checksum"), "{err:#}");
}

#[test]
fn test_extract_msi_duplicate_path_keeps_last_installed() {
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("app.msi");
    build_package(
        &archive,
        DIRECTORIES,
        &[
            test_file("tool_x86", "APPDIR", "tool.exe", b"x86"),
            test_file("tool_x64", "APPDIR", "tool.exe", b"x64"),
        ],
    );

    let dest = dir.path().join("out");
    extract_archive(
        &archive,
        &dest,
        ExtractionFormat::Msi,
        &ExtractOptions::default(),
    )
    .unwrap();
    assert_eq!(
        std::fs::read(dest.join("Vendor/App/tool.exe")).unwrap(),
        b"x64"
    );
}

#[test]
fn test_extract_msi_rejects_unsafe_names() {
    for (directories, files) in [
        (
            &[
                ("TARGETDIR", None, "SourceDir"),
                ("Escape", Some("TARGETDIR"), ".."),
            ][..],
            vec![test_file("tool", "Escape", "tool.exe", b"tool")],
        ),
        (
            DIRECTORIES,
            vec![test_file("tool", "APPDIR", "../tool.exe", b"tool")],
        ),
        (
            DIRECTORIES,
            vec![test_file("tool", "APPDIR", "sub\\tool.exe", b"tool")],
        ),
        (
            DIRECTORIES,
            vec![test_file("tool", "APPDIR", "tool.exe:stream", b"tool")],
        ),
        // Windows devices, in any directory and with any extension.
        (
            DIRECTORIES,
            vec![test_file("tool", "APPDIR", "nul.txt", b"tool")],
        ),
        (
            DIRECTORIES,
            vec![test_file("tool", "APPDIR", "COM1.exe", b"tool")],
        ),
        (
            &[
                ("TARGETDIR", None, "SourceDir"),
                ("Device", Some("TARGETDIR"), "con"),
            ][..],
            vec![test_file("tool", "Device", "tool.exe", b"tool")],
        ),
        // Windows drops a trailing period or space, so these would be the
        // same file as `tool.exe`, written from another cabinet folder.
        (
            DIRECTORIES,
            vec![
                test_file("tool", "APPDIR", "tool.exe", b"tool"),
                test_file("tool_dot", "APPDIR", "tool.exe.", b"dot"),
            ],
        ),
        (
            DIRECTORIES,
            vec![
                test_file("tool", "APPDIR", "tool.exe", b"tool"),
                test_file("tool_space", "APPDIR", "tool.exe ", b"space"),
            ],
        ),
        (
            &[
                ("TARGETDIR", None, "SourceDir"),
                ("Dotted", Some("TARGETDIR"), "App."),
            ][..],
            vec![test_file("tool", "Dotted", "tool.exe", b"tool")],
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("app.msi");
        build_package(&archive, directories, &files);
        let err = extract_archive(
            &archive,
            &dir.path().join("out"),
            ExtractionFormat::Msi,
            &ExtractOptions::default(),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("unsafe"), "{err:#}");
        assert!(!dir.path().join("tool.exe").exists());
    }
}

#[test]
fn test_extract_msi_rejects_directory_cycle() {
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("app.msi");
    build_package(
        &archive,
        &[("A", Some("B"), "a"), ("B", Some("A"), "b")],
        &[test_file("tool", "A", "tool.exe", b"tool")],
    );
    let err = extract_archive(
        &archive,
        &dir.path().join("out"),
        ExtractionFormat::Msi,
        &ExtractOptions::default(),
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("cycle"), "{err:#}");
}

#[test]
fn test_extract_msi_rejects_external_cabinet() {
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("app.msi");
    build_package_with_cabinet(&archive, DIRECTORIES, &app_files(), "data.cab", |_| {});
    let err = extract_archive(
        &archive,
        &dir.path().join("out"),
        ExtractionFormat::Msi,
        &ExtractOptions::default(),
    )
    .unwrap_err();
    assert!(
        format!("{err:#}").contains("cabinet outside the package"),
        "{err:#}"
    );
}

#[test]
fn test_extract_msi_refuses_a_bomb() {
    let _lock = crate::testing::lock_ignoring_poison(&crate::testing::SETTINGS_LOCK);
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("app.msi");
    let zeroes = vec![0; 4 * 1024 * 1024];
    build_package(
        &archive,
        DIRECTORIES,
        &[test_file("zeroes", "APPDIR", "zeroes", &zeroes)],
    );
    assert!(extract_limit(&archive).unwrap() < zeroes.len() as u64);

    let dest = dir.path().join("out");
    let err = extract_archive(
        &archive,
        &dest,
        ExtractionFormat::Msi,
        &ExtractOptions::default(),
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("extract_max_ratio"), "{err:#}");
    assert!(!dest.join("Vendor/App/zeroes").exists());
}
