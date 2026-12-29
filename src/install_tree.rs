//! A digest of an installed tool's files.
//!
//! With [`verify_installs`](https://mise.jdx.dev/configuration/settings.html#verify_installs)
//! on, `mise.lock` records it as `tree` next to each platform's `checksum`, and
//! `mise install` checks installed tools against it. The checksum vouches for
//! the downloaded artifact; this vouches for what unpacking it left on disk,
//! so a tool restored from a CI cache can be checked without its download.
//!
//! The digest is the sha256 of a list of records, one per file,
//! directory and symlink under the install directory, sorted by path:
//!
//! - a file: `f`, its path, three characters that say whether its owner, its
//!   group and everyone else may execute it (`x`) or not (`-`), the sha256 of
//!   its contents;
//! - a symlink: `l`, its path, its target; an absolute target inside the
//!   install directory is resolved and written relative to the link, as
//!   publishing a system install writes it, and any other is kept as it is;
//! - a directory: `d` and its path, so that an empty directory counts too (an
//!   empty `bin` changes which directory mise puts on PATH);
//! - anything else: `o` and its path.
//!
//! Fields end with a NUL byte and records with a newline. Paths are relative to
//! the install directory and joined with `/`. The files mise writes at the top
//! of the install directory as its records of the install (`.mise-install.toml`,
//! `.mise.published-at`, `.mise.checksum`, `.mise-additional-assets.toml`,
//! `.mise-go-files`, `.mise-generated-bins` and the `.mise-bins` it marks) are
//! left out when they are plain, non-executable files. Anything else is recorded,
//! whatever its name: `.mise-bins`, or a `.mise-env` an artifact brings.
//! Every other file is recorded: unpacking removes the AppleDouble sidecars
//! macOS folds into their files on every OS, so hosts agree without leaving any
//! file out.
//!
//! The digest is written as `v1-sha256:<hex>`. A different record format would
//! take another version, so that a digest one mise recorded is never compared
//! with one another mise computed differently.
//!
//! A Windows target's files are recorded by another rule ([`Rule::Windows`]),
//! written as `windows-v1-sha256:<hex>`, so that `mise lock` on Linux or macOS
//! and an install on Windows agree. Windows has no execute bits, and an
//! install there copies the files other platforms link (`.mise-bins`), so:
//!
//! - a file: `f`, its path, the sha256 of its contents, with no execute bits;
//! - a symlink: recorded as the file it resolves to, a copy of it would be. A
//!   link to a directory, to nothing, or out of the install is refused: no
//!   digest is recorded, and the tool is not verified on Windows.
//! - a directory and anything else, as above.
//!
//! A name Windows cannot give a file (a reserved character or device name, a
//! trailing dot or space, not Unicode) and two paths that differ only in case
//! are refused too, as is a layout that finds a file only by ignoring case
//! (`crate::backend::static_helpers::exists`):
//! unpacking them on Windows does not leave the same files. mise's records of
//! the install are left out whether or not they look executable. mise on
//! Windows records digests only for Windows targets: it cannot make the
//! execute bits and links another platform's install has.
//!
//! What an archive unpacks to also depends on the tool's options (`bin_path`,
//! `filter_bins`, `rename_exe`, ...). When the tool has options, `mise.lock`
//! records the digest followed by `;options=` and a fingerprint of them, and a
//! digest recorded for other options is neither checked nor kept by
//! `mise lock`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use jdx_err::{Result, WrapErr};
use sha2::{Digest, Sha256};

use crate::backend::platform_target::PlatformTarget;
use crate::config::Settings;

/// What a digest of an install for Linux or macOS starts with.
const PREFIX: &str = "v1-sha256:";
/// What a digest of an install for Windows starts with.
const WINDOWS_PREFIX: &str = "windows-v1-sha256:";
/// Between a digest and the fingerprint of the options it was taken with.
const OPTIONS: &str = ";options=";

/// A fingerprint of the options `tv` is installed with, which change what
/// unpacking leaves on disk; `None` when it sets none. Options that only pick
/// versions or order installs are left out, and credentials in values are
/// redacted before hashing, as for an install's identity. Every platform's
/// options take part, so an install and `mise lock` for another target agree.
/// So do the settings the backend names
/// ([`crate::backend::Backend::install_tree_settings`]).
pub(crate) fn options_fingerprint(tv: &crate::toolset::ToolVersion) -> Option<String> {
    let options: BTreeMap<String, String> = tv
        .request
        .options()
        .opts_as_strings()
        .into_iter()
        .filter(|(key, _)| {
            !crate::toolset::EPHEMERAL_OPT_KEYS.contains(&key.as_str())
                && !crate::backend::static_helpers::LISTING_ONLY_OPT_KEYS.contains(&key.as_str())
        })
        .map(|(key, value)| {
            let value = crate::install_layout::resolver::identity_option_value(&value);
            (key, value)
        })
        .collect();
    let mut options = options;
    // Settings that change what the backend's install leaves on disk, so that
    // a tree taken with one value is not another's.
    if let Ok(backend) = tv.backend() {
        options.extend(backend.install_tree_settings());
    }
    if options.is_empty() {
        return None;
    }
    let mut hasher = Sha256::new();
    for (key, value) in &options {
        hasher.update(key.as_bytes());
        hasher.update(b"\0");
        hasher.update(value.as_bytes());
        hasher.update(b"\n");
    }
    Some(hex::encode(&hasher.finalize()[..8]))
}

/// What `mise.lock` records for `digest` taken with `options`.
pub(crate) fn recorded_value(digest: &str, options: Option<&str>) -> String {
    match options {
        Some(options) => format!("{digest}{OPTIONS}{options}"),
        None => digest.to_string(),
    }
}

/// The fingerprint of the options `recorded` was taken with, if any.
pub(crate) fn recorded_options(recorded: &str) -> Option<&str> {
    recorded.split_once(OPTIONS).map(|(_, o)| o)
}

/// Whether `recorded` was taken with the options whose fingerprint is `options`.
pub(crate) fn same_options(recorded: &str, options: Option<&str>) -> bool {
    recorded_options(recorded) == options
}

