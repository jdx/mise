//! Shared, immutable flake inputs. Never save project sources or a second lock.
use super::super::roots;
use jdix_nix_build::SourceCache;
use jdix_store::source::Spool;
use jdx_err::Result;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

pub(super) struct Cache {
    root: PathBuf,
    // Whether inputs stay in memory while they are fetched.
    in_memory: AtomicBool,
}

impl Cache {
    pub(super) fn new(root: PathBuf) -> Result<Self> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&root)?;
        roots::private(&root)?;
        Ok(Self::of(root))
    }

    fn of(root: PathBuf) -> Self {
        Self {
            root,
            in_memory: AtomicBool::new(false),
        }
    }

    /// From now on, keep inputs in memory instead of files. False if they were already.
    pub(super) fn use_memory(&self) -> bool {
        !self.in_memory.swap(true, Ordering::Relaxed)
    }

    fn path(&self, hash: &str) -> PathBuf {
        // SRI contains slashes and is never a path component.
        self.root.join(hex::encode(Sha256::digest(hash.as_bytes())))
    }

    // Records share the directory under a prefix no NAR name has.
    fn record_path(&self, key: &str) -> PathBuf {
        self.root
            .join(format!("r-{}", hex::encode(Sha256::digest(key.as_bytes()))))
    }

    fn open_regular(path: &Path) -> io::Result<Option<File>> {
        let file = match File::options()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(path)
        {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        if !file.metadata()?.is_file() {
            return Err(io::Error::other("expected a regular Nix input archive"));
        }
        Ok(Some(file))
    }
}

/// Let large inputs in files stop before the disk is full, so that other programs still have
/// some. jdix then gives up, and the caller tries again in memory.
pub(super) fn keep_free(spool: Spool) -> Spool {
    let reserve = 1 << 30;
    // Debug builds only, so that tests need no disk that is full.
    #[cfg(debug_assertions)]
    let reserve = match std::env::var("MISE_NIX_TEST_KEEP_FREE") {
        Ok(bytes) => bytes.parse().unwrap_or(reserve),
        Err(_) => reserve,
    };
    spool.keep_free(reserve)
}

/// Give `file`, which has no name, the name `path` on the same disk. It takes no more space.
#[cfg(target_os = "linux")]
fn name(file: &File, path: &Path) -> io::Result<()> {
    use rustix::fs::{AtFlags, CWD, linkat};
    use std::os::fd::AsRawFd;
    let open = format!("/proc/self/fd/{}", file.as_raw_fd());
    linkat(CWD, open, CWD, path, AtFlags::SYMLINK_FOLLOW)?;
    Ok(())
}

/// As on Linux, but `path` is a clone, which shares the blocks of `file`.
#[cfg(target_os = "macos")]
fn name(file: &File, path: &Path) -> io::Result<()> {
    use rustix::fs::{CWD, CloneFlags, fclonefileat};
    fclonefileat(file, CWD, path, CloneFlags::empty())?;
    Ok(())
}

