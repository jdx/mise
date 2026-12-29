//! Capturing a live directory into a source directory that already exists.
//!
//! The live directory then usually holds links that mise made to that same
//! source. Putting it in the source's place would replace each file with a link
//! to itself, so only what the source does not hold yet is captured, path by
//! path.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};

use jdx_err::{Result, bail};
use walkdir::WalkDir;

use super::add::{MovedTarget, move_target, remove_path, stage_target};
use crate::file;
use crate::path::PathExt;
use crate::system;
use crate::system::files::{DirectoryCapture, FileMode, FileRequest};

/// What to capture from a live directory into its existing source directory.
pub(super) struct DirCapture {
    /// the source directory, with any symlink to it resolved
    pub(super) root: PathBuf,
    /// `root` without a symlink anywhere on the way
    canonical_root: PathBuf,
    /// live links that already lead to their own source path
    pub(super) linked: Vec<PathBuf>,
    /// the source paths of `linked`
    kept: Vec<PathBuf>,
    /// source paths that are gone from the live directory
    stale: Vec<PathBuf>,
    /// directories the source lacks, parents first, as (live, stored)
    dirs: Vec<(PathBuf, PathBuf)>,
    files: Vec<CapturedFile>,
}

struct CapturedFile {
    live: PathBuf,
    stored: PathBuf,
    form: StoredForm,
}

/// What the source gets for a live path.
enum StoredForm {
    /// the path as it is
    Same,
    /// a relative link to this path of the source, for a relative link whose own
    /// text only leads to the same content from the live directory. The live link
    /// says of which type it is on Windows
    Link(PathBuf, file::SavedLink),
    /// the old contents of a link into the source that leads through something
    /// this capture replaces: the path in a copy of the source from before the
    /// capture, or an absolute path when they are outside the source
    Contents(PathBuf),
}

/// A live link that leads into the source, but not to its own place there.
struct SourceLink {
    /// where its text leads, following only the links that a `..` leaves
    first: PathBuf,
    /// where it ends
    dest: PathBuf,
    /// every path of the source it goes through or ends at, relative to it
    through: Vec<PathBuf>,
}

impl SourceLink {
    fn read(link: &Path, live: &Path, source: &Path, root: &Path) -> Option<Self> {
        let text = std::fs::read_link(link).ok()?;
        let dir = dunce::canonicalize(link.parent()?).ok()?;
        let path = moved_link_target(link, live, source, root).unwrap_or_else(|| dir.join(text));
        let first = without_parents(&path)?;
        // it is captured along with the path it names
        if first.starts_with(live) {
            return None;
        }
        let dest = dunce::canonicalize(&path).ok()?;
        let through = links_followed(&path)
            .iter()
            .chain([&dest])
            .filter_map(|path| Some(path.strip_prefix(root).ok()?.to_path_buf()))
            .collect::<Vec<_>>();
        (!through.is_empty()).then_some(Self {
            first,
            dest,
            through,
        })
    }
}

/// The path in the source that a relative link led to before it was moved to
/// another directory of `live`, which broke it. Its text goes up to a directory
/// above the source, and down from there, by the name `source` or by `root`,
/// which is the same directory without symlinks. The result starts with `root`.
///
/// Another broken link can have such a text too. This one was made for the path,
/// so it led there from where the path is deployed.
fn moved_link_target(link: &Path, live: &Path, source: &Path, root: &Path) -> Option<PathBuf> {
    let text = std::fs::read_link(link).ok()?;
    if dunce::canonicalize(link).is_ok() || !text.starts_with("..") {
        return None;
    }
    let is_up = |part: &Component| *part == Component::ParentDir;
    let up = text.components().take_while(is_up).count();
    let down = text.components().skip(up).collect::<PathBuf>();
    if down.components().any(|part| is_up(&part)) {
        return None;
    }
    [source, root]
        .into_iter()
        .flat_map(|dir| dir.ancestors().skip(1))
        .filter(|dir| occupied(&dir.join(&down)))
        .find_map(|dir| {
            let path = physical_entry(&dir.join(&down));
            let place = live.join(path.strip_prefix(root).ok()?.parent()?);
            // the root directory is its own parent
            let above = place.ancestors().take(up + 1).last()?;
            (dunce::canonicalize(dir).ok()? == above).then_some(path)
        })
}