/// Set by a command's `--verify` flag, for the rest of the process: lockfile
/// generation, which `mise install` also runs, reads [`enabled`] far from it.
static REQUESTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Turn install verification on for this run, as `--verify` does.
pub fn request() {
    REQUESTED.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Whether install verification is on: the setting, or `--verify` for this
/// run. It is experimental: without `experimental = true` it is off, and
/// `mise install` and `mise lock` say so ([`ensure_available`]).
pub fn enabled(verify_flag: bool) -> bool {
    let settings = Settings::get();
    (verify_flag
        || REQUESTED.load(std::sync::atomic::Ordering::Relaxed)
        || settings.verify_installs)
        && settings.experimental
}

/// Fail when install verification was asked for without `experimental = true`.
pub fn ensure_available(verify_flag: bool) -> Result<()> {
    if verify_flag || Settings::get().verify_installs {
        Settings::get().ensure_experimental("install verification")?;
    }
    Ok(())
}

/// How an install's files are recorded, which depends on the platform the
/// install is for, never on the one hashing it (see the module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rule {
    /// Linux and macOS: execute bits and link targets count.
    Unix,
    /// Windows: no execute bits, and a link counts as the file it names.
    Windows,
}

impl Rule {
    pub(crate) fn for_target(target: &PlatformTarget) -> Self {
        if target.os_name() == "windows" {
            Rule::Windows
        } else {
            Rule::Unix
        }
    }

    fn prefix(self) -> &'static str {
        match self {
            Rule::Unix => PREFIX,
            Rule::Windows => WINDOWS_PREFIX,
        }
    }
}

/// Whether this mise can record the digest of an install for `target`: any
/// target on Linux and macOS, and only Windows targets on Windows, which cannot
/// make the execute bits and links an install for another platform has.
pub(crate) fn supported_for(target: &PlatformTarget) -> bool {
    !cfg!(windows) || Rule::for_target(target) == Rule::Windows
}

/// Whether an install on this machine lays its files out as `mise lock` does
/// for this machine's platform. Not on Windows when `windows_executable_extensions`
/// differs from its default, by which `mise lock` picks a Windows install's
/// programs on every host.
pub(crate) fn host_lays_out_as_locked() -> bool {
    !cfg!(windows) || crate::backend::static_helpers::windows_extensions_are_default()
}

/// Whether `mise.lock` gets the digest of what `backend` installs for `tv` on
/// `target`. Not for a tool with a `postinstall` hook: what the hook changes
/// would differ from the digest on every check.
pub(crate) fn recordable(
    backend: &(impl crate::backend::Backend + ?Sized),
    tv: &crate::toolset::ToolVersion,
    target: &PlatformTarget,
) -> bool {
    supported_for(target)
        && tv.request.options().postinstall().is_none()
        && covers(backend, tv, target)
        && backend.install_tree_skipped(tv).is_none()
}

/// Whether `backend` records a tree for `tv` on `target`. A Windows target
/// counts like any other: each backend's [`unpack_artifacts`] lays out a
/// Windows install as an install on Windows does, on every host.
///
/// [`unpack_artifacts`]: crate::backend::Backend::unpack_artifacts
pub(crate) fn covers(
    backend: &(impl crate::backend::Backend + ?Sized),
    tv: &crate::toolset::ToolVersion,
    target: &PlatformTarget,
) -> bool {
    backend.records_install_tree_on(tv, target)
}

/// Whether `info` is an entry for a tool built from its source (`install =
/// "source"`), not unpacked from a prebuilt artifact. A build leaves other
/// files on each machine, so its tree is never recorded.
pub(crate) fn built(info: &crate::lockfile::PlatformInfo) -> bool {
    info.install.is_some()
}

/// What install verification found for a version that is already installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstalledTree {
    /// Verification is off, or the install is being replaced anyway.
    NotChecked,
    /// The files match the digest `mise.lock` records.
    Verified,
    /// Verification is on but cannot check this tool, for this reason.
    NotVerified(&'static str),
    /// The files differ from the digest, or cannot be read.
    Differs,
    /// The files differ from the digest, but a reinstall would delete files
    /// the user put in the install
    /// ([`crate::backend::Backend::install_tree_kept_files`]): the install
    /// fails instead of replacing them.
    Refused,
}

/// How the files of an installed version compare with the digest `mise.lock`
/// records for this platform, before anything acts on it: `mise install`
/// reinstalls what differs, and `mise doctor` only reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeAudit {
    /// The files match the digest `mise.lock` records.
    Verified,
    /// The files cannot be checked, for this reason.
    NotVerified(&'static str),
    /// The files differ from a digest from mise-versions that no install has
    /// confirmed, so it is not known which of them is wrong.
    Unconfirmed {
        platform: String,
        recorded: String,
        actual: String,
    },
    /// The files differ from the digest. `kept` names files the user put in
    /// the install that a reinstall would delete
    /// ([`crate::backend::Backend::install_tree_kept_files`]).
    Differs {
        platform: String,
        recorded: String,
        actual: String,
        kept: Option<String>,
    },
    /// The files cannot be read to compute a digest from mise-versions that
    /// no install has confirmed, which proves even less than a mismatch.
    UnconfirmedUnreadable { platform: String, error: String },
    /// The files cannot be read to compute their digest.
    Unreadable {
        platform: String,
        error: String,
        kept: Option<String>,
    },
}

/// What install verification found for each version this process checked,
/// for [`report`].
static CHECKED: std::sync::Mutex<Vec<(String, InstalledTree)>> = std::sync::Mutex::new(Vec::new());

/// Remember what verification found for `tool`, an installed version.
pub(crate) fn note(tool: String, found: InstalledTree) {
    if found != InstalledTree::NotChecked {
        CHECKED.lock().unwrap().push((tool, found));
    }
}

/// Say what install verification found for the versions this run left as they
/// were: how many match mise.lock, and each it could not check and why. The
/// ones that differed were reinstalled with a warning of their own.
pub fn report() {
    let checked = std::mem::take(&mut *CHECKED.lock().unwrap());
    let verified = checked
        .iter()
        .filter(|(_, found)| *found == InstalledTree::Verified)
        .count();
    if verified > 0 {
        let tools = if verified == 1 {
            "tool matches"
        } else {
            "tools match"
        };
        info!("{verified} installed {tools} mise.lock");
    }
    for (tool, found) in &checked {
        if let InstalledTree::NotVerified(why) = found {
            info!("{tool} is not verified: {why}");
        }
    }
}

