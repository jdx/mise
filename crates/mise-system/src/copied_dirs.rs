//! What each `[dotfiles]` entry that copies a directory put at its target.
//!
//! A directory copy shares its target with files mise does not manage, and a copy whose source was
//! deleted looks like any of them. This record tells them apart, so `mise dot apply --prune` can
//! remove it. Files of a dotfile group are in the record of the group instead.
//!
//! A path is recorded once an apply left it holding what its source holds, with a digest of that,
//! and only this proves that it is mise's. So a copy made before the record existed, or by an apply
//! that was killed, stays until an apply records it, and its source has to be there for that. A
//! path stays recorded after its source is gone, and after it was edited, which prune reports.
//!
//! The same target in another config file is another entry with its own record: two projects can
//! copy into one directory, and pruning in one must not take the copies of the other.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use jdx_err::{Result, bail};
use mise_config::dotfiles::DotfilesTomlConfig;
use mise_util::hash::{file_hash_sha256, hash_to_str};
use mise_util::lock_file::LockFile;
use mise_util::path::PathExt;
use mise_util::{dirs, file};
use serde::{Deserialize, Serialize};

use crate::dotfile_groups::{self, Claimed, RecordedPath, Removal, RemoveOpts, is_gone};
use crate::edits::EditRequest;
use crate::files::{self, FileMode, FileRequest};
use crate::host::BootstrapConfig;
use crate::merge_records::config_identity;

const VERSION: u8 = 1;

/// New fields must default, so a record written by an older mise still loads; bump the version only
/// for an incompatible change.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CopiedDir {
    version: u8,
    target: PathBuf,
    /// the config file that declared the entry, see [`config_identity`]
    config: PathBuf,
    pub paths: Vec<RecordedPath>,
}

fn records_dir() -> PathBuf {
    dirs::STATE.join("dotfiles").join("copies")
}

fn record_path(target: &Path, config: &Path) -> PathBuf {
    records_dir().join(format!("{}.toml", hash_to_str(&(target, config))))
}

/// Held while a record is read, changed and written, so that two mise processes do not each
/// overwrite what the other recorded.
fn lock() -> Result<fslock::LockFile> {
    LockFile::at(&records_dir().join("lock")).lock()
}

/// The record at `path`, or an error when it is there and cannot be used.
fn read(path: &Path) -> Result<Option<CopiedDir>> {
    if std::fs::symlink_metadata(path).is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound)
    {
        return Ok(None);
    }
    let record: CopiedDir = toml::from_str(&file::read_to_string(path)?)?;
    if record.version != VERSION {
        bail!("it is of another version of mise");
    }
    if record.path() != path {
        bail!("it is not the record of {}", record.target.display_user());
    }
    Ok(Some(record))
}

fn warn_unusable(path: &Path, err: &jdx_err::Report) {
    warn!(
        "files: ignoring the record of copied files {}: {err}",
        path.display_user()
    );
}

fn load_all() -> Vec<CopiedDir> {
    let Ok(entries) = std::fs::read_dir(records_dir()) else {
        return vec![];
    };
    let mut records = entries
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "toml"))
        .filter_map(|path| match read(&path) {
            Ok(record) => record,
            Err(err) => {
                warn_unusable(&path, &err);
                None
            }
        })
        .collect::<Vec<_>>();
    records.sort_by(|a, b| a.target.cmp(&b.target));
    records
}

fn save(record: &CopiedDir) -> Result<()> {
    let path = record.path();
    if record.paths.is_empty() {
        if path.exists() {
            file::remove_file(&path)?;
        }
        return Ok(());
    }
    file::write_atomic(&path, toml::to_string_pretty(record)?)
}

fn is_copied_dir(req: &FileRequest) -> bool {
    req.group.is_none() && req.mode == FileMode::Copy && req.source.is_dir()
}

/// What mise last wrote for `req`, if it copies a directory and has a record.
pub(crate) fn recorded(req: &FileRequest) -> Option<Vec<RecordedPath>> {
    if !is_copied_dir(req) {
        return None;
    }
    let path = record_path(&req.target, &config_identity(&req.origin.config));
    match read(&path) {
        Ok(record) => record.map(|record| record.paths),
        Err(err) => {
            warn_unusable(&path, &err);
            None
        }
    }
}

/// Record what `req` has at its target after an apply, if it copies a directory.
pub(crate) fn record_applied(req: &FileRequest) {
    record(req, |_| true);
}