/// Where the source keeps the path that a relative link leads to in the same
/// live directory, when the link's own text does not lead there from `stored`:
/// `.rc` is stored as `dot-rc` with `dot_prefix`.
fn stored_neighbor(
    link: &Path,
    live: &Path,
    stored: &Path,
    root: &Path,
    stored_rel: impl Fn(&Path) -> PathBuf,
) -> Option<PathBuf> {
    let text = std::fs::read_link(link).ok()?;
    if !text.is_relative() {
        return None;
    }
    let dir = dunce::canonicalize(link.parent()?).ok()?;
    let mut first = without_parents(&dir.join(&text))?;
    // the names behind a link to a directory are only stored under other ones
    // when it leads back into the live directory
    let mut beyond = PathBuf::new();
    while let Some(link) = first
        .ancestors()
        .skip(1)
        .take_while(|dir| dir.starts_with(live) && *dir != live)
        .filter(|dir| file::is_symlink_or_junction(dir))
        .last()
        .map(Path::to_path_buf)
    {
        let rest = first.strip_prefix(&link).ok()?.to_path_buf();
        let dir = dunce::canonicalize(&link).ok()?;
        if !dir.starts_with(live) {
            first = link;
            beyond = rest;
            break;
        }
        first = dir.join(rest);
    }
    let rel = first.strip_prefix(live).ok()?;
    let path = root
        .join(stored_rel(rel))
        .join(beyond)
        .components()
        .collect::<PathBuf>();
    let normal = system::files::lexical_normalize;
    (normal(&stored.parent()?.join(text)) != normal(&path)).then_some(path)
}

/// `path` without its `..` parts. The parent of a link to a directory is the
/// parent of what it leads to.
fn without_parents(path: &Path) -> Option<PathBuf> {
    let mut at = PathBuf::new();
    for part in path.components() {
        if part == Component::ParentDir {
            at = dunce::canonicalize(&at).ok()?;
            at.pop();
        } else {
            at.push(part);
        }
    }
    Some(at)
}

/// The physical paths of the links followed on the way along `path`.
fn links_followed(path: &Path) -> Vec<PathBuf> {
    let parts = |path: &Path| {
        path.components()
            .rev()
            .map(|part| part.as_os_str().to_os_string())
            .collect::<Vec<_>>()
    };
    let mut links = vec![];
    let mut at = PathBuf::new();
    let mut left = parts(path);
    while let Some(part) = left.pop() {
        if part == ".." {
            at.pop();
            continue;
        }
        let next = at.join(&part);
        // the caller resolved the path, so a loop cannot get here
        match std::fs::read_link(&next) {
            Ok(text) => {
                links.push(next);
                left.extend(parts(&text));
            }
            Err(_) => at = next,
        }
    }
    links
}