/// How an install compares with the digest `mise.lock` records for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Comparison {
    Matches,
    /// The files differ; holds the digest they have now.
    Differs(String),
    /// The recorded digest is of a format this mise does not compute.
    UnknownFormat,
    /// The recorded digest was taken with other tool options.
    OtherOptions,
}

/// Compare the install at `root`, made with the options whose fingerprint is
/// `options`, with `recorded`, a digest by `rule`.
pub(crate) fn compare(
    root: &Path,
    recorded: &str,
    options: Option<&str>,
    rule: Rule,
) -> Result<Comparison> {
    if !recorded.starts_with(rule.prefix()) {
        return Ok(Comparison::UnknownFormat);
    }
    if !same_options(recorded, options) {
        return Ok(Comparison::OtherOptions);
    }
    let recorded = recorded.split_once(OPTIONS).map_or(recorded, |(d, _)| d);
    let actual = digest(root, rule)?;
    Ok(if actual.eq_ignore_ascii_case(recorded) {
        Comparison::Matches
    } else {
        Comparison::Differs(actual)
    })
}

/// The digest of the files under `root`, by `rule`.
pub(crate) fn digest(root: &Path, rule: Rule) -> Result<String> {
    digest_with(root, rule, &|path| {
        crate::hash::file_hash_sha256(path, None)
    })
}

/// The digest of the files under `root`, an install of stand-ins for the
/// artifacts `lists` describe (see [`mise_archive_list::stand_in`]): each file
/// holds a placeholder, and counts as the contents the list gives for it. The
/// record of where a `.mise-bins` copy came from, which a Windows install
/// writes ([`crate::backend::mise_bins`]), holds no placeholder and is hashed
/// as it is; a file of that name the artifact brings holds one, and counts as
/// the list says.
pub(crate) fn digest_listed(
    root: &Path,
    lists: &[mise_archive_list::ArchiveList],
    rule: Rule,
) -> Result<String> {
    digest_with(root, rule, &|path| match listed_file_hash(path, lists) {
        Some(sha256) => Ok(sha256),
        None if crate::backend::mise_bins::is_source_record(path) => {
            crate::hash::file_hash_sha256(path, None)
        }
        None => Err(jdx_err::err!(
            "{} does not come from the artifacts",
            path.display()
        )),
    })
}

/// Like [`digest_listed`], except a file that is not a placeholder counts as
/// the sha256 of what is on disk. `mise lock` uses this when unpacking a
/// listed artifact also writes files the list does not describe, such as a
/// packslip statement or a fetched resource.
pub(crate) fn digest_listed_with_local_files(
    root: &Path,
    lists: &[mise_archive_list::ArchiveList],
    rule: Rule,
) -> Result<String> {
    digest_with(root, rule, &|path| {
        listed_file_hash(path, lists).map_or_else(|| crate::hash::file_hash_sha256(path, None), Ok)
    })
}

fn listed_file_hash(path: &Path, lists: &[mise_archive_list::ArchiveList]) -> Option<String> {
    use std::io::Read;
    let mut contents = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(mise_archive_list::PLACEHOLDER_MAX_LEN as u64 + 1)
        .read_to_end(&mut contents)
        .ok()?;
    mise_archive_list::placeholder_index(&contents)
        .and_then(|(artifact, entry)| lists.get(artifact)?.entries.get(entry)?.sha256.clone())
}

/// The digest of the files under `root` by `rule`, each file's contents hashed
/// by `file_hash` (sha256, in hex).
fn digest_with(
    root: &Path,
    rule: Rule,
    file_hash: &dyn Fn(&Path) -> Result<String>,
) -> Result<String> {
    let resolved = std::fs::canonicalize(root)
        .wrap_err_with(|| format!("cannot read the install at {}", root.display()))?;
    let mut records = Vec::new();
    let walk = Walk {
        roots: &[root, &resolved],
        root: &resolved,
        rule,
        file_hash,
    };
    walk.collect(&resolved, &mut records)
        .and_then(|()| match rule {
            Rule::Unix => Ok(()),
            Rule::Windows => ensure_case_distinct(&records),
        })
        .wrap_err_with(|| format!("cannot hash the install at {}", root.display()))?;
    records.sort_by(|a, b| a.0.cmp(&b.0));
    let mut hasher = Sha256::new();
    for (path, record) in records {
        hasher.update(&record[..1]);
        hasher.update(b"\0");
        hasher.update(&path);
        hasher.update(b"\0");
        hasher.update(&record[1..]);
        hasher.update(b"\n");
    }
    Ok(format!(
        "{}{}",
        rule.prefix(),
        hex::encode(hasher.finalize())
    ))
}

/// One record: its path, then its kind followed by its remaining fields.
type Record = (Vec<u8>, Vec<u8>);

/// A walk of an install for its records.
struct Walk<'a> {
    /// The install directory as given and resolved, for absolute link targets.
    roots: &'a [&'a Path],
    /// The install directory, resolved.
    root: &'a Path,
    rule: Rule,
    file_hash: &'a dyn Fn(&Path) -> Result<String>,
}

