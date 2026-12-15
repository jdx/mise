//! How much a downloaded archive may unpack to, and tar extraction that stops
//! there. `mise-util` has the same rule for mise's own installs: this crate
//! does not depend on it.

use std::io::Read;
use std::path::Path;
use std::sync::OnceLock;

use xx::{XXError, XXResult};

/// The default of mise's `extract_max_ratio` setting.
const DEFAULT_MAX_RATIO: u64 = 100;

static MAX_RATIO: OnceLock<fn() -> u64> = OnceLock::new();

/// Sets how many times its own size an archive may unpack to, which is read
/// each time one is unpacked. Whatever the ratio, an archive may unpack to
/// 256 MiB, and 0 means there is no limit. Until this is called the ratio is
/// 100, the default of mise's `extract_max_ratio` setting.
///
/// The limit holds for the archives a plugin's `PreInstall` hook has mise
/// download and for those its hooks unpack with `archiver.decompress`.
pub fn set_extract_max_ratio(ratio: fn() -> u64) {
    let _ = MAX_RATIO.set(ratio);
}

fn max_ratio() -> u64 {
    MAX_RATIO.get().map_or(DEFAULT_MAX_RATIO, |ratio| ratio())
}

/// Unpacking may always produce this much, whatever the ratio allows: a small
/// download that compresses well is no threat to the disk. Lower in tests,
/// which have to unpack more than this to reach the limit.
const MIN_LIMIT: u64 = if cfg!(test) {
    256 * 1024
} else {
    256 * 1024 * 1024
};

/// The most bytes unpacking `archive` may produce. Release archives rarely
/// unpack to more than 10 times their size, while 1 GiB of zeroes is under
/// 1 KiB of bzip2, so without a bound a small download could fill the disk.
pub(crate) fn extract_limit(archive: &Path) -> std::io::Result<u64> {
    extract_limit_with_ratio(archive, max_ratio())
}

fn extract_limit_with_ratio(archive: &Path, max_ratio: u64) -> std::io::Result<u64> {
    if max_ratio == 0 {
        return Ok(u64::MAX);
    }
    let size = archive.metadata()?.len();
    Ok(size.saturating_mul(max_ratio).max(MIN_LIMIT))
}

/// The message mise's own extraction fails with.
pub(crate) fn limit_error(limit: u64) -> std::io::Error {
    std::io::Error::other(format!(
        "unpacked size exceeds {limit} bytes, the limit set by the extract_max_ratio setting"
    ))
}

/// Fails once more than `limit` bytes have been read from `inner`.
struct LimitedReader<R> {
    inner: R,
    limit: u64,
    remaining: u64,
    exceeded: bool,
}

impl<R: Read> LimitedReader<R> {
    fn new(inner: R, limit: u64) -> Self {
        Self {
            inner,
            limit,
            remaining: limit,
            exceeded: false,
        }
    }
}

impl<R: Read> Read for LimitedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        match self.remaining.checked_sub(n as u64) {
            Some(remaining) => self.remaining = remaining,
            None => {
                self.exceeded = true;
                return Err(limit_error(self.limit));
            }
        }
        Ok(n)
    }
}

/// How a tar archive is compressed.
#[derive(Debug, Clone, Copy)]
pub(crate) enum TarCompression {
    Gz,
    Xz,
    Bz2,
}

/// Unpacks the tar archive `archive` into `destination`, stopping once its
/// decoded stream is larger than [`extract_limit`]. Entries are written as
/// `xx::archive::untar_*` writes them: a hard link stays a link and the holes
/// of a sparse member stay holes, so neither adds to what the stream carries.
pub(crate) fn untar(
    archive: &Path,
    destination: &Path,
    compression: TarCompression,
) -> XXResult<()> {
    untar_with_ratio(archive, destination, compression, max_ratio())
}