impl DirCapture {
    /// The capture of the live directory `live` into `source`, which is the
    /// source of `req` or a directory in it. `None` when `live` can take the
    /// place of `source` as a whole: `source` is not a directory yet, or
    /// nothing in `live` shows that it was deployed from there and what else it
    /// holds is not `kept`.
    ///
    /// `symlink-each` links the files the source holds and leaves the rest of
    /// the directory alone, so a live directory without a source file (an
    /// excluded one, say) does not mean the file was deleted. In other modes
    /// it does. `selected` says which files the entries leave out.
    pub(super) fn plan(
        req: &FileRequest,
        selected: Option<&DirectoryCapture>,
        mode: FileMode,
        kept: bool,
        live: &Path,
        source: &Path,
    ) -> Result<Option<Self>> {
        if !live.is_dir() || !source.is_dir() {
            return Ok(None);
        }
        let canonical_root = dunce::canonicalize(source)?;
        let root = if file::is_symlink_or_junction(source) {
            canonical_root.clone()
        } else {
            source.to_path_buf()
        };
        let canonical_live = dunce::canonicalize(live)?;
        if canonical_root.starts_with(&canonical_live) {
            bail!(
                "{} contains its own source {}; add the files in it one at a time",
                live.display_user(),
                source.display_user()
            );
        }
        // a directory that becomes one link takes every file with it
        let stored_rel = |rel: &Path| match selected {
            Some(selected) => selected.stored_path(rel),
            None => system::dotfile_groups::source_rel_for(&root, rel, req.dot_prefix),
        };
        let mut applies = kept && mode == FileMode::SymlinkEach;
        let mut capture = Self {
            root: root.clone(),
            canonical_root: canonical_root.clone(),
            linked: vec![],
            kept: vec![],
            stale: vec![],
            dirs: vec![],
            files: vec![],
        };
        let mut names = HashSet::new();
        let mut replaced = HashSet::new();
        let mut source_links = vec![];
        let mut behind_link = None;
        // source paths that live links lead to, which stay with all they hold
        let mut reached = vec![];
        let mut walk = WalkDir::new(live)
            .min_depth(1)
            .sort_by_file_name()
            .into_iter();
        while let Some(entry) = walk.next() {
            let entry = entry?;
            let live_path = entry.path().to_path_buf();
            let live_rel = live_path.strip_prefix(live)?;
            let rel = stored_rel(live_rel);
            let is_dir = entry.file_type().is_dir();
            if let Some(selected) = selected
                && selected.leaves_out(live_rel, &rel, is_dir)?
            {
                if is_dir {
                    walk.skip_current_dir();
                }
                continue;
            }
            let stored = capture.root.join(&rel);
            if !names.insert(rel.clone()) {
                bail!(
                    "{} and another path beside it are both stored as {} with dot_prefix",
                    live_path.display_user(),
                    stored.display_user()
                );
            }
            // a socket or a pipe holds nothing to capture. It only goes along
            // when the whole directory moves
            let holds_content =
                is_dir || entry.file_type().is_file() || file::is_symlink_or_junction(&live_path);
            let existing = std::fs::symlink_metadata(&stored).ok();
            if !holds_content && mode != FileMode::Symlink {
                // replacing the source would lose what it has there
                applies |= existing.is_some();
                continue;
            }
            if is_dir {
                if existing.as_ref().is_some_and(|meta| meta.is_dir()) {
                    continue;
                }
                if existing.is_some() && stored.is_dir() && behind_link.is_none() {
                    behind_link = Some((live_path.clone(), stored.clone()));
                }
            } else if system::files::link_points_to(&stored, &live_path)
                || moved_link_target(&live_path, &canonical_live, source, &canonical_root)
                    .is_some_and(|path| path == physical_entry(&stored))
            {
                applies = true;
                capture.linked.push(live_path);
                capture.kept.push(stored);
                reached.push(rel);
                continue;
            } else if file::is_symlink_or_junction(&live_path)
                && let Some(link) =
                    SourceLink::read(&live_path, &canonical_live, source, &canonical_root)
            {
                applies = true;
                reached.extend(link.through.iter().cloned());
                source_links.push((capture.files.len(), link));
            }
            // it was deployed as a copy, as without symlinks on Windows
            if !applies && mode == FileMode::SymlinkEach {
                applies = identical_files(&live_path, &stored);
            }
            if existing.is_some() {
                replaced.insert(rel);
            }
            if is_dir {
                capture.dirs.push((live_path, stored));
            } else {
                let neighbor = stored_neighbor(
                    &live_path,
                    &canonical_live,
                    &stored,
                    &capture.root,
                    stored_rel,
                );
                let form = match neighbor {
                    Some(path) => StoredForm::Link(path, file::SavedLink::read(&live_path)?),
                    None => StoredForm::Same,
                };
                capture.files.push(CapturedFile {
                    live: live_path,
                    stored,
                    form,
                });
            }
        }
        if !applies {
            return Ok(None);
        }
        if let Some((live, stored)) = behind_link {
            bail!(
                "{} is a directory, but its source {} is a symlink to one; change what the symlink leads to instead",
                live.display_user(),
                stored.display_user()
            );
        }
        for (index, link) in source_links {
            let file = &mut capture.files[index];
            if link
                .through
                .iter()
                .any(|path| path.ancestors().any(|dir| replaced.contains(dir)))
            {
                file.form = StoredForm::Contents(match link.dest.strip_prefix(&canonical_root) {
                    Ok(rel) => rel.to_path_buf(),
                    Err(_) => link.dest,
                });
            } else if std::fs::read_link(&file.live)?.is_relative() {
                file.form = StoredForm::Link(link.first, file::SavedLink::read(&file.live)?);
            }
        }
        if mode != FileMode::SymlinkEach {
            let excluded = match selected {
                Some(selected) => selected.excluded_in_source()?,
                None => vec![],
            };
            capture.stale = stale_paths(&capture.root, &names, &reached, |rel| {
                excluded.iter().any(|path| rel.starts_with(path))
            })?;
        }
        Ok(Some(capture))
    }