impl Walk<'_> {
    fn collect(&self, dir: &Path, records: &mut Vec<Record>) -> Result<()> {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let relative = path.strip_prefix(self.root)?;
            let meta = std::fs::symlink_metadata(&path)?;
            let file_type = meta.file_type();
            // mise's generated `.mise-bins` and its marker, only when both are what
            // mise makes: anything else is the artifact's and is recorded.
            if dir == self.root
                && (entry.file_name() == crate::backend::MISE_BINS_DIR
                    || entry.file_name() == GENERATED_BINS)
                && self.rule == Rule::Unix
                && generated_bins_marked(self.root)
                && only_links_to_root_files(
                    &self.root.join(crate::backend::MISE_BINS_DIR),
                    self.root,
                )
            {
                continue;
            }
            if dir == self.root
                && (is_mise_record(&entry.file_name(), &meta, self.rule)
                    || is_packslip_instance(&entry.file_name(), &meta, self.root, self.rule))
            {
                continue;
            }
            if self.rule == Rule::Windows {
                ensure_windows_name(&entry.file_name(), relative)?;
            }
            let name = path_bytes(relative);
            if file_type.is_symlink() && self.rule == Rule::Windows {
                let mut record = b"f".to_vec();
                record.extend((self.file_hash)(&self.linked_file(&path, relative)?)?.as_bytes());
                records.push((name, record));
            } else if file_type.is_symlink() {
                let target = std::fs::read_link(&path)?;
                let mut record = b"l".to_vec();
                record.extend(link_target(&target, relative.parent(), self.roots));
                records.push((name, record));
            } else if file_type.is_dir() {
                self.collect(&path, records)?;
                records.push((name, b"d".to_vec()));
            } else if file_type.is_file() {
                let mut record = b"f".to_vec();
                if self.rule == Rule::Unix {
                    record.extend(execute_bits(&meta));
                    record.push(0);
                }
                record.extend((self.file_hash)(&path)?.as_bytes());
                records.push((name, record));
            } else {
                records.push((name, b"o".to_vec()));
            }
        }
        Ok(())
    }

    /// The file the link at `path` resolves to, for a Windows target, where
    /// it stands for a copy of that file. Only a file inside the install:
    /// Windows makes a link to a directory only with privileges, and a link
    /// to nothing or out of the install has no contents an install there
    /// would have the same.
    fn linked_file(&self, path: &Path, relative: &Path) -> Result<PathBuf> {
        std::fs::canonicalize(path)
            .ok()
            .filter(|resolved| resolved.starts_with(self.root) && resolved.is_file())
            .ok_or_else(|| {
                jdx_err::err!(
                    "{} links to something other than a file in the install, which an install on Windows may not have",
                    relative.display()
                )
            })
    }
}

/// Whether `name` is a device name Windows reserves, with or without an
/// extension: `CON`, `PRN`, `AUX`, `NUL`, and `COM` or `LPT` followed by a
/// digit from 1 to 9 or a superscript 1 to 3.
fn is_windows_device(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or(name)
        .trim_end()
        .to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"))
            .is_some_and(|n| {
                matches!(
                    n,
                    "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            })
}

/// Fail on a name Windows cannot give a file: one that is not Unicode, holds
/// a character Windows reserves, ends in a space or a dot, which Windows
/// drops, or names a device (`NUL`, `CON.txt`). An install there would not
/// have the file under that name.
pub(crate) fn ensure_windows_name(name: &std::ffi::OsStr, relative: &Path) -> Result<()> {
    let allowed = name.to_str().is_some_and(|name| {
        !is_windows_device(name)
            && !name.ends_with([' ', '.'])
            && !name.chars().any(|c| {
                c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
            })
    });
    jdx_err::ensure!(
        allowed,
        "{} has a name no file on Windows can have",
        relative.display()
    );
    Ok(())
}

/// Fail when two paths differ only in case: Windows does not tell them apart,
/// so unpacking there leaves one file where elsewhere there are two.
fn ensure_case_distinct(records: &[Record]) -> Result<()> {
    let mut seen = std::collections::HashMap::new();
    for (path, _) in records {
        let path = String::from_utf8_lossy(path);
        if let Some(other) = seen.insert(path.to_lowercase(), path.clone()) {
            jdx_err::bail!(
                "{other} and {path} differ only in case, which Windows does not tell apart"
            );
        }
    }
    Ok(())
}

/// Marks a `.mise-bins` that mise made for an identity-layout install, so that
/// the digest leaves it out. Unpacking the artifact does not make one.
pub(crate) const GENERATED_BINS: &str = ".mise-generated-bins";
/// What mise writes in [`GENERATED_BINS`]. A file of that name with other
/// contents came from the artifact and hides nothing.
pub(crate) const GENERATED_BINS_TOKEN: &str = "mise: .mise-bins made for the identity layout\n";

/// mise's own records of an install at the top of its directory, which an
/// install writes and `mise lock` does not unpack. Each is named, rather than
/// every `.mise*` file, so that one an artifact brings still counts;
/// `.mise-bins` holds links on PATH, so it counts too. A backend that comes to
/// record digests ([`crate::backend::Backend::records_install_tree`]) adds the
/// state files its install writes here.
const MISE_RECORDS: [&str; 6] = [
    crate::install_layout::record::RECEIPT_FILE,
    crate::backend::release_dates::MARKER,
    crate::toolset::install_state::CHECKSUM_FILE,
    crate::backend::github::ADDITIONAL_ASSETS_STATE_FILENAME,
    crate::backend::github::INSTALL_OPTIONS_FILENAME,
    crate::plugins::core::go::ARCHIVE_FILES,
];

/// The nonce a packslip install writes. Only in a packslip install, which
/// holds its statement: the same name in another backend's install is a file
/// of the artifact. Under [`Rule::Windows`] whether it looks executable does
/// not count, as for [`is_mise_record`].
fn is_packslip_instance(
    name: &std::ffi::OsStr,
    meta: &std::fs::Metadata,
    root: &Path,
    rule: Rule,
) -> bool {
    name == crate::backend::packslip::INSTANCE_FILE
        && meta.file_type().is_file()
        && (rule == Rule::Windows || !is_executable(meta))
        && root
            .join(crate::backend::packslip::STATEMENT_FILE)
            .is_file()
}

/// Whether the install has the `.mise-bins` mise generated: its marker, and only
/// links to top-level files (a later hook may have added files they do not cover).
pub(crate) fn generated_bins_in(root: &Path) -> bool {
    generated_bins_marked(root)
        && every_entry_links_to_root(&root.join(crate::backend::MISE_BINS_DIR), root)
}

/// Whether `name` at the top of an install is one of mise's own files: a record
/// or the generated links. Nothing else counts as one, whatever it is called.
pub(crate) fn is_own_name(name: &std::ffi::OsStr) -> bool {
    name == crate::backend::MISE_BINS_DIR
        || name == GENERATED_BINS
        || MISE_RECORDS.iter().any(|record| name == *record)
        // What a packslip install writes beside its files.
        || [
            crate::backend::packslip::STATEMENT_FILE,
            crate::backend::packslip::SELECTED_ARTIFACT_FILE,
            crate::backend::packslip::INSTANCE_FILE,
        ]
        .iter()
        .any(|record| name == *record)
}

/// Whether the install's marker file holds mise's text. Only a regular file is
/// read: a link or a FIFO could name another file or block the open.
pub(crate) fn generated_bins_marked(root: &Path) -> bool {
    let marker = root.join(GENERATED_BINS);
    std::fs::symlink_metadata(&marker).is_ok_and(|meta| meta.file_type().is_file())
        && std::fs::read_to_string(&marker).is_ok_and(|text| text == GENERATED_BINS_TOKEN)
}

/// Whether every entry of the generated `.mise-bins` at `dir` is a link to the
/// top-level file of the same name, which the digest records itself. Any other
/// entry could put something unrecorded on PATH, so it is recorded too.
fn only_links_to_root_files(dir: &Path, root: &Path) -> bool {
    // One link for each top-level entry that is not one of mise's own records
    // (the rule `keep_receipt_off_path` links by), no more and no fewer: mise makes
    // the directory only for an install of nothing but executables, and a link
    // gone from it would take a command off PATH without the digest noticing.
    let names = |dir: &Path, visible_only: bool| {
        std::fs::read_dir(dir).map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.file_name())
                .filter(|name| !visible_only || !is_own_name(name))
                .collect::<std::collections::BTreeSet<_>>()
        })
    };
    match (names(dir, false), names(root, true)) {
        (Ok(linked), Ok(top)) if !linked.is_empty() && linked == top => {}
        _ => return false,
    }
    every_entry_links_to_root(dir, root)
}

