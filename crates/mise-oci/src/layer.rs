//! Reproducible tar builder for OCI layers.
//!
//! Produces a gzipped tar where:
//! - All mtimes are zeroed (or set from SOURCE_DATE_EPOCH).
//! - All uid/gid are set from a fixed owner (default 0:0) with empty uname/gname.
//! - Entries are sorted by path before writing.
//! - Permissions are normalized (dirs 0755, exec files 0755, others 0644).
//! - Gzip header mtime is zero'd (fixed compression level).
//!
//! The result is byte-identical across re-runs on the same host for the same
//! input tree, which is required for the "swap one tool → swap one layer"
//! caching story.

use std::io::{BufRead, Cursor, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use flate2::Compression;
use flate2::write::GzEncoder;
use jdx_err::{Context, Result};
#[cfg(test)]
use jdx_tar::Archive;
use jdx_tar::{Builder, EntryType, Header};
use sha2::{Digest, Sha256};
use walkdir::WalkDir;

mod cache;
pub use cache::build_cached_tool_layer;

/// Host-to-image path mappings used while packaging an installed tool.
///
/// Most tools are relocatable as-is, but virtual environments commonly embed
/// their host install path in launcher shebangs and interpreter symlinks.
/// Keeping the mappings here lets the layer writer fix those references while
/// retaining the one-layer-per-tool layout.
#[derive(Debug, Clone, Default)]
pub struct ToolRelocation {
    paths: Vec<(PathBuf, PathBuf)>,
    pythons: Vec<PythonRelocation>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PythonRelocation {
    pub version: String,
    pub host: PathBuf,
    pub image: PathBuf,
}

impl ToolRelocation {
    pub fn new(paths: Vec<(PathBuf, PathBuf)>) -> Self {
        Self {
            paths,
            pythons: Vec::new(),
        }
    }

    pub fn with_pythons(mut self, pythons: Vec<PythonRelocation>) -> Self {
        self.pythons = pythons;
        self
    }
}

/// The result of building a layer blob.
#[derive(Debug, Clone)]
pub struct LayerBlob {
    /// sha256 digest of the gzipped tar (the "blob digest"; what the manifest
    /// descriptor's `digest` field references).
    pub digest: String,
    /// sha256 digest of the uncompressed tar (the "diff_id"; what the image
    /// config's `rootfs.diff_ids` references).
    pub diff_id: String,
    /// Compressed size in bytes.
    pub size: u64,
    /// The gzipped tar bytes.
    pub bytes: Vec<u8>,
}

/// Numeric owner to write into every tar header in a generated OCI layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayerOwner {
    pub uid: u32,
    pub gid: u32,
}

impl LayerOwner {
    pub const fn new(uid: u32, gid: u32) -> Self {
        Self { uid, gid }
    }
}

impl Default for LayerOwner {
    fn default() -> Self {
        Self::new(0, 0)
    }
}

impl FromStr for LayerOwner {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        let mut parts = s.split(':');
        let uid = parse_owner_id(parts.next().unwrap_or_default(), "uid")?;
        let gid = match parts.next() {
            Some(gid) => parse_owner_id(gid, "gid")?,
            None => uid,
        };
        if parts.next().is_some() {
            return Err("owner must be UID or UID:GID".to_string());
        }
        Ok(Self::new(uid, gid))
    }
}

fn parse_owner_id(value: &str, name: &str) -> std::result::Result<u32, String> {
    if value.is_empty() {
        return Err(format!("{name} must not be empty"));
    }
    value
        .parse::<u32>()
        .map_err(|_| format!("{name} must be a non-negative integer <= {}", u32::MAX))
}

/// Build a reproducible gzipped tar layer from files in `src_dir`, placing them
/// under `target_prefix` inside the tar (e.g. `/mise/installs/node/20.0.0`).
///
/// `src_dir` must exist and be a directory. Symlinks are preserved; their
/// targets are NOT followed. `owner` is applied to every emitted tar entry.
pub(crate) fn build_layer_from_dir(
    src_dir: &Path,
    target_prefix: &str,
    owner: LayerOwner,
) -> Result<LayerBlob> {
    if !src_dir.is_dir() {
        jdx_err::bail!("not a directory: {}", src_dir.display());
    }

    let entries = collect_sorted_entries(src_dir, false, owner, None)?;
    build_layer_from_entries(&entries, target_prefix, owner, None)
}

/// Build a layer from a plugin checkout, leaving out `.git` directories.
///
/// The image only needs the plugin's source to run its hooks; git metadata
/// would add size and make the layer digest depend on fetch history.
pub fn build_plugin_layer_from_dir(
    src_dir: &Path,
    target_prefix: &str,
    owner: LayerOwner,
) -> Result<LayerBlob> {
    if !src_dir.is_dir() {
        jdx_err::bail!("not a directory: {}", src_dir.display());
    }

    let entries = collect_plugin_entries(src_dir, owner)?;
    build_layer_from_entries(&entries, target_prefix, owner, None)
}

/// Walk a plugin checkout for its layer.
///
/// `.git` directories are pruned during the walk, so a large or partly
/// unreadable object store costs nothing. A symlink that resolves to, or
/// passes through, a path outside the checkout is rejected: it would dangle in
/// the image, and copying its target instead could publish an unrelated host
/// file. A link already dangling on the host carries no contents and is kept
/// as-is, so a stray broken link doesn't block packaging a working plugin.
fn collect_plugin_entries(src_dir: &Path, owner: LayerOwner) -> Result<Vec<Entry>> {
    let canonical_src = std::fs::canonicalize(src_dir)
        .wrap_err_with(|| format!("resolving {}", src_dir.display()))?;

    let mut entries: Vec<Entry> = Vec::new();
    let walker = WalkDir::new(src_dir)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|e| e.depth() == 0 || e.file_name() != ".git");
    for entry in walker {
        let entry = entry.wrap_err("walking plugin directory")?;
        let abs = entry.path().to_path_buf();
        let rel = abs.strip_prefix(src_dir).unwrap().to_path_buf();
        if rel.as_os_str().is_empty() {
            continue;
        }
        let md = entry.path().symlink_metadata()?;
        let kind = if entry.file_type().is_dir() {
            EntryKind::Dir
        } else if entry.file_type().is_symlink() {
            let raw = std::fs::read_link(&abs)?;
            // Check both where the link resolves and the path it spells: a
            // link can leave the checkout through an external symlink and
            // resolve back inside, but that detour won't exist in the image.
            if let Ok(target) = std::fs::canonicalize(&abs)
                && (!target.starts_with(&canonical_src)
                    || !link_stays_inside(&abs, &raw, src_dir, &canonical_src))
            {
                jdx_err::bail!(
                    "plugin symlink {} points to {} ({}), outside the plugin directory; \
                     mise oci build won't copy files from outside a plugin into the image. \
                     Replace the link with a copy of the file to package this plugin.",
                    abs.display(),
                    raw.display(),
                    target.display()
                );
            }
            // In-checkout links stay links; dangling ones are emitted as-is.
            EntryKind::Symlink(rebase_symlink_target(
                &raw,
                &abs,
                &canonical_src,
                src_dir,
                None,
            ))
        } else {
            EntryKind::File
        };
        let (mode, size) = match &kind {
            EntryKind::Dir => (0o755, 0),
            EntryKind::Symlink(_) => (0o777, 0),
            EntryKind::File if file_is_executable(&abs, &md) => (0o755, md.len()),
            EntryKind::File => (0o644, md.len()),
        };
        entries.push(Entry {
            rel,
            abs,
            kind,
            mode,
            owner,
            size,
        });
    }
    entries.sort_by(|a, b| a.rel.cmp(&b.rel));
    Ok(entries)
}

/// Whether a symlink's raw target, normalized lexically against the link's
/// directory, stays inside the plugin checkout.
fn link_stays_inside(link: &Path, raw: &Path, src_dir: &Path, canonical_src: &Path) -> bool {
    use std::path::Component;

    let joined = link.parent().unwrap_or_else(|| Path::new("")).join(raw);
    let mut normalized = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other),
        }
    }
    normalized.starts_with(src_dir) || normalized.starts_with(canonical_src)
}

/// Build a tool layer while rebasing host paths embedded by its installer.
pub fn build_relocated_tool_layer_from_dir(
    src_dir: &Path,
    target_prefix: &str,
    owner: LayerOwner,
    relocation: &ToolRelocation,
) -> Result<LayerBlob> {
    if !src_dir.is_dir() {
        jdx_err::bail!("not a directory: {}", src_dir.display());
    }

    let entries = collect_sorted_entries(src_dir, false, owner, Some(relocation))?;
    build_layer_from_entries(&entries, target_prefix, owner, Some(relocation))
}

