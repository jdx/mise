//! Readable names for the checkouts of a repository.

use std::ffi::OsStr;
use std::path::Path;

use jdx_err::{Result, bail};

use super::{linked_worktree_root, registered_worktree_gitdir, resolve_checkout_path};

/// The name of a main checkout, and of a directory outside a linked worktree.
const MAIN: &str = "main";

/// Longest name by default. Postgres cuts names at 63 bytes and a DNS label
/// holds as many, so this leaves 23 for what a project puts around the name.
pub const WORKTREE_NAME_MAX_LENGTH: usize = 40;

/// Shortest limit accepted: a hash with a few readable characters before it.
const MIN_MAX_LENGTH: usize = 16;

/// Hexadecimal digits of the path's hash in a name that has one.
const HASH_LENGTH: usize = 8;

/// A name for the checkout holding `path`, for a database, a container or a
/// host: `main` unless it is in a linked worktree, otherwise the worktree's
/// directory name in `a-z`, `0-9` and `_`, at most `max_length` characters.
/// The `worktree_name` template filter returns it.
///
/// No two worktrees of a repository share a name, and none is called `main`.
/// A name depends only on its own worktree, so adding or removing another one
/// never changes it. That rules out adding a hash only when two names
/// collide: instead, a directory name stands without one when no other
/// worktree can get the same result, whatever it is called, and every other
/// name ends with a hash of the worktree's path.
pub fn worktree_name(path: &Path, max_length: usize) -> Result<String> {
    if max_length < MIN_MAX_LENGTH {
        bail!("max_length must be at least {MIN_MAX_LENGTH}, not {max_length}");
    }
    let path = resolve_checkout_path(path);
    let Some(root) = linked_worktree_root(&path) else {
        return Ok(MAIN.to_string());
    };
    let directory = root.file_name().unwrap_or_default();
    if let Some(name) = directory.to_str()
        && name.len() <= max_length
        && stands_alone(name)
        && owns_directory_name(root, directory)
    {
        return Ok(name.replace('-', "_"));
    }
    Ok(hashed_name(root, &directory.to_string_lossy(), max_length))
}

/// Whether the repository registered `root` under its directory's own name.
///
/// Two worktrees can be in directories of the same name, but git gives each
/// its own entry in `<common>/worktrees`: the first gets the directory's name
/// and later ones a number after it. An entry keeps its name for as long as
/// the worktree exists, so at most one worktree has this claim at a time.
fn owns_directory_name(root: &Path, directory: &OsStr) -> bool {
    registered_worktree_gitdir(&root.join(".git"))
        .is_some_and(|entry| entry.file_name() == Some(directory))
}

/// Whether only this directory name turns into its result: words of `a-z` and
/// `0-9` with one `-` between them, which becomes `_`. A name that has a `_`
/// itself, an upper case letter or anything else could meet one of these, so
/// it needs a hash. So do `main` and a name that looks like it has a hash.
fn stands_alone(name: &str) -> bool {
    let is_word = |word: &str| {
        !word.is_empty()
            && word
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    };
    let ends_like_a_hash = name.rsplit_once('-').is_some_and(|(_, last)| {
        last.len() == HASH_LENGTH && last.bytes().all(|b| b.is_ascii_hexdigit())
    });
    name != MAIN && !ends_like_a_hash && name.split('-').all(is_word)
}