/// Whether the directory is not empty and each of its entries is a link to the
/// top-level file of the same name. It need not cover every top-level file.
fn every_entry_links_to_root(dir: &Path, root: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    let mut any = false;
    let all = entries.flatten().all(|entry| {
        any = true;
        let path = entry.path();
        let Ok(target) = std::fs::read_link(&path) else {
            return false;
        };
        let want = root.join(entry.file_name());
        let target = if target.is_absolute() {
            target
        } else {
            dir.join(target)
        };
        matches!((std::fs::canonicalize(&target), std::fs::canonicalize(&want)), (Ok(t), Ok(w)) if t == w)
            && std::fs::symlink_metadata(&want)
                .is_ok_and(|meta| meta.file_type().is_file() || meta.file_type().is_symlink())
    });
    any && all
}

/// Whether `name`, at the top of an install, is one of mise's records of it.
/// Under [`Rule::Windows`] whether the file looks executable does not count:
/// Windows has no execute bits.
pub(crate) fn is_mise_record(name: &std::ffi::OsStr, meta: &std::fs::Metadata, rule: Rule) -> bool {
    MISE_RECORDS.iter().any(|record| name == *record)
        && meta.file_type().is_file()
        && (rule == Rule::Windows || !is_executable(meta))
}

/// A link's target as recorded, written as publishing a system install writes
/// it (`system_install::archive`), so that a published install hashes as the
/// staged one did. A relative target is kept as it is: what each `..` means
/// depends on the links it passes through, so it is never worked out by name.
/// An absolute target is resolved through any links, and one inside the install
/// is written relative to the link's directory `parent` (relative to the root),
/// with a `..` for each of its components; any other is kept as it is.
fn link_target(target: &Path, parent: Option<&Path>, roots: &[&Path]) -> Vec<u8> {
    if target.is_absolute() {
        let resolved = std::fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
        if let Some(within) = roots
            .iter()
            .find_map(|root| resolved.strip_prefix(root).ok())
        {
            let relative = parent
                .unwrap_or(Path::new(""))
                .components()
                .map(|_| "..")
                .collect::<PathBuf>()
                .join(within);
            return path_bytes(&relative);
        }
    }
    path_bytes(target)
}

#[cfg(unix)]
fn path_bytes(path: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    path.as_os_str().as_bytes().to_vec()
}

#[cfg(not(unix))]
fn path_bytes(path: &Path) -> Vec<u8> {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
        .into_bytes()
}

#[cfg(unix)]
fn is_executable(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_meta: &std::fs::Metadata) -> bool {
    false
}

/// Who may execute a file: its owner, its group and everyone else, each `x` or
/// `-`. Each bit counts, not only whether any is set: a restore that keeps one
/// but drops the owner's leaves a binary its owner cannot run. Unpacking sets
/// these bits from the archive, or all three, never through the umask, so
/// every host records the same.
fn execute_bits(meta: &std::fs::Metadata) -> [u8; 3] {
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode()
    };
    #[cfg(not(unix))]
    let mode = {
        let _ = meta;
        0
    };
    [0o100, 0o010, 0o001].map(|bit| if mode & bit != 0 { b'x' } else { b'-' })
}

