//! Where `mise lock` puts the release artifacts it downloads only to hash or verify, with
//! their checksum, provenance and signature files: aqua, the git forges, spm, the `http:`
//! and core-plugin downloads in `lockfile::generate`, and the check of a locked download all
//! use [`download_dir`].

use std::path::{Path, PathBuf};

use jdx_err::Result;

use crate::dirs;

/// The name of the scratch root under `MISE_CACHE_DIR`.
pub(crate) const ROOT_NAME: &str = "lock-provenance";

/// `MISE_CACHE_DIR/lock-provenance`, which holds the directories [`download_dir`] makes.
/// Cache pruning leaves it alone (see [`download_dir`]).
pub(crate) fn root() -> PathBuf {
    dirs::CACHE.join(ROOT_NAME)
}

/// A scratch directory for one lock-time download, under `MISE_CACHE_DIR/lock-provenance`.
///
/// Deliberately not `TEMP`. A lockfile is a committed artifact, so its contents must not
/// depend on where a machine happens to point `TEMP` — and they did: on Windows a `TEMP`
/// deep enough to push this download past `MAX_PATH` made the download fail, which drops
/// `provenance` for the current platform from the generated lockfile. On Linux `/tmp` is
/// often a small tmpfs, and `mise lock` verifies every target platform's artifact, several
/// at once: for a few large tools that is gigabytes, which filled it (#16968).
///
/// Deliberately not `MISE_DOWNLOADS_DIR` either, though that is where install puts the same
/// artifact. This copy is verified and thrown away, never reused.
///
/// The directory is made in this process's folder under the root, claimed the way the HTTP
/// client claims its download staging ([`crate::http::claimed_scratch`]): held through a
/// lock while the process runs, deleted when it exits, and deleted by the next `mise lock`
/// once its process is gone, however it ended. That lifetime is why cache pruning skips the
/// root: no file time shows that a stalled download or a long provenance check is still in
/// use. The directory is deleted on drop.
///
/// Owner-only, since it can hold a private release (a GitHub token fetches it) and what
/// is extracted from it, and the cache may be readable by others.
pub(crate) fn download_dir() -> Result<tempfile::TempDir> {
    Ok(owner_only_dir_in(&crate::http::claimed_scratch(&root())?)?)
}

#[cfg(unix)]
fn owner_only_dir_in(parent: &Path) -> std::io::Result<tempfile::TempDir> {
    use std::os::unix::fs::PermissionsExt;
    tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(parent)
}

/// The folder inherits its ACL from the cache, which is under the user's profile.
#[cfg(not(unix))]
fn owner_only_dir_in(parent: &Path) -> std::io::Result<tempfile::TempDir> {
    tempfile::tempdir_in(parent)
}

/// A note about the scratch directory's length, appended when lock-time verification fails.
///
/// Moving the scratch out of `TEMP` removed one environment variable from the answer, not the
/// arithmetic: `MISE_CACHE_DIR` is configurable too, and past `MAX_PATH` the download comes back
/// as a bare `os error 3` while the lockfile quietly loses `provenance` for this platform.
/// Measured on 2026.8.6: with the cache at 200 characters `mise install` and `mise lock` both
/// still exit 0, so nothing else fails at that depth to suggest why.
///
/// This deliberately annotates the *failure* rather than predicting it. Several files land in
/// that directory — the artifact and its `.mise-part.json` sidecar, a checksum file, a
/// provenance or signature file — with names taken from URLs, and a check on any one of them
/// passes while a later one is longer. Reporting after the fact covers all of them.
pub(crate) fn length_hint() -> String {
    length_hint_for(&root())
}

/// Split out from [`length_hint`] so it can be tested without depending on wherever the
/// machine running the tests happens to keep its cache.
fn length_hint_for(root: &Path) -> String {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;

        // The scratch adds `\pXXXXXX\.tmpXXXXXX` and then a downloaded name; 72 is a modest
        // allowance for them, so this fires while a real name could still have fitted. That is
        // the right side to err on for a note that is only printed once something has already
        // failed.
        const ALLOWANCE: usize = 72;

        let len = root.as_os_str().encode_wide().count();
        if len + ALLOWANCE >= crate::file::MAX_PATH {
            return format!(
                "\nthe download directory is {len} characters ({}) and Windows stops at {}, \
                 which may be the reason — point MISE_CACHE_DIR at a shorter directory",
                crate::file::display_path(root),
                crate::file::MAX_PATH,
            );
        }
    }
    #[cfg(not(windows))]
    let _ = root;
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lock_time_download_lands_in_a_sweepable_cache_directory() {
        // Two things at once. A lockfile is a committed artifact, so what `mise lock` writes
        // must not depend on where the machine points TEMP — and the scratch has to sit
        // somewhere `mise cache clear` and later claims reach, because `TempDir` cleanup is
        // best-effort and an orphan under the persistent downloads directory would never be
        // collected.
        let expected = dirs::CACHE.join("lock-provenance");
        let dir = download_dir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = dir.path().metadata().unwrap().permissions().mode();
            assert_eq!(
                mode & 0o077,
                0,
                "the scratch is readable by others: {mode:o}"
            );
        }
        assert!(
            dir.path().starts_with(&expected),
            "expected {} to be under {}",
            dir.path().display(),
            expected.display()
        );
    }

    #[test]
    fn an_ordinary_cache_path_gets_no_length_note() {
        // The note is only worth printing when length is a plausible explanation, so on a
        // normal machine it must stay out of the way. On unix it never appears at all.
        let root = PathBuf::from(r"C:\Users\u\AppData\Local\Temp\mise\lock-provenance");
        assert_eq!(length_hint_for(&root), "");
    }

    #[test]
    #[cfg(windows)]
    fn a_deep_cache_path_says_which_variable_to_change() {
        // Measured: at a 200-character cache, `mise install` and `mise lock` both still exit
        // 0, so a failure here comes with no other signal about why.
        let root = PathBuf::from(format!(r"C:\{}", "d".repeat(200)));
        let hint = length_hint_for(&root);
        assert!(hint.contains("MISE_CACHE_DIR"), "{hint}");
        assert!(hint.contains("260"), "{hint}");
    }
}
