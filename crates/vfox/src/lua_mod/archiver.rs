use crate::error::Result;
use crate::extract::{TarCompression, extract_limit, untar};
use crate::unzip::extract_zip;
use mlua::{ExternalResult, Lua, MultiValue, Table, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

pub(crate) fn mod_archiver(lua: &Lua) -> Result<()> {
    let package: Table = lua.globals().get("package")?;
    let loaded: Table = package.get("loaded")?;
    Ok(loaded.set(
        "archiver",
        lua.create_table_from(vec![(
            "decompress",
            lua.create_async_function(
                |_lua: mlua::Lua, input| async move { decompress(&_lua, input) },
            )?,
        )])?,
    )?)
}

fn decompress(_lua: &Lua, input: MultiValue) -> mlua::Result<()> {
    let paths: Vec<mlua::Value> = input.into_iter().collect();
    if paths.len() < 2 {
        return Err(mlua::Error::runtime(
            "archiver.decompress requires an archive and destination",
        ));
    }
    let archive: PathBuf = PathBuf::from(paths[0].to_string()?);
    let destination: PathBuf = PathBuf::from(paths[1].to_string()?);
    let strip_components = match paths.get(2) {
        None | Some(Value::Nil) => 0,
        Some(Value::Table(options)) => options
            .get::<Option<usize>>("strip_components")?
            .unwrap_or(0),
        Some(value) => {
            return Err(mlua::Error::runtime(format!(
                "archiver.decompress options must be a table, got {}",
                value.type_name()
            )));
        }
    };
    if strip_components > 1 {
        return Err(mlua::Error::runtime(
            "archiver.decompress only supports strip_components values of 0 or 1",
        ));
    }

    if strip_components == 0 {
        decompress_archive(&archive, &destination)?;
        return ensure_links_stay_within(&destination);
    }

    let parent = destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    xx::file::mkdirp(parent).into_lua_err()?;
    let temp_dir = tempfile::Builder::new()
        .prefix(".mise-extract-")
        .tempdir_in(parent)
        .into_lua_err()?;
    decompress_archive(&archive, temp_dir.path())?;
    xx::file::mkdirp(&destination).into_lua_err()?;
    strip_archive_path_components(temp_dir.path(), &destination)?;
    ensure_links_stay_within(&destination)
}

/// Plugins go on to write and chmod fixed names below the destination, which
/// would follow a link the archive shipped out of it.
fn ensure_links_stay_within(destination: &Path) -> mlua::Result<()> {
    crate::vfox::ensure_symlinks_stay_within(destination).map_err(mlua::Error::external)
}

/// Match mise's built-in archive extraction behavior: promote the contents of
/// top-level directories while retaining files that are already at the root.
fn strip_archive_path_components(extracted: &Path, destination: &Path) -> mlua::Result<()> {
    let mut moves = vec![];
    let mut targets = BTreeSet::new();
    for entry in xx::file::ls(extracted).into_lua_err()? {
        if entry
            .symlink_metadata()
            .into_lua_err()?
            .file_type()
            .is_dir()
        {
            for child in xx::file::ls(&entry).into_lua_err()? {
                let file_name = child.file_name().ok_or_else(|| {
                    mlua::Error::runtime(format!("invalid archive entry: {}", child.display()))
                })?;
                plan_move(
                    child.clone(),
                    destination.join(file_name),
                    &mut moves,
                    &mut targets,
                )?;
            }
        } else {
            let file_name = entry.file_name().ok_or_else(|| {
                mlua::Error::runtime(format!("invalid archive entry: {}", entry.display()))
            })?;
            plan_move(
                entry.clone(),
                destination.join(file_name),
                &mut moves,
                &mut targets,
            )?;
        }
    }
    for (source, target) in moves {
        xx::file::mv(source, target).into_lua_err()?;
    }
    Ok(())
}

fn plan_move(
    source: PathBuf,
    target: PathBuf,
    moves: &mut Vec<(PathBuf, PathBuf)>,
    targets: &mut BTreeSet<PathBuf>,
) -> mlua::Result<()> {
    let target_exists = match target.symlink_metadata() {
        Ok(_) => true,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) => return Err(mlua::Error::external(err)),
    };
    if target_exists || !targets.insert(target.clone()) {
        return Err(mlua::Error::runtime(format!(
            "archive strip destination already exists: {}",
            target.display()
        )));
    }
    moves.push((source, target));
    Ok(())
}