/// A directory for unpacking artifacts in, removed when dropped.
pub(crate) fn scratch_dir() -> Result<tempfile::TempDir> {
    let parent: PathBuf = crate::dirs::CACHE.join("install-tree");
    crate::file::create_dir_all(&parent)?;
    Ok(tempfile::tempdir_in(parent)?)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    /// The digest by the rule of Linux and macOS targets.
    fn digest(root: &Path) -> Result<String> {
        super::digest(root, Rule::Unix)
    }

    fn write(path: &Path, contents: &str, mode: u32) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn tree(root: &Path) {
        write(&root.join("bin/tool"), "#!/bin/sh\n", 0o755);
        write(&root.join("share/doc.txt"), "doc", 0o644);
        symlink("tool", root.join("bin/alias")).unwrap();
        std::fs::create_dir_all(root.join(".mise-bins")).unwrap();
        symlink(root.join("bin/tool"), root.join(".mise-bins/tool")).unwrap();
    }

    #[test]
    fn same_files_in_another_place_have_the_same_digest() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        tree(a.path());
        tree(b.path());
        let a = digest(a.path()).unwrap();
        assert!(a.starts_with(PREFIX), "{a}");
        assert_eq!(a, digest(b.path()).unwrap());
    }

    #[test]
    fn comparing_changes_nothing() {
        use std::os::unix::fs::PermissionsExt;
        let outside = tempfile::tempdir().unwrap();
        write(&outside.path().join("kept/x"), "x", 0o644);
        let dir = tempfile::tempdir().unwrap();
        tree(dir.path());
        // A link out of the install, and files where a cache once lived.
        symlink(outside.path(), dir.path().join(".mise-packslip")).unwrap();
        write(&dir.path().join("completions-v2"), "x", 0o644);
        let recorded = digest(dir.path()).unwrap();
        let mut modes = Vec::new();
        for path in ["bin", "share"] {
            let p = dir.path().join(path);
            modes.push((p.clone(), std::fs::metadata(&p).unwrap().permissions()));
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o555)).unwrap();
        }
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
        let compared = compare(dir.path(), &recorded, None, Rule::Unix);
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        for (p, perms) in modes {
            std::fs::set_permissions(p, perms).unwrap();
        }
        assert!(matches!(compared.unwrap(), Comparison::Matches));
        assert!(outside.path().join("kept/x").is_file());
        assert!(dir.path().join("completions-v2").is_file());
    }

    #[test]
    fn the_packslip_instance_file_is_left_out_only_of_a_packslip_install() {
        let name = crate::backend::packslip::INSTANCE_FILE;
        let plain = tempfile::tempdir().unwrap();
        tree(plain.path());
        let before = digest(plain.path()).unwrap();
        write(&plain.path().join(name), "x", 0o644);
        assert_ne!(before, digest(plain.path()).unwrap());
        let packslip = tempfile::tempdir().unwrap();
        tree(packslip.path());
        write(
            &packslip
                .path()
                .join(crate::backend::packslip::STATEMENT_FILE),
            "{}",
            0o644,
        );
        let before = digest(packslip.path()).unwrap();
        write(&packslip.path().join(name), "x", 0o644);
        assert_eq!(before, digest(packslip.path()).unwrap());
    }

    #[test]
    fn generated_bins_are_left_out() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(&root.join("tool"), "#!/bin/sh\n", 0o755);
        let before = digest(root).unwrap();
        let bins = root.join(".mise-bins");
        let marker = root.join(GENERATED_BINS);
        // `.mise-bins` made for the identity layout, with its marker.
        std::fs::create_dir_all(&bins).unwrap();
        symlink(root.join("tool"), bins.join("tool")).unwrap();
        assert_ne!(before, digest(root).unwrap());
        // A same-named file from an artifact hides nothing.
        write(&marker, "x", 0o644);
        assert_ne!(before, digest(root).unwrap());
        // Nor does a link carrying the text.
        std::fs::remove_file(&marker).unwrap();
        write(&root.join("marker-text"), GENERATED_BINS_TOKEN, 0o644);
        symlink("marker-text", &marker).unwrap();
        assert_ne!(before, digest(root).unwrap());
        std::fs::remove_file(&marker).unwrap();
        std::fs::remove_file(root.join("marker-text")).unwrap();
        write(&marker, GENERATED_BINS_TOKEN, 0o644);
        assert_eq!(before, digest(root).unwrap());
        // An entry that is not a link to a top-level file counts.
        write(&bins.join("extra"), "x", 0o755);
        assert_ne!(before, digest(root).unwrap());
        std::fs::remove_file(bins.join("extra")).unwrap();
        assert_eq!(before, digest(root).unwrap());
        // A link gone from the directory is noticed.
        std::fs::remove_file(bins.join("tool")).unwrap();
        assert_ne!(before, digest(root).unwrap());
        // A dangling link is not a link to a recorded file.
        symlink(root.join("gone"), bins.join("tool")).unwrap();
        assert_ne!(before, digest(root).unwrap());
    }

    #[test]
    fn a_file_named_like_the_marker_is_recorded_without_generated_bins() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(&root.join("tool"), "#!/bin/sh\n", 0o755);
        let before = digest(root).unwrap();
        write(&root.join(GENERATED_BINS), GENERATED_BINS_TOKEN, 0o644);
        assert_ne!(before, digest(root).unwrap());
        write(&root.join(".mise-data"), "x", 0o644);
        assert!(!is_own_name(std::ffi::OsStr::new(".mise-data")));
        for packslip in [
            crate::backend::packslip::STATEMENT_FILE,
            crate::backend::packslip::SELECTED_ARTIFACT_FILE,
            crate::backend::packslip::INSTANCE_FILE,
        ] {
            assert!(is_own_name(std::ffi::OsStr::new(packslip)), "{packslip}");
        }
    }

    #[test]
    fn generated_bins_link_hidden_executables_too() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(&root.join("tool"), "#!/bin/sh\n", 0o755);
        write(&root.join(".helper"), "#!/bin/sh\n", 0o755);
        let before = digest(root).unwrap();
        let bins = root.join(".mise-bins");
        std::fs::create_dir_all(&bins).unwrap();
        symlink(root.join("tool"), bins.join("tool")).unwrap();
        symlink(root.join(".helper"), bins.join(".helper")).unwrap();
        write(&root.join(GENERATED_BINS), GENERATED_BINS_TOKEN, 0o644);
        assert_eq!(before, digest(root).unwrap());
    }

    #[test]
    fn generated_bins_may_link_a_top_level_link() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(&root.join("tool-real"), "#!/bin/sh\n", 0o755);
        symlink("tool-real", root.join("tool")).unwrap();
        let before = digest(root).unwrap();
        let bins = root.join(".mise-bins");
        std::fs::create_dir_all(&bins).unwrap();
        symlink(root.join("tool"), bins.join("tool")).unwrap();
        symlink(root.join("tool-real"), bins.join("tool-real")).unwrap();
        write(&root.join(GENERATED_BINS), GENERATED_BINS_TOKEN, 0o644);
        assert_eq!(before, digest(root).unwrap());
    }

    #[test]
    fn mise_records_are_left_out() {
        let dir = tempfile::tempdir().unwrap();
        tree(dir.path());
        let before = digest(dir.path()).unwrap();
        // The generated-bins marker also hides `.mise-bins`: see the next test.
        for record in MISE_RECORDS.into_iter().filter(|r| *r != GENERATED_BINS) {
            write(&dir.path().join(record), "x", 0o644);
        }
        assert_eq!(before, digest(dir.path()).unwrap());
        // Only at the top, and only plain files: a `.mise` file the archive put
        // deeper counts, and so does an executable or a directory at the top,
        // which could reach PATH.
        for (path, mode) in [
            ("share/.mise-x", 0o644),
            // A `.mise` file an artifact brings, which the tool may read.
            (".mise-env", 0o644),
            (".mise-install.toml.bak", 0o644),
            (".mise-run", 0o755),
            (".mise-extra/bin/tool", 0o755),
        ] {
            let dir = tempfile::tempdir().unwrap();
            tree(dir.path());
            write(&dir.path().join(path), "x", mode);
            assert_ne!(before, digest(dir.path()).unwrap(), "{path}");
        }
        // Every other file counts, an AppleDouble sidecar planted next to a
        // tool included: unpacking never leaves one.
        let dir = tempfile::tempdir().unwrap();
        tree(dir.path());
        let mut sidecar = vec![0x00, 0x05, 0x16, 0x07];
        sidecar.extend(b"rest");
        std::fs::write(dir.path().join("bin/._tool"), &sidecar).unwrap();
        assert_ne!(before, digest(dir.path()).unwrap());
    }

    #[test]
    fn changes_change_the_digest() {
        let changes: &[fn(&Path)] = &[
            |root| write(&root.join("bin/tool"), "#!/bin/sh\necho pwned\n", 0o755),
            |root| write(&root.join("share/doc.txt"), "doc", 0o755),
            // Each execute bit counts: here the owner's is gone.
            |root| write(&root.join("bin/tool"), "#!/bin/sh\n", 0o655),
            |root| write(&root.join("bin/tool"), "#!/bin/sh\n", 0o754),
            |root| write(&root.join("bin/sha256sum"), "#!/bin/sh\n", 0o755),
            |root| {
                std::fs::remove_file(root.join("bin/alias")).unwrap();
                symlink("/usr/bin/env", root.join("bin/alias")).unwrap();
            },
            |root| symlink(root.join("share/doc.txt"), root.join(".mise-bins/doc")).unwrap(),
            |root| std::fs::remove_file(root.join("share/doc.txt")).unwrap(),
            // An empty directory counts: an empty `bin` at the top would
            // change which directory goes on PATH.
            |root| std::fs::create_dir(root.join("lib")).unwrap(),
        ];
        for (i, change) in changes.iter().enumerate() {
            let dir = tempfile::tempdir().unwrap();
            tree(dir.path());
            let before = digest(dir.path()).unwrap();
            change(dir.path());
            assert_ne!(before, digest(dir.path()).unwrap(), "change {i}");
        }
    }

    /// Publishing a system install makes absolute links in it relative.
    #[test]
    fn an_absolute_link_into_the_install_hashes_as_its_published_form() {
        let absolute = tempfile::tempdir().unwrap();
        tree(absolute.path());
        let published = tempfile::tempdir().unwrap();
        tree(published.path());
        std::fs::remove_file(published.path().join(".mise-bins/tool")).unwrap();
        symlink("../bin/tool", published.path().join(".mise-bins/tool")).unwrap();
        assert_eq!(
            digest(absolute.path()).unwrap(),
            digest(published.path()).unwrap()
        );
    }

    /// A relative target is not worked out by name: `up/../tool` with `up`
    /// a link to `..` leaves the install although it reads as `tool`.
    #[test]
    fn relative_links_are_kept_as_they_are() {
        let dir = tempfile::tempdir().unwrap();
        tree(dir.path());
        symlink("..", dir.path().join("bin/up")).unwrap();
        let before = digest(dir.path()).unwrap();
        for target in ["up/../tool", "./tool"] {
            std::fs::remove_file(dir.path().join("bin/alias")).unwrap();
            symlink(target, dir.path().join("bin/alias")).unwrap();
            assert_ne!(before, digest(dir.path()).unwrap(), "{target}");
        }
    }

    #[test]
    fn an_install_reached_through_a_link_is_hashed_where_it_points() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        tree(&real);
        let link = dir.path().join("link");
        symlink(&real, &link).unwrap();
        assert_eq!(digest(&real).unwrap(), digest(&link).unwrap());
    }

    #[test]
    fn listed_digest_can_hash_files_that_are_not_placeholders() {
        let dir = tempfile::tempdir().unwrap();
        tree(dir.path());
        std::fs::write(dir.path().join(".mise-packslip.json"), b"{}").unwrap();
        let lists: &[mise_archive_list::ArchiveList] = &[];
        assert!(digest_listed(dir.path(), lists, Rule::Unix).is_err());
        assert_eq!(
            digest(dir.path()).unwrap(),
            digest_listed_with_local_files(dir.path(), lists, Rule::Unix).unwrap()
        );
    }

    #[test]
    fn compare_reports_unknown_formats_and_other_options() {
        let dir = tempfile::tempdir().unwrap();
        tree(dir.path());
        let recorded = digest(dir.path()).unwrap();
        assert_eq!(
            compare(dir.path(), &recorded, None, Rule::Unix).unwrap(),
            Comparison::Matches
        );
        assert_eq!(
            compare(dir.path(), "v2-sha256:00", None, Rule::Unix).unwrap(),
            Comparison::UnknownFormat
        );

        // A digest taken with options matches only for the same options.
        let with_options = recorded_value(&recorded, Some("0123456789abcdef"));
        assert!(with_options.starts_with(&recorded));
        assert_eq!(
            compare(
                dir.path(),
                &with_options,
                Some("0123456789abcdef"),
                Rule::Unix
            )
            .unwrap(),
            Comparison::Matches
        );
        for (recorded, options) in [
            (with_options.as_str(), None),
            (with_options.as_str(), Some("fedcba9876543210")),
            (recorded.as_str(), Some("0123456789abcdef")),
        ] {
            assert_eq!(
                compare(dir.path(), recorded, options, Rule::Unix).unwrap(),
                Comparison::OtherOptions,
                "{recorded} with {options:?}"
            );
        }

        write(&dir.path().join("bin/tool"), "changed", 0o755);
        assert!(matches!(
            compare(dir.path(), &recorded, None, Rule::Unix).unwrap(),
            Comparison::Differs(_)
        ));
    }

    /// The digest a Linux or macOS target gets is the one mise recorded
    /// before Windows targets had one: worked out by hand from the record
    /// format in the module docs.
    #[test]
    fn the_unix_digest_is_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        super::windows_rule_tests::fixed_tree(dir.path());
        std::fs::set_permissions(
            dir.path().join("bin/tool.exe"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        std::fs::set_permissions(
            dir.path().join("share/doc.txt"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        assert_eq!(
            digest(dir.path()).unwrap(),
            "v1-sha256:e07a2b588448219fe8a6a1ae3e98141d1cb164a018ba6b03a90ab43d001fe78c"
        );
    }

    fn windows(root: &Path) -> Result<String> {
        super::digest(root, Rule::Windows)
    }

    /// An install on Windows copies what `mise lock` elsewhere links, and has
    /// no execute bits: both hash the same.
    #[test]
    fn a_windows_target_counts_links_as_their_files_and_no_modes() {
        let linked = tempfile::tempdir().unwrap();
        write(&linked.path().join("bin/tool.exe"), "MZ", 0o755);
        write(&linked.path().join("share/doc.txt"), "doc", 0o644);
        std::fs::create_dir_all(linked.path().join(".mise-bins")).unwrap();
        symlink(
            linked.path().join("bin/tool.exe"),
            linked.path().join(".mise-bins/tool.exe"),
        )
        .unwrap();
        symlink("tool.exe", linked.path().join("bin/alias.exe")).unwrap();
        let copied = tempfile::tempdir().unwrap();
        write(&copied.path().join("bin/tool.exe"), "MZ", 0o644);
        write(&copied.path().join("bin/alias.exe"), "MZ", 0o644);
        write(&copied.path().join("share/doc.txt"), "doc", 0o600);
        write(&copied.path().join(".mise-bins/tool.exe"), "MZ", 0o644);
        let digest = windows(linked.path()).unwrap();
        assert!(digest.starts_with(WINDOWS_PREFIX), "{digest}");
        assert_eq!(digest, windows(copied.path()).unwrap());
        // The Unix rule tells them apart.
        assert_ne!(
            super::digest(linked.path(), Rule::Unix).unwrap(),
            super::digest(copied.path(), Rule::Unix).unwrap()
        );
        // Contents still count, through a link too.
        write(&linked.path().join("bin/tool.exe"), "MZ pwned", 0o755);
        assert_ne!(digest, windows(linked.path()).unwrap());
    }

    /// Something done to an install's files.
    type Change = fn(&Path);

    #[test]
    fn a_windows_target_refuses_what_windows_cannot_unpack_the_same() {
        let cases: &[(&str, Change)] = &[
            ("a link to a directory", |root| {
                symlink("bin", root.join("tools")).unwrap()
            }),
            ("a link to nothing", |root| {
                symlink("missing.exe", root.join("bin/gone.exe")).unwrap()
            }),
            ("a link out of the install", |root| {
                symlink("/bin/sh", root.join("bin/sh")).unwrap()
            }),
            ("names that differ only in case", |root| {
                write(&root.join("bin/Tool.exe"), "MZ", 0o644)
            }),
            ("a reserved character", |root| {
                write(&root.join("share/a:b"), "x", 0o644)
            }),
            ("a backslash", |root| {
                write(&root.join("share/a\\b"), "x", 0o644)
            }),
            ("a device name", |root| {
                write(&root.join("share/nul.txt"), "x", 0o644)
            }),
            ("a superscript device name", |root| {
                write(&root.join("bin/COM¹.exe"), "x", 0o644)
            }),
            ("a trailing dot", |root| {
                write(&root.join("share/doc."), "x", 0o644)
            }),
        ];
        for (what, change) in cases {
            let dir = tempfile::tempdir().unwrap();
            if what.contains("case") && !crate::backend::static_helpers::case_sensitive(dir.path())
            {
                // A default macOS volume writes `Tool.exe` over `tool.exe`.
                continue;
            }
            super::windows_rule_tests::fixed_tree(dir.path());
            windows(dir.path()).unwrap();
            change(dir.path());
            assert!(windows(dir.path()).is_err(), "{what}");
            // The Unix rule records each of them.
            super::digest(dir.path(), Rule::Unix).unwrap();
        }
    }

    #[test]
    fn mise_records_are_left_out_of_a_windows_digest_even_if_executable() {
        let dir = tempfile::tempdir().unwrap();
        super::windows_rule_tests::fixed_tree(dir.path());
        let before = windows(dir.path()).unwrap();
        for record in MISE_RECORDS {
            write(&dir.path().join(record), "x", 0o755);
        }
        assert_eq!(before, windows(dir.path()).unwrap());
    }
}

/// The Windows rule on any host, Windows included: CI runs these there too,
/// so a digest Linux computes is checked against one Windows computes.
#[cfg(test)]
mod windows_rule_tests {
    use super::*;

    /// Files and directories every host makes alike: no links, no modes.
    pub(super) fn fixed_tree(root: &Path) {
        for (path, contents) in [("bin/tool.exe", "MZ tool\r\n"), ("share/doc.txt", "doc")] {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        }
        std::fs::create_dir_all(root.join("lib")).unwrap();
    }

    /// Worked out by hand from the record format in the module docs, so a
    /// Windows install and `mise lock` on any other host must both get it.
    #[test]
    fn a_windows_digest_is_the_same_on_every_host() {
        let dir = tempfile::tempdir().unwrap();
        fixed_tree(dir.path());
        assert_eq!(
            digest(dir.path(), Rule::Windows).unwrap(),
            "windows-v1-sha256:ce8842f841d3d56079dc7ce3e321814b08d34168f9269686f1f240f7d8fab75c"
        );
    }

    #[test]
    fn each_rule_checks_only_its_own_digests() {
        let dir = tempfile::tempdir().unwrap();
        fixed_tree(dir.path());
        let windows = digest(dir.path(), Rule::Windows).unwrap();
        assert_eq!(
            compare(dir.path(), &windows, None, Rule::Windows).unwrap(),
            Comparison::Matches
        );
        assert_eq!(
            compare(dir.path(), &windows, None, Rule::Unix).unwrap(),
            Comparison::UnknownFormat
        );
        let unix = digest(dir.path(), Rule::Unix).unwrap();
        assert_eq!(
            compare(dir.path(), &unix, None, Rule::Windows).unwrap(),
            Comparison::UnknownFormat
        );
    }

    #[test]
    fn the_rule_follows_the_target() {
        let rule = |key: &str| {
            Rule::for_target(&PlatformTarget::new(
                crate::platform::Platform::parse(key).unwrap(),
            ))
        };
        assert_eq!(rule("windows-x64"), Rule::Windows);
        assert_eq!(rule("windows-arm64"), Rule::Windows);
        assert_eq!(rule("linux-x64"), Rule::Unix);
        assert_eq!(rule("macos-arm64"), Rule::Unix);
        let windows = PlatformTarget::new(crate::platform::Platform::parse("windows-x64").unwrap());
        let linux = PlatformTarget::new(crate::platform::Platform::parse("linux-x64").unwrap());
        assert!(supported_for(&windows));
        assert_eq!(supported_for(&linux), !cfg!(windows));
    }
}