fn untar_with_ratio(
    archive: &Path,
    destination: &Path,
    compression: TarCompression,
    max_ratio: u64,
) -> XXResult<()> {
    let io_err = |err| XXError::ArchiveIOError(err, archive.to_path_buf());
    let limit = extract_limit_with_ratio(archive, max_ratio).map_err(io_err)?;
    let file = xx::file::open(archive)?;
    let decoder: Box<dyn Read> = match compression {
        TarCompression::Gz => Box::new(flate2::read::GzDecoder::new(file)),
        TarCompression::Xz => Box::new(xz2::read::XzDecoder::new(file)),
        TarCompression::Bz2 => Box::new(bzip2::read::BzDecoder::new(file)),
    };
    let mut tar = tar::Archive::new(LimitedReader::new(decoder, limit));
    let result = tar.unpack(destination);
    // tar's error names the entry it stopped at, not why its reader failed.
    if tar.into_inner().exceeded {
        return Err(io_err(limit_error(limit)));
    }
    result.map_err(io_err)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A tar stream with one file, `name`, of `len` zeroes.
    pub(crate) fn tar_of_zeroes(name: &str, len: u64) -> Vec<u8> {
        let mut tar = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o644);
        header.set_size(len);
        tar.append_data(&mut header, name, std::io::repeat(0).take(len))
            .unwrap();
        tar.into_inner().unwrap()
    }

    /// Writes `tar` to `path`, compressed the way its file name says.
    pub(crate) fn write_compressed(path: &Path, tar: &[u8]) -> TarCompression {
        use std::io::Write;
        let file = std::fs::File::create(path).unwrap();
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        if name.ends_with("gz") {
            let mut encoder = flate2::write::GzEncoder::new(file, flate2::Compression::best());
            encoder.write_all(tar).unwrap();
            encoder.finish().unwrap();
            TarCompression::Gz
        } else if name.ends_with("xz") {
            let mut encoder = xz2::write::XzEncoder::new(file, 6);
            encoder.write_all(tar).unwrap();
            encoder.finish().unwrap();
            TarCompression::Xz
        } else {
            let mut encoder = bzip2::write::BzEncoder::new(file, bzip2::Compression::best());
            encoder.write_all(tar).unwrap();
            encoder.finish().unwrap();
            TarCompression::Bz2
        }
    }

    #[test]
    fn untar_stops_at_the_limit_for_every_compression() {
        let temp = tempfile::tempdir().unwrap();
        let bomb = tar_of_zeroes("tool/padding", 4 * MIN_LIMIT);
        let small = tar_of_zeroes("tool/padding", MIN_LIMIT / 2);
        for name in ["tool.tar.gz", "tool.tar.xz", "tool.tar.bz2"] {
            let archive = temp.path().join(name);
            let compression = write_compressed(&archive, &bomb);
            let limit = extract_limit(&archive).unwrap();
            assert_eq!(limit, MIN_LIMIT, "{name}");

            let dest = temp.path().join(format!("{name}.bomb"));
            let err = untar(&archive, &dest, compression).unwrap_err();
            assert!(
                err.to_string().starts_with(&format!(
                    "unpacked size exceeds {limit} bytes, the limit set by the extract_max_ratio setting"
                )),
                "{name}: {err}"
            );
            let written = dest.join("tool/padding").metadata().map_or(0, |m| m.len());
            assert!(written <= limit, "{name}: wrote {written} bytes");

            // No limit when the ratio is 0.
            let dest = temp.path().join(format!("{name}.unlimited"));
            untar_with_ratio(&archive, &dest, compression, 0).unwrap();
            let written = dest.join("tool/padding").metadata().unwrap().len();
            assert_eq!(written, 4 * MIN_LIMIT, "{name}");

            let compression = write_compressed(&archive, &small);
            let dest = temp.path().join(format!("{name}.small"));
            untar(&archive, &dest, compression).unwrap();
            let written = dest.join("tool/padding").metadata().unwrap().len();
            assert_eq!(written, MIN_LIMIT / 2, "{name}");
        }
    }

    #[test]
    fn the_limit_grows_with_the_archive() {
        let temp = tempfile::tempdir().unwrap();
        let archive = temp.path().join("tool.tar.gz");
        let file = std::fs::File::create(&archive).unwrap();
        assert_eq!(extract_limit(&archive).unwrap(), MIN_LIMIT);
        file.set_len(MIN_LIMIT).unwrap();
        assert_eq!(extract_limit(&archive).unwrap(), 100 * MIN_LIMIT);
        assert_eq!(
            extract_limit_with_ratio(&archive, 3).unwrap(),
            3 * MIN_LIMIT
        );
        assert_eq!(extract_limit_with_ratio(&archive, 0).unwrap(), u64::MAX);
    }
}
