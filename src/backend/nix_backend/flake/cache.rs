//! Shared, immutable flake inputs. Never save project sources or a second lock.
use super::super::roots;
use eyre::Result;
use mise_pkg_nix_build::SourceCache;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::PathBuf;

pub(super) struct Cache(PathBuf);

impl Cache {
    pub(super) fn new(root: PathBuf) -> Result<Self> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&root)?;
        roots::private(&root)?;
        Ok(Self(root))
    }

    fn path(&self, hash: &str) -> PathBuf {
        // SRI contains slashes and is never a path component.
        self.0.join(hex::encode(Sha256::digest(hash.as_bytes())))
    }
}

impl SourceCache for Cache {
    fn open(&self, hash: &str) -> io::Result<Option<Box<dyn Read + '_>>> {
        let file = match File::options()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(self.path(hash))
        {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        if !file.metadata()?.is_file() {
            return Err(io::Error::other("expected a regular Nix input archive"));
        }
        Ok(Some(Box::new(file)))
    }

    fn store(&self, hash: &str, bytes: &[u8]) -> io::Result<()> {
        let mut temp = tempfile::NamedTempFile::new_in(&self.0)?;
        temp.write_all(bytes)?;
        temp.persist(self.path(hash))?;
        Ok(())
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
        assert_eq!(fs::read_dir(&cache.0)?.count(), 1);
        symlink(cache.path(hash), cache.path("other"))?;
        assert!(cache.open("other").is_err());
        symlink(&cache.0, dir.path().join("link"))?;
        assert!(Cache::new(dir.path().join("link")).is_err());
        Ok(())
    }
}
