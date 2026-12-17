//! What a release archive holds, entry by entry.
//!
//! mise's `verify_installs` records the digest of an install's files in
//! `mise.lock` (see `src/install_tree.rs` in mise). To record it for a platform
//! without downloading that platform's artifact, `mise lock` can ask
//! mise-versions for an [`ArchiveList`] of the artifact. mise-versions builds the
//! list with this crate, compiled to WebAssembly, as the artifact downloads
//! ([`Lister`]); [`list`] reads one already in memory.
//!
//! The list says what the archive format says and nothing more: each entry's
//! path, kind, mode, link target and the sha256 of its contents, in archive
//! order. It does not strip, rename or lay anything out. mise does that itself:
//! it rebuilds a stand-in of the artifact from the list ([`stand_in`]), the same
//! entries with placeholder contents, and installs that with its usual code. So
//! the only thing this crate and mise must agree on is how an archive is read,
//! and both use the same libraries for that: `jdx-tar` for tar and `zip` for zip.
//!
//! Only pure-Rust decoders are used, so the crate builds for
//! `wasm32-unknown-unknown`.

use std::cell::Cell;
use std::io::{Cursor, Read, Seek};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

mod push;
mod stand_in;

pub use push::{Lister, MAX_ZIP_BYTES};
pub use stand_in::{PLACEHOLDER_MAX_LEN, placeholder_index, stand_in};

/// GitHub's release download host, and the hosts it redirects downloads to.
const GITHUB_HOSTS: &[&str] = &[
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

/// The default GitLab and Forgejo download hosts. A release link can point
/// somewhere else; that URL is listed only when its own host is allowed.
/// `gitlab.com` and `codeberg.org` are also aqua registry hosts today.
/// `code.forgejo.org` is not.
const FORGE_HOSTS: &[&str] = &["code.forgejo.org", "codeberg.org", "gitlab.com"];

/// The download hosts an aqua registry names: the literal host of each
/// `url: https://<host>/...` line of its merged `registry.yml`, sorted and
/// lowercase. A host made from a template, or with a port or login, is left
/// out. mise builds this from its vendored registry, and mise-versions from the
/// same file, so both allow the same hosts.
pub fn registry_hosts(registry_yaml: &str) -> Vec<String> {
    let hosts: std::collections::BTreeSet<String> = registry_yaml
        .lines()
        .filter_map(|line| {
            let value = line
                .trim_start()
                .trim_start_matches("- ")
                .strip_prefix("url:")?;
            let value = value.trim().trim_matches(['"', '\'']);
            let host = value
                .strip_prefix("https://")?
                .split(['/', '?', '#'])
                .next()?;
            let literal = !host.is_empty()
                && host
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-');
            literal.then(|| host.to_ascii_lowercase())
        })
        .collect();
    hosts.into_iter().collect()
}

/// Whether an artifact at `url` may be listed: an `https` URL with no login or
/// port, on GitHub, on a default GitLab or Forgejo download host, or on one of
/// `aqua_hosts` (from [`registry_hosts`], sorted). mise asks mise-versions only
/// about such URLs, and mise-versions fetches only them, redirects included.
pub fn allowed_url<S: AsRef<str>>(url: &str, aqua_hosts: &[S]) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    // A login (`user@host`) or a port (`host:8443`) is left out on purpose.
    if host.is_empty() || host.contains(['@', ':']) {
        return false;
    }
    let host = host.to_ascii_lowercase();
    GITHUB_HOSTS.contains(&host.as_str())
        || FORGE_HOSTS.contains(&host.as_str())
        || aqua_hosts
            .binary_search_by(|known| known.as_ref().cmp(host.as_str()))
            .is_ok()
}

/// The version of the list format. A change to what a list holds or how an
/// archive is read bumps it, so a list one version wrote is never read as
/// another's.
pub const VERSION: u32 = 1;