/// Build a reproducible layer from one host file, symlink, or directory.
/// Directory contents are placed under `image_path`; a file or symlink is
/// placed at `image_path` itself.
pub fn build_layer_from_path(
    host_path: &Path,
    image_path: &str,
    owner: LayerOwner,
) -> Result<LayerBlob> {
    let metadata = std::fs::symlink_metadata(host_path)
        .wrap_err_with(|| format!("reading metadata for {}", host_path.display()))?;
    let target = image_path.trim_matches('/');

    if metadata.is_dir() {
        return build_layer_from_dir(host_path, target, owner);
    }
    if target.is_empty() {
        jdx_err::bail!("cannot copy a file or symlink to the image root");
    }
    if image_path.ends_with('/') {
        jdx_err::bail!(
            "copy image path {image_path:?} ends with `/` but {} is not a directory; \
             specify the exact destination file name",
            host_path.display()
        );
    }

    let kind = if metadata.file_type().is_symlink() {
        EntryKind::Symlink(
            std::fs::read_link(host_path)
                .wrap_err_with(|| format!("reading symlink {}", host_path.display()))?,
        )
    } else if metadata.is_file() {
        EntryKind::File
    } else {
        jdx_err::bail!("unsupported host path type: {}", host_path.display());
    };
    let mode = match &kind {
        EntryKind::Symlink(_) => 0o777,
        EntryKind::File if file_is_executable(host_path, &metadata) => 0o755,
        EntryKind::File => 0o644,
        EntryKind::Dir => unreachable!(),
    };
    let target_path = Path::new(target);
    let rel = target_path
        .file_name()
        .map(PathBuf::from)
        .ok_or_else(|| jdx_err::err!("copy image path has no file name: {image_path}"))?;
    let prefix = target_path
        .parent()
        .unwrap_or_else(|| Path::new(""))
        .to_string_lossy();
    let size = if matches!(kind, EntryKind::Symlink(_)) {
        0
    } else {
        metadata.len()
    };
    let entry = Entry {
        rel,
        abs: host_path.to_path_buf(),
        kind,
        mode,
        owner,
        size,
    };
    build_layer_from_entries(&[entry], &prefix, owner, None)
}

/// One piece of a layer assembled from several host locations.
#[derive(Debug, Clone)]
pub enum LayerSource {
    /// A host file or directory placed at `image`. A directory brings its
    /// contents along.
    Path { host: PathBuf, image: String },
    /// A symlink created at `image` that points at `target` as written.
    Symlink { image: String, target: PathBuf },
}

/// Build a reproducible layer from several host files, directories, and
/// synthesized symlinks. Parent directories of every image path are emitted.
pub fn build_layer_from_sources(sources: &[LayerSource], owner: LayerOwner) -> Result<LayerBlob> {
    let mut entries: Vec<Entry> = Vec::new();
    for source in sources {
        match source {
            LayerSource::Path { host, image } => {
                // A host path that is itself a symlink, from a dotfiles manager or
                // a Nix profile, is packaged as what it points to.
                let metadata = std::fs::metadata(host)
                    .wrap_err_with(|| format!("reading metadata for {}", host.display()))?;
                let base = PathBuf::from(image.trim_matches('/'));
                if base.as_os_str().is_empty() {
                    jdx_err::bail!("cannot place {} at the image root", host.display());
                }
                if metadata.is_dir() {
                    entries.push(Entry {
                        rel: base.clone(),
                        abs: host.clone(),
                        kind: EntryKind::Dir,
                        mode: 0o755,
                        owner,
                        size: 0,
                    });
                    for mut entry in collect_sorted_entries(host, false, owner, None)? {
                        entry.rel = base.join(&entry.rel);
                        entries.push(entry);
                    }
                } else if metadata.is_file() {
                    let mode = if file_is_executable(host, &metadata) {
                        0o755
                    } else {
                        0o644
                    };
                    entries.push(Entry {
                        rel: base,
                        abs: host.clone(),
                        kind: EntryKind::File,
                        mode,
                        owner,
                        size: metadata.len(),
                    });
                } else {
                    jdx_err::bail!("unsupported host path type: {}", host.display());
                }
            }
            LayerSource::Symlink { image, target } => entries.push(Entry {
                rel: PathBuf::from(image.trim_matches('/')),
                abs: PathBuf::new(),
                kind: EntryKind::Symlink(target.clone()),
                mode: 0o777,
                owner,
                size: 0,
            }),
        }
    }

    let explicit: std::collections::BTreeSet<PathBuf> =
        entries.iter().map(|e| e.rel.clone()).collect();
    if explicit.len() != entries.len() {
        jdx_err::bail!("layer sources place more than one entry at the same image path");
    }
    let mut parents: std::collections::BTreeSet<PathBuf> = Default::default();
    for entry in &entries {
        for parent in entry.rel.ancestors().skip(1) {
            if !parent.as_os_str().is_empty() && !explicit.contains(parent) {
                parents.insert(parent.to_path_buf());
            }
        }
    }
    entries.extend(parents.into_iter().map(|rel| Entry {
        rel,
        abs: PathBuf::new(),
        kind: EntryKind::Dir,
        mode: 0o755,
        owner,
        size: 0,
    }));
    entries.sort_by(|a, b| a.rel.cmp(&b.rel));
    build_layer_from_entries(&entries, "", owner, None)
}

/// Build a layer from a source directory, preserving uid/gid/mode from disk.
pub(crate) fn build_layer_from_dir_preserve_metadata(
    src_dir: &Path,
    target_prefix: &str,
) -> Result<LayerBlob> {
    if !src_dir.is_dir() {
        jdx_err::bail!("not a directory: {}", src_dir.display());
    }

    let entries = collect_sorted_entries(src_dir, true, LayerOwner::default(), None)?;
    build_layer_from_entries(&entries, target_prefix, LayerOwner::default(), None)
}

/// Build a layer from an in-memory list of (path_in_tar, content) pairs.
/// Useful for layers that don't correspond to a real directory (e.g. the
/// synthesized config layer). `owner` is applied to every emitted tar entry.
pub fn build_layer_from_files(
    files: &[(String, Vec<u8>, u32)],
    owner: LayerOwner,
) -> Result<LayerBlob> {
    build_layer_from_parts(files, &[], &[], owner)
}

/// Build a layer from in-memory file, directory and (path, text) symlink entries.
pub fn build_layer_from_parts(
    files: &[(String, Vec<u8>, u32)],
    dirs: &[String],
    links: &[(String, PathBuf)],
    owner: LayerOwner,
) -> Result<LayerBlob> {
    let mut sorted: Vec<&(String, Vec<u8>, u32)> = files.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    let mut sorted_dirs: Vec<&String> = dirs.iter().collect();
    sorted_dirs.sort();
    let mut sorted_links: Vec<&(String, PathBuf)> = links.iter().collect();
    sorted_links.sort();

    let mut tar_bytes = Vec::new();
    {
        let mut builder = Builder::new(&mut tar_bytes);

        // Track which parent directories we've emitted so we don't repeat them.
        let mut emitted_dirs: std::collections::BTreeSet<String> = Default::default();

        for dir in sorted_dirs {
            for parent in parent_dirs(dir) {
                if emitted_dirs.insert(parent.clone()) {
                    emit_dir(&mut builder, &parent, owner)?;
                }
            }
            if emitted_dirs.insert((*dir).clone()) {
                emit_dir(&mut builder, dir, owner)?;
            }
        }

        for (path, contents, mode) in sorted {
            for dir in parent_dirs(path) {
                if emitted_dirs.insert(dir.clone()) {
                    emit_dir(&mut builder, &dir, owner)?;
                }
            }
            let mut header = Header::new_gnu(EntryType::File);
            header.set_mode(*mode);
            apply_owner(&mut header, owner);
            header.set_size(contents.len() as u64);
            header.set_mtime(0);
            builder
                .append_data(&mut header, path, contents.as_slice())
                .wrap_err_with(|| format!("writing file entry {path}"))?;
        }

        for (path, text) in sorted_links {
            for dir in parent_dirs(path) {
                if emitted_dirs.insert(dir.clone()) {
                    emit_dir(&mut builder, &dir, owner)?;
                }
            }
            let mut header = Header::new_gnu(EntryType::Symlink);
            header.set_mode(0o777);
            apply_owner(&mut header, owner);
            header.set_size(0);
            header.set_mtime(0);
            builder
                .append_link(&mut header, path, text)
                .wrap_err_with(|| format!("writing symlink entry {path}"))?;
        }
        builder.finish()?;
    }

    finalize_layer(tar_bytes)
}

