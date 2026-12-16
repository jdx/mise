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
//! - a file: `f`, its path, `x` when it is executable or `-`, the sha256 of its
//!   contents;
//! - a symlink: `l`, its path, its target, where a target inside the install
//!   directory, absolute or relative, is written as its path there after
//!   `@root/`;
//! - a directory: `d` and its path, so that an empty directory counts too (an
//!   empty `bin` changes which directory mise puts on PATH);
//! - anything else: `o` and its path.
//!
//! Fields end with a NUL byte and records with a newline. Paths are relative to
//! the install directory and joined with `/`. Files at the top of the install
//! directory whose name starts with `.mise` and that are not executable are
//! mise's own records of the install, written after the digest is taken, and
//! are left out; a directory or link named so (`.mise-bins`) is recorded. So is
//! an AppleDouble sidecar (`._name` next to `name`) that unpacking on macOS
//! merges into `name`, so that hosts agree.
//!
//! The digest is written as `v1-sha256:<hex>`. A different record format would
//! take another version, so that a digest one mise recorded is never compared
//! with one another mise computed differently.
//!
//! What an archive unpacks to also depends on the tool's options (`bin_path`,
//! `filter_bins`, `rename_exe`, ...). When the tool has options, `mise.lock`
//! records the digest followed by `;options=` and a fingerprint of them, and a
//! digest recorded for other options is neither checked nor kept by
//! `mise lock`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use eyre::{Result, WrapErr};
use sha2::{Digest, Sha256};

use crate::backend::platform_target::PlatformTarget;
use crate::config::Settings;

/// What a digest this mise computes starts with.
const PREFIX: &str = "v1-sha256:";
/// Between a digest and the fingerprint of the options it was taken with.
const OPTIONS: &str = ";options=";

/// A fingerprint of the options `tv` is installed with, which change what
/// unpacking leaves on disk; `None` when it sets none. Options that only pick
/// versions or order installs are left out, and credentials in values are
/// redacted before hashing, as for an install's identity. Every platform's
/// options take part, so an install and `mise lock` for another target agree.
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

/// Whether `recorded` was taken with the options whose fingerprint is `options`.
pub(crate) fn same_options(recorded: &str, options: Option<&str>) -> bool {
    recorded.split_once(OPTIONS).map(|(_, o)| o) == options
}

/// Whether install verification is on: the setting, or `--verify` for this
/// run. It is experimental: without `experimental = true` it is off, and
/// `mise install` says so ([`ensure_available`]).
pub fn enabled(verify_flag: bool) -> bool {
    let settings = Settings::get();
    (verify_flag || settings.verify_installs) && settings.experimental
}

/// Fail when install verification was asked for without `experimental = true`.
pub fn ensure_available(verify_flag: bool) -> Result<()> {
    if verify_flag || Settings::get().verify_installs {
        Settings::get().ensure_experimental("install verification")?;
    }
    Ok(())
}