/// How many bytes an archive may unpack to per byte of archive, as mise's own
/// `archive_content_files` allows.
const MAX_RATIO: u64 = 100;
/// An archive may always unpack to this much, whatever its ratio.
const MIN_BUDGET: u64 = 256 * 1024 * 1024;
/// The most entries a list holds.
const MAX_ENTRIES: usize = 200_000;
/// The most bytes of names and link targets a list holds. The other budgets
/// bound what is read; this one bounds what is kept, since every name and
/// target stays in memory until the list is written out.
const MAX_LISTED_TEXT: u64 = 16 * 1024 * 1024;
/// The largest zstd window decoded, as mise's extractor allows (2^30).
const ZSTD_MAX_WINDOW: u64 = 1 << 30;

/// The longest symlink target a zip entry may hold, in bytes.
const MAX_LINK_TARGET: u64 = 64 * 1024;

/// AppleDouble's magic number, big endian.
pub const APPLEDOUBLE_MAGIC: [u8; 4] = [0x00, 0x05, 0x16, 0x07];

/// The entries of one artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveList {
    /// [`VERSION`].
    pub v: u32,
    /// The [`Format`] it was read as, by [`Format::name`].
    pub format: String,
    /// The sha256 of the artifact, in hex.
    pub sha256: String,
    pub entries: Vec<Entry>,
}

/// One archive entry, as the archive states it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// The path the archive gives: for tar the one after long-name and pax
    /// records, for zip the decoded name. Empty for a compressed single file
    /// or a raw binary, whose name comes from the artifact.
    pub path: String,
    pub kind: Kind,
    /// The mode the archive stores, when it stores one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<u32>,
    /// A link's target, as stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// A file's contents, in hex.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// A file named `._*` whose contents start with [`APPLEDOUBLE_MAGIC`]:
    /// macOS folds these into the file they describe.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub appledouble: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    File,
    Dir,
    Symlink,
    Hardlink,
}

/// The formats a list can be made of, named as mise names them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Tar,
    TarGz,
    TarXz,
    TarBz2,
    TarZst,
    Zip,
    Gz,
    Xz,
    Bz2,
    Zst,
    /// A file used as it is, such as a bare binary.
    Raw,
}

impl Format {
    const ALL: [Format; 11] = [
        Format::Tar,
        Format::TarGz,
        Format::TarXz,
        Format::TarBz2,
        Format::TarZst,
        Format::Zip,
        Format::Gz,
        Format::Xz,
        Format::Bz2,
        Format::Zst,
        Format::Raw,
    ];

    /// The format mise calls `name` (`tar.gz`, `zip`, `raw`, ...), ignoring case.
    pub fn from_name(name: &str) -> Option<Self> {
        let name = name.to_ascii_lowercase();
        Self::ALL.into_iter().find(|format| format.name() == name)
    }

    pub fn name(self) -> &'static str {
        match self {
            Format::Tar => "tar",
            Format::TarGz => "tar.gz",
            Format::TarXz => "tar.xz",
            Format::TarBz2 => "tar.bz2",
            Format::TarZst => "tar.zst",
            Format::Zip => "zip",
            Format::Gz => "gz",
            Format::Xz => "xz",
            Format::Bz2 => "bz2",
            Format::Zst => "zst",
            Format::Raw => "raw",
        }
    }

    fn is_tar(self) -> bool {
        matches!(
            self,
            Format::Tar | Format::TarGz | Format::TarXz | Format::TarBz2 | Format::TarZst
        )
    }
}

/// Why an artifact has no list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The artifact is not the one asked for.
    ChecksumMismatch { expected: String, actual: String },
    /// The archive holds something a list cannot describe, such as a device
    /// file, a name that is not UTF-8 or an encrypted zip entry.
    Unsupported(String),
    /// It unpacks to more than the budget, or holds too many entries.
    TooLarge(String),
    /// It cannot be read as its format.
    Invalid(String),
    /// [`list`] reads it, but a [`Lister`] cannot as it streams in: an xz
    /// block found past the first 64 KiB chains more than one filter before
    /// LZMA2. That is this reader's limit, not the artifact's.
    Unstreamable(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::ChecksumMismatch { expected, actual } => {
                write!(f, "sha256 is {actual}, not {expected}")
            }
            Error::Unsupported(why) => write!(f, "unsupported: {why}"),
            Error::TooLarge(why) => write!(f, "too large: {why}"),
            Error::Invalid(why) => write!(f, "invalid: {why}"),
            Error::Unstreamable(why) => write!(f, "unstreamable: {why}"),
        }
    }
}

