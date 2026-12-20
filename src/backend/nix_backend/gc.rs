//! Only the host publishes prefixes. Keep an install guard for each selected
//! output until its individual receipt is durable and the prefix is visible.
use super::private;
use eyre::{Result, WrapErr, ensure, eyre};
use jdix_lib::nix::{
    Client, Object,
    gc::{LeasedInstall, Registry},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

pub(crate) const RECORD: &str = ".mise-gc.json";
const MAX_RECORD: u64 = 64 << 20;
pub(crate) type Infos = BTreeMap<String, String>;

pub(crate) fn sync_dir(path: &Path) -> Result<()> {
    let dir = File::open(path)?;
    dir.sync_all()?;
    #[cfg(target_os = "macos")]
    rustix::fs::fcntl_fullfsync(&dir).map_err(io::Error::from)?;
    Ok(())
}

pub(crate) fn registry(store: &Path) -> Result<Registry> {
    let parent = store
        .parent()
        .ok_or_else(|| eyre!("missing Nix store parent"))?;
    private(parent)?;
    // Serialize first use only. Never bootstrap an empty registry on restart
    // if the store or its root evidence disappeared.
    let marker = parent.join(".mise-gc-v1");
    let lock = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(parent.join(".mise-gc.lock"))?;
    let meta = lock.metadata()?;
    ensure!(
        meta.is_file()
            && meta.nlink() == 1
            && meta.mode() & 0o077 == 0
            && meta.uid() == nix::unistd::geteuid().as_raw(),
        "invalid Nix GC lock"
    );
    lock.lock()?;
    match marker.symlink_metadata() {
        Ok(meta) => {
            ensure!(meta.is_file() && meta.len() == 0, "invalid Nix GC marker");
            Ok(Registry::open(store)?)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let registry = Registry::initialize(store)?;
            File::create_new(marker)?.sync_all()?;
            sync_dir(parent)?;
            Ok(registry)
        }
        Err(e) => Err(e.into()),
    }
}

// Bind the cache pass to the selected output and retain only narinfos.
// Archive bodies stream through the store verifier once.
pub(crate) fn install<'a, 'r, R: Read + 'r>(
    registry: &'a Registry,
    client: &Client,
    root: &str,
    pin: Option<&jdix_lib::nix::catalog::InstallRecord>,
    infos: &mut Infos,
    mut fetch: impl FnMut(&str) -> io::Result<R>,
) -> Result<LeasedInstall<'a>> {
    let root_key = jdix_lib::narinfo_path(root).ok_or_else(|| eyre!("invalid Nix root"))?;
    Ok(
        registry.install(client, root, |key| -> io::Result<Box<dyn Read + 'r>> {
            if !key.ends_with(".narinfo") {
                return Ok(Box::new(fetch(key)?));
            }
            if !infos.contains_key(key) {
                let mut text = String::new();
                fetch(key)?.take(65537).read_to_string(&mut text)?;
                infos.insert(key.to_owned(), text);
            }
            if key == root_key && pin.is_some_and(|pin| !pin.matches_narinfo(infos[key].as_bytes()))
            {
                return Err(io::Error::other(
                    "root narinfo does not match the signed catalog",
                ));
            }
            Ok(Box::new(io::Cursor::new(infos[key].clone())))
        })?,
    )
}

// Reuse the exact verified metadata for the existing higher-level relocation
// APIs. A missing metadata entry or a second archive request is an error.
pub(crate) fn replay<'a>(infos: &'a Infos, key: &str) -> io::Result<&'a [u8]> {
    infos
        .get(key)
        .map(String::as_bytes)
        .ok_or_else(|| io::Error::other("missing verified Nix metadata"))
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    prefix: PathBuf,
    owners: BTreeMap<String, String>,
    infos: Infos,
}

// Call only while holding the prefix reservation. The callback's last step
// must be atomic publication. An error must mean no publication.
pub(crate) fn publish(
    registry: &Registry,
    installs: &[LeasedInstall<'_>],
    infos: &Infos,
    prefix: &Path,
    publish: impl FnOnce() -> Result<()>,
) -> Result<()> {
    ensure!(!installs.is_empty(), "empty Nix installation");
    let mut record = Record {
        prefix: prefix.to_owned(),
        owners: BTreeMap::new(),
        infos: Infos::new(),
    };
    for install in installs {
        for entry in install.objects() {
            let key = jdix_lib::narinfo_path(&entry.object.store_path)
                .ok_or_else(|| eyre!("invalid Nix path"))?;
            let info = infos
                .get(&key)
                .ok_or_else(|| eyre!("missing Nix metadata"))?;
            record.infos.entry(key).or_insert_with(|| info.clone());
        }
    }
    let register = || -> Result<()> {
        for install in installs {
            let object = install.root();
            ensure!(
                !record.owners.contains_key(&object.store_path),
                "duplicate Nix installation"
            );
            let id = match registry.record_installation(object) {
                Ok(id) => id,
                Err(err) => {
                    err.cancel().wrap_err_with(|| {
                        format!("failed to cancel Nix registration after {err}")
                    })?;
                    return Err(err.into());
                }
            };
            record.owners.insert(object.store_path.clone(), id);
        }
        let pending = tempfile::NamedTempFile::new_in(prefix)?;
        serde_json::to_writer(&pending, &record)?;
        ensure!(
            pending.as_file().metadata()?.len() <= MAX_RECORD,
            "Nix registration too large"
        );
        pending.as_file().sync_all()?;
        pending.persist_noclobber(prefix.join(RECORD))?;
        sync_dir(prefix)?;
        publish()
    };
    if let Err(err) = register() {
        for install in installs {
            let object = install.root();
            if let Some(id) = record.owners.get(&object.store_path) {
                registry
                    .retire_installation(object, id)
                    .wrap_err_with(|| format!("failed to cancel Nix receipt after {err}"))?;
            }
        }
        return Err(err);
    }
    Ok(())
}

// Read only after checking the independent prefix ownership proof. Authenticate
// the full original metadata locally, without consulting the network or lockfile.
pub(crate) struct Retirement {
    registry: Registry,
    roots: Vec<(Object, String)>,
}

impl Retirement {
    pub(crate) fn load(prefix: &Path, client: &Client) -> Result<Option<Self>> {
        let file = match File::options()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(prefix.join(RECORD))
        {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let meta = file.metadata()?;
        ensure!(
            meta.is_file()
                && meta.len() <= MAX_RECORD
                && meta.nlink() == 1
                && meta.uid() == nix::unistd::geteuid().as_raw()
                && meta.mode() & 0o077 == 0,
            "unsafe Nix GC receipt"
        );
        let record: Record = serde_json::from_reader(file.take(MAX_RECORD + 1))?;
        ensure!(
            record.prefix == prefix && !record.owners.is_empty(),
            "wrong Nix GC receipt"
        );
        let parent = prefix
            .parent()
            .ok_or_else(|| eyre!("missing Nix prefix parent"))?;
        let registry = Registry::open(&parent.join("store"))?;
        let mut roots = Vec::new();
        for (path, id) in record.owners {
            let object = client
                .resolve(&path, |key| replay(&record.infos, key))?
                .into_iter()
                .next()
                .ok_or_else(|| eyre!("empty Nix closure"))?;
            roots.push((object, id));
        }
        Ok(Some(Self { registry, roots }))
    }

    // Only after durable unpublication. Keep the local marker for retries
    // until every matching generation has retired successfully.
    pub(crate) fn finish(self) -> Result<()> {
        for (root, id) in self.roots {
            self.registry.retire_installation(&root, &id)?;
        }
        Ok(())
    }
}