#[derive(Debug, Clone)]
struct Entry {
    rel: PathBuf,
    abs: PathBuf,
    kind: EntryKind,
    mode: u32,
    owner: LayerOwner,
    size: u64,
}

#[derive(Debug, Clone)]
enum EntryKind {
    Dir,
    File,
    Symlink(PathBuf),
}

fn collect_sorted_entries(
    src_dir: &Path,
    preserve_metadata: bool,
    owner: LayerOwner,
    relocation: Option<&ToolRelocation>,
) -> Result<Vec<Entry>> {
    // Canonicalize once so we can match symlink targets that traverse via
    // different path spellings (e.g. with `..` components or through
    // intermediate symlinks).
    let canonical_src = std::fs::canonicalize(src_dir).unwrap_or_else(|_| src_dir.to_path_buf());

    let mut entries: Vec<Entry> = Vec::new();
    for entry in WalkDir::new(src_dir).sort_by_file_name() {
        let entry = entry.wrap_err("walking source directory")?;
        let abs = entry.path().to_path_buf();
        let rel = abs.strip_prefix(src_dir).unwrap().to_path_buf();
        if rel.as_os_str().is_empty() {
            continue;
        }
        let file_type = entry.file_type();
        let md = entry.path().symlink_metadata()?;
        let (kind, mode, size) = if file_type.is_dir() {
            let mode = if preserve_metadata {
                mode_from_metadata(&md)
            } else {
                0o755u32
            };
            (EntryKind::Dir, mode, 0u64)
        } else if file_type.is_symlink() {
            let raw_target = std::fs::read_link(entry.path())?;
            // A preserved-metadata layer is a rootfs overlay extracted at `/`
            // (system packages), so its absolute targets are already image
            // paths and must not be rebased against the build directory.
            let target = if preserve_metadata {
                raw_target
            } else {
                rebase_symlink_target(&raw_target, &abs, &canonical_src, src_dir, relocation)
            };
            let mode = if preserve_metadata {
                mode_from_metadata(&md)
            } else {
                0o777u32
            };
            (EntryKind::Symlink(target), mode, 0u64)
        } else {
            let mode = if preserve_metadata {
                mode_from_metadata(&md)
            } else {
                let is_exec = file_is_executable(entry.path(), &md);
                if is_exec { 0o755 } else { 0o644 }
            };
            (EntryKind::File, mode, md.len())
        };
        let entry_owner = if preserve_metadata {
            owner_from_metadata(&md)
        } else {
            owner
        };
        entries.push(Entry {
            rel,
            abs,
            kind,
            mode,
            owner: entry_owner,
            size,
        });
    }
    // WalkDir's sort_by_file_name sorts per-parent; we additionally sort the
    // full relative path so siblings interleave deterministically with their
    // children (parent-dir-first). Preserves `a/` before `a/b` because `/` is
    // lexically smaller than any file-name character mise will emit.
    entries.sort_by(|a, b| a.rel.cmp(&b.rel));
    Ok(entries)
}

fn build_layer_from_entries(
    entries: &[Entry],
    target_prefix: &str,
    owner: LayerOwner,
    relocation: Option<&ToolRelocation>,
) -> Result<LayerBlob> {
    let prefix = target_prefix.trim_matches('/');

    let mut tar_bytes = Vec::new();
    {
        let mut builder = Builder::new(&mut tar_bytes);

        // Always emit a directory entry for the target prefix chain itself
        // (e.g. `/mise`, `/mise/installs`, `/mise/installs/node`). This
        // guarantees parent dirs exist even if the src_dir is empty.
        let mut emitted_dirs: std::collections::BTreeSet<String> = Default::default();
        for dir in prefix_parents(prefix) {
            if emitted_dirs.insert(dir.clone()) {
                emit_dir(&mut builder, &dir, owner)?;
            }
        }

        for e in entries {
            // Tar entry paths must use forward slashes regardless of host;
            // on Windows `rel` may contain `\` from `Path::to_string_lossy`.
            let rel_str = e.rel.to_string_lossy().replace('\\', "/");
            let path_in_tar = if prefix.is_empty() {
                rel_str
            } else {
                format!("{prefix}/{rel_str}")
            };

            match &e.kind {
                EntryKind::Dir => {
                    if emitted_dirs.insert(path_in_tar.clone()) {
                        emit_dir_with_mode(&mut builder, &path_in_tar, e.owner, e.mode)?;
                    }
                }
                EntryKind::File => {
                    let mut header = Header::new_gnu(EntryType::File);
                    header.set_mode(e.mode);
                    apply_owner(&mut header, e.owner);
                    header.set_mtime(0);
                    if let Some(mut contents) = relocated_file_contents(e, relocation)? {
                        header.set_size(contents.size);
                        builder
                            .append_data(&mut header, &path_in_tar, &mut contents.reader)
                            .wrap_err_with(|| format!("writing {path_in_tar}"))?;
                    } else {
                        header.set_size(e.size);
                        let f = std::fs::File::open(&e.abs)
                            .wrap_err_with(|| format!("opening {}", e.abs.display()))?;
                        builder
                            .append_data(&mut header, &path_in_tar, f)
                            .wrap_err_with(|| format!("writing {path_in_tar}"))?;
                    }
                }
                EntryKind::Symlink(target) => {
                    let mut header = Header::new_gnu(EntryType::Symlink);
                    header.set_mode(e.mode);
                    apply_owner(&mut header, e.owner);
                    header.set_size(0);
                    header.set_mtime(0);
                    // append_link emits a GNU @LongLink extension when the target
                    // exceeds the ustar 100-byte linkname limit (aube/npm deep store
                    // paths) and sets the checksum; set_link_name() alone errors on
                    // long targets (#10416).
                    builder
                        .append_link(&mut header, &path_in_tar, target)
                        .wrap_err_with(|| {
                            format!("writing symlink {path_in_tar} -> {}", target.display())
                        })?;
                }
            }
        }
        builder.finish()?;
    }

    finalize_layer(tar_bytes)
}

fn apply_owner(header: &mut Header, owner: LayerOwner) {
    header.set_uid(owner.uid as u64);
    header.set_gid(owner.gid as u64);
}

#[cfg(unix)]
fn mode_from_metadata(md: &std::fs::Metadata) -> u32 {
    md.mode() & 0o7777
}

#[cfg(not(unix))]
fn mode_from_metadata(md: &std::fs::Metadata) -> u32 {
    if md.is_dir() { 0o755 } else { 0o644 }
}

#[cfg(unix)]
fn owner_from_metadata(md: &std::fs::Metadata) -> LayerOwner {
    LayerOwner::new(md.uid(), md.gid())
}

#[cfg(not(unix))]
fn owner_from_metadata(_md: &std::fs::Metadata) -> LayerOwner {
    LayerOwner::default()
}

fn emit_dir<W: Write>(builder: &mut Builder<W>, path: &str, owner: LayerOwner) -> Result<()> {
    emit_dir_with_mode(builder, path, owner, 0o755)
}

fn emit_dir_with_mode<W: Write>(
    builder: &mut Builder<W>,
    path: &str,
    owner: LayerOwner,
    mode: u32,
) -> Result<()> {
    let mut header = Header::new_gnu(EntryType::Directory);
    header.set_mode(mode);
    apply_owner(&mut header, owner);
    header.set_size(0);
    header.set_mtime(0);
    let path_with_slash = if path.ends_with('/') {
        path.to_string()
    } else {
        format!("{path}/")
    };
    builder
        .append_data(&mut header, &path_with_slash, std::io::empty())
        .wrap_err_with(|| format!("writing dir {path_with_slash}"))?;
    Ok(())
}

fn prefix_parents(prefix: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for part in prefix.split('/').filter(|s| !s.is_empty()) {
        if !cur.is_empty() {
            cur.push('/');
        }
        cur.push_str(part);
        out.push(cur.clone());
    }
    out
}

fn parent_dirs(path: &str) -> Vec<String> {
    let mut out = Vec::new();
    let components: Vec<&str> = path.split('/').collect();
    if components.len() <= 1 {
        return out;
    }
    let mut cur = String::new();
    for part in &components[..components.len() - 1] {
        if part.is_empty() {
            continue;
        }
        if !cur.is_empty() {
            cur.push('/');
        }
        cur.push_str(part);
        out.push(cur.clone());
    }
    out
}