/// Whether this mise can record the digest of an install for `target`.
///
/// Not on Windows, and not for Windows targets: unpacking there has no
/// executable bits and may copy what other platforms link, so a digest taken
/// by `mise lock` elsewhere would not match an install made there.
pub(crate) fn supported_for(target: &PlatformTarget) -> bool {
    !cfg!(windows) && target.os_name() != "windows"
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
        && backend.records_install_tree(tv)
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
/// `options`, with `recorded`.
pub(crate) fn compare(root: &Path, recorded: &str, options: Option<&str>) -> Result<Comparison> {
    if !recorded.starts_with(PREFIX) {
        return Ok(Comparison::UnknownFormat);
    }
    if !same_options(recorded, options) {
        return Ok(Comparison::OtherOptions);
    }
    let recorded = recorded.split_once(OPTIONS).map_or(recorded, |(d, _)| d);
    let actual = digest(root)?;
    Ok(if actual.eq_ignore_ascii_case(recorded) {
        Comparison::Matches
    } else {
        Comparison::Differs(actual)
    })
}

/// The digest of the files under `root`.
pub(crate) fn digest(root: &Path) -> Result<String> {
    let resolved = std::fs::canonicalize(root)
        .wrap_err_with(|| format!("cannot read the install at {}", root.display()))?;
    let mut records = Vec::new();
    collect(&resolved, &[root, &resolved], &resolved, &mut records)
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
    Ok(format!("{PREFIX}{}", hex::encode(hasher.finalize())))
}

/// One record: its path, then its kind followed by its remaining fields.
type Record = (Vec<u8>, Vec<u8>);

fn collect(dir: &Path, roots: &[&Path], root: &Path, records: &mut Vec<Record>) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let relative = path.strip_prefix(root)?;
        let meta = std::fs::symlink_metadata(&path)?;
        let file_type = meta.file_type();
        if dir == root && is_mise_record(&entry.file_name(), &meta) {
            continue;
        }
        if file_type.is_file() && is_merged_appledouble(&path)? {
            continue;
        }
        let name = path_bytes(relative);
        if file_type.is_symlink() {
            let target = std::fs::read_link(&path)?;
            let mut record = b"l".to_vec();
            record.extend(link_target(&target, relative.parent(), roots));
            records.push((name, record));
        } else if file_type.is_dir() {
            collect(&path, roots, root, records)?;
            records.push((name, b"d".to_vec()));
        } else if file_type.is_file() {
            let mut record = b"f".to_vec();
            record.push(if is_executable(&meta) { b'x' } else { b'-' });
            record.push(0);
            record.extend(crate::hash::file_hash_sha256(&path, None)?.as_bytes());
            records.push((name, record));
        } else {
            records.push((name, b"o".to_vec()));
        }
    }
    Ok(())
}

/// mise's own records of an install at the top of its directory, which change
/// after the files are unpacked. `.mise-bins` holds links on PATH, so it counts.
fn is_mise_record(name: &std::ffi::OsStr, meta: &std::fs::Metadata) -> bool {
    name.to_string_lossy().starts_with(".mise")
        && meta.file_type().is_file()
        && !is_executable(meta)
}

/// Whether `path` is an AppleDouble sidecar (`._name`, next to `name`) that
/// unpacking a tar archive on macOS folds into `name` and removes, as
/// `mise-util`'s `untar` does. Left out everywhere, so that a digest `mise lock`
/// records on Linux matches a macOS install, and the other way round.
fn is_merged_appledouble(path: &Path) -> Result<bool> {
    const MAGIC: [u8; 4] = [0x00, 0x05, 0x16, 0x07];
    let Some(name) = path.file_name().map(|n| n.to_string_lossy()) else {
        return Ok(false);
    };
    let Some(described) = name.strip_prefix("._") else {
        return Ok(false);
    };
    if matches!(described, "" | "." | "..")
        || std::fs::symlink_metadata(path.with_file_name(described)).is_err()
    {
        return Ok(false);
    }
    let mut magic = [0u8; 4];
    let read = std::io::Read::read_exact(&mut std::fs::File::open(path)?, &mut magic);
    Ok(read.is_ok() && magic == MAGIC)
}

/// A link's target as recorded. One that points into the install is written as
/// the path it reaches there, after `@root/`, whether the link is absolute or
/// relative: the same for every location, and the same after publishing a
/// system install, which makes absolute links relative. Any other target is
/// written as it is. `parent` is the link's directory, relative to the root.
fn link_target(target: &Path, parent: Option<&Path>, roots: &[&Path]) -> Vec<u8> {
    let inside = if target.is_absolute() {
        roots
            .iter()
            .find_map(|root| target.strip_prefix(root).ok())
            .and_then(|inside| within_root(Path::new(""), inside))
    } else {
        within_root(parent.unwrap_or(Path::new("")), target)
    };
    match inside {
        Some(inside) => {
            let mut bytes = b"@root/".to_vec();
            bytes.extend(path_bytes(&inside));
            bytes
        }
        None => path_bytes(target),
    }
}