    /// Whether the source already matches the live directory.
    pub(super) fn is_empty(&self) -> bool {
        self.stale.is_empty() && self.dirs.is_empty() && self.files.is_empty()
    }

    /// Whether this capture reads the contents of `path`, or of a directory that
    /// holds it, through a link that leads out of the source.
    pub(super) fn copies_from(&self, path: &Path) -> bool {
        let canonical = dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        self.files.iter().any(
            |file| matches!(&file.form, StoredForm::Contents(from) if canonical.starts_with(from)),
        )
    }

    /// `stored` without a symlink on the way to it.
    fn physical(&self, stored: &Path) -> PathBuf {
        match stored.strip_prefix(&self.root) {
            Ok(rel) => self.canonical_root.join(rel),
            Err(_) => stored.to_path_buf(),
        }
    }

    /// Move what is captured into the source. `backup` is a copy of the source
    /// from before the capture.
    pub(super) fn move_live(&self, backup: &Path, moved: &mut Vec<MovedTarget>) -> Result<()> {
        self.store(self.files.iter().collect(), |file| {
            if matches!(file.form, StoredForm::Same) {
                return move_target(&file.live, &file.stored, moved);
            }
            moved.push(stage_target(&file.live, &file.stored)?);
            file.write_form(backup)
        })
    }

    /// Copy what is captured into the source, leaving the live directory as it
    /// is. `backup` is a copy of the source from before the capture.
    pub(super) fn copy_live(&self, backup: &Path) -> Result<()> {
        let is_link = |file: &CapturedFile| file::is_symlink_or_junction(&file.live);
        // not a socket or a pipe
        let files = self
            .files
            .iter()
            .filter(|file| is_link(file) || file.live.is_file())
            .collect();
        self.store(files, |file| {
            if !matches!(file.form, StoredForm::Same) {
                file.write_form(backup)
            } else if is_link(file) {
                file::SavedLink::read(&file.live)?.write(&file.stored)
            } else {
                system::files::copy_path(&file.live, &file.stored)
            }
        })
    }

    /// Write `files` and the directories to the source. The filesystem there can
    /// take two live names for one, by rules of its own: it ignores case, or how
    /// a letter is composed. So everything that is replaced goes first. What is
    /// at a path after that was put there under another name.
    fn store(
        &self,
        files: Vec<&CapturedFile>,
        mut store_file: impl FnMut(&CapturedFile) -> Result<()>,
    ) -> Result<()> {
        let refuse = |stored: &Path| -> Result<()> {
            bail!(
                "another name in the same directory is the same file as {} to the filesystem of the source; rename one of them",
                stored.display_user()
            )
        };
        let kept: Vec<_> = self.kept.iter().filter(|path| occupied(path)).collect();
        let dirs = self.dirs.iter().map(|(_, stored)| stored);
        for path in self
            .stale
            .iter()
            .chain(dirs)
            .chain(files.iter().map(|file| &file.stored))
        {
            remove_path(path)?;
        }
        if let Some(path) = kept.into_iter().find(|path| !occupied(path)) {
            return refuse(path);
        }
        for (_, stored) in &self.dirs {
            if occupied(stored) {
                return refuse(stored);
            }
            file::create_dir_all(stored)?;
        }
        for file in files {
            if occupied(&file.stored) {
                return refuse(&file.stored);
            }
            store_file(file)?;
        }
        self.retype_links()?;
        // last, so that a read-only directory can be filled first
        for (live, stored) in self.dirs.iter().rev() {
            std::fs::set_permissions(stored, std::fs::metadata(live)?.permissions())?;
        }
        Ok(())
    }

    /// Windows links are typed, and one that was written before the directory it
    /// leads to is of the wrong type. Fixing it can let another one resolve.
    fn retype_links(&self) -> Result<()> {
        let links: Vec<_> = self
            .files
            .iter()
            .filter(|file| matches!(file.form, StoredForm::Link(..)))
            .map(|file| &file.stored)
            .collect();
        for _ in &links {
            let wrong: Vec<_> = links
                .iter()
                .filter(|link| file::symlink_needs_retype(link))
                .collect();
            if wrong.is_empty() {
                break;
            }
            for link in wrong {
                file::retype_symlink(link)?;
            }
        }
        Ok(())
    }
}