impl std::error::Error for Error {}

impl Error {
    /// A short name for the kind of error, for callers that cache it.
    pub fn kind(&self) -> &'static str {
        match self {
            Error::ChecksumMismatch { .. } => "checksum_mismatch",
            Error::Unsupported(_) => "unsupported",
            Error::TooLarge(_) => "too_large",
            Error::Invalid(_) => "invalid",
            Error::Unstreamable(_) => "unstreamable",
        }
    }
}

fn invalid(err: impl std::fmt::Display) -> Error {
    Error::Invalid(err.to_string())
}

/// The sha256 of `bytes`, in hex.
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// List `artifact`, read as `format`, after checking that its sha256 is
/// `expected` (hex, either case).
pub fn list_checked(format: Format, artifact: &[u8], expected: &str) -> Result<ArchiveList, Error> {
    let actual = sha256_hex(artifact);
    if !actual.eq_ignore_ascii_case(expected) {
        return Err(Error::ChecksumMismatch {
            expected: expected.to_ascii_lowercase(),
            actual,
        });
    }
    list(format, artifact)
}

/// List `artifact`, read as `format`.
pub fn list(format: Format, artifact: &[u8]) -> Result<ArchiveList, Error> {
    list_within(format, artifact, Budget::for_artifact(artifact.len()))
}

fn list_within(format: Format, artifact: &[u8], mut budget: Budget) -> Result<ArchiveList, Error> {
    let entries = if format == Format::Zip {
        list_zip(Cursor::new(artifact), &mut budget)?
    } else {
        list_decoded(format, decoder(format, artifact)?, budget)?
    };
    Ok(ArchiveList {
        v: VERSION,
        format: format.name().to_string(),
        sha256: sha256_hex(artifact),
        entries,
    })
}

/// The entries of `stream`, the decoded stream of a tar or single-file
/// `format`.
fn list_decoded(
    format: Format,
    stream: impl Read,
    mut budget: Budget,
) -> Result<Vec<Entry>, Error> {
    if format.is_tar() {
        // jdx-tar reads headers and pax records before it yields an entry, so
        // the whole decoded stream counts, not only file contents.
        let exceeded = Cell::new(false);
        let stream = Limited {
            inner: stream,
            left: budget.bytes,
            exceeded: &exceeded,
        };
        list_tar(stream, &mut budget).map_err(|err| if exceeded.get() { past_ratio() } else { err })
    } else {
        let mut file = stream;
        let (sha256, _) = hash(&mut file, &mut budget, false)?;
        Ok(vec![Entry {
            path: String::new(),
            kind: Kind::File,
            mode: None,
            target: None,
            sha256: Some(sha256),
            appledouble: false,
        }])
    }
}

impl ArchiveList {
    /// Checks that the list is no larger than one [`list`] makes, and that
    /// every file has a sha256 as [`list`] gives it (64 lowercase hex digits)
    /// and nothing else has one, so a list read from elsewhere costs no more
    /// to use than one made here (a file's sha256 is copied into every link to
    /// it) and gives the digest one made here would: the sha256 is hashed as
    /// text.
    pub fn check_limits(&self) -> Result<(), Error> {
        if self.entries.len() > MAX_ENTRIES {
            return Err(Error::TooLarge(format!("more than {MAX_ENTRIES} entries")));
        }
        let mut budget = Budget::for_artifact(0);
        for entry in &self.entries {
            budget.charge_text(entry)?;
            let is_sha256 = |hash: &str| {
                hash.len() == 64 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            };
            let well_formed = match (entry.kind, entry.sha256.as_deref()) {
                (Kind::File, Some(hash)) => is_sha256(hash),
                (Kind::File, None) => false,
                (_, hash) => hash.is_none(),
            };
            if !well_formed {
                return Err(invalid(format!("{} has no valid sha256", entry.path)));
            }
        }
        Ok(())
    }
}