/// After `req` failed partway, record those of its files that it did write.
pub(crate) fn record_written(req: &FileRequest, written: &[PathBuf]) {
    record(req, |path| written.contains(&path.target));
}

/// Without its record a copy stays when its source goes, which only warrants a warning.
fn record(req: &FileRequest, picked: impl Fn(&RecordedPath) -> bool) {
    if !is_copied_dir(req) {
        return;
    }
    if let Err(err) = try_record(req, picked) {
        warn!(
            "files: failed to record the files copied to {}, so `--prune` may leave some there: {err}",
            req.target.display_user()
        );
    }
}

fn try_record(req: &FileRequest, picked: impl Fn(&RecordedPath) -> bool) -> Result<()> {
    let sources = files::directory_source_files(req)?
        .into_iter()
        .map(|(source, target)| (target, source))
        .collect::<HashMap<_, _>>();
    let mut paths = dotfile_groups::deployed_paths(req);
    paths.retain(|path| {
        picked(path)
            // the record is TOML, which holds only UTF-8 paths
            && path.target.to_str().is_some()
            && path.link_text.as_ref().is_none_or(|text| text.to_str().is_some())
            && path.safe_to_remove()
            // an edit made since the apply compared or wrote the file is not mise's
            && path.digest.as_ref().is_none_or(|digest| {
                sources
                    .get(&path.target)
                    .and_then(|source| file_hash_sha256(source, None).ok())
                    .is_some_and(|source| source == *digest)
            })
    });
    let mut record = CopiedDir {
        version: VERSION,
        target: req.target.clone(),
        config: config_identity(&req.origin.config),
        paths,
    };
    if record.paths.is_empty() && !record.path().exists() {
        return Ok(());
    }
    let _lock = lock()?;
    // a file that another entry had copied no longer holds what that one wrote
    for mut other in load_all() {
        let known = other.paths.len();
        other.paths.retain(|path| {
            other.config == record.config && other.target == record.target
                || !record
                    .paths
                    .iter()
                    .any(|new| new.target == path.target && !new.holds_the_same(path))
        });
        if other.paths.len() != known {
            save(&other)?;
        }
    }
    let old = read(&record.path())?;
    if let Some(old) = &old {
        // what the entry does not deploy now stays recorded while it is there, so prune finds it
        let kept = old.paths.iter().filter(|path| {
            !record.paths.iter().any(|new| new.is_same_file(path))
                && path.is_file_or_link()
                && path.safe_to_remove()
        });
        let kept = kept.cloned().collect::<Vec<_>>();
        record.paths.extend(kept);
    }
    record.paths.sort_by(|a, b| a.target.cmp(&b.target));
    if old.as_ref() == Some(&record) {
        return Ok(());
    }
    save(&record)
}

/// What a file that is gone is recognized by: its path without links on the way, as far as it
/// exists, and without letter case, as nothing tells any more whether the file system ignored it.
fn gone_key(path: &Path) -> PathBuf {
    let resolved = path
        .ancestors()
        .find_map(|dir| Some(dir.canonicalize().ok()?.join(path.strip_prefix(dir).ok()?)));
    let resolved = resolved.as_deref().unwrap_or(path);
    PathBuf::from(resolved.to_string_lossy().to_lowercase())
}

/// Forget the copied files at or beneath the `unapplied` targets that are gone, whichever entry
/// copied them and through which links: one made there later is the user's, even with the same
/// content. A file that is missing elsewhere stays recorded, since its disk may only be unmounted.
pub(crate) fn forget_gone<'a>(unapplied: impl IntoIterator<Item = &'a Path>) {
    if !records_dir().exists() {
        return;
    }
    let forget = || -> Result<()> {
        let unapplied = unapplied.into_iter().map(gone_key).collect::<HashSet<_>>();
        let _lock = lock()?;
        for mut record in load_all() {
            let known = record.paths.len();
            record.paths.retain(|path| {
                !is_gone(&path.target)
                    || !gone_key(&path.target)
                        .ancestors()
                        .any(|path| unapplied.contains(path))
            });
            if record.paths.len() != known {
                save(&record)?;
            }
        }
        Ok(())
    };
    if let Err(err) = forget() {
        warn!("files: failed to update the records of copied files: {err}");
    }
}