/// `path` taken from `base`, both relative to the install root, with `.` and
/// `..` worked out by name; `None` when it leaves the root.
fn within_root(base: &Path, path: &Path) -> Option<PathBuf> {
    use std::path::Component;
    let mut parts: Vec<&std::ffi::OsStr> = Vec::new();
    for component in base.components().chain(path.components()) {
        match component {
            Component::Normal(part) => parts.push(part),
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(parts.iter().collect())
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
        let digest = digest(a.path()).unwrap();
        assert!(digest.starts_with(PREFIX), "{digest}");
        assert_eq!(digest, super::digest(b.path()).unwrap());
    }

    #[test]
    fn mise_records_are_left_out() {
        let dir = tempfile::tempdir().unwrap();
        tree(dir.path());
        let before = digest(dir.path()).unwrap();
        write(&dir.path().join(".mise-install.toml"), "x", 0o644);
        write(&dir.path().join(".mise.published-at"), "x", 0o644);
        assert_eq!(before, digest(dir.path()).unwrap());
        // AppleDouble sidecars that macOS merges into their file.
        let mut sidecar = vec![0x00, 0x05, 0x16, 0x07];
        sidecar.extend(b"rest");
        std::fs::write(dir.path().join("bin/._tool"), &sidecar).unwrap();
        assert_eq!(before, digest(dir.path()).unwrap());
        // Only at the top, and only plain files: a `.mise` file the archive put
        // deeper counts, and so does an executable or a directory at the top,
        // which could reach PATH.
        for (path, mode) in [
            ("share/.mise-x", 0o644),
            (".mise-run", 0o755),
            (".mise-extra/bin/tool", 0o755),
        ] {
            let dir = tempfile::tempdir().unwrap();
            tree(dir.path());
            write(&dir.path().join(path), "x", mode);
            assert_ne!(before, digest(dir.path()).unwrap(), "{path}");
        }
        // A sidecar is only one with the magic, next to the file it describes.
        for (path, contents) in [("bin/._tool", &b"plain"[..]), ("bin/._gone", &sidecar)] {
            let dir = tempfile::tempdir().unwrap();
            tree(dir.path());
            std::fs::write(dir.path().join(path), contents).unwrap();
            assert_ne!(before, digest(dir.path()).unwrap(), "{path}");
        }
    }

    #[test]
    fn changes_change_the_digest() {
        let changes: &[fn(&Path)] = &[
            |root| write(&root.join("bin/tool"), "#!/bin/sh\necho pwned\n", 0o755),
            |root| write(&root.join("share/doc.txt"), "doc", 0o755),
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
    fn absolute_and_relative_links_into_the_install_are_the_same() {
        let absolute = tempfile::tempdir().unwrap();
        tree(absolute.path());
        let relative = tempfile::tempdir().unwrap();
        tree(relative.path());
        std::fs::remove_file(relative.path().join(".mise-bins/tool")).unwrap();
        symlink("../bin/./tool", relative.path().join(".mise-bins/tool")).unwrap();
        assert_eq!(
            digest(absolute.path()).unwrap(),
            digest(relative.path()).unwrap()
        );
        // A relative link that leaves the install is kept as it is.
        std::fs::remove_file(relative.path().join("bin/alias")).unwrap();
        symlink("../../tool", relative.path().join("bin/alias")).unwrap();
        assert_ne!(
            digest(absolute.path()).unwrap(),
            digest(relative.path()).unwrap()
        );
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
    fn compare_reports_unknown_formats_and_other_options() {
        let dir = tempfile::tempdir().unwrap();
        tree(dir.path());
        let recorded = digest(dir.path()).unwrap();
        assert_eq!(
            compare(dir.path(), &recorded, None).unwrap(),
            Comparison::Matches
        );
        assert_eq!(
            compare(dir.path(), "v2-sha256:00", None).unwrap(),
            Comparison::UnknownFormat
        );

        // A digest taken with options matches only for the same options.
        let with_options = recorded_value(&recorded, Some("0123456789abcdef"));
        assert!(with_options.starts_with(&recorded));
        assert_eq!(
            compare(dir.path(), &with_options, Some("0123456789abcdef")).unwrap(),
            Comparison::Matches
        );
        for (recorded, options) in [
            (with_options.as_str(), None),
            (with_options.as_str(), Some("fedcba9876543210")),
            (recorded.as_str(), Some("0123456789abcdef")),
        ] {
            assert_eq!(
                compare(dir.path(), recorded, options).unwrap(),
                Comparison::OtherOptions,
                "{recorded} with {options:?}"
            );
        }

        write(&dir.path().join("bin/tool"), "changed", 0o755);
        assert!(matches!(
            compare(dir.path(), &recorded, None).unwrap(),
            Comparison::Differs(_)
        ));
    }
}