/// A reader that yields at most `left` bytes, and records in `exceeded` that
/// it refused more, since the error it returns may reach the caller rewrapped.
struct Limited<'a, R> {
    inner: R,
    left: u64,
    exceeded: &'a Cell<bool>,
}

impl<R: Read> Read for Limited<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        match self.left.checked_sub(n as u64) {
            Some(left) => {
                self.left = left;
                Ok(n)
            }
            None => {
                self.exceeded.set(true);
                Err(std::io::Error::other(past_ratio().to_string()))
            }
        }
    }
}

fn past_ratio() -> Error {
    Error::TooLarge(format!("unpacks to more than {MAX_RATIO} times its size"))
}

/// The decoded stream of `artifact`: the tar stream of a tar format, the file
/// of a single-file one. They read what mise's extractor reads: one gzip,
/// xz or bzip2 stream, and every zstd frame.
fn decoder<'a>(format: Format, artifact: &'a [u8]) -> Result<Box<dyn Read + 'a>, Error> {
    Ok(match format {
        Format::Tar | Format::Raw => Box::new(artifact),
        Format::TarGz | Format::Gz => Box::new(flate2::read::GzDecoder::new(artifact)),
        Format::TarXz | Format::Xz => Box::new(lzma_rust2::XzReader::new(artifact, false)),
        Format::TarBz2 | Format::Bz2 => Box::new(bzip2::read::BzDecoder::new(artifact)),
        Format::TarZst | Format::Zst => Box::new(ZstdFrames::new(artifact).map_err(invalid)?),
        Format::Zip => return Err(invalid("zip is not a stream")),
    })
}

/// Every frame of a zstd stream, one after another, as libzstd (mise's
/// extractor) decodes them: tools such as `pzstd` write one frame per chunk,
/// and ruzstd's decoder stops after the first. Skippable frames hold no data
/// and are skipped, as libzstd skips them.
struct ZstdFrames<'a> {
    /// The input after the current frame, or all of it before the first.
    rest: &'a [u8],
    frame: Option<ruzstd::decoding::StreamingDecoder<&'a [u8], ruzstd::decoding::FrameDecoder>>,
}

impl<'a> ZstdFrames<'a> {
    fn new(artifact: &'a [u8]) -> std::io::Result<Self> {
        let mut frames = Self {
            rest: artifact,
            frame: None,
        };
        // Read the first frame's header now, so a stream that is not zstd at
        // all fails here.
        if !frames.open_next()? {
            return Err(std::io::Error::other("no zstd frame"));
        }
        Ok(frames)
    }

    /// Opens the next frame with data, skipping skippable ones. `false` at
    /// the end of the input.
    fn open_next(&mut self) -> std::io::Result<bool> {
        use ruzstd::decoding::errors::{FrameDecoderError, ReadFrameHeaderError};
        loop {
            if self.rest.is_empty() {
                return Ok(false);
            }
            match ruzstd::decoding::StreamingDecoder::new_with_max_window_size(
                self.rest,
                ZSTD_MAX_WINDOW,
            ) {
                Ok(frame) => {
                    self.frame = Some(frame);
                    return Ok(true);
                }
                Err(FrameDecoderError::ReadFrameHeaderError(ReadFrameHeaderError::SkipFrame {
                    length,
                    ..
                })) => {
                    // A 4-byte magic number and a 4-byte length, then data.
                    let skip = usize::try_from(length)
                        .ok()
                        .and_then(|length| length.checked_add(8))
                        .filter(|skip| *skip <= self.rest.len())
                        .ok_or_else(|| std::io::Error::other("truncated skippable zstd frame"))?;
                    self.rest = &self.rest[skip..];
                }
                Err(err) => return Err(std::io::Error::other(err)),
            }
        }
    }
}

