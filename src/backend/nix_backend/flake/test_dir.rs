//! A temporary folder for tests that put packages or finished builds in it.
use std::fs::Permissions;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// Only its owner can use it, and it is deleted with everything in it. Packages and builds have
/// read-only folders, which `TempDir` can't delete and leaves behind without an error.
pub(super) struct TestDir(tempfile::TempDir);

impl TestDir {
    pub(super) fn new() -> io::Result<Self> {
        let private = Permissions::from_mode(0o700);
        let dir = tempfile::Builder::new().permissions(private).tempdir()?;
        Ok(Self(dir))
    }

    pub(super) fn path(&self) -> &Path {
        self.0.path()
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let removed = jdix_relocate::remove_tree(self.path());
        assert!(removed.is_ok() || std::thread::panicking(), "{removed:?}");
    }
}

#[test]
fn a_test_leaves_no_read_only_folder() -> io::Result<()> {
    let dir = TestDir::new()?;
    let path = dir.path().to_owned();
    std::fs::create_dir_all(path.join("package/bin"))?;
    std::fs::set_permissions(path.join("package"), Permissions::from_mode(0o555))?;
    drop(dir);
    assert!(!path.exists());
    Ok(())
}