/// Copy a file that is in use. Its position belongs to the user, so leave that alone.
fn copy(from: &File, to: &mut File) -> io::Result<()> {
    let mut buf = vec![0; 256 << 10];
    let mut offset = 0;
    loop {
        match from.read_at(&mut buf, offset) {
            Ok(0) => return Ok(()),
            Ok(read) => {
                to.write_all(&buf[..read])?;
                offset += read as u64;
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
}

/// A cache that holds nothing and is never created, for tests. Leaked so it can
/// outlive any fixture.
// Only the build and import tests use it, which run on x86_64 Linux.
#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
pub(super) fn none() -> &'static Cache {
    let root = PathBuf::from("/nonexistent/mise-test-nix-inputs");
    Box::leak(Box::new(Cache::of(root)))
}

/// A record holds a NAR hash and a time, far below this.
const MAX_RECORD_BYTES: u64 = 64 << 10;

impl SourceCache for Cache {
    fn open(&self, hash: &str) -> io::Result<Option<Box<dyn Read + '_>>> {
        Ok(Self::open_regular(&self.path(hash))?.map(|file| Box::new(file) as _))
    }

    fn store(&self, hash: &str, bytes: &[u8]) -> io::Result<()> {
        let mut temp = tempfile::NamedTempFile::new_in(&self.root)?;
        temp.write_all(bytes)?;
        temp.persist(self.path(hash))?;
        Ok(())
    }

    // With these three, jdix reads a large input from a file instead of keeping it in
    // memory. It checks every block that it reads against the verified contents.
    fn open_file(&self, hash: &str) -> io::Result<Option<File>> {
        Self::open_regular(&self.path(hash))
    }

    fn spool(&self) -> Option<Spool> {
        let in_memory = self.in_memory.load(Ordering::Relaxed);
        (!in_memory).then(|| keep_free(Spool::new(&self.root)))
    }

    fn store_file(&self, hash: &str, nar: &File) -> io::Result<()> {
        // In one step, so a kill leaves no other name behind. It fails if there is an entry.
        if name(nar, &self.path(hash)).is_ok() {
            return Ok(());
        }
        let dir = tempfile::tempdir_in(&self.root)?;
        let path = dir.path().join("nar");
        if name(nar, &path).is_err() {
            let mut temp = File::options()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)?;
            copy(nar, &mut temp)?;
        }
        fs::rename(path, self.path(hash))
    }

    // Records of fetches the evaluated code locks itself. mise-pkg needs
    // both the record and the NAR it names for a hit, so these make offline
    // replay possible.
    fn open_record(&self, key: &str) -> io::Result<Option<String>> {
        let Some(file) = Self::open_regular(&self.record_path(key))? else {
            return Ok(None);
        };
        let mut record = String::new();
        file.take(MAX_RECORD_BYTES + 1)
            .read_to_string(&mut record)?;
        if record.len() as u64 > MAX_RECORD_BYTES {
            return Err(io::Error::other("oversized Nix fetch record"));
        }
        Ok(Some(record))
    }

    // The first record published wins. A concurrent writer's is kept.
    fn store_record(&self, key: &str, record: &str) -> io::Result<()> {
        let mut temp = tempfile::NamedTempFile::new_in(&self.root)?;
        temp.write_all(record.as_bytes())?;
        match temp.persist_noclobber(self.record_path(key)) {
            Ok(_) => Ok(()),
            Err(err) if err.error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            Err(err) => Err(err.error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn cache_is_private_and_preserves_a_readers_snapshot() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cache = Cache::new(dir.path().join("inputs"))?;
        let hash = "sha256-ab/c+de=";
        assert!(cache.open(hash)?.is_none());
        cache.store(hash, b"first")?;
        let mut first = cache.open(hash)?.unwrap();
        cache.store(hash, b"second")?;
        let mut bytes = Vec::new();
        first.read_to_end(&mut bytes)?;
        assert_eq!(bytes, b"first");
        assert_eq!(fs::read(cache.path(hash))?, b"second");
        assert_eq!(fs::read_dir(&cache.root)?.count(), 1);
        symlink(cache.path(hash), cache.path("other"))?;
        assert!(cache.open("other").is_err());
        symlink(&cache.root, dir.path().join("link"))?;
        assert!(Cache::new(dir.path().join("link")).is_err());
        Ok(())
    }

    #[test]
    fn a_large_input_moves_from_its_temporary_file_into_the_cache() -> Result<()> {
        use std::io::{Seek, SeekFrom};
        let dir = tempfile::tempdir()?;
        let cache = Cache::new(dir.path().join("inputs"))?;
        assert_eq!(cache.spool().unwrap().dir(), cache.root);
        let hash = "sha256-ab/c+de=";
        assert!(cache.open_file(hash)?.is_none());
        cache.store(hash, b"damaged")?;
        // More than one buffer of a copy.
        let nar = [b'x'; 600 << 10];
        let mut file = tempfile::tempfile_in(&cache.root)?;
        file.write_all(&nar)?;
        file.seek(SeekFrom::Start(3))?;
        cache.store_file(hash, &file)?;
        assert_eq!(file.stream_position()?, 3);
        let mut bytes = Vec::new();
        let mut stored = cache.open_file(hash)?.unwrap();
        stored.read_to_end(&mut bytes)?;
        assert!(bytes == nar);
        assert_eq!(fs::read_dir(&cache.root)?.count(), 1);

        let copied = dir.path().join("copied");
        copy(&file, &mut File::create(&copied)?)?;
        assert!(fs::read(copied)? == nar);
        assert_eq!(file.stream_position()?, 3);

        // Without an entry to replace.
        cache.store_file("new", &file)?;
        assert!(fs::read(cache.path("new"))? == nar);
        assert_eq!(fs::read_dir(&cache.root)?.count(), 2);

        assert!(cache.use_memory());
        assert!(!cache.use_memory());
        assert!(cache.spool().is_none());

        symlink(cache.path(hash), cache.path("other"))?;
        assert!(cache.open_file("other").is_err());
        Ok(())
    }

    #[test]
    fn the_first_fetch_record_wins_and_records_never_shadow_archives() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cache = Cache::new(dir.path().join("inputs"))?;
        let key = "github:owner/repo/0123";
        assert!(cache.open_record(key)?.is_none());
        cache.store_record(key, "first")?;
        cache.store_record(key, "second")?;
        assert_eq!(cache.open_record(key)?.as_deref(), Some("first"));
        // A record and an archive under the same key stay apart.
        assert!(cache.open(key)?.is_none());
        cache.store(key, b"nar")?;
        assert_eq!(cache.open_record(key)?.as_deref(), Some("first"));
        fs::write(
            cache.record_path("big"),
            vec![b'x'; MAX_RECORD_BYTES as usize + 1],
        )?;
        assert!(cache.open_record("big").is_err());
        symlink(cache.record_path(key), cache.record_path("linked"))?;
        assert!(cache.open_record("linked").is_err());
        Ok(())
    }
}