impl Read for ZstdFrames<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            let Some(frame) = self.frame.as_mut() else {
                return Ok(0);
            };
            let read = frame.read(buf)?;
            if read > 0 {
                return Ok(read);
            }
            // This frame is done, checksum included: go on after it.
            self.rest = self.frame.take().expect("a frame is open").into_inner();
            if !self.open_next()? {
                return Ok(0);
            }
        }
    }
}

/// What an artifact may unpack to, and what its list may keep.
struct Budget {
    bytes: u64,
    entries: usize,
    text: u64,
}

impl Budget {
    fn for_artifact(len: usize) -> Self {
        Self {
            bytes: Self::bytes_for(len as u64),
            entries: MAX_ENTRIES,
            text: MAX_LISTED_TEXT,
        }
    }

    /// What an artifact of `len` bytes may unpack to.
    fn bytes_for(len: u64) -> u64 {
        len.saturating_mul(MAX_RATIO).max(MIN_BUDGET)
    }

    /// Charges `entry`'s name and link target to what the list keeps.
    fn keep(&mut self, entry: Entry) -> Result<Entry, Error> {
        self.charge_text(&entry)?;
        Ok(entry)
    }

    fn charge_text(&mut self, entry: &Entry) -> Result<(), Error> {
        let len = entry.path.len() + entry.target.as_ref().map_or(0, String::len);
        self.text = self.text.checked_sub(len as u64).ok_or_else(|| {
            Error::TooLarge(format!(
                "its names and link targets are longer than {MAX_LISTED_TEXT} bytes"
            ))
        })?;
        Ok(())
    }

    fn entry(&mut self) -> Result<(), Error> {
        self.entries = self
            .entries
            .checked_sub(1)
            .ok_or_else(|| Error::TooLarge(format!("more than {MAX_ENTRIES} entries")))?;
        Ok(())
    }
}

/// The sha256 of what `reader` yields, and whether it starts with
/// [`APPLEDOUBLE_MAGIC`] when `sidecar` asks.
fn hash(
    reader: &mut impl Read,
    budget: &mut Budget,
    sidecar: bool,
) -> Result<(String, bool), Error> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0; 64 * 1024];
    let mut head = Vec::with_capacity(4);
    loop {
        let n = reader.read(&mut buf).map_err(invalid)?;
        if n == 0 {
            break;
        }
        budget.bytes = budget.bytes.checked_sub(n as u64).ok_or_else(past_ratio)?;
        if sidecar && head.len() < 4 {
            let take = (4 - head.len()).min(n);
            head.extend_from_slice(&buf[..take]);
        }
        hasher.update(&buf[..n]);
    }
    Ok((
        hex::encode(hasher.finalize()),
        sidecar && head == APPLEDOUBLE_MAGIC,
    ))
}

/// Whether `path` names an AppleDouble sidecar, `._<name>`, as mise's
/// extractor decides it.
pub fn is_appledouble_name(path: &str) -> bool {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .and_then(|name| name.strip_prefix("._"))
        .is_some_and(|described| !matches!(described, "" | "." | ".."))
}

fn utf8_path(bytes: Vec<u8>, what: &str) -> Result<String, Error> {
    String::from_utf8(bytes).map_err(|_| Error::Unsupported(format!("{what} is not UTF-8")))
}

#[cfg(unix)]
fn os_bytes(path: &std::path::Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    path.as_os_str().as_bytes().to_vec()
}

/// jdx-tar decodes a name that is not UTF-8 with replacement characters on
/// targets other than Unix, such as wasm32, so a name holding U+FFFD is
/// taken for one that was not UTF-8, as it is on Unix.
#[cfg(not(unix))]
fn os_bytes(path: &std::path::Path) -> Vec<u8> {
    match path.to_str() {
        Some(path) if !path.contains(char::REPLACEMENT_CHARACTER) => path.as_bytes().to_vec(),
        // Not UTF-8, which `utf8_path` refuses.
        _ => vec![0xff],
    }
}