/// Whether something is at `path`, also a link that leads nowhere.
fn occupied(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// What two spellings of one path have in common, as on a filesystem that
/// ignores case.
#[cfg(unix)]
type EntryId = (u64, u64);
#[cfg(windows)]
type EntryId = u64;

/// The identity of what is at `path`, not of what a link there leads to.
#[cfg(unix)]
fn entry_id(path: &Path) -> Option<EntryId> {
    use std::os::unix::fs::MetadataExt;

    let meta = std::fs::symlink_metadata(path).ok()?;
    Some((meta.dev(), meta.ino()))
}

/// The identity of what is at `path`, not of what a link there leads to.
#[cfg(windows)]
fn entry_id(path: &Path) -> Option<EntryId> {
    use std::hash::{DefaultHasher, Hash, Hasher};
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    };

    let file = std::fs::OpenOptions::new()
        // enough to read attributes, also of a file that is in use
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .ok()?;
    // the handle hashes as its volume and file index
    let mut hasher = DefaultHasher::new();
    same_file::Handle::from_file(file).ok()?.hash(&mut hasher);
    Some(hasher.finish())
}

/// The source paths that one `add` has captured so far, each with the live path
/// it holds. Entries can share a source, and a later one must not replace what
/// an earlier one put there: it can be the only copy.
#[derive(Default)]
pub(super) struct Captured {
    live: HashMap<PathBuf, PathBuf>,
    /// the key in `live` of each entry
    ids: HashMap<EntryId, PathBuf>,
}

impl Captured {
    /// Fail when capturing `live` replaces or removes an earlier capture. It
    /// goes into `source` as a whole when there is no `capture`, and is taken
    /// out of its place when it `moves`.
    pub(super) fn check(
        &self,
        live: &Path,
        source: &Path,
        capture: Option<&DirCapture>,
        moves: bool,
    ) -> Result<()> {
        if self.live.is_empty() {
            return Ok(());
        }
        let replaced: Vec<(Option<&Path>, PathBuf)> = match capture {
            None => whole_paths(source)
                .into_iter()
                .map(|path| (Some(live), path))
                .collect(),
            Some(capture) => {
                let files = capture.files.iter().map(|file| (&file.live, &file.stored));
                let dirs = capture.dirs.iter().map(|(live, stored)| (live, stored));
                files
                    .chain(dirs)
                    .map(|(live, stored)| (Some(live.as_path()), capture.physical(stored)))
                    .chain(
                        capture
                            .stale
                            .iter()
                            .map(|path| (None, capture.physical(path))),
                    )
                    .collect()
            }
        };
        for (from, stored) in replaced {
            if let Some(first) = self.other(from, &stored)
                && (moves || !from.is_some_and(|from| identical_files(from, &stored)))
            {
                bail!(
                    "{} and {} share the source {}; add them one at a time",
                    first.display_user(),
                    from.unwrap_or(live).display_user(),
                    stored.display_user()
                );
            }
        }
        Ok(())
    }

    /// Whether an earlier capture is in the directory `source`.
    pub(super) fn is_in(&self, source: &Path) -> bool {
        dunce::canonicalize(source)
            .is_ok_and(|dir| self.live.keys().any(|path| path.starts_with(&dir)))
    }

    /// The live path other than `live` whose capture is at, in or above `stored`.
    fn other(&self, live: Option<&Path>, stored: &Path) -> Option<PathBuf> {
        // nothing is there to replace
        let meta = std::fs::symlink_metadata(stored).ok()?;
        for path in stored.ancestors() {
            if let Some(first) = self.at(path) {
                // `components` drops the slash that joining an empty path leaves
                let held: PathBuf = first
                    .join(stored.strip_prefix(path).ok()?)
                    .components()
                    .collect();
                if live != Some(held.as_path()) {
                    return Some(held);
                }
            }
        }
        if !meta.is_dir() {
            return None;
        }
        let id = entry_id(stored);
        self.live
            .iter()
            .find(|(path, first)| {
                path.ancestors()
                    .skip(1)
                    .find(|dir| *dir == stored || entry_id(dir) == id)
                    .and_then(|dir| path.strip_prefix(dir).ok())
                    .is_some_and(|rel| {
                        // `live` can hold the same path, which then goes along
                        !(live.is_some_and(|live| live.join(rel) == **first)
                            && std::fs::symlink_metadata(first).is_ok())
                    })
            })
            .map(|(_, first)| first.clone())
    }