fn finalize_layer(tar_bytes: Vec<u8>) -> Result<LayerBlob> {
    let diff_id = {
        let mut h = Sha256::new();
        h.update(&tar_bytes);
        format!("sha256:{}", hex_encode(&h.finalize()))
    };

    // Gzip with a fixed compression level and zeroed header mtime for
    // reproducibility.
    let mut gz_bytes = Vec::new();
    {
        let mut encoder = GzEncoder::new(&mut gz_bytes, Compression::new(6));
        encoder.write_all(&tar_bytes)?;
        encoder.finish()?;
    }

    // flate2 writes the current time into the gzip header and host OS. To get
    // deterministic output, zero out MTIME (bytes 4..8), XFL (byte 8), and
    // normalize OS (byte 9) to 0xff ("unknown"). Gzip headers are always ≥10
    // bytes (magic + CM + FLG + MTIME + XFL + OS), so a single guard covers
    // all three writes.
    // (gzip header layout: [0x1f, 0x8b, CM, FLG, MTIME(4), XFL, OS, ...])
    if gz_bytes.len() >= 10 {
        gz_bytes[4..8].copy_from_slice(&[0, 0, 0, 0]);
        gz_bytes[8] = 0;
        gz_bytes[9] = 0xff;
    }

    let digest = {
        let mut h = Sha256::new();
        h.update(&gz_bytes);
        format!("sha256:{}", hex_encode(&h.finalize()))
    };
    let size = gz_bytes.len() as u64;

    Ok(LayerBlob {
        digest,
        diff_id,
        size,
        bytes: gz_bytes,
    })
}

/// Cross-platform exec-bit detection for tar-header mode normalization.
///
/// On Unix we inspect the real mode bits. On Windows there's no exec bit on
/// the filesystem, so we fall back to extension-based heuristics that match
/// the host's usual notion of "executable" (PATHEXT-style). This matters
/// only for symmetry — the resulting layer is consumed inside a Linux
/// container, which uses the mode we set here, so OCI tools like aqua or
/// ubi-style binaries get the exec bit they need.
#[cfg(unix)]
fn file_is_executable(_path: &Path, md: &std::fs::Metadata) -> bool {
    (md.mode() & 0o111) != 0
}

#[cfg(not(unix))]
fn file_is_executable(path: &Path, _md: &std::fs::Metadata) -> bool {
    // Treat common Windows executable extensions as exec. For anything else,
    // default to non-exec; users building linux OCI images on Windows can
    // add `--exec-bit` in the future if this proves insufficient.
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref(),
        Some("exe") | Some("bat") | Some("cmd") | Some("ps1") | Some("com"),
    )
}

/// If a symlink's target is an absolute path that points inside the tool's
/// install tree, rewrite it to a *relative* symlink so it stays valid after
/// the layer extracts to a different prefix inside the container.
///
/// Known cross-tool targets are rebased to their in-image install path. Pipx
/// venv interpreter links may also use a compatible configured Python, as
/// identified by the venv's pyvenv.cfg. Other absolute targets outside the
/// tool tree are left alone with a warning.
fn rebase_symlink_target(
    raw: &Path,
    link_abs_path: &Path,
    canonical_src: &Path,
    src_dir: &Path,
    relocation: Option<&ToolRelocation>,
) -> PathBuf {
    if !raw.is_absolute() {
        return raw.to_path_buf();
    }

    // Canonicalize the target's parent so we can match layouts where the
    // target is expressed via a different symlink path or with `..`. Fall
    // back to the raw target if canonicalize fails (e.g. the symlink is
    // already dangling on disk — we still want to emit it verbatim).
    let target_canon = std::fs::canonicalize(raw).unwrap_or_else(|_| raw.to_path_buf());

    let rel_target: PathBuf = if let Ok(r) = target_canon.strip_prefix(canonical_src) {
        r.to_path_buf()
    } else if let Ok(r) = raw.strip_prefix(src_dir) {
        r.to_path_buf()
    } else if let Some(target) = relocate_absolute_path(&target_canon, relocation) {
        return target;
    } else if is_python_interpreter_link(link_abs_path)
        && let Some(target) = compatible_python(link_abs_path, relocation)
    {
        return target.image.join("bin/python");
    } else {
        warn!(
            "oci layer: symlink {} → {} has an absolute target outside the tool's install dir; \
             it will be dangling inside the container",
            link_abs_path.display(),
            raw.display()
        );
        return raw.to_path_buf();
    };

    // Compute a relative path from the symlink's directory back up to
    // `src_dir`, then descend into the rebased target. This gives a symlink
    // that's correct in both the host layout and the in-image layout.
    let link_rel = link_abs_path
        .strip_prefix(src_dir)
        .unwrap_or(Path::new(""))
        .to_path_buf();
    let depth = link_rel.components().count().saturating_sub(1);
    let mut out = PathBuf::new();
    for _ in 0..depth {
        out.push("..");
    }
    out.push(rel_target);
    out
}

fn relocate_absolute_path(raw: &Path, relocation: Option<&ToolRelocation>) -> Option<PathBuf> {
    let relocation = relocation?;
    let canonical_raw = std::fs::canonicalize(raw).unwrap_or_else(|_| raw.to_path_buf());
    relocation.paths.iter().find_map(|(host, image)| {
        let canonical_host = std::fs::canonicalize(host).unwrap_or_else(|_| host.clone());
        canonical_raw
            .strip_prefix(&canonical_host)
            .ok()
            .map(|rel| image.join(rel))
    })
}

fn is_python_interpreter_link(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            name == "python"
                || name == "python3"
                || name
                    .strip_prefix("python3.")
                    .is_some_and(|minor| minor.chars().all(|c| c.is_ascii_digit()))
        })
}

struct RelocatedFileContents {
    size: u64,
    reader: Box<dyn Read>,
}

fn relocated_file_contents(
    entry: &Entry,
    relocation: Option<&ToolRelocation>,
) -> Result<Option<RelocatedFileContents>> {
    if entry
        .abs
        .file_name()
        .is_some_and(|name| name == "pyvenv.cfg")
    {
        return relocated_pyvenv_contents(entry, relocation);
    }
    relocated_script_contents(entry, relocation)
}

fn relocated_script_contents(
    entry: &Entry,
    relocation: Option<&ToolRelocation>,
) -> Result<Option<RelocatedFileContents>> {
    if entry.mode & 0o111 == 0 {
        return Ok(None);
    }
    let Some(relocation) = relocation else {
        return Ok(None);
    };

    let mut file = std::fs::File::open(&entry.abs)
        .wrap_err_with(|| format!("opening executable {}", entry.abs.display()))?;
    if entry.size < 2 {
        return Ok(None);
    }
    let mut magic = [0; 2];
    file.read_exact(&mut magic)?;
    if magic != *b"#!" {
        return Ok(None);
    }

    let mut reader = std::io::BufReader::new(file);
    let mut line = b"#!".to_vec();
    reader.read_until(b'\n', &mut line)?;
    if !line.ends_with(b"\n") {
        return Ok(None);
    }

    // uv writes `#!/bin/sh` and puts the interpreter on a second
    // `'''exec' '<python>' "$0" "$@"` line when the path is too long for a
    // shebang, so that line holds a host path too.
    let mut pending = Vec::new();
    if line.starts_with(b"#!/bin/sh") {
        let mut second = Vec::new();
        reader.read_until(b'\n', &mut second)?;
        if second.starts_with(b"'''exec' ") && second.ends_with(b"\n") {
            line.extend_from_slice(&second);
        } else {
            // Not a uv launcher: relocate the first line as before and
            // pass the consumed line through unchanged.
            pending = second;
        }
    }

    let mut shebang = String::from_utf8_lossy(&line).into_owned();
    let original = shebang.clone();
    for (host, image) in &relocation.paths {
        shebang = shebang.replace(
            &host.to_string_lossy().to_string(),
            &image.to_string_lossy(),
        );
    }
    if shebang == original {
        return Ok(None);
    }

    let Some(size) = entry
        .size
        .checked_sub(line.len() as u64)
        .and_then(|rest| rest.checked_add(shebang.len() as u64))
    else {
        // The file changed after collect_sorted_entries recorded its size.
        // Let the ordinary file path detect a short read instead of creating
        // a relocated tar header with a wrapped size.
        return Ok(None);
    };
    let contents = Cursor::new(shebang.into_bytes())
        .chain(Cursor::new(pending))
        .chain(reader);
    Ok(Some(RelocatedFileContents {
        size,
        reader: Box::new(contents),
    }))
}

