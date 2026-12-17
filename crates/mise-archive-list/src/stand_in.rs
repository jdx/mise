//! A stand-in for an artifact: the same entries as its [`ArchiveList`], in the
//! same order and format, with placeholder contents.
//!
//! mise installs the stand-in with the code that installs the real artifact,
//! so every step after reading the archive (extracting, stripping a top
//! directory, renaming, linking bins) runs as it would. The digest of the
//! result then takes each file's sha256 from the list, found through the
//! placeholder the file holds ([`placeholder_index`]).

use std::io::{Cursor, Write};

use crate::{APPLEDOUBLE_MAGIC, ArchiveList, Entry, Error, Format, Kind, invalid};

const PLACEHOLDER: &str = "mise-archive-list placeholder ";

/// What the stand-in of entry `index` of artifact `artifact` holds. A sidecar
/// the list marks as AppleDouble keeps the magic number, so it is still
/// recognised as one.
pub(crate) fn placeholder(artifact: usize, index: usize, entry: &Entry) -> Vec<u8> {
    let mut bytes = Vec::new();
    if entry.appledouble {
        bytes.extend_from_slice(&APPLEDOUBLE_MAGIC);
    }
    bytes.extend_from_slice(format!("{PLACEHOLDER}{artifact}.{index}\n").as_bytes());
    bytes
}

/// The artifact and entry whose placeholder `contents` is, if it is one.
pub fn placeholder_index(contents: &[u8]) -> Option<(usize, usize)> {
    let contents = contents
        .strip_prefix(&APPLEDOUBLE_MAGIC)
        .unwrap_or(contents);
    let (artifact, index) = std::str::from_utf8(contents)
        .ok()?
        .strip_prefix(PLACEHOLDER)?
        .strip_suffix('\n')?
        .split_once('.')?;
    Some((artifact.parse().ok()?, index.parse().ok()?))
}

/// The most a placeholder can hold, for a caller reading one back.
pub const PLACEHOLDER_MAX_LEN: usize = 128;

/// Build the stand-in of the artifact `list` describes. `artifact` numbers it
/// among the artifacts of one install, so that their placeholders differ.
pub fn stand_in(artifact: usize, list: &ArchiveList) -> Result<Vec<u8>, Error> {
    let format = Format::from_name(&list.format)
        .ok_or_else(|| Error::Unsupported(format!("format {}", list.format)))?;
    if format == Format::Zip {
        return zip(artifact, list);
    }
    let stream = if format.is_tar() {
        tar(artifact, list)?
    } else {
        let [entry] = list.entries.as_slice() else {
            return Err(invalid("a single-file list has one entry"));
        };
        placeholder(artifact, 0, entry)
    };
    compress_bytes(format, stream)
}

pub(crate) fn compress_bytes(format: Format, stream: Vec<u8>) -> Result<Vec<u8>, Error> {
    Ok(match format {
        Format::Tar | Format::Raw => stream,
        Format::TarGz | Format::Gz => {
            let mut encoder =
                flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            encoder.write_all(&stream).map_err(invalid)?;
            encoder.finish().map_err(invalid)?
        }
        Format::TarXz | Format::Xz => {
            let mut encoder =
                lzma_rust2::XzWriter::new(Vec::new(), lzma_rust2::XzOptions::with_preset(0))
                    .map_err(invalid)?;
            encoder.write_all(&stream).map_err(invalid)?;
            encoder.finish().map_err(invalid)?
        }
        Format::TarBz2 | Format::Bz2 => {
            let mut encoder = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast());
            encoder.write_all(&stream).map_err(invalid)?;
            encoder.finish().map_err(invalid)?
        }
        Format::TarZst | Format::Zst => ruzstd::encoding::compress_to_vec(
            stream.as_slice(),
            ruzstd::encoding::CompressionLevel::Fastest,
        ),
        Format::Zip => return Err(invalid("zip is not a stream")),
    })
}

fn tar(artifact: usize, list: &ArchiveList) -> Result<Vec<u8>, Error> {
    use jdx_tar::{EntryType, Header};

    let mut builder = jdx_tar::Builder::new(Vec::new());
    for (index, entry) in list.entries.iter().enumerate() {
        let mode = entry.mode.unwrap_or(0o644);
        match entry.kind {
            Kind::File => {
                let contents = placeholder(artifact, index, entry);
                let mut header = Header::new_gnu(EntryType::File);
                header.set_mode(mode);
                header.set_size(contents.len() as u64);
                builder
                    .append_data(&mut header, &entry.path, contents.as_slice())
                    .map_err(invalid)?;
            }
            Kind::Dir => {
                let mut header = Header::new_gnu(EntryType::Directory);
                header.set_mode(mode);
                let path = if entry.path.ends_with('/') {
                    entry.path.clone()
                } else {
                    format!("{}/", entry.path)
                };
                builder
                    .append_data(&mut header, path, std::io::empty())
                    .map_err(invalid)?;
            }
            Kind::Symlink | Kind::Hardlink => {
                let mut header = Header::new_gnu(if entry.kind == Kind::Symlink {
                    EntryType::Symlink
                } else {
                    EntryType::Hardlink
                });
                header.set_mode(mode);
                let target = entry
                    .target
                    .as_deref()
                    .ok_or_else(|| invalid(format!("link {} has no target", entry.path)))?;
                builder
                    .append_link(&mut header, &entry.path, target)
                    .map_err(invalid)?;
            }
        }
    }
    builder.into_inner().map_err(invalid)
}

fn zip(artifact: usize, list: &ArchiveList) -> Result<Vec<u8>, Error> {
    use zip::write::SimpleFileOptions;

    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (index, entry) in list.entries.iter().enumerate() {
        // Unix, as the zip crate otherwise picks DOS on Windows, which
        // stores no modes: the stand-in must not depend on the host.
        let mut options = SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored)
            .system(zip::System::Unix);
        if let Some(mode) = entry.mode {
            options = options.unix_permissions(mode & 0o7777);
        }
        match entry.kind {
            Kind::File => {
                writer.start_file(&entry.path, options).map_err(invalid)?;
                writer
                    .write_all(&placeholder(artifact, index, entry))
                    .map_err(invalid)?;
            }
            Kind::Dir => writer
                .add_directory(&entry.path, options)
                .map_err(invalid)?,
            Kind::Symlink => {
                let target = entry
                    .target
                    .as_deref()
                    .ok_or_else(|| invalid(format!("link {} has no target", entry.path)))?;
                writer
                    .add_symlink(&entry.path, target, options)
                    .map_err(invalid)?;
            }
            Kind::Hardlink => return Err(invalid("a zip has no hard links")),
        }
    }
    Ok(writer.finish().map_err(invalid)?.into_inner())
}