fn decompress_archive(archive: &Path, destination: &Path) -> mlua::Result<()> {
    let filename = archive
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            mlua::Error::runtime(format!("invalid archive path: {}", archive.display()))
        })?;
    if filename.ends_with(".zip") {
        // `extract_zip` refuses entry names that leave the destination (`../x`,
        // `/x`) and links that lead out of it, and leaves out links to absolute
        // paths.
        let unzip = || -> zip::result::ZipResult<()> {
            let limit = extract_limit(archive)?;
            let mut zip = zip::ZipArchive::new(std::fs::File::open(archive)?)?;
            extract_zip(&mut zip, destination, limit)
        };
        unzip().map_err(|err| {
            mlua::Error::runtime(format!(
                "failed to extract {} into {}: {err}",
                archive.display(),
                destination.display()
            ))
        })?;
    } else if filename.ends_with(".tar.gz") {
        untar(archive, destination, TarCompression::Gz).into_lua_err()?;
    } else if filename.ends_with(".tar.xz") {
        untar(archive, destination, TarCompression::Xz).into_lua_err()?;
    } else if filename.ends_with(".tar.bz2") {
        untar(archive, destination, TarCompression::Bz2).into_lua_err()?;
    } else {
        return Err(mlua::Error::runtime(format!(
            "unsupported archive format: {}",
            archive.display()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_zip() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let dst_path = temp_dir.path().join("unzip");
        let dst_path_str = dst_path.to_string_lossy().to_string();
        let lua = Lua::new();
        mod_archiver(&lua).unwrap();
        lua.load(mlua::chunk! {
            local archiver = require("archiver")
            archiver.decompress("test/data/foo.zip", $dst_path_str)
        })
        .exec()
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(dst_path.join("foo/test.txt")).unwrap(),
            "yep\n"
        );
        // TempDir automatically cleans up when dropped
    }

    #[test]
    fn test_zip_strip_components() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let dst_path = temp_dir.path().join("unzip");
        let dst_path_str = dst_path.to_string_lossy().to_string();
        let lua = Lua::new();
        mod_archiver(&lua).unwrap();
        lua.load(mlua::chunk! {
            local archiver = require("archiver")
            archiver.decompress("test/data/foo.zip", $dst_path_str, {strip_components = 1})
        })
        .exec()
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(dst_path.join("test.txt")).unwrap(),
            "yep\n"
        );
        assert!(!dst_path.join("foo").exists());
    }

    #[test]
    fn test_strip_components_preserves_root_files() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let extracted = temp_dir.path().join("extracted");
        let destination = temp_dir.path().join("destination");
        std::fs::create_dir_all(extracted.join("pkg")).unwrap();
        std::fs::create_dir_all(&destination).unwrap();
        std::fs::write(extracted.join("README"), "readme").unwrap();
        std::fs::write(extracted.join("pkg/tool"), "tool").unwrap();

        strip_archive_path_components(&extracted, &destination).unwrap();

        assert_eq!(
            std::fs::read_to_string(destination.join("README")).unwrap(),
            "readme"
        );
        assert_eq!(
            std::fs::read_to_string(destination.join("tool")).unwrap(),
            "tool"
        );
        assert!(!destination.join("pkg").exists());
    }

    #[test]
    fn test_strip_components_rejects_collisions_before_moving() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let extracted = temp_dir.path().join("extracted");
        let destination = temp_dir.path().join("destination");
        std::fs::create_dir_all(extracted.join("pkg")).unwrap();
        std::fs::create_dir_all(&destination).unwrap();
        std::fs::write(extracted.join("tool"), "root").unwrap();
        std::fs::write(extracted.join("pkg/tool"), "nested").unwrap();

        let err = strip_archive_path_components(&extracted, &destination).unwrap_err();

        assert!(err.to_string().contains("destination already exists"));
        assert!(!destination.join("tool").exists());
        assert!(extracted.join("tool").exists());
        assert!(extracted.join("pkg/tool").exists());
    }

    #[cfg(unix)]
    #[test]
    fn test_decompress_rejects_symlinks_leaving_the_destination() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let source = temp_dir.path().join("pkg");
        std::fs::create_dir_all(source.join("bin")).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", source.join("bin/tool")).unwrap();
        let archive = temp_dir.path().join("pkg.tar.gz");
        let packed = std::process::Command::new("tar")
            .arg("-czf")
            .arg(&archive)
            .arg("-C")
            .arg(temp_dir.path())
            .arg("pkg")
            .status()
            .is_ok_and(|status| status.success());
        if !packed {
            return; // no tar to build the fixture with
        }
        let archive = archive.to_string_lossy().to_string();
        for strip in [0, 1] {
            let dst_path = temp_dir.path().join(format!("out-{strip}"));
            let dst_path_str = dst_path.to_string_lossy().to_string();
            let archive = archive.clone();
            let lua = Lua::new();
            mod_archiver(&lua).unwrap();
            let err = lua
                .load(mlua::chunk! {
                    local archiver = require("archiver")
                    archiver.decompress($archive, $dst_path_str, {strip_components = $strip})
                })
                .exec()
                .unwrap_err();
            assert!(err.to_string().contains("points outside of"), "{err}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_decompress_accepts_absolute_links_inside_the_destination() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let dst_path = temp_dir.path().join("unzip");
        std::fs::create_dir_all(dst_path.join("lib")).unwrap();
        std::fs::write(dst_path.join("lib/tool"), "tool").unwrap();
        // Already in the destination, pointing into it by absolute path.
        std::os::unix::fs::symlink(dst_path.join("lib/tool"), dst_path.join("tool")).unwrap();
        let dst_path_str = dst_path.to_string_lossy().to_string();
        let lua = Lua::new();
        mod_archiver(&lua).unwrap();
        lua.load(mlua::chunk! {
            local archiver = require("archiver")
            archiver.decompress("test/data/foo.zip", $dst_path_str)
        })
        .exec()
        .unwrap();
        assert!(dst_path.join("foo/test.txt").is_file());
    }

    fn write_zip(path: &Path, entries: &[(&str, &str)]) {
        let mut zip = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        for (name, content) in entries {
            zip.start_file(*name, options).unwrap();
            std::io::Write::write_all(&mut zip, content.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
    }

    #[test]
    fn test_zip_entries_leaving_the_destination_are_refused() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let work = temp_dir.path().join("a/b");
        std::fs::create_dir_all(&work).unwrap();
        let escape = temp_dir.path().join("a/escaped.txt");
        let archive = work.join("evil.zip");
        write_zip(
            &archive,
            &[("pkg/ok.txt", "ok"), ("../../escaped.txt", "pwned")],
        );
        let archive = archive.to_string_lossy().to_string();
        for strip in [0, 1] {
            let dst_path = work.join(format!("out-{strip}"));
            let dst_path_str = dst_path.to_string_lossy().to_string();
            let archive = archive.clone();
            let lua = Lua::new();
            mod_archiver(&lua).unwrap();
            let err = lua
                .load(mlua::chunk! {
                    local archiver = require("archiver")
                    archiver.decompress($archive, $dst_path_str, {strip_components = $strip})
                })
                .exec()
                .unwrap_err();
            assert!(err.to_string().contains("failed to extract"), "{err}");
            assert!(!escape.exists(), "strip {strip} wrote {}", escape.display());
            assert!(!work.join("escaped.txt").exists());
        }
    }

    #[test]
    fn test_zip_absolute_entry_names_stay_in_the_destination() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let outside = temp_dir.path().join("outside.txt");
        let archive = temp_dir.path().join("abs.zip");
        let name = outside.to_string_lossy().to_string();
        write_zip(&archive, &[(name.as_str(), "pwned")]);
        let archive = archive.to_string_lossy().to_string();
        let dst_path = temp_dir.path().join("out");
        let dst_path_str = dst_path.to_string_lossy().to_string();
        let lua = Lua::new();
        mod_archiver(&lua).unwrap();
        // Either refused or unpacked below the destination; never at the name.
        let _ = lua
            .load(mlua::chunk! {
                local archiver = require("archiver")
                archiver.decompress($archive, $dst_path_str)
            })
            .exec();
        assert!(!outside.exists());
    }

    #[test]
    fn test_decompress_stops_at_the_extract_limit() {
        use crate::extract::tests::{tar_of_zeroes, write_compressed};
        let temp_dir = tempfile::TempDir::new().unwrap();
        let bomb = tar_of_zeroes("pkg/padding", 1024 * 1024);
        let zip = temp_dir.path().join("pkg.zip");
        {
            let mut writer = zip::ZipWriter::new(std::fs::File::create(&zip).unwrap());
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            writer.start_file("pkg/padding", options).unwrap();
            std::io::Write::write_all(&mut writer, &vec![0; 1024 * 1024]).unwrap();
            writer.finish().unwrap();
        }
        for name in ["pkg.tar.gz", "pkg.tar.xz", "pkg.tar.bz2", "pkg.zip"] {
            let archive = temp_dir.path().join(name);
            if !name.ends_with(".zip") {
                write_compressed(&archive, &bomb);
            }
            let archive = archive.to_string_lossy().to_string();
            for strip in [0, 1] {
                let dst_path = temp_dir.path().join(format!("{name}-{strip}"));
                let dst_path_str = dst_path.to_string_lossy().to_string();
                let archive = archive.clone();
                let lua = Lua::new();
                mod_archiver(&lua).unwrap();
                let err = lua
                    .load(mlua::chunk! {
                        local archiver = require("archiver")
                        archiver.decompress($archive, $dst_path_str, {strip_components = $strip})
                    })
                    .exec()
                    .unwrap_err();
                // The minimum, 256 KiB in tests: the archives are about 1 KiB.
                assert!(
                    err.to_string().contains(
                        "unpacked size exceeds 262144 bytes, the limit set by the extract_max_ratio setting"
                    ),
                    "{name} strip {strip}: {err}"
                );
                let padding = if strip == 0 { "pkg/padding" } else { "padding" };
                let written = dst_path.join(padding).metadata().map_or(0, |m| m.len());
                assert!(written <= 256 * 1024, "{name} strip {strip}: {written}");
            }
        }
    }

    #[test]
    fn test_decompress_error_can_be_caught_with_pcall() {
        let lua = Lua::new();
        mod_archiver(&lua).unwrap();
        lua.load(mlua::chunk! {
            local archiver = require("archiver")
            local ok, err = pcall(archiver.decompress, "archive.rar", "destination")
            assert(not ok, "pcall should catch decompression errors")
            assert(tostring(err):match("unsupported archive format"))
        })
        .exec()
        .unwrap();
    }

    #[test]
    fn test_unsupported_archive_returns_lua_error() {
        let lua = Lua::new();
        mod_archiver(&lua).unwrap();
        let err = lua
            .load(mlua::chunk! {
                local archiver = require("archiver")
                archiver.decompress("archive.rar", "destination")
            })
            .exec()
            .unwrap_err();
        assert!(err.to_string().contains("unsupported archive format"));
    }
}