/// What is readable of the directory's name, and a hash of the whole path.
fn hashed_name(root: &Path, directory: &str, max_length: usize) -> String {
    let mut readable = String::new();
    for c in directory.chars().map(|c| c.to_ascii_lowercase()) {
        if c.is_ascii_alphanumeric() {
            readable.push(c);
        } else if !readable.is_empty() && !readable.ends_with('_') {
            readable.push('_');
        }
    }
    // ASCII only, so any length is a character boundary.
    readable.truncate(max_length - HASH_LENGTH - 1);
    let readable = match readable.trim_end_matches('_') {
        "" => "wt",
        readable => readable,
    };
    // These names outlive a mise release, in databases for one, so the hash is
    // one whose value is specified, unlike `hash_to_str`.
    let hash = blake3::hash(root.as_os_str().as_encoded_bytes()).to_hex();
    format!("{readable}_{}", &hash[..HASH_LENGTH])
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    /// What `git worktree add <root>` leaves behind, with `entry` as the name
    /// git picked in the shared git dir.
    fn add_worktree(common: &Path, entry: &str, root: &Path) {
        let gitdir = common.join("worktrees").join(entry);
        std::fs::create_dir_all(&gitdir).unwrap();
        std::fs::create_dir_all(root).unwrap();
        std::fs::write(common.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(gitdir.join("commondir"), "../..\n").unwrap();
        std::fs::write(
            gitdir.join("gitdir"),
            format!("{}\n", root.join(".git").display()),
        )
        .unwrap();
        std::fs::write(root.join(".git"), format!("gitdir: {}\n", gitdir.display())).unwrap();
    }

    struct Repo {
        base: PathBuf,
        common: PathBuf,
        _tmp: tempfile::TempDir,
    }

    impl Repo {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().canonicalize().unwrap();
            let common = base.join("repo/.git");
            std::fs::create_dir_all(&common).unwrap();
            std::fs::write(common.join("HEAD"), "ref: refs/heads/main\n").unwrap();
            Self {
                base,
                common,
                _tmp: tmp,
            }
        }

        /// The name of a new worktree in `directory`, registered as `entry`.
        fn add_as(&self, entry: &str, directory: &str) -> String {
            let root = self.base.join(directory);
            add_worktree(&self.common, entry, &root);
            name(&root)
        }

        fn add(&self, directory: &str) -> String {
            self.add_as(directory, directory)
        }
    }

    fn name(path: &Path) -> String {
        worktree_name(path, WORKTREE_NAME_MAX_LENGTH).unwrap()
    }

    #[track_caller]
    fn assert_hashed(name: &str, readable: &str) {
        let (start, hash) = name.rsplit_once('_').unwrap();
        assert_eq!(start, readable, "{name}");
        assert_eq!(hash.len(), HASH_LENGTH, "{name}");
        assert!(hash.bytes().all(|b| b.is_ascii_hexdigit()), "{name}");
    }

    #[test]
    fn main_checkout_and_directories_outside_git_are_main() {
        let repo = Repo::new();
        std::fs::create_dir_all(repo.base.join("repo/packages/api")).unwrap();
        assert_eq!(name(&repo.base.join("repo")), "main");
        assert_eq!(name(&repo.base.join("repo/packages/api")), "main");
        assert_eq!(name(&repo.base), "main");
        assert_eq!(name(&repo.base.join("missing")), "main");
    }

    #[test]
    fn a_worktree_has_its_directory_name() {
        let repo = Repo::new();
        assert_eq!(repo.add("fix-login"), "fix_login");
        // a digit may come first: a prefix usually goes before the name
        assert_eq!(repo.add("18053-names"), "18053_names");
        // a path in the worktree gives the worktree's name
        let sub = repo.base.join("fix-login/packages/api");
        std::fs::create_dir_all(&sub).unwrap();
        assert_eq!(name(&sub), "fix_login");
        assert_eq!(name(&sub.join("missing")), "fix_login");
    }

    #[test]
    fn a_worktree_of_a_bare_repository_has_its_directory_name() {
        let repo = Repo::new();
        let bare = repo.base.join("bare.git");
        let root = repo.base.join("topic");
        add_worktree(&bare, "topic", &root);
        assert_eq!(name(&root), "topic");
    }

    #[test]
    fn names_that_clean_to_the_same_differ() {
        let repo = Repo::new();
        assert_eq!(repo.add("fix-login"), "fix_login");
        let mut names = vec!["fix_login".to_string()];
        for directory in [
            "fix_login",
            "fix.login",
            "fix--login",
            "-fix-login",
            "fix login",
        ] {
            let name = repo.add(directory);
            assert_hashed(&name, "fix_login");
            assert!(!names.contains(&name), "{name}");
            names.push(name);
        }
        // the first one keeps its name, now that others are close to it
        assert_eq!(name(&repo.base.join("fix-login")), "fix_login");
    }

    #[test]
    fn a_worktree_called_main_is_not_the_main_checkout() {
        let repo = Repo::new();
        assert_hashed(&repo.add_as("main", "wt/main"), "main");
        assert_hashed(&repo.add("MAIN-"), "main");
    }

    #[test]
    fn directories_of_the_same_name_differ() {
        let repo = Repo::new();
        // git numbers the entry of the second one
        assert_eq!(repo.add_as("fix", "a/fix"), "fix");
        assert_hashed(&repo.add_as("fix1", "b/fix"), "fix");
        // so this one is not `fix1` to git
        assert_hashed(&repo.add_as("fix11", "fix1"), "fix1");
        assert_eq!(name(&repo.base.join("a/fix")), "fix");
        // a copy of a worktree is not the one the repository registered
        let copy = repo.base.join("c/fix");
        std::fs::create_dir_all(&copy).unwrap();
        std::fs::copy(repo.base.join("a/fix/.git"), copy.join(".git")).unwrap();
        assert_hashed(&name(&copy), "fix");
    }

    #[test]
    fn a_directory_cannot_take_the_hashed_name_of_another() {
        let repo = Repo::new();
        let hashed = repo.add("fix_login");
        let lookalike = repo.add(&hashed.replace('_', "-"));
        assert_ne!(lookalike, hashed);
        assert_hashed(&lookalike, &hashed);
    }

    #[test]
    fn other_characters_are_replaced() {
        let repo = Repo::new();
        assert_hashed(&repo.add("JIRA-12.Fix"), "jira_12_fix");
        assert_hashed(&repo.add("caf\u{e9} cr\u{e8}me"), "caf_cr_me");
        assert_hashed(&repo.add("\u{4fee}\u{6b63}"), "wt");
    }

    #[test]
    fn long_names_are_cut_and_keep_a_hash() {
        let repo = Repo::new();
        let fits = "a".repeat(WORKTREE_NAME_MAX_LENGTH);
        assert_eq!(repo.add(&fits), fits);
        let long = format!("{fits}b");
        let first = repo.add(&long);
        assert_eq!(first.len(), WORKTREE_NAME_MAX_LENGTH);
        assert_hashed(&first, &fits[..31]);
        assert_ne!(first, repo.add(&format!("{fits}c")));

        let root = repo.base.join(&long);
        assert_eq!(worktree_name(&root, 41).unwrap(), long);
        assert_eq!(worktree_name(&root, 16).unwrap().len(), 16);
        let err = worktree_name(&root, 15).unwrap_err().to_string();
        assert!(err.contains("at least 16"), "{err}");
        // the limit is checked in the main checkout too, not first in a worktree
        assert!(worktree_name(&repo.base, 15).is_err());

        // no separator is left before the hash's own
        repo.add("abcdef-ghijklmno");
        let root = repo.base.join("abcdef-ghijklmno-p");
        add_worktree(&repo.common, "abcdef-ghijklmno-p", &root);
        assert_hashed(&worktree_name(&root, 16).unwrap(), "abcdef");
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_to_a_worktree_has_the_same_name() {
        let repo = Repo::new();
        let hashed = repo.add("fix_login");
        let link = repo.base.join("link");
        std::os::unix::fs::symlink(repo.base.join("fix_login"), &link).unwrap();
        assert_eq!(name(&link), hashed);
        // also below it, where nothing exists yet
        assert_eq!(name(&link.join("missing/dir")), hashed);
        let slot = super::super::worktree_slot(&link.join("missing"));
        std::fs::create_dir(link.join("missing")).unwrap();
        assert_eq!(super::super::worktree_slot(&link.join("missing")), slot);

        // `..` after a link is the parent of the directory the link names
        let child = repo.base.join("fix_login/child");
        std::fs::create_dir(&child).unwrap();
        let alias = repo.base.join("alias");
        std::os::unix::fs::symlink(&child, &alias).unwrap();
        assert_eq!(name(&alias.join("../later")), hashed);
        std::fs::create_dir(repo.base.join("fix_login/later")).unwrap();
        assert_eq!(name(&alias.join("../later")), hashed);
        // and after a missing directory it is the one holding that
        assert_eq!(name(&alias.join("gone/../../gone")), hashed);
        assert_eq!(name(&alias.join("gone/../../../gone")), "main");
        // a link is followed after one too
        assert_eq!(name(&repo.base.join("gone/../link/gone")), hashed);
        std::fs::create_dir(repo.base.join("gone")).unwrap();
        assert_eq!(name(&repo.base.join("gone/../link/gone")), hashed);

        // a link to what does not exist yet leads to the same checkout
        for (link, target) in [
            ("absolute", repo.base.join("fix_login/a")),
            ("relative", PathBuf::from("fix_login/b/../c")),
        ] {
            let link = repo.base.join(link);
            std::os::unix::fs::symlink(&target, &link).unwrap();
            assert_eq!(name(&link), hashed);
            assert_eq!(name(&link.join("data")), hashed);
            std::fs::create_dir_all(repo.base.join(&target)).unwrap();
            assert_eq!(name(&link.join("data")), hashed);
        }
        // and one that leads nowhere ends
        std::os::unix::fs::symlink("loop", repo.base.join("loop")).unwrap();
        assert_eq!(name(&repo.base.join("loop/data")), "main");
    }
}