/// The copies that no active entry deploys now: those whose source was deleted, renamed or
/// excluded, and all of an entry that was removed from its config file. Each returned record holds
/// only those paths, some of which may have changed since mise wrote them.
///
/// Nothing is returned for an entry when it is not certain what it deploys: its source is missing
/// or empty, as an unmounted disk looks, or the config file that declared it is not loaded, as one
/// of another project.
pub fn orphaned(
    config: &dyn BootstrapConfig,
    active: &[FileRequest],
    edits: &[EditRequest],
) -> Orphans {
    find(config, active, edits, |reason| warn!("files: {reason}"))
}

/// What [`orphaned`] found.
pub struct Orphans {
    pub copies: Vec<CopiedDir>,
    /// every record that there was, by its path, with each target it held
    recorded: HashSet<(PathBuf, PathBuf)>,
}

impl Orphans {
    /// What records other than the one at `file` hold only since `before`: another mise process
    /// copied these files.
    fn copied_since(&self, before: &Self, file: &Path) -> Claimed {
        let new = self.recorded.difference(&before.recorded);
        let new = new.filter(|(other, _)| other != file);
        Claimed::new(new.map(|(_, target)| target.clone()).collect())
    }
}

fn find(
    config: &dyn BootstrapConfig,
    active: &[FileRequest],
    edits: &[EditRequest],
    explain: impl Fn(String),
) -> Orphans {
    let mut records = load_all();
    let recorded = records
        .iter()
        .flat_map(|record| {
            let file = record.path();
            let targets = record.paths.iter().map(|path| path.target.clone());
            targets.map(move |target| (file.clone(), target))
        })
        .collect();
    if records.is_empty() {
        return Orphans {
            copies: records,
            recorded,
        };
    }
    let claimed = dotfile_groups::claimed_paths(active).with_edits(edits);
    let loaded = config
        .bootstrap_config_maps()
        .into_iter()
        .flatten()
        .map(|(path, config_file)| (config_identity(&path), config_file.dotfiles_config()))
        .collect::<Vec<_>>();
    // what an entry of a config file that is not loaded copied too may still be wanted there
    let elsewhere = records
        .iter()
        .filter(|record| !loaded.iter().any(|(path, _)| *path == record.config))
        .flat_map(|record| &record.paths)
        .map(|path| path.target.clone())
        .collect::<HashSet<_>>();
    let elsewhere = Claimed::new(elsewhere);
    records.retain_mut(|record| {
        let root = record.target.clone();
        record.paths.retain(|path| {
            path.root == root
                && is_beneath(&path.target, &root)
                && path.is_file_or_link()
                && !elsewhere.has(path)
                && !claimed.has(path)
        });
        if record.paths.is_empty() {
            return false;
        }
        match certainty(&loaded, record, active) {
            Certainty::Certain => true,
            Certainty::Inactive => false,
            Certainty::Unknown(reason) => {
                explain(format!(
                    "not pruning {}: {reason}",
                    record.target.display_user()
                ));
                false
            }
        }
    });
    Orphans {
        copies: records,
        recorded,
    }
}

/// Whether mise knows that the paths of a record are not deployed any more.
enum Certainty {
    /// they are not
    Certain,
    /// the entry does not copy a directory here now, which is no reason to say anything
    Inactive,
    Unknown(String),
}

fn certainty(
    loaded: &[(PathBuf, Option<DotfilesTomlConfig>)],
    record: &CopiedDir,
    active: &[FileRequest],
) -> Certainty {
    if !loaded.iter().any(|(path, _)| *path == record.config) {
        return Certainty::Inactive;
    }
    // the entry that applies at the target now, and whether it is the one that was recorded
    let mut copies = false;
    let mut ours = false;
    for req in active {
        if matches!(
            req.mode,
            FileMode::Track | FileMode::Permissions | FileMode::Absent
        ) {
            continue;
        }
        let same = req.group.is_none() && req.target == record.target;
        let overlaps =
            req.target.starts_with(&record.target) || record.target.starts_with(&req.target);
        if !same && !overlaps {
            continue;
        }
        let walks = matches!(req.mode, FileMode::Copy | FileMode::SymlinkEach);
        if !walks {
            if same {
                return Certainty::Inactive;
            }
            continue;
        }
        if !req.source.exists() {
            return Certainty::Unknown(format!(
                "the source {} does not exist",
                req.source.display_user()
            ));
        }
        if !req.source.is_dir() {
            if same {
                return Certainty::Inactive;
            }
            continue;
        }
        match files::directory_source_files(req) {
            Err(err) => {
                return Certainty::Unknown(format!(
                    "cannot list the source {}: {err}",
                    req.source.display_user()
                ));
            }
            Ok(sources) if same && sources.is_empty() => {
                return Certainty::Unknown(format!(
                    "the source {} has no files to copy; if that is intended, remove the entry to prune its copies",
                    req.source.display_user()
                ));
            }
            Ok(_) => {}
        }
        copies |= same;
        ours |= same && config_identity(&req.origin.config) == record.config;
    }
    if ours {
        return Certainty::Certain;
    }
    // the entry was removed from its config file, or only does not apply here
    let may_apply = loaded.iter().any(|(path, dotfiles)| {
        // another file's entry that does apply was checked above
        (!copies || *path == record.config)
            && dotfiles
                .as_ref()
                .is_some_and(|dotfiles| may_declare(dotfiles, &record.target))
    });
    if may_apply {
        return Certainty::Inactive;
    }
    if dotfile_groups::any_unexpanded() {
        return Certainty::Unknown(
            "a dotfile group that could not be read may deploy its files now".to_string(),
        );
    }
    Certainty::Certain
}

