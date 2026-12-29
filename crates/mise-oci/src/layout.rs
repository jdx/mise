//! OCI image layout writer — produces a directory conforming to the
//! [OCI image-layout spec](https://github.com/opencontainers/image-spec/blob/main/image-layout.md).
//!
//! Layout:
//! ```text
//! <root>/
//!   oci-layout
//!   index.json
//!   blobs/
//!     sha256/
//!       <digest>     — manifest / config / layer blobs
//! ```

use std::path::{Path, PathBuf};

use jdx_err::{Context, Result};
use sha2::{Digest, Sha256};

use crate::manifest::{
    Descriptor, ImageIndex, ImageManifest, MEDIA_TYPE_OCI_INDEX, OciLayout, Platform,
};
use mise_util::file;

pub struct ImageLayout {
    pub root: PathBuf,
}

impl ImageLayout {
    pub fn init(root: &Path) -> Result<Self> {
        file::create_dir_all(root)?;
        file::create_dir_all(root.join("blobs/sha256"))?;
        let layout_path = root.join("oci-layout");
        let layout = OciLayout::default();
        file::write(&layout_path, serde_json::to_vec(&layout)?)?;
        Ok(Self {
            root: root.to_path_buf(),
        })
    }

    /// Write raw bytes as a blob. Returns the blob digest (as `sha256:...`).
    /// Idempotent — a blob already there with this content is left untouched.
    pub fn write_blob(&self, bytes: &[u8]) -> Result<(String, u64)> {
        let mut h = Sha256::new();
        h.update(bytes);
        let hex = crate::layer::hex_encode(&h.finalize());
        let digest = format!("sha256:{hex}");
        self.store_blob(&digest, bytes)?;
        Ok((digest, bytes.len() as u64))
    }

    /// Copy a blob into the layout by its known digest.
    ///
    /// Two guards:
    ///  1. The digest must be `sha256:` followed by 64 lowercase hex chars.
    ///     This prevents path traversal (e.g. a malicious registry returning
    ///     `sha256:../../etc/passwd` would otherwise let us write attacker-
    ///     controlled bytes to an arbitrary filesystem path).
    ///  2. We verify `sha256(bytes) == digest` before writing so corrupted
    ///     or tampered content surfaces with a clear "got X, wanted Y"
    ///     message instead of later as a confusing mismatch from skopeo /
    ///     podman.
    pub fn write_blob_with_digest(&self, digest: &str, bytes: &[u8]) -> Result<()> {
        validate_sha256_digest(digest)?;
        let mut h = Sha256::new();
        h.update(bytes);
        let actual = format!("sha256:{}", crate::layer::hex_encode(&h.finalize()));
        if actual != digest {
            jdx_err::bail!("blob digest mismatch: got {actual}, expected {digest}");
        }
        self.store_blob(digest, bytes)
    }

    /// Whether the layout holds `digest` as a regular file whose content hashes to it.
    ///
    /// A file named after a digest proves nothing: the layout outlives a build and defaults to
    /// `./mise-oci`, so it can hold an interrupted write or a file the repository the build runs
    /// in ships. A check that skips a download because the blob is already there goes through
    /// here.
    pub(crate) fn has_blob(&self, digest: &str) -> Result<bool> {
        validate_sha256_digest(digest)?;
        let path = self.blob_path(digest);
        // a symlink is never a blob, wherever it points
        if !path.symlink_metadata().is_ok_and(|m| m.is_file()) {
            return Ok(false);
        }
        let actual = mise_util::hash::file_hash_prog::<Sha256>(&path, None)
            .wrap_err_with(|| format!("hashing blob {}", path.display()))?;
        Ok(digest.strip_prefix("sha256:") == Some(actual.as_str()))
    }

    /// Store `bytes`, which hash to `digest`. A blob already there with that content is kept;
    /// anything else at the path (other content, a symlink) is replaced, never kept or written
    /// through.
    fn store_blob(&self, digest: &str, bytes: &[u8]) -> Result<()> {
        if self.has_blob(digest)? {
            return Ok(());
        }
        let path = self.blob_path(digest);
        if path.symlink_metadata().is_ok() {
            warn!(
                "replacing {}: its content does not match its digest",
                path.display()
            );
            file::remove_file(&path)?;
        }
        file::write(&path, bytes)?;
        Ok(())
    }

    pub(crate) fn blob_path(&self, digest: &str) -> PathBuf {
        let hex = digest.trim_start_matches("sha256:");
        self.root.join("blobs/sha256").join(hex)
    }

    pub(crate) fn read_blob(&self, digest: &str) -> Result<Vec<u8>> {
        // Validate before turning the digest into a path component — a crafted
        // layout (`mise oci push/run --image-dir <untrusted>`) could otherwise
        // use `sha256:../../etc/passwd` to read outside the blobs directory.
        validate_sha256_digest(digest)?;
        let path = self.blob_path(digest);
        std::fs::read(&path).wrap_err_with(|| format!("reading blob {}", path.display()))
    }