    /// The live path whose capture is at `stored`, however that is spelled.
    fn at(&self, stored: &Path) -> Option<&PathBuf> {
        self.live
            .get(stored)
            .or_else(|| self.live.get(self.ids.get(&entry_id(stored)?)?))
    }

    /// Remember what capturing `live` put into the source.
    pub(super) fn record(&mut self, live: &Path, source: &Path, capture: Option<&DirCapture>) {
        let captured: Vec<_> = match capture {
            None => whole_paths(source)
                .into_iter()
                .map(|path| (path, live.to_path_buf()))
                .collect(),
            Some(capture) => capture
                .files
                .iter()
                .map(|file| (capture.physical(&file.stored), file.live.clone()))
                .collect(),
        };
        for (stored, live) in captured {
            if let Some(id) = entry_id(&stored) {
                self.ids.insert(id, stored.clone());
            }
            self.live.insert(stored, live);
        }
    }
}

/// Whether two regular files have the same contents and permissions.
fn identical_files(a: &Path, b: &Path) -> bool {
    let read = |path: &Path| {
        let meta = std::fs::symlink_metadata(path).ok()?;
        meta.is_file()
            .then(|| Some((meta.permissions(), std::fs::read(path).ok()?)))
            .flatten()
    };
    read(a).is_some_and(|file| read(b) == Some(file))
}

/// The paths a capture of a whole `source` is known by: its own, and where it
/// leads when it is a symlink.
fn whole_paths(source: &Path) -> HashSet<PathBuf> {
    [physical_entry(source)]
        .into_iter()
        .chain(dunce::canonicalize(source).ok())
        .collect()
}

/// `path` with the directory it is in resolved, but not `path` itself.
fn physical_entry(path: &Path) -> PathBuf {
    path.parent()
        .and_then(|dir| dunce::canonicalize(dir).ok())
        .zip(path.file_name())
        .map_or_else(|| path.to_path_buf(), |(dir, name)| dir.join(name))
}

impl CapturedFile {
    /// Write a form that is not the live path itself.
    fn write_form(&self, backup: &Path) -> Result<()> {
        match &self.form {
            StoredForm::Same => Ok(()),
            StoredForm::Link(path, live) => live
                .with_text(system::files::relative_link_path(path, &self.stored))
                .write(&self.stored),
            // `join` keeps an absolute path as it is
            StoredForm::Contents(path) => {
                system::files::copy_path(&backup.join(path), &self.stored)
            }
        }
    }
}

/// `rel` as the directories in `root` list it. A filesystem that ignores case
/// also finds it by other names. There is more than one answer when hard links
/// to the same file leave open which of them it is.
fn listed_spellings(root: &Path, rel: &Path) -> Vec<PathBuf> {
    let mut spelled = vec![PathBuf::new()];
    for name in rel {
        spelled = spelled
            .into_iter()
            .flat_map(|parent| {
                let dir = root.join(&parent);
                let names = listed_names(&dir, name).unwrap_or_default();
                if names.is_empty() {
                    vec![parent.join(name)]
                } else {
                    names.iter().map(|listed| parent.join(listed)).collect()
                }
            })
            .collect();
    }
    spelled
}

/// The names under which `dir` lists what it finds as `name`, if anything.
fn listed_names(dir: &Path, name: &OsStr) -> Option<Vec<OsString>> {
    let id = entry_id(&dir.join(name))?;
    let names: Vec<_> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|entry| Some(entry.ok()?.file_name()))
        .collect();
    if names.iter().any(|listed| listed == name) {
        return None;
    }
    let same = names
        .into_iter()
        .filter(|listed| entry_id(&dir.join(listed)) == Some(id))
        .collect();
    Some(closest_names(name, same))
}

/// The one of `names` that differs from `name` in case only. Other rules that a
/// filesystem has for names are not known here, so without one it can be any.
fn closest_names(name: &OsStr, names: Vec<OsString>) -> Vec<OsString> {
    let lower = |name: &OsStr| name.to_string_lossy().to_lowercase();
    match names.iter().find(|listed| lower(listed) == lower(name)) {
        Some(listed) => vec![listed.clone()],
        None => names,
    }
}