fn relocated_pyvenv_contents(
    entry: &Entry,
    relocation: Option<&ToolRelocation>,
) -> Result<Option<RelocatedFileContents>> {
    let Some(python) = compatible_python(&entry.abs, relocation) else {
        return Ok(None);
    };
    let original = std::fs::read_to_string(&entry.abs)
        .wrap_err_with(|| format!("reading {}", entry.abs.display()))?;
    let venv_image = entry
        .abs
        .parent()
        .and_then(|path| relocate_absolute_path(path, relocation));
    let mut changed = false;
    let mut output = String::with_capacity(original.len());
    for line in original.split_inclusive('\n') {
        let newline = if line.ends_with('\n') { "\n" } else { "" };
        let line = line.trim_end_matches('\n').trim_end_matches('\r');
        let key = line.split_once('=').map(|(key, _)| key.trim());
        let replacement = match key {
            Some("home") => Some(format!("home = {}", python.image.join("bin").display())),
            Some("executable") => Some(format!(
                "executable = {}",
                python.image.join("bin/python").display()
            )),
            Some("command") => venv_image.as_ref().map(|venv| {
                format!(
                    "command = {} -m venv {}",
                    python.image.join("bin/python").display(),
                    venv.display()
                )
            }),
            _ => None,
        };
        if let Some(replacement) = replacement {
            changed |= replacement != line;
            output.push_str(&replacement);
        } else {
            output.push_str(line);
        }
        output.push_str(newline);
    }
    if !changed {
        return Ok(None);
    }
    let bytes = output.into_bytes();
    Ok(Some(RelocatedFileContents {
        size: bytes.len() as u64,
        reader: Box::new(Cursor::new(bytes)),
    }))
}

fn compatible_python<'a>(
    path: &Path,
    relocation: Option<&'a ToolRelocation>,
) -> Option<&'a PythonRelocation> {
    let relocation = relocation?;
    let version = pyvenv_version(path)?;
    if let Some(exact) = relocation
        .pythons
        .iter()
        .find(|python| python.version == version)
    {
        return Some(exact);
    }
    if let Some(requested) = python_release(&version) {
        let mut compatible = relocation
            .pythons
            .iter()
            .filter(|python| python_release(&python.version) == Some(requested));
        if let Some(candidate) = compatible.next()
            && compatible.next().is_none()
        {
            return Some(candidate);
        }
    }
    let requested = python_major_minor(&version)?;
    let mut compatible = relocation
        .pythons
        .iter()
        .filter(|python| python_major_minor(&python.version) == Some(requested));
    let candidate = compatible.next()?;
    compatible.next().is_none().then_some(candidate)
}

fn python_release(version: &str) -> Option<(&str, &str, &str)> {
    let mut parts = version.split('.');
    let major = parts.next()?;
    let minor = parts.next()?;
    let patch = parts.next()?;
    [major, minor, patch]
        .iter()
        .all(|part| part.chars().all(|c| c.is_ascii_digit()))
        .then_some((major, minor, patch))
}

fn pyvenv_version(path: &Path) -> Option<String> {
    let cfg = path.ancestors().find_map(|dir| {
        let cfg = dir.join("pyvenv.cfg");
        cfg.is_file().then_some(cfg)
    })?;
    let contents = std::fs::read_to_string(cfg).ok()?;
    contents.lines().find_map(|line| {
        let (key, value) = line.split_once('=')?;
        matches!(key.trim(), "version" | "version_info").then(|| value.trim().to_string())
    })
}

fn python_major_minor(version: &str) -> Option<(&str, &str)> {
    let mut parts = version.split('.');
    let major = parts.next()?;
    let minor = parts.next()?;
    (major.chars().all(|c| c.is_ascii_digit()) && minor.chars().all(|c| c.is_ascii_digit()))
        .then_some((major, minor))
}

