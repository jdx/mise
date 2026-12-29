//! Publish shared .NET SDKs on macOS without overwriting a signed inode.

use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use jdx_err::{Result, WrapErr};
use nix::errno::Errno;
use nix::fcntl::{Flock, FlockArg};

use super::DOTNET_BIN;
use crate::file::display_path;

pub(super) async fn lock(
    root: &Path,
    pr: &dyn crate::ui::progress_report::SingleReport,
) -> Result<Flock<fs::File>> {
    // Lock the directory itself, so aliases and different cache directories
    // coordinate without writing a lockfile in a user-supplied .NET root.
    let mut dir = fs::File::open(root)
        .wrap_err_with(|| format!("cannot open shared .NET root {}", display_path(root)))?;
    let mut waiting = false;
    loop {
        match Flock::lock(dir, FlockArg::LockExclusiveNonblock) {
            Ok(lock) => return Ok(lock),
            Err((open_dir, Errno::EWOULDBLOCK)) => {
                dir = open_dir;
                if !waiting {
                    pr.set_message("waiting for shared .NET root lock".to_owned());
                    waiting = true;
                }
                // Yield to CLI cancellation rather than blocking the thread.
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            Err((_, err)) => {
                return Err(err).wrap_err_with(|| {
                    format!("cannot lock shared .NET root {}", display_path(root))
                });
            }
        }
    }
}

pub(super) fn check_version(version_dir: &Path, framework: Option<&str>) -> Result<()> {
    // .NET's host ignores SDKs without dotnet.dll and runtimes without the
    // framework's dependency manifest. We keep existing version directories,
    // so downloading cannot repair missing markers in those directories.
    let marker = framework.map_or_else(
        || "dotnet.dll".to_owned(),
        |name| format!("{name}.deps.json"),
    );
    if version_dir.is_dir() && !version_dir.join(&marker).is_file() {
        jdx_err::bail!(
            "the shared .NET version at {} is incomplete (missing {marker}); repair or move that directory before retrying, or choose a different .NET root",
            display_path(version_dir)
        );
    }
    Ok(())
}

pub(super) fn check_layout(root: &Path, version_dir: &Path, runtime_only: bool) -> Result<()> {
    // Fail early for known SDK/runtime destinations. Publish still checks
    // every actual destination from the downloaded package.
    let dirs = [
        "host",
        "host/fxr",
        "shared",
        "shared/Microsoft.NETCore.App",
        "shared/Microsoft.AspNetCore.App",
        "shared/Microsoft.WindowsDesktop.App",
    ];
    let sdk_dirs = if runtime_only {
        &[][..]
    } else {
        &["sdk", "sdk-manifests", "packs", "templates", "metadata"][..]
    };
    for path in dirs
        .into_iter()
        .chain(sdk_dirs.iter().copied())
        .map(|dir| root.join(dir))
        .chain([version_dir.to_owned()])
    {
        match fs::symlink_metadata(&path) {
            Ok(meta) if !meta.is_dir() => jdx_err::bail!(
                "cannot update the shared .NET root: {} must be a real directory, not a symlink or file; choose a different .NET root or enable dotnet.isolated",
                display_path(&path)
            ),
            Ok(_) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

pub(super) struct StagedRoot {
    temp: Option<tempfile::TempDir>,
    payload: PathBuf,
    backup: PathBuf,
    changes: Vec<Change>,
}

struct Change {
    target: PathBuf,
    undo: Undo,
}

enum Undo {
    Remove,
    RemoveEmptyDirectory,
    Restore(PathBuf),
}

impl StagedRoot {
    pub(super) fn new(root: &Path) -> Result<Self> {
        // Work on the destination filesystem and require write access only to
        // the .NET root (it can be a custom or symlinked directory).
        let temp = tempfile::Builder::new()
            .prefix(".mise-dotnet-stage-")
            .tempdir_in(root)?;
        let payload = temp.path().join("payload");
        let backup = temp.path().join("backup");
        fs::create_dir(&payload)?;
        fs::create_dir(&backup)?;
        Ok(Self {
            temp: Some(temp),
            payload,
            backup,
            changes: Vec::new(),
        })
    }

    pub(super) fn path(&self) -> &Path {
        &self.payload
    }

    pub(super) fn publish(&mut self, root: &Path) -> Result<()> {
        let mut version_dirs = BTreeSet::new();
        let mut other_files = BTreeSet::new();
        for entry in walkdir::WalkDir::new(&self.payload) {
            let entry = entry?;
            if !entry.file_type().is_file() && !entry.file_type().is_symlink() {
                continue;
            }
            let path = entry.path().strip_prefix(&self.payload)?;
            // Match the upstream installer's deepest versioned ancestor. In
            // particular a new workload manifest can live below a feature band
            // directory that already exists in the shared root.
            if let Some(dir) = path
                .ancestors()
                .skip(1)
                .find(|p| p.file_name().is_some_and(is_version_dir))
            {
                version_dirs.insert(dir.to_owned());
            } else {
                other_files.insert(path.to_owned());
            }
        }

        let (hostfxr, versions): (Vec<_>, Vec<_>) = version_dirs
            .into_iter()
            .partition(|path| path.starts_with("host/fxr"));
        for relative in versions {
            self.publish_version_dir(root, relative)?;
        }

        // Publish ordinary files before exposing a candidate hostfxr, which
        // even a concurrent launch of the old host might try to load. Direct
        // .NET runners don't take our lock, so the multi-file update isn't a
        // snapshot for those readers.
        let host = other_files.take(Path::new(DOTNET_BIN));
        for relative in other_files {
            let (staged, target, backup) = self.prepare_file(root, &relative)?;
            self.publish_entry(&staged, target, backup)?;
        }
        let host = host
            .map(|relative| self.prepare_file(root, &relative))
            .transpose()?;
        for relative in hostfxr {
            self.publish_version_dir(root, relative)?;
        }
        if let Some((staged, target, backup)) = host {
            self.publish_entry(&staged, target, backup)?;
        }
        Ok(())
    }

    fn publish_version_dir(&mut self, root: &Path, relative: PathBuf) -> Result<()> {
        let staged = self.payload.join(&relative);
        if !staged.exists() {
            // A versioned ancestor was moved as a whole above.
            return Ok(());
        }
        self.create_parents(root, &relative)?;
        let target = root.join(relative);
        match fs::symlink_metadata(&target) {
            Ok(meta) if meta.is_dir() => return Ok(()),
            Ok(_) => return Err(incompatible_entry(&target)),
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        self.publish_entry(&staged, target, None)
    }

    fn prepare_file(
        &mut self,
        root: &Path,
        relative: &Path,
    ) -> Result<(PathBuf, PathBuf, Option<PathBuf>)> {
        self.create_parents(root, relative)?;
        let staged = self.payload.join(relative);
        let target = root.join(relative);
        let backup = match fs::symlink_metadata(&target) {
            Ok(meta) if meta.is_file() => {
                let backup = self.backup.join(self.changes.len().to_string());
                fs::hard_link(&target, &backup)
                    .or_else(|_| fs::copy(&target, &backup).map(|_| ()))?;
                Some(backup)
            }
            Ok(meta) if meta.is_symlink() => {
                let backup = self.backup.join(self.changes.len().to_string());
                symlink(fs::read_link(&target)?, &backup)?;
                Some(backup)
            }
            Ok(_) => return Err(incompatible_entry(&target)),
            Err(err) if err.kind() == ErrorKind::NotFound => None,
            Err(err) => return Err(err.into()),
        };
        Ok((staged, target, backup))
    }

    fn create_parents(&mut self, root: &Path, relative: &Path) -> Result<()> {
        let mut target = root.to_path_buf();
        if let Some(parent) = relative.parent() {
            for component in parent.components() {
                target.push(component);
                match fs::symlink_metadata(&target) {
                    Ok(meta) if meta.is_dir() => {}
                    Ok(_) => return Err(incompatible_entry(&target)),
                    Err(err) if err.kind() == ErrorKind::NotFound => {
                        fs::create_dir(&target)?;
                        self.changes.push(Change {
                            target: target.clone(),
                            undo: Undo::RemoveEmptyDirectory,
                        });
                    }
                    Err(err) => return Err(err.into()),
                }
            }
        }
        Ok(())
    }

    fn publish_entry(
        &mut self,
        staged: &Path,
        target: PathBuf,
        backup: Option<PathBuf>,
    ) -> Result<()> {
        fs::rename(staged, &target).wrap_err_with(|| {
            format!("cannot publish .NET SDK entry at {}", display_path(&target))
        })?;
        self.changes.push(Change {
            target,
            undo: backup.map_or(Undo::Remove, Undo::Restore),
        });
        Ok(())
    }

    pub(super) fn commit(mut self) {
        self.changes.clear();
    }
}

impl Drop for StagedRoot {
    fn drop(&mut self) {
        for Change { target, undo } in self.changes.drain(..).rev() {
            let result = match undo {
                Undo::Restore(backup) => fs::rename(backup, &target).map_err(Into::into),
                Undo::Remove => crate::file::remove_all(&target),
                Undo::RemoveEmptyDirectory => match fs::remove_dir(&target) {
                    Err(err) if err.kind() == ErrorKind::DirectoryNotEmpty => Ok(()),
                    result => result.map_err(Into::into),
                },
            };
            if let Err(err) = result {
                // Don't delete the new SDK's dependencies if the previous
                // host couldn't be restored, or modify any more live paths
                // after knowing this rollback cannot complete.
                if let Some(temp) = self.temp.take() {
                    let recovery = temp.keep();
                    warn!(
                        "stopped .NET rollback at {}: {err:#}; staging files retained at {}",
                        display_path(&target),
                        display_path(&recovery)
                    );
                }
                break;
            }
        }
    }
}

fn incompatible_entry(path: &Path) -> jdx_err::Report {
    jdx_err::err!(
        "cannot publish .NET SDK entry over {}: incompatible file type",
        display_path(path)
    )
}

// The upstream installer preserves existing directories with a numeric
// major.minor prefix (versions, including prereleases, and feature bands).
fn is_version_dir(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .and_then(|name| name.split_once('.'))
        .is_some_and(|(major, rest)| {
            !major.is_empty()
                && major.bytes().all(|b| b.is_ascii_digit())
                && rest.starts_with(|ch: char| ch.is_ascii_digit())
        })
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::process::Command;

    use super::*;

    const OLD: &str = "sdk/8.0.411";
    const NEW: &str = "sdk/8.0.412";

    fn host_at(path: &Path, version: &str) {
        fs::write(path, format!("#!/bin/sh\nprintf '%s\\n' '{version}'\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn run_host(root: &Path) -> String {
        let out = Command::new(root.join(DOTNET_BIN)).output().unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn seed(root: &Path) -> StagedRoot {
        fs::create_dir_all(root.join(OLD)).unwrap();
        fs::write(root.join(OLD).join("keep.txt"), "old").unwrap();
        host_at(&root.join(DOTNET_BIN), "old");
        let staged = StagedRoot::new(root).unwrap();
        // Includes assets the old SDK already uses and a new SDK version.
        fs::create_dir_all(staged.path().join(OLD)).unwrap();
        fs::write(staged.path().join(OLD).join("keep.txt"), "don't overwrite").unwrap();
        fs::create_dir_all(staged.path().join(NEW)).unwrap();
        fs::write(staged.path().join(NEW).join("new.txt"), "new").unwrap();
        host_at(&staged.path().join(DOTNET_BIN), "new");
        staged
    }

    #[test]
    fn directory_lock_is_shared_by_different_handles() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("shared");
        let alias = dir.path().join("alias");
        fs::create_dir(&root).unwrap();
        symlink(&root, &alias).unwrap();
        let a = fs::File::open(root).unwrap();
        let b = fs::File::open(alias).unwrap();
        let held = Flock::lock(a, FlockArg::LockExclusiveNonblock).unwrap();
        let (waiting, err) = Flock::lock(b, FlockArg::LockExclusiveNonblock).unwrap_err();
        assert_eq!(err, Errno::EWOULDBLOCK);
        drop(held);
        assert!(Flock::lock(waiting, FlockArg::LockExclusiveNonblock).is_ok());
    }

    #[tokio::test]
    async fn contended_lock_wait_is_cancellable() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let progress = crate::ui::progress_report::QuietReport::new();
        let held = lock(root, &progress).await.unwrap();
        let waiting =
            tokio::time::timeout(std::time::Duration::from_millis(20), lock(root, &progress)).await;
        assert!(waiting.is_err(), "wait did not yield before the deadline");
        drop(held);
        assert!(lock(root, &progress).await.is_ok());
    }

    #[test]
    fn distinguishes_incomplete_sdk_and_runtime_from_healthy_version() {
        let root = tempfile::tempdir().unwrap();
        let version = root.path().join("8.0.411");
        check_version(&version, None).unwrap();
        fs::create_dir(&version).unwrap();
        let err = check_version(&version, None).unwrap_err();
        assert!(err.to_string().contains("missing dotnet.dll"));
        fs::write(version.join("dotnet.dll"), "test marker").unwrap();
        check_version(&version, None).unwrap();

        let framework = "Microsoft.NETCore.App";
        let err = check_version(&version, Some(framework)).unwrap_err();
        assert!(
            err.to_string()
                .contains("missing Microsoft.NETCore.App.deps.json")
        );
        fs::write(version.join("Microsoft.NETCore.App.deps.json"), "{}").unwrap();
        check_version(&version, Some(framework)).unwrap();
    }

    #[test]
    fn rejects_symlinked_sdk_directory_before_staging() {
        let root = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        symlink(destination.path(), root.path().join("sdk")).unwrap();
        let err = check_layout(root.path(), &root.path().join(NEW), false).unwrap_err();
        assert!(err.to_string().contains("/sdk must be a real directory"));
        assert!(destination.path().read_dir().unwrap().next().is_none());
        assert!(
            check_layout(
                root.path(),
                &root.path().join("shared/Microsoft.NETCore.App/8.0.1"),
                true
            )
            .is_ok()
        );
    }

    #[test]
    fn publishes_new_host_by_rename_and_keeps_old_sdk() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let mut staged = seed(root);
        let unrelated = root.join("user-owned.txt");
        fs::write(&unrelated, "unrelated").unwrap();
        let foreign_stage = root.join(".mise-dotnet-stage-unrelated");
        fs::create_dir(&foreign_stage).unwrap();
        fs::write(foreign_stage.join("keep"), "other staging").unwrap();
        let old_inode = fs::metadata(root.join(DOTNET_BIN)).unwrap().ino();
        let new_inode = fs::metadata(staged.path().join(DOTNET_BIN)).unwrap().ino();

        assert_eq!(run_host(root), "old");
        assert_eq!(run_host(staged.path()), "new");
        staged.publish(root).unwrap();
        staged.commit();

        assert_eq!(run_host(root), "new");
        assert_eq!(
            fs::metadata(root.join(DOTNET_BIN)).unwrap().ino(),
            new_inode
        );
        assert_ne!(old_inode, new_inode);
        assert!(root.join(NEW).is_dir());
        assert_eq!(fs::read_to_string(unrelated).unwrap(), "unrelated");
        assert_eq!(
            fs::read_to_string(foreign_stage.join("keep")).unwrap(),
            "other staging"
        );
        assert_eq!(
            fs::read_to_string(root.join(OLD).join("keep.txt")).unwrap(),
            "old"
        );
    }

    #[test]
    fn restores_prior_host_and_sdk_if_live_validation_fails() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let mut staged = seed(root);
        let old_inode = fs::metadata(root.join(DOTNET_BIN)).unwrap().ino();

        staged.publish(root).unwrap();
        assert_eq!(run_host(root), "new");
        // No commit: e.g. the final smoke test of the combined root failed.
        drop(staged);

        assert_eq!(run_host(root), "old");
        assert_eq!(
            fs::metadata(root.join(DOTNET_BIN)).unwrap().ino(),
            old_inode
        );
        assert!(!root.join(NEW).exists());
        assert_eq!(
            fs::read_to_string(root.join(OLD).join("keep.txt")).unwrap(),
            "old"
        );
    }

    #[test]
    fn tracking_failure_does_not_roll_back_the_published_sdk() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let mut staged = seed(root);
        staged.publish(root).unwrap();
        let blocker = root.join("blocker");
        fs::write(&blocker, "keep").unwrap();

        let err = super::super::DotnetPlugin::track_staged_shared_install(
            staged,
            root,
            &blocker.join("install-link"),
        )
        .unwrap_err();
        assert!(err.to_string().contains(".NET is ready in"));
        assert_eq!(fs::read_to_string(blocker).unwrap(), "keep");
        assert_eq!(run_host(root), "new");
        assert!(root.join(OLD).is_dir());
        assert!(root.join(NEW).is_dir());
    }

    #[test]
    fn failed_host_restore_keeps_new_sdk_and_staging() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let mut staged = seed(root);
        staged.publish(root).unwrap();
        let txn = staged.temp.as_ref().unwrap().path().to_owned();
        let Some(Change {
            undo: Undo::Restore(backup),
            ..
        }) = staged.changes.last()
        else {
            panic!("expected previous host backup");
        };
        // Simulate a backup that cannot be restored without touching permissions.
        fs::remove_file(backup).unwrap();
        drop(staged);

        assert_eq!(run_host(root), "new");
        assert!(root.join(NEW).is_dir());
        assert!(root.join(OLD).is_dir());
        assert!(txn.is_dir());
    }

    #[test]
    fn rejected_staged_host_never_publishes() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let staged = seed(root);
        fs::write(staged.path().join(DOTNET_BIN), "#!/bin/sh\nexit 38\n").unwrap();

        let output = Command::new(staged.path().join(DOTNET_BIN))
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(38));
        drop(staged);

        assert_eq!(run_host(root), "old");
        assert!(!root.join(NEW).exists());
    }

    #[test]
    fn restores_added_versions_if_publication_fails_midway() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let mut staged = seed(root);
        fs::create_dir(root.join("license")).unwrap();
        fs::write(staged.path().join("license"), "conflict").unwrap();
        let candidate_fxr = "host/fxr/8.0.412";
        fs::create_dir_all(staged.path().join(candidate_fxr)).unwrap();
        fs::write(
            staged.path().join(candidate_fxr).join("libhostfxr.dylib"),
            "new",
        )
        .unwrap();

        assert!(staged.publish(root).is_err());
        assert!(!root.join(candidate_fxr).exists());

        assert!(root.join(NEW).exists());
        drop(staged);
        assert!(!root.join(NEW).exists());
        assert!(root.join("license").is_dir());
        assert_eq!(run_host(root), "old");
    }

    #[test]
    fn publication_does_not_follow_shared_directory_symlink() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let mut staged = seed(root);
        let external = tempfile::tempdir().unwrap();
        symlink(external.path(), root.join("host")).unwrap();
        let hostfxr = staged.path().join("host/fxr/8.0.412");
        fs::create_dir_all(&hostfxr).unwrap();
        fs::write(hostfxr.join("libhostfxr.dylib"), "new").unwrap();

        assert!(staged.publish(root).is_err());
        drop(staged);
        assert_eq!(run_host(root), "old");
        assert!(!root.join(NEW).exists());
        assert!(external.path().read_dir().unwrap().next().is_none());
    }

    #[test]
    fn adds_nested_version_in_an_existing_feature_band() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let mut staged = seed(root);
        let band = "sdk-manifests/8.0.400";
        let manifest_dir = "sdk-manifests/8.0.400/workload/8.0.412";
        fs::create_dir_all(root.join(band)).unwrap();
        fs::write(root.join(band).join("keep.txt"), "old").unwrap();
        fs::create_dir_all(staged.path().join(manifest_dir)).unwrap();
        fs::write(staged.path().join(band).join("keep.txt"), "don't overwrite").unwrap();
        fs::write(staged.path().join(manifest_dir).join("manifest.json"), "{}").unwrap();

        staged.publish(root).unwrap();
        staged.commit();
        assert_eq!(
            fs::read_to_string(root.join(band).join("keep.txt")).unwrap(),
            "old"
        );
        assert!(root.join(manifest_dir).join("manifest.json").is_file());
    }
}