/// The outermost paths in the source `root` that the live directory no longer
/// has: neither one of its `names`, nor `reached` by a link in it.
fn stale_paths(
    root: &Path,
    names: &HashSet<PathBuf>,
    reached: &[PathBuf],
    excluded: impl Fn(&Path) -> bool,
) -> Result<Vec<PathBuf>> {
    // directories that hold an excluded path, which has to stay
    let mut holds_excluded = HashSet::new();
    let mut listed = HashSet::new();
    for entry in WalkDir::new(root).min_depth(1) {
        let entry = entry?;
        let rel = entry.path().strip_prefix(root)?;
        if excluded(rel) {
            holds_excluded.extend(rel.ancestors().skip(1).map(Path::to_path_buf));
        }
        listed.insert(rel.to_path_buf());
    }
    let spelled = |path: &PathBuf| {
        if listed.contains(path) {
            vec![path.clone()]
        } else {
            listed_spellings(root, path)
        }
    };
    let names: HashSet<_> = names.iter().flat_map(spelled).collect();
    let reached: Vec<_> = reached.iter().flat_map(spelled).collect();
    let mut stale = vec![];
    let mut walk = WalkDir::new(root).min_depth(1).into_iter();
    while let Some(entry) = walk.next() {
        let entry = entry?;
        let rel = entry.path().strip_prefix(root)?;
        let kept = excluded(rel) || reached.iter().any(|path| rel.starts_with(path));
        if !kept && (names.contains(rel) || reached.iter().any(|path| path.starts_with(rel))) {
            continue;
        }
        if !kept {
            // the paths beside the excluded one are still stale
            if holds_excluded.contains(rel) {
                continue;
            }
            stale.push(entry.path().to_path_buf());
        }
        if entry.file_type().is_dir() {
            walk.skip_current_dir();
        }
    }
    Ok(stale)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_captured_file_is_found_by_another_spelling() -> Result<()> {
        let root = tempfile::tempdir()?;
        let source = root.path().join("source");
        let [one, two] = ["one", "two"].map(|name| root.path().join(name));
        file::create_dir_all(&source)?;
        file::write(source.join("x.conf"), "first")?;
        file::write(source.join("other.conf"), "other")?;
        let mut captured = Captured::default();
        captured.record(&one.join("x.conf"), &source.join("x.conf"), None);

        // a second name of the file, where the filesystem does not ignore case
        if !source.join("X.conf").exists() {
            std::fs::hard_link(source.join("x.conf"), source.join("X.conf"))?;
        }
        let check = |name: &str| captured.check(&two.join(name), &source.join(name), None, true);
        assert!(check("x.conf").is_err());
        assert!(check("X.conf").is_err());
        assert!(check("other.conf").is_ok());
        assert!(check("missing.conf").is_ok());
        // the whole directory would go with it
        assert!(captured.check(&two, &source, None, true).is_err());
        Ok(())
    }

    #[test]
    fn two_live_names_cannot_take_one_source_path() -> Result<()> {
        let root = tempfile::tempdir()?;
        let source = root.path().join("source");
        file::create_dir_all(&source)?;
        file::write(source.join("x.conf"), "old")?;
        // a second name of every file, where the filesystem does not ignore case
        let other = if source.join("X.conf").exists() {
            "X.conf"
        } else {
            file::make_symlink(&source, &source.join("again"))?;
            "again/x.conf"
        };
        let capture = |names: &[&str], kept: &[&str]| DirCapture {
            root: source.clone(),
            canonical_root: source.clone(),
            linked: vec![],
            kept: kept.iter().map(|name| source.join(name)).collect(),
            stale: vec![],
            dirs: vec![],
            files: names
                .iter()
                .map(|name| CapturedFile {
                    live: root.path().join("live").join(name),
                    stored: source.join(name),
                    form: StoredForm::Same,
                })
                .collect(),
        };
        let store = |capture: &DirCapture| {
            capture.store(capture.files.iter().collect(), |captured| {
                assert!(!occupied(&captured.stored));
                file::write(&captured.stored, captured.live.to_string_lossy().as_ref())
            })
        };
        assert!(store(&capture(&["x.conf", other], &[])).is_err());
        // the first one is still there to roll back
        assert!(file::read_to_string(source.join("x.conf"))?.ends_with("x.conf"));
        // a file that a live link keeps in the source
        assert!(store(&capture(&[other], &["x.conf"])).is_err());

        // hard links are files of their own
        file::write(source.join("x.conf"), "old")?;
        std::fs::hard_link(source.join("x.conf"), source.join("y.conf"))?;
        store(&capture(&["y.conf"], &["x.conf"]))?;
        store(&capture(&["x.conf", "y.conf"], &[]))?;
        assert!(file::read_to_string(source.join("x.conf"))?.ends_with("x.conf"));
        assert!(file::read_to_string(source.join("y.conf"))?.ends_with("y.conf"));
        Ok(())
    }

    #[test]
    fn a_source_path_in_another_spelling_is_not_stale() -> Result<()> {
        let root = tempfile::tempdir()?;
        let root = root.path();
        file::create_dir_all(root.join("Dir"))?;
        for name in ["x.conf", "gone.conf", "Dir/kept", "Dir/gone"] {
            file::write(root.join(name), "")?;
        }
        std::fs::hard_link(root.join("x.conf"), root.join("a.conf"))?;
        let stale = |names: &[&str], reached: &[&str]| -> Result<Vec<PathBuf>> {
            let names = names.iter().map(PathBuf::from).collect();
            let reached: Vec<_> = reached.iter().map(PathBuf::from).collect();
            let mut stale = stale_paths(root, &names, &reached, |_| false)?;
            stale.sort();
            Ok(stale)
        };
        let gone = ["Dir/gone", "a.conf", "gone.conf"].map(|name| root.join(name));
        assert_eq!(stale(&["x.conf", "Dir", "Dir/kept"], &[])?, gone);
        // only where the filesystem ignores case
        if root.join("X.CONF").exists() {
            assert_eq!(stale(&["X.conf", "dir", "dir/Kept"], &[])?, gone);
            assert_eq!(stale(&["dir"], &["X.conf", "dir/Kept"])?, gone);
        }
        Ok(())
    }

    #[test]
    fn a_name_that_can_be_several_hard_links_is_all_of_them() -> Result<()> {
        let names = |names: &[&str]| names.iter().map(OsString::from).collect::<Vec<_>>();
        let closest = |name: &str, listed: &[&str]| closest_names(OsStr::new(name), names(listed));
        assert_eq!(closest("X.conf", &["a.conf", "x.conf"]), names(&["x.conf"]));
        let both = ["a.conf", "\u{df}.conf"];
        assert_eq!(closest("SS.conf", &both), names(&both));

        // only where the filesystem takes the two names for one
        let root = tempfile::tempdir()?;
        let root = root.path();
        file::write(root.join(both[1]), "")?;
        std::fs::hard_link(root.join(both[1]), root.join(both[0]))?;
        file::write(root.join("gone.conf"), "")?;
        if root.join("SS.conf").exists() {
            let names = [PathBuf::from("SS.conf")].into_iter().collect();
            let stale = stale_paths(root, &names, &[], |_| false)?;
            assert_eq!(stale, [root.join("gone.conf")]);
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_moved_link_can_go_up_past_the_root_directory() -> Result<()> {
        let root = tempfile::tempdir()?;
        let root = dunce::canonicalize(root.path())?;
        let (live, source) = (root.join("live"), root.join("source"));
        file::create_dir_all(live.join("one/two/three"))?;
        file::create_dir_all(&source)?;
        file::write(source.join("a.conf"), "")?;
        let depth = live.components().count() - 1;
        let down = source.join("a.conf").strip_prefix("/")?.to_path_buf();
        let moved = |up: usize| -> Result<Option<PathBuf>> {
            let text = PathBuf::from("../".repeat(up)).join(&down);
            // the text works in the live directory only when it goes up enough
            let link = live.join("one/two/three/a.conf");
            file::make_symlink(&text, &link)?;
            Ok(moved_link_target(&link, &live, &source, &source))
        };
        assert_eq!(moved(depth)?, Some(source.join("a.conf")));
        assert_eq!(moved(depth + 1)?, Some(source.join("a.conf")));
        assert_eq!(moved(depth - 1)?, None);
        Ok(())
    }
}
