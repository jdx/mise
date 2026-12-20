//! Receipts and original build objects are untrusted cache data. Only an
//! independent pin published by this installation authorizes local replay.
use super::super::super::{gc, roots};
use super::{Local, output, runtime};
use eyre::{Result, WrapErr, ensure, eyre};
use mise_pkg::nix::{Client, Report};
use mise_pkg_nix_build::{
    BuildDirs, LocalBuildReceipt, PlanOptions, ResolvedInstallable, SandboxCheck, check_sandbox,
};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

const ID: usize = 16;
const OFFLINE_MISS: &str =
    "missing signed flake build receipt and no independent local build pin in offline mode";

// Open the host pin without following links or blocking on special files.
// It names one immutable generation and authenticates the entire receipt.
fn read_pin(path: &Path) -> Result<Option<(String, [u8; 32])>> {
    let mut file = match File::options()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)
    {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        other => other?,
    };
    let meta = file.metadata()?;
    ensure!(
        meta.is_file()
            && meta.nlink() == 1
            && meta.uid() == nix::unistd::geteuid().as_raw()
            && meta.mode() & 0o077 == 0
            && meta.len() == (ID + 32) as u64,
        "invalid local Nix build pin"
    );
    let mut generation = [0; ID];
    let mut pin = [0; 32];
    file.read_exact(&mut generation)?;
    file.read_exact(&mut pin)?;
    ensure!(
        generation.iter().all(u8::is_ascii_alphanumeric),
        "invalid local Nix generation"
    );
    Ok(Some((String::from_utf8(generation.to_vec())?, pin)))
}

struct Entry {
    _lock: File,
    generations: PathBuf,
    pin: PathBuf,
}

impl Local<'_> {
    fn entry(&self, root: &Path, resolved: &ResolvedInstallable, offline: bool) -> Result<Entry> {
        let data = self.data.canonicalize()?;
        let pins = data.join("nix-local-pins");
        if offline
            && pins
                .symlink_metadata()
                .is_err_and(|err| err.kind() == io::ErrorKind::NotFound)
        {
            eyre::bail!(OFFLINE_MISS);
        }
        let meta = data.metadata()?;
        ensure!(
            meta.uid() == nix::unistd::geteuid().as_raw() && meta.mode() & 0o022 == 0,
            "insecure mise data directory for local build pins"
        );
        ensure!(
            !pins.starts_with(root)
                && !root.starts_with(&pins)
                && !pins.starts_with(self.project)
                && !self.project.starts_with(&pins),
            "local build pins must be outside the project and Nix root"
        );
        runtime::private_dir(&pins)?;
        let closure = &resolved.closure;
        let identity = serde_json::to_vec(&(
            "local-out-v1",
            root,
            self.project,
            self.snapshot.nar_hash(),
            &closure.attribute,
            &closure.drv_path,
            &closure.outputs()["out"],
        ))?;
        let key = hex::encode(Sha256::digest(identity));
        let local = root.join("runtime/local");
        runtime::private_dir(&local)?;
        let generations = local.join(&key);
        runtime::private_dir(&generations)?;
        // The shared runtime lease covers the complete operation. Serialize
        // this selection only, without holding the signed cache writer lock.
        let lock = File::options()
            .read(true)
            .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW)
            .open(&generations)?;
        lock.lock()?;
        Ok(Entry {
            _lock: lock,
            generations,
            pin: pins.join(key),
        })
    }

    pub(super) fn realize<R: Read>(
        self,
        resolved: &ResolvedInstallable,
        root: &Path,
        client: &Client,
        dir: &output::Prefix,
        offline: bool,
        mut fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Report> {
        let entry = self.entry(root, resolved, offline)?;
        let closure = &resolved.closure;
        let prefix = dir.path.join("r");
        if let Some((id, pin)) = read_pin(&entry.pin)? {
            let work = entry.generations.join(id);
            roots::private(&work)?;
            let store = work.join("store");
            let builds = work.join("builds");
            roots::private(&store)?;
            roots::private(&builds)?;
            let receipt = LocalBuildReceipt::open(&work.join("receipt"), pin)?;
            return Ok(receipt
                .replay(
                    self.snapshot,
                    (closure, "out"),
                    client,
                    BuildDirs::new(&store, &builds),
                    PlanOptions::new(),
                    (&prefix, &prefix),
                )?
                .relocation);
        }
        ensure!(!offline, OFFLINE_MISS);
        ensure!(
            check_sandbox()? == SandboxCheck::Verified,
            "could not verify the Linux build sandbox"
        );
        let work = tempfile::Builder::new()
            .prefix("")
            .rand_bytes(ID)
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(&entry.generations)?;
        let store = work.path().join("store");
        let builds = work.path().join("builds");
        runtime::private_dir(&store)?;
        runtime::private_dir(&builds)?;
        let missing = mise_pkg::narinfo_path(&closure.outputs()["out"])
            .ok_or_else(|| eyre!("invalid output path"))?;
        let recorded = self
            .snapshot
            .plan_recorded(
                closure,
                "out",
                client,
                BuildDirs::new(&store, &builds),
                PlanOptions::new(),
                |key| {
                    if key == missing {
                        return Err(io::ErrorKind::NotFound.into());
                    }
                    // Even a dependency 404 must stop planning.
                    fetch(key).map_err(io::Error::other)
                },
            )
            .wrap_err("planning a local build with signed dependencies")?;
        ensure!(
            recorded.plan().builds() == [closure.drv_path.as_str()]
                && recorded.plan().fetches().is_empty(),
            "only the selected package may be built locally"
        );
        let running = dir.lease.before_launch()?;
        // Keep the inputs and blocker on an ambiguous execution failure.
        let work = work.keep();
        let (report, receipt) = recorded.execute_trusted(&prefix, &prefix)?;
        running.finish()?;
        ensure!(
            report
                .relocation
                .objects
                .first()
                .is_some_and(|o| o.source.store_path == closure.outputs()["out"]),
            "unexpected local build output"
        );
        let pin = receipt.publish(&work.join("receipt"))?;
        gc::sync_dir(&entry.generations)?;
        let parent = entry.pin.parent().unwrap();
        let mut pending = tempfile::NamedTempFile::new_in(parent)?;
        pending.write_all(work.file_name().unwrap().as_encoded_bytes())?;
        pending.write_all(&pin)?;
        pending.as_file().sync_all()?;
        pending.persist_noclobber(&entry.pin)?;
        gc::sync_dir(parent)?;
        Ok(report.relocation)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn pin_must_be_a_private_regular_file_and_name_one_generation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let pin = dir.path().join("pin");
        assert!(read_pin(&pin)?.is_none());
        let mut bytes = [b'a'; ID + 32];
        fs::write(&pin, bytes)?;
        fs::set_permissions(&pin, fs::Permissions::from_mode(0o600))?;
        assert_eq!(read_pin(&pin)?, Some(("a".repeat(ID), [b'a'; 32])));
        let alias = dir.path().join("alias");
        symlink(&pin, &alias)?;
        assert!(read_pin(&alias).is_err());
        fs::remove_file(&alias)?;
        fs::hard_link(&pin, &alias)?;
        assert!(read_pin(&pin).is_err());
        fs::remove_file(&alias)?;
        bytes[0] = b'/';
        fs::write(&pin, bytes)?;
        assert!(read_pin(&pin).is_err());
        fs::write(&pin, "short")?;
        assert!(read_pin(&pin).is_err());
        Ok(())
    }
}