/// Whether an entry of `dotfiles` is, or could be, the one for `target`: it may be invalid,
/// disabled, or for another machine, and then nothing says that its copies are retired.
fn may_declare(dotfiles: &DotfilesTomlConfig, target: &Path) -> bool {
    let names = |raw: &str| {
        let path = files::resolve_target_arg(raw);
        path == target
            || glob::Pattern::new(&path.to_string_lossy())
                .is_ok_and(|pattern| pattern.matches_path(target))
    };
    dotfiles.0.iter().any(|(key, value)| {
        names(key)
            || value
                .get("variants")
                .and_then(|variants| variants.as_array())
                .into_iter()
                .flatten()
                .filter_map(|variant| variant.get("target")?.as_str())
                // the path a template gives is not known here
                .any(|raw| raw.contains("{{") || raw.contains("{%") || names(raw))
    })
}

/// Whether `path` lies beneath `root` as written, without a `..` that would lead out again.
fn is_beneath(path: &Path, root: &Path) -> bool {
    path != root
        && path.starts_with(root)
        && !path
            .components()
            .any(|component| component == Component::ParentDir)
}

impl CopiedDir {
    fn path(&self) -> PathBuf {
        record_path(&self.target, &self.config)
    }

    /// The paths that [`remove()`] would remove now.
    pub fn removable<'a>(
        &'a self,
        opts: &'a RemoveOpts,
    ) -> impl Iterator<Item = &'a RecordedPath> + 'a {
        self.paths.iter().filter(|path| path.is_removable(opts))
    }
}