fn list_tar(stream: impl Read, budget: &mut Budget) -> Result<Vec<Entry>, Error> {
    let mut archive = jdx_tar::Archive::new(stream);
    let mut entries = Vec::new();
    for entry in archive.entries().map_err(invalid)? {
        budget.entry()?;
        let mut entry = entry.map_err(invalid)?;
        // The stored bytes, which `path()` would decode lossily off Unix.
        let path = utf8_path(entry.metadata().path_bytes().to_vec(), "an entry's path")?;
        let mode = Some(entry.header().mode());
        let target = || -> Result<String, Error> {
            let target = entry
                .header()
                .link_name()
                .ok_or_else(|| invalid(format!("link {path} has no target")))?;
            utf8_path(os_bytes(&target), "a link's target")
        };
        let listed = match entry.entry_type() {
            jdx_tar::EntryType::File => {
                let (sha256, appledouble) = hash(&mut entry, budget, is_appledouble_name(&path))?;
                Entry {
                    kind: Kind::File,
                    mode,
                    target: None,
                    sha256: Some(sha256),
                    appledouble,
                    path,
                }
            }
            jdx_tar::EntryType::Directory => Entry {
                kind: Kind::Dir,
                mode,
                target: None,
                sha256: None,
                appledouble: false,
                path,
            },
            kind @ (jdx_tar::EntryType::Symlink | jdx_tar::EntryType::Hardlink) => Entry {
                kind: if kind == jdx_tar::EntryType::Symlink {
                    Kind::Symlink
                } else {
                    Kind::Hardlink
                },
                mode,
                target: Some(target()?),
                sha256: None,
                appledouble: false,
                path,
            },
            other => {
                return Err(Error::Unsupported(format!("{path} is a {other:?} entry")));
            }
        };
        entries.push(budget.keep(listed)?);
    }
    Ok(entries)
}

fn list_zip(artifact: impl Read + Seek, budget: &mut Budget) -> Result<Vec<Entry>, Error> {
    let mut archive = zip::ZipArchive::new(artifact).map_err(invalid)?;
    let mut entries = Vec::new();
    for i in 0..archive.len() {
        budget.entry()?;
        let mut file = archive.by_index(i).map_err(|err| match err {
            zip::result::ZipError::UnsupportedArchive(why) => Error::Unsupported(why.to_string()),
            err => invalid(err),
        })?;
        let path = file.name().map_err(invalid)?.into_owned();
        if file.encrypted() {
            return Err(Error::Unsupported(format!("{path} is encrypted")));
        }
        let mode = file.unix_mode();
        // `is_dir` only looks at the name and `is_symlink` only at the mode,
        // so one entry can be both. `ZipArchive::extract` makes it a symlink,
        // so ask in the same order.
        let listed = if file.is_symlink() {
            // Read one byte past the limit: a longer target is refused, not
            // cut short into one the archive does not hold.
            let mut target = Vec::new();
            (&mut file)
                .take(MAX_LINK_TARGET + 1)
                .read_to_end(&mut target)
                .map_err(invalid)?;
            if target.len() as u64 > MAX_LINK_TARGET {
                return Err(Error::TooLarge(format!(
                    "{path} links to a target longer than {MAX_LINK_TARGET} bytes"
                )));
            }
            Entry {
                kind: Kind::Symlink,
                mode,
                target: Some(utf8_path(target, "a link's target")?),
                sha256: None,
                appledouble: false,
                path,
            }
        } else if file.is_dir() {
            Entry {
                kind: Kind::Dir,
                mode,
                target: None,
                sha256: None,
                appledouble: false,
                path,
            }
        } else {
            let (sha256, appledouble) = hash(&mut file, budget, is_appledouble_name(&path))?;
            Entry {
                kind: Kind::File,
                mode,
                target: None,
                sha256: Some(sha256),
                appledouble,
                path,
            }
        };
        entries.push(budget.keep(listed)?);
    }
    Ok(entries)
}

#[cfg(test)]
mod tests;