pub fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn reproducible_same_inputs_same_digest() {
        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join("bin")).unwrap();
        fs::write(dir.path().join("bin/hello"), b"#!/bin/sh\necho hi\n").unwrap();
        fs::write(dir.path().join("README"), b"hello\n").unwrap();

        let a = build_layer_from_dir(dir.path(), "mise/installs/test/1.0", LayerOwner::default())
            .unwrap();
        let b = build_layer_from_dir(dir.path(), "mise/installs/test/1.0", LayerOwner::default())
            .unwrap();
        assert_eq!(a.digest, b.digest, "digests should match across runs");
        assert_eq!(a.diff_id, b.diff_id, "diff_ids should match across runs");
        assert_eq!(a.bytes, b.bytes, "bytes should match across runs");
    }

    #[test]
    fn different_prefix_different_digest() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("x"), b"x").unwrap();
        let a = build_layer_from_dir(dir.path(), "a", LayerOwner::default()).unwrap();
        let b = build_layer_from_dir(dir.path(), "b", LayerOwner::default()).unwrap();
        assert_ne!(a.digest, b.digest);
    }

    #[test]
    fn host_file_is_copied_to_exact_image_path() {
        let dir = tempdir().unwrap();
        let source = dir.path().join("hello.txt");
        fs::write(&source, b"hello\n").unwrap();

        let blob =
            build_layer_from_path(&source, "/opt/app/greeting.txt", LayerOwner::default()).unwrap();
        let decoder = flate2::read::GzDecoder::new(blob.bytes.as_slice());
        let mut archive = Archive::new(decoder);
        let paths = archive
            .entries()
            .unwrap()
            .map(|entry| entry.unwrap().path().unwrap().into_owned())
            .collect::<Vec<_>>();

        assert!(paths.contains(&PathBuf::from("opt/app/greeting.txt")));
        assert!(!paths.contains(&PathBuf::from("opt/app/hello.txt")));
    }

    #[test]
    fn sources_layer_places_paths_and_symlinks_with_parents() {
        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join("tc/bin")).unwrap();
        fs::write(dir.path().join("tc/bin/rustc"), b"rustc").unwrap();
        fs::write(dir.path().join("settings.toml"), b"profile = \"minimal\"\n").unwrap();

        let blob = build_layer_from_sources(
            &[
                LayerSource::Path {
                    host: dir.path().join("tc"),
                    image: "/opt/rust/rustup/toolchains/stable".into(),
                },
                LayerSource::Path {
                    host: dir.path().join("settings.toml"),
                    image: "/opt/rust/rustup/settings.toml".into(),
                },
                LayerSource::Symlink {
                    image: "/opt/rust/cargo/bin/cargo".into(),
                    target: PathBuf::from("rustup"),
                },
            ],
            LayerOwner::default(),
        )
        .unwrap();
        let decoder = flate2::read::GzDecoder::new(blob.bytes.as_slice());
        let mut archive = Archive::new(decoder);
        let entries = archive
            .entries()
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                let link = (entry.entry_type() == EntryType::Symlink)
                    .then(|| entry.header().link_name().unwrap().into_owned());
                (entry.path().unwrap().into_owned(), link)
            })
            .collect::<Vec<_>>();
        let has = |path: &str| entries.iter().any(|(p, _)| p == Path::new(path));

        for path in [
            "opt",
            "opt/rust/cargo/bin",
            "opt/rust/rustup/toolchains",
            "opt/rust/rustup/toolchains/stable/bin/rustc",
            "opt/rust/rustup/settings.toml",
        ] {
            assert!(has(path), "{path} missing from {entries:?}");
        }
        assert!(entries.contains(&(
            PathBuf::from("opt/rust/cargo/bin/cargo"),
            Some(PathBuf::from("rustup"))
        )));
    }

    #[test]
    fn sources_layer_rejects_duplicate_image_paths() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("a"), b"a").unwrap();
        let source = LayerSource::Path {
            host: dir.path().join("a"),
            image: "/x/a".into(),
        };
        assert!(
            build_layer_from_sources(&[source.clone(), source], LayerOwner::default()).is_err()
        );
    }

    #[test]
    fn plugin_layer_omits_git_metadata() {
        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join("hooks")).unwrap();
        fs::create_dir_all(dir.path().join(".git/objects")).unwrap();
        fs::write(dir.path().join("metadata.lua"), b"PLUGIN = {}\n").unwrap();
        fs::write(dir.path().join("hooks/available.lua"), b"").unwrap();
        fs::write(dir.path().join(".git/HEAD"), b"ref: refs/heads/main\n").unwrap();

        let blob =
            build_plugin_layer_from_dir(dir.path(), "mise/plugins/demo", LayerOwner::default())
                .unwrap();
        let decoder = flate2::read::GzDecoder::new(blob.bytes.as_slice());
        let mut archive = Archive::new(decoder);
        let paths = archive
            .entries()
            .unwrap()
            .map(|entry| entry.unwrap().path().unwrap().into_owned())
            .collect::<Vec<_>>();

        assert!(paths.contains(&PathBuf::from("mise/plugins/demo/metadata.lua")));
        assert!(paths.contains(&PathBuf::from("mise/plugins/demo/hooks/available.lua")));
        assert!(
            !paths.iter().any(|p| p.to_string_lossy().contains(".git")),
            "git metadata leaked into the plugin layer: {paths:?}"
        );

        // Git history must not change the layer: only plugin sources count.
        fs::write(dir.path().join(".git/HEAD"), b"ref: refs/heads/other\n").unwrap();
        let again =
            build_plugin_layer_from_dir(dir.path(), "mise/plugins/demo", LayerOwner::default())
                .unwrap();
        assert_eq!(blob.diff_id, again.diff_id);
    }

    #[cfg(unix)]
    #[test]
    fn plugin_layer_rejects_links_that_leave_the_checkout() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let plugin = dir.path().join("plugin");
        fs::create_dir_all(plugin.join("hooks")).unwrap();
        fs::create_dir_all(dir.path().join("shared")).unwrap();
        fs::write(dir.path().join("shared/secret"), b"token\n").unwrap();
        fs::write(plugin.join("metadata.lua"), b"PLUGIN = {}\n").unwrap();
        // In-checkout and dangling links are packaged as links.
        symlink("../metadata.lua", plugin.join("hooks/meta.lua")).unwrap();
        symlink("../missing.lua", plugin.join("hooks/gone.lua")).unwrap();
        build_plugin_layer_from_dir(&plugin, "mise/plugins/demo", LayerOwner::default()).unwrap();

        // A link out of the checkout must not pull a host file into the image.
        symlink("../../shared/secret", plugin.join("hooks/install.lua")).unwrap();
        let err = build_plugin_layer_from_dir(&plugin, "mise/plugins/demo", LayerOwner::default())
            .unwrap_err();
        assert!(
            err.to_string().contains("outside the plugin directory"),
            "{err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn plugin_layer_rejects_links_that_detour_outside_the_checkout() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let plugin = dir.path().join("plugin");
        fs::create_dir_all(plugin.join("hooks")).unwrap();
        fs::create_dir_all(dir.path().join("shared")).unwrap();
        fs::write(plugin.join("metadata.lua"), b"PLUGIN = {}\n").unwrap();
        // shared/bridge leads back into the plugin, so the link resolves
        // inside it, but the image has no shared/bridge to follow.
        symlink("../plugin/metadata.lua", dir.path().join("shared/bridge")).unwrap();
        symlink("../../shared/bridge", plugin.join("hooks/indirect.lua")).unwrap();

        let err = build_plugin_layer_from_dir(&plugin, "mise/plugins/demo", LayerOwner::default())
            .unwrap_err();
        assert!(
            err.to_string().contains("outside the plugin directory"),
            "{err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn plugin_layer_does_not_walk_git_metadata() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let objects = dir.path().join(".git/objects");
        fs::create_dir_all(objects.join("ab")).unwrap();
        fs::write(dir.path().join("metadata.lua"), b"PLUGIN = {}\n").unwrap();
        // Walking into an unreadable directory would fail the build.
        fs::set_permissions(&objects, fs::Permissions::from_mode(0o000)).unwrap();
        let result =
            build_plugin_layer_from_dir(dir.path(), "mise/plugins/demo", LayerOwner::default());
        fs::set_permissions(&objects, fs::Permissions::from_mode(0o755)).unwrap();
        result.unwrap();
    }

    #[test]
    fn host_file_rejects_directory_style_image_path() {
        let dir = tempdir().unwrap();
        let source = dir.path().join("hello.txt");
        fs::write(&source, b"hello\n").unwrap();

        let err = build_layer_from_path(&source, "/opt/app/", LayerOwner::default()).unwrap_err();
        assert!(err.to_string().contains("exact destination file name"));
    }

    #[test]
    fn host_directory_contents_are_copied_beneath_image_path() {
        let dir = tempdir().unwrap();
        fs::create_dir(dir.path().join("assets")).unwrap();
        fs::write(dir.path().join("assets/index.html"), b"hello\n").unwrap();

        let blob = build_layer_from_path(
            &dir.path().join("assets"),
            "/srv/www",
            LayerOwner::default(),
        )
        .unwrap();
        let decoder = flate2::read::GzDecoder::new(blob.bytes.as_slice());
        let mut archive = Archive::new(decoder);
        let paths = archive
            .entries()
            .unwrap()
            .map(|entry| entry.unwrap().path().unwrap().into_owned())
            .collect::<Vec<_>>();

        assert!(paths.contains(&PathBuf::from("srv/www/index.html")));
        assert!(!paths.contains(&PathBuf::from("srv/www/assets/index.html")));
    }

    #[test]
    fn files_layer_is_reproducible() {
        let files = vec![
            ("etc/mise/config.toml".to_string(), b"foo\n".to_vec(), 0o644),
            (
                "usr/local/bin/mise".to_string(),
                b"#!/bin/sh\nexec true\n".to_vec(),
                0o755,
            ),
        ];
        let a = build_layer_from_files(&files, LayerOwner::default()).unwrap();
        let b = build_layer_from_files(&files, LayerOwner::default()).unwrap();
        assert_eq!(a.bytes, b.bytes);
    }

    #[test]
    fn default_files_layer_owner_is_root() {
        let files = vec![("etc/mise/config.toml".to_string(), b"foo\n".to_vec(), 0o644)];
        let blob = build_layer_from_files(&files, LayerOwner::default()).unwrap();

        assert_layer_owner(&blob, 0, 0);
    }

    #[test]
    fn configured_files_layer_owner_applies_to_every_entry_and_is_reproducible() {
        let files = vec![
            ("etc/mise/config.toml".to_string(), b"foo\n".to_vec(), 0o644),
            (
                "usr/local/bin/mise".to_string(),
                b"#!/bin/sh\nexec true\n".to_vec(),
                0o755,
            ),
        ];
        let owner = LayerOwner::new(1000, 1001);

        let a = build_layer_from_files(&files, owner).unwrap();
        let b = build_layer_from_files(&files, owner).unwrap();

        assert_layer_owner(&a, 1000, 1001);
        assert_eq!(a.bytes, b.bytes);
    }

    #[test]
    fn configured_dir_layer_owner_applies_to_every_entry() {
        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join("bin")).unwrap();
        fs::write(dir.path().join("bin/hello"), b"#!/bin/sh\necho hi\n").unwrap();

        let blob = build_layer_from_dir(
            dir.path(),
            "opt/mise/installs/test/1.0",
            LayerOwner::new(1000, 1000),
        )
        .unwrap();

        assert_layer_owner(&blob, 1000, 1000);
    }

    #[test]
    fn synthetic_layer_entries_preserve_special_permission_bits() {
        let dir = tempdir().unwrap();
        let bin = dir.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        let helper = bin.join("helper");
        let contents = b"#!/bin/sh\necho hi\n";
        fs::write(&helper, contents).unwrap();

        let entries = vec![
            Entry {
                rel: PathBuf::from("bin"),
                abs: bin,
                kind: EntryKind::Dir,
                mode: 0o1777,
                owner: LayerOwner::default(),
                size: 0,
            },
            Entry {
                rel: PathBuf::from("bin/helper"),
                abs: helper,
                kind: EntryKind::File,
                mode: 0o4755,
                owner: LayerOwner::default(),
                size: contents.len() as u64,
            },
        ];

        let blob = build_layer_from_entries(&entries, "", LayerOwner::default(), None).unwrap();

        assert_layer_mode(&blob, "bin", 0o1777);
        assert_layer_mode(&blob, "bin/helper", 0o4755);
    }

    #[cfg(unix)]
    #[test]
    fn preserve_metadata_dir_layer_keeps_special_permission_bits() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let bin = dir.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        if let Err(err) = fs::set_permissions(&bin, fs::Permissions::from_mode(0o1777)) {
            eprintln!("skipping test: failed to set sticky bit: {err}");
            return;
        }
        let helper = bin.join("helper");
        fs::write(&helper, b"#!/bin/sh\necho hi\n").unwrap();
        if let Err(err) = fs::set_permissions(&helper, fs::Permissions::from_mode(0o4755)) {
            eprintln!("skipping test: failed to set SUID bit: {err}");
            return;
        }
        let helper_mode = fs::symlink_metadata(&helper).unwrap().permissions().mode() & 0o7777;

        let blob = build_layer_from_dir_preserve_metadata(dir.path(), "").unwrap();

        assert_layer_mode(&blob, "bin", 0o1777);
        assert_layer_mode(&blob, "bin/helper", helper_mode);
        let md = fs::symlink_metadata(&helper).unwrap();
        assert_layer_entry_owner(&blob, "bin/helper", md.uid() as u64, md.gid() as u64);
    }

    #[test]
    fn layer_owner_parses_uid_and_optional_gid() {
        assert_eq!(
            "1000".parse::<LayerOwner>().unwrap(),
            LayerOwner::new(1000, 1000)
        );
        assert_eq!(
            "1000:1001".parse::<LayerOwner>().unwrap(),
            LayerOwner::new(1000, 1001)
        );

        for invalid in ["", ":", "1000:", ":1000", "1:2:3", "abc", "-1"] {
            assert!(
                invalid.parse::<LayerOwner>().is_err(),
                "{invalid:?} should be rejected"
            );
        }
    }

    fn assert_layer_owner(blob: &LayerBlob, uid: u64, gid: u64) {
        let decoder = flate2::read::GzDecoder::new(blob.bytes.as_slice());
        let mut archive = Archive::new(decoder);
        let mut entries_seen = 0;

        for entry in archive.entries().unwrap() {
            let entry = entry.unwrap();
            let path = entry.path().unwrap().to_string_lossy().into_owned();
            assert_eq!(entry.header().uid(), uid, "uid for {path}");
            assert_eq!(entry.header().gid(), gid, "gid for {path}");
            entries_seen += 1;
        }

        assert!(entries_seen > 0, "expected at least one tar entry");
    }

    fn assert_layer_mode(blob: &LayerBlob, expected_path: &str, expected_mode: u32) {
        let decoder = flate2::read::GzDecoder::new(blob.bytes.as_slice());
        let mut archive = Archive::new(decoder);

        for entry in archive.entries().unwrap() {
            let entry = entry.unwrap();
            let path = entry.path().unwrap().to_string_lossy().into_owned();
            if path.trim_end_matches('/') == expected_path.trim_end_matches('/') {
                assert_eq!(entry.header().mode(), expected_mode, "mode for {path}");
                return;
            }
        }

        panic!("expected layer entry {expected_path}");
    }

    #[cfg(unix)]
    fn assert_layer_entry_owner(blob: &LayerBlob, expected_path: &str, uid: u64, gid: u64) {
        let decoder = flate2::read::GzDecoder::new(blob.bytes.as_slice());
        let mut archive = Archive::new(decoder);

        for entry in archive.entries().unwrap() {
            let entry = entry.unwrap();
            let path = entry.path().unwrap().to_string_lossy().into_owned();
            if path == expected_path {
                assert_eq!(entry.header().uid(), uid, "uid for {path}");
                assert_eq!(entry.header().gid(), gid, "gid for {path}");
                return;
            }
        }

        panic!("expected layer entry {expected_path}");
    }

    #[cfg(unix)]
    #[test]
    fn preserved_metadata_layers_keep_absolute_symlink_targets() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let src = dir.path();
        fs::create_dir_all(src.join("etc/alternatives")).unwrap();
        symlink(
            "/usr/sbin/arptables-nft",
            src.join("etc/alternatives/arptables"),
        )
        .unwrap();
        // An absolute target that happens to match the build directory is
        // still an image path, so the old rebase would have made it relative.
        let canonical = std::fs::canonicalize(src).unwrap();
        fs::write(src.join("etc/real"), b"x").unwrap();
        symlink(canonical.join("etc/real"), src.join("etc/inside")).unwrap();

        let entries = collect_sorted_entries(src, true, LayerOwner::default(), None).unwrap();
        let inside = entries
            .iter()
            .find(|e| e.rel == Path::new("etc/inside"))
            .unwrap();
        match &inside.kind {
            EntryKind::Symlink(t) => assert_eq!(t, &canonical.join("etc/real")),
            k => panic!("expected symlink, got {k:?}"),
        }
        let link = entries
            .iter()
            .find(|e| e.rel == Path::new("etc/alternatives/arptables"))
            .unwrap();
        match &link.kind {
            EntryKind::Symlink(t) => assert_eq!(t, Path::new("/usr/sbin/arptables-nft")),
            k => panic!("expected symlink, got {k:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn absolute_intra_tree_symlinks_become_relative() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let src = dir.path();
        fs::create_dir_all(src.join("bin")).unwrap();
        fs::create_dir_all(src.join("lib/node_modules/npm/bin")).unwrap();
        fs::write(
            src.join("lib/node_modules/npm/bin/npm-cli.js"),
            b"#!/bin/sh\n",
        )
        .unwrap();

        // Absolute symlink pointing within the same install tree.
        let canonical = std::fs::canonicalize(src).unwrap();
        let target = canonical.join("lib/node_modules/npm/bin/npm-cli.js");
        symlink(&target, src.join("bin/npm")).unwrap();

        // Absolute symlink pointing OUTSIDE the install tree (should be left
        // as-is with a warning; we only assert it doesn't panic).
        symlink("/usr/bin/false", src.join("bin/external")).unwrap();

        let entries = collect_sorted_entries(src, false, LayerOwner::default(), None).unwrap();
        let npm = entries
            .iter()
            .find(|e| e.rel == Path::new("bin/npm"))
            .unwrap();
        match &npm.kind {
            EntryKind::Symlink(t) => {
                assert!(
                    !t.is_absolute(),
                    "intra-tree symlink should have been rewritten to relative, got {t:?}",
                );
                assert_eq!(t, &PathBuf::from("../lib/node_modules/npm/bin/npm-cli.js"),);
            }
            k => panic!("expected symlink, got {k:?}"),
        }
        let external = entries
            .iter()
            .find(|e| e.rel == Path::new("bin/external"))
            .unwrap();
        match &external.kind {
            EntryKind::Symlink(t) => assert_eq!(t, &PathBuf::from("/usr/bin/false")),
            k => panic!("expected symlink, got {k:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn relocates_pipx_shebangs_and_python_links() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let dir = tempdir().unwrap();
        let installs = dir.path().join("installs");
        let python = installs.join("python/3.14.3");
        let pipx = installs.join("pipx-gitlabcis/1.20.0");
        fs::create_dir_all(python.join("bin")).unwrap();
        fs::create_dir_all(installs.join("python")).unwrap();
        fs::create_dir_all(pipx.join("gitlabcis/bin")).unwrap();
        fs::create_dir_all(pipx.join("bin")).unwrap();
        fs::write(python.join("bin/python"), b"python").unwrap();
        symlink("./3.14.3", installs.join("python/latest")).unwrap();

        // uv-created venvs can point either through a mise runtime alias or
        // at the host interpreter uv selected during installation.
        symlink(
            installs.join("python/latest/bin/python"),
            pipx.join("gitlabcis/bin/python3"),
        )
        .unwrap();
        symlink("/usr/sbin/python", pipx.join("gitlabcis/bin/python")).unwrap();
        fs::write(
            pipx.join("gitlabcis/pyvenv.cfg"),
            "home = /usr/sbin\nimplementation = CPython\nversion_info = 3.14.3.final.0\nexecutable = /usr/sbin/python\ncommand = /usr/sbin/python -m venv /tmp/host-venv\n",
        )
        .unwrap();

        let launcher = pipx.join("bin/gitlabcis");
        fs::write(
            &launcher,
            format!(
                "#!{}\nfrom gitlabcis.cli.main import main\n",
                pipx.join("gitlabcis/bin/python").display()
            ),
        )
        .unwrap();
        fs::set_permissions(&launcher, fs::Permissions::from_mode(0o755)).unwrap();

        let image_pipx = PathBuf::from("/mise/installs/pipx-gitlabcis/1.20.0");
        let image_python = PathBuf::from("/mise/installs/python/3.14.3");
        let relocation = ToolRelocation::new(vec![
            (pipx.clone(), image_pipx.clone()),
            (python.clone(), image_python.clone()),
        ])
        .with_pythons(vec![
            PythonRelocation {
                version: "3.14.2".to_string(),
                host: installs.join("python/3.14.2"),
                image: PathBuf::from("/mise/installs/python/3.14.2"),
            },
            PythonRelocation {
                version: "3.14.3".to_string(),
                host: python,
                image: image_python.clone(),
            },
        ]);
        let blob = build_relocated_tool_layer_from_dir(
            &pipx,
            "mise/installs/pipx-gitlabcis/1.20.0",
            LayerOwner::default(),
            &relocation,
        )
        .unwrap();

        let decoder = flate2::read::GzDecoder::new(blob.bytes.as_slice());
        let mut archive = Archive::new(decoder);
        let mut launcher_contents = String::new();
        let mut pyvenv_contents = String::new();
        let mut links = std::collections::BTreeMap::new();
        for entry in archive.entries().unwrap() {
            let mut entry = entry.unwrap();
            let path = entry.path().unwrap().to_string_lossy().into_owned();
            if path.ends_with("bin/gitlabcis") {
                entry.read_to_string(&mut launcher_contents).unwrap();
            }
            if path.ends_with("gitlabcis/pyvenv.cfg") {
                entry.read_to_string(&mut pyvenv_contents).unwrap();
            }
            if let Some(target) = entry.header().link_name() {
                links.insert(path, target.into_owned());
            }
        }

        assert!(
            launcher_contents
                .starts_with("#!/mise/installs/pipx-gitlabcis/1.20.0/gitlabcis/bin/python\n")
        );
        assert_eq!(
            links["mise/installs/pipx-gitlabcis/1.20.0/gitlabcis/bin/python"],
            image_python.join("bin/python")
        );
        assert_eq!(
            links["mise/installs/pipx-gitlabcis/1.20.0/gitlabcis/bin/python3"],
            image_python.join("bin/python")
        );
        assert!(pyvenv_contents.contains("home = /mise/installs/python/3.14.3/bin\n"));
        assert!(pyvenv_contents.contains("executable = /mise/installs/python/3.14.3/bin/python\n"));
        assert!(pyvenv_contents.contains(
            "command = /mise/installs/python/3.14.3/bin/python -m venv /mise/installs/pipx-gitlabcis/1.20.0/gitlabcis\n"
        ));
    }

    #[cfg(unix)]
    #[test]
    fn relocates_uv_long_path_launcher() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let pipx = dir.path().join("installs/pipx-sqlfluff/4.4.0");
        fs::create_dir_all(pipx.join("bin")).unwrap();
        let launcher = pipx.join("bin/sqlfluff");
        fs::write(
            &launcher,
            format!(
                "#!/bin/sh\n'''exec' '{}' \"$0\" \"$@\"\n' '''\nimport sys\n",
                pipx.join(".mise-uv/.venv/bin/python").display()
            ),
        )
        .unwrap();
        fs::set_permissions(&launcher, fs::Permissions::from_mode(0o755)).unwrap();

        let relocation = ToolRelocation::new(vec![(
            pipx.clone(),
            PathBuf::from("/mise/installs/pipx-sqlfluff/4.4.0"),
        )]);
        let blob = build_relocated_tool_layer_from_dir(
            &pipx,
            "mise/installs/pipx-sqlfluff/4.4.0",
            LayerOwner::default(),
            &relocation,
        )
        .unwrap();

        let mut archive = Archive::new(flate2::read::GzDecoder::new(blob.bytes.as_slice()));
        let mut contents = String::new();
        for entry in archive.entries().unwrap() {
            let mut entry = entry.unwrap();
            if entry
                .path()
                .unwrap()
                .to_string_lossy()
                .ends_with("bin/sqlfluff")
            {
                entry.read_to_string(&mut contents).unwrap();
            }
        }
        assert_eq!(
            contents,
            "#!/bin/sh\n'''exec' '/mise/installs/pipx-sqlfluff/4.4.0/.mise-uv/.venv/bin/python' \"$0\" \"$@\"\n' '''\nimport sys\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn keeps_second_line_of_plain_sh_script_when_relocating_first_line() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let tool = dir.path().join("installs/demo/1.0.0");
        fs::create_dir_all(tool.join("bin")).unwrap();
        let script = tool.join("bin/demo");
        fs::write(&script, format!("#!/bin/sh{}\necho hi\n", tool.display())).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let relocation = ToolRelocation::new(vec![(
            tool.clone(),
            PathBuf::from("/mise/installs/demo/1.0.0"),
        )]);
        let blob = build_relocated_tool_layer_from_dir(
            &tool,
            "mise/installs/demo/1.0.0",
            LayerOwner::default(),
            &relocation,
        )
        .unwrap();

        let mut archive = Archive::new(flate2::read::GzDecoder::new(blob.bytes.as_slice()));
        let mut contents = String::new();
        for entry in archive.entries().unwrap() {
            let mut entry = entry.unwrap();
            if entry
                .path()
                .unwrap()
                .to_string_lossy()
                .ends_with("bin/demo")
            {
                entry.read_to_string(&mut contents).unwrap();
            }
        }
        assert_eq!(contents, "#!/bin/sh/mise/installs/demo/1.0.0\necho hi\n");
    }

    #[cfg(unix)]
    #[test]
    fn does_not_relocate_pipx_to_an_incompatible_python() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let pipx = dir.path().join("pipx-tool/1.0.0");
        fs::create_dir_all(pipx.join("venv/bin")).unwrap();
        fs::write(
            pipx.join("venv/pyvenv.cfg"),
            "home = /usr/bin\nversion_info = 3.13.9\nexecutable = /usr/bin/python3.13\n",
        )
        .unwrap();
        symlink("/usr/bin/python3.13", pipx.join("venv/bin/python")).unwrap();

        let relocation = ToolRelocation::new(vec![(
            pipx.clone(),
            PathBuf::from("/mise/installs/pipx-tool/1.0.0"),
        )])
        .with_pythons(vec![PythonRelocation {
            version: "3.14.3".to_string(),
            host: PathBuf::from("/host/python/3.14.3"),
            image: PathBuf::from("/mise/installs/python/3.14.3"),
        }]);
        let entries =
            collect_sorted_entries(&pipx, false, LayerOwner::default(), Some(&relocation)).unwrap();
        let python = entries
            .iter()
            .find(|entry| entry.rel == Path::new("venv/bin/python"))
            .unwrap();
        match &python.kind {
            EntryKind::Symlink(target) => assert_eq!(target, Path::new("/usr/bin/python3.13")),
            kind => panic!("expected symlink, got {kind:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn relocation_matches_canonicalized_source_paths() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let real = dir.path().join("real");
        let alias = dir.path().join("alias");
        fs::create_dir_all(real.join("venv")).unwrap();
        symlink(&real, &alias).unwrap();

        let relocation = ToolRelocation::new(vec![(
            alias.clone(),
            PathBuf::from("/mise/installs/pipx-tool/1.0.0"),
        )]);
        assert_eq!(
            relocate_absolute_path(&alias.join("venv"), Some(&relocation)),
            Some(PathBuf::from("/mise/installs/pipx-tool/1.0.0/venv"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn long_symlink_target_written_via_gnu_longlink() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let src = dir.path();
        fs::create_dir_all(src.join("bin")).unwrap();

        // A relative symlink target well over tar's 100-byte linkname limit,
        // mirroring aube/npm deep node_modules store paths (#10416). With the old
        // manual set_link_name() this aborted the whole layer build.
        let long_target = format!("../{}cli.js", "node_modules/.aube/pkg/".repeat(8));
        assert!(
            long_target.len() > 100,
            "target must exceed the tar linkname limit"
        );
        symlink(&long_target, src.join("bin/cli")).unwrap();

        let entries = collect_sorted_entries(src, false, LayerOwner::default(), None).unwrap();
        let blob = build_layer_from_entries(&entries, "mise", LayerOwner::default(), None).unwrap();

        // The GNU @LongLink extension must round-trip back to the full target.
        let decoder = flate2::read::GzDecoder::new(blob.bytes.as_slice());
        let mut archive = Archive::new(decoder);
        let mut found = false;
        for entry in archive.entries().unwrap() {
            let entry = entry.unwrap();
            let path = entry.path().unwrap().to_string_lossy().into_owned();
            if path == "mise/bin/cli" {
                let link = entry.header().link_name().unwrap();
                assert_eq!(&*link, Path::new(&long_target));
                found = true;
            }
        }
        assert!(found, "symlink entry mise/bin/cli not found in layer");
    }
}