/// Remove the copies in `asked`, which [`orphaned`] returned, that still hold what mise wrote, or
/// any with `force`, and the directories mise made that this empties. Others stay, with a warning,
/// and stay recorded. Returns the removed paths.
///
/// What is orphaned is worked out again, since the user may have taken a while to agree: a source
/// can be back by then, or another entry can have copied the file.
pub fn remove(
    config: &dyn BootstrapConfig,
    active: &[FileRequest],
    edits: &[EditRequest],
    asked: &Orphans,
    opts: &RemoveOpts,
    written: &mut Vec<PathBuf>,
) -> Result<()> {
    if opts.dry_run {
        for record in &asked.copies {
            let removal = dotfile_groups::remove_paths(&record.paths, None, opts);
            if let Some(err) = removal.failed {
                return Err(err);
            }
        }
        return Ok(());
    }
    if asked.copies.is_empty() {
        return Ok(());
    }
    let _lock = lock()?;
    // it said before why it leaves something out
    let mut now = find(config, active, edits, |_| {});
    for mut orphan in std::mem::take(&mut now.copies) {
        let file = orphan.path();
        let copied_since = now.copied_since(asked, &file);
        orphan.paths.retain(|path| {
            !copied_since.has(path)
                && asked
                    .copies
                    .iter()
                    .any(|record| record.path() == file && record.paths.contains(path))
        });
        let Removal {
            removed, failed, ..
        } = dotfile_groups::remove_paths(&orphan.paths, None, opts);
        // also when the record cannot be updated
        written.extend(removed.iter().cloned());
        if let Some(mut stored) = read(&file)? {
            stored
                .paths
                .retain(|path| !removed.contains(&path.target) && !is_gone(&path.target));
            save(&stored)?;
        }
        if let Some(err) = failed {
            return Err(err);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_entry_that_may_deploy_to_the_target_is_still_declared() {
        let declares = |entry: &str| {
            let dotfiles: DotfilesTomlConfig = toml::from_str(entry).unwrap();
            may_declare(&dotfiles, Path::new("/home/me/out"))
        };
        assert!(declares(r#""/home/me/out" = "tree""#));
        assert!(declares(r#""/home/me/./x/../out" = { mode = "typo" }"#));
        assert!(declares(r#""/home/me/o*" = "trees/o*""#));
        assert!(declares(
            r#"name = { source = "x", variants = [{ os = "macos", target = "/home/me/out" }] }"#
        ));
        assert!(declares(
            r#"name = { source = "x", variants = [{ default = true, target = "{{ dir }}/x" }] }"#
        ));
        assert!(!declares(r#""/home/me/out/sub" = "tree""#));
        assert!(!declares(r#""/home/me/other" = "tree""#));
        assert!(!declares(
            r#"name = { source = "x", variants = [{ os = "macos", target = "/home/me/other" }] }"#
        ));
    }

    #[test]
    fn a_path_that_leads_out_of_the_target_is_not_beneath_it() {
        let root = Path::new("/home/me/out");
        assert!(is_beneath(Path::new("/home/me/out/a/b"), root));
        assert!(!is_beneath(root, root));
        assert!(!is_beneath(Path::new("/home/me/outer/a"), root));
        assert!(!is_beneath(Path::new("/home/me/out/../precious"), root));
    }

    #[test]
    fn a_copy_whose_source_is_back_when_the_user_agrees_stays() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let [tree, out] = ["tree", "out"].map(|name| dir.path().join(name));
        for (name, text) in [("keep", "keep"), ("old", "old")] {
            file::create_dir_all(&tree)?;
            file::create_dir_all(&out)?;
            file::write(tree.join(name), text)?;
            file::write(out.join(name), text)?;
        }
        let config = crate::test_host::config_with_file(
            &dir.path().join("mise.toml"),
            &format!("[dotfiles]\n{out:?} = {{ source = {tree:?}, mode = \"copy\" }}"),
        );
        let active = files::files_from_config(&*config)?;
        let [req] = active.as_slice() else {
            panic!("expected one entry, got {active:?}");
        };
        record_applied(req);
        let old = out.join("old");
        let opts = |shown: &[&PathBuf]| RemoveOpts {
            dry_run: false,
            force: false,
            shown: Some(shown.iter().copied().cloned().collect()),
        };
        let prune = |asked: &Orphans, shown: &[&PathBuf]| -> Result<Vec<PathBuf>> {
            let mut removed = vec![];
            remove(&*config, &active, &[], asked, &opts(shown), &mut removed)?;
            Ok(removed)
        };
        file::remove_file(tree.join("old"))?;
        let mut asked = orphaned(&*config, &active, &[]);
        // the state directory is shared with other tests
        asked.copies.retain(|record| record.target == out);
        assert_eq!(asked.copies.len(), 1);
        file::write(tree.join("old"), "old")?;
        assert!(prune(&asked, &[&old])?.is_empty());
        assert!(old.exists());
        file::remove_file(tree.join("old"))?;
        // one that the prompt left out, because it was edited then
        assert!(prune(&asked, &[])?.is_empty());
        assert!(old.exists());
        // one that the entry of another loaded config file copied in the meantime
        let mut other = asked.copies[0].clone();
        other.config = dir.path().join("other.toml");
        let before = find(&*config, &active, &[], |_| {});
        save(&other)?;
        let now = find(&*config, &active, &[], |_| {});
        let file = asked.copies[0].path();
        let recorded = asked.copies[0].paths.clone();
        let recorded = recorded.iter().find(|path| path.target == old).unwrap();
        assert!(now.copied_since(&before, &file).has(recorded));
        assert!(!now.copied_since(&now, &file).has(recorded));
        assert!(!now.copied_since(&before, &other.path()).has(recorded));
        #[cfg(unix)]
        {
            // the same file through a linked directory
            let alias = dir.path().join("alias");
            std::os::unix::fs::symlink(&out, &alias)?;
            for path in &mut other.paths {
                path.target = alias.join(path.target.file_name().unwrap());
            }
            save(&other)?;
            let now = find(&*config, &active, &[], |_| {});
            assert!(now.copied_since(&before, &file).has(recorded));
        }
        file::remove_file(other.path())?;
        assert_eq!(prune(&asked, &[&old])?, [old]);
        assert!(out.join("keep").exists());
        Ok(())
    }
}
