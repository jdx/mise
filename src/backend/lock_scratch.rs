//! Where `mise lock` puts the release artifacts it downloads only to hash or verify, with
//! their checksum, provenance and signature files: aqua, the git forges, spm, the `http:`
//! and core-plugin downloads in `lockfile::generate`, and the check of a locked download all
//! use [`download_dir`].

use std::path::{Path, PathBuf};

use eyre::Result;

use crate::dirs;

/// `MISE_CACHE_DIR/lock-provenance`, which holds the directories [`download_dir`] makes.
fn root() -> PathBuf {
    dirs::CACHE.join("lock-provenance")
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
/// artifact. This copy is verified and thrown away, never reused, and `TempDir` cleanup is
/// best-effort: a crash or a failed delete strands a randomly named directory. At the root of
/// the persistent downloads directory nothing would ever collect it — not `mise cache clear`,
/// not the per-tool download cleanup. Under a named directory in the cache, ordinary cache
/// clearing sweeps it up.
pub(crate) fn download_dir() -> Result<tempfile::TempDir> {
    let scratch = root();
    crate::file::create_dir_all(&scratch)?;
    Ok(tempfile::tempdir_in(&scratch)?)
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

        // The scratch adds `\.tmpXXXXXX` and then a downloaded name; 64 is a modest allowance
        // for both, so this fires while a real name could still have fitted. That is the right
        // side to err on for a note that is only printed once something has already failed.
        const ALLOWANCE: usize = 64;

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
        // somewhere ordinary cache clearing reaches, because `TempDir` cleanup is best-effort
        // and an orphan under the persistent downloads directory would never be collected.
        let expected = dirs::CACHE.join("lock-provenance");
        let dir = download_dir().unwrap();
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