    /// Write the top-level `index.json` pointing at a single manifest descriptor.
    pub fn write_index(
        &self,
        manifest_digest: &str,
        manifest_size: u64,
        platform: Option<Platform>,
        tag: Option<&str>,
    ) -> Result<()> {
        use indexmap::IndexMap;

        let mut annotations = IndexMap::new();
        if let Some(tag) = tag {
            annotations.insert(
                "org.opencontainers.image.ref.name".to_string(),
                tag.to_string(),
            );
        }
        let desc = Descriptor {
            media_type: crate::manifest::MEDIA_TYPE_OCI_MANIFEST.to_string(),
            size: manifest_size,
            digest: manifest_digest.to_string(),
            annotations,
            platform,
        };
        let index = ImageIndex {
            schema_version: 2,
            media_type: MEDIA_TYPE_OCI_INDEX.to_string(),
            manifests: vec![desc],
        };
        let path = self.root.join("index.json");
        file::write(&path, serde_json::to_vec_pretty(&index)?)?;
        Ok(())
    }

    pub fn write_manifest(&self, manifest: &ImageManifest) -> Result<(String, u64)> {
        let bytes = serde_json::to_vec(manifest)?;
        self.write_blob(&bytes)
    }
}

/// Validate that `digest` is a well-formed `sha256:<64 lowercase hex>` string.
/// Guards against path traversal from a malicious registry returning something
/// like `sha256:../../etc/passwd` as a layer digest — without this check, that
/// would be used directly as a filesystem path component.
pub(crate) fn validate_sha256_digest(digest: &str) -> Result<()> {
    let Some(hex) = digest.strip_prefix("sha256:") else {
        jdx_err::bail!("invalid blob digest (expected sha256: prefix): {digest}");
    };
    if hex.len() != 64
        || !hex
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
    {
        jdx_err::bail!("invalid blob digest (expected 64 lowercase hex chars): {digest}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_path_traversal() {
        assert!(validate_sha256_digest("sha256:../../etc/passwd").is_err());
        assert!(validate_sha256_digest("sha256:../foo").is_err());
        assert!(validate_sha256_digest("../bad").is_err());
        assert!(validate_sha256_digest("sha256:DEADBEEF").is_err());
    }

    #[test]
    fn accepts_valid_digest() {
        let d = "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        assert!(validate_sha256_digest(d).is_ok());
    }

    #[test]
    fn a_file_named_after_a_digest_is_not_a_blob_until_it_hashes_to_it() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = ImageLayout::init(tmp.path()).unwrap();
        let bytes = b"genuine layer";
        let digest = format!(
            "sha256:{}",
            crate::layer::hex_encode(&Sha256::digest(bytes))
        );
        let path = layout.blob_path(&digest);
        assert!(!layout.has_blob(&digest).unwrap());

        // a file with other content is replaced, not kept
        std::fs::write(&path, b"planted layer").unwrap();
        assert!(!layout.has_blob(&digest).unwrap());
        layout.write_blob_with_digest(&digest, bytes).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert!(layout.has_blob(&digest).unwrap());

        std::fs::write(&path, b"planted layer").unwrap();
        assert_eq!(layout.write_blob(bytes).unwrap().0, digest);
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_at_a_blob_path_is_replaced_not_followed() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = ImageLayout::init(&tmp.path().join("layout")).unwrap();
        let bytes = b"genuine layer";
        let digest = format!(
            "sha256:{}",
            crate::layer::hex_encode(&Sha256::digest(bytes))
        );
        let path = layout.blob_path(&digest);

        // neither a symlink to the right bytes nor a dangling one counts, and writing the blob
        // leaves both targets alone
        let same = tmp.path().join("same");
        std::fs::write(&same, bytes).unwrap();
        let absent = tmp.path().join("absent");
        for target in [&same, &absent] {
            let _ = std::fs::remove_file(&path);
            std::os::unix::fs::symlink(target, &path).unwrap();
            assert!(!layout.has_blob(&digest).unwrap());
            layout.write_blob_with_digest(&digest, bytes).unwrap();
            assert!(path.symlink_metadata().unwrap().is_file());
            assert!(layout.has_blob(&digest).unwrap());
        }
        assert!(!absent.exists());
    }

    #[test]
    fn read_blob_rejects_traversal_digest() {
        // A crafted layout must not be able to read outside blobs/sha256.
        let tmp = tempfile::tempdir().unwrap();
        let layout = ImageLayout::init(tmp.path()).unwrap();
        assert!(layout.read_blob("sha256:../../../../etc/passwd").is_err());
    }
}
