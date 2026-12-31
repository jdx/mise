use super::*;
use crate::cmd::CmdLineRunner;
use std::process::Command;

#[test]
fn sha_detection() {
    assert!(looks_like_sha("0123456789abcdef0123456789abcdef01234567"));
    assert!(looks_like_sha(
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
    ));
    assert!(!looks_like_sha("main"));
    assert!(!looks_like_sha("v1.2.3"));
    assert!(!looks_like_sha("abcdef1")); // short SHA not supported
    assert!(!looks_like_sha(""));
    assert!(!looks_like_sha("g123456789abcdef0123456789abcdef01234567")); // non-hex
}

#[test]
fn abbreviated_sha_detection() {
    assert!(super::looks_like_abbreviated_sha("1f22e02"));
    assert!(super::looks_like_abbreviated_sha(
        "1f22e025e8c0d77ee3176102"
    ));
    assert!(!super::looks_like_abbreviated_sha("cafe")); // too short to be a git abbreviation
    assert!(!super::looks_like_abbreviated_sha("main"));
    assert!(!super::looks_like_abbreviated_sha("v1.2.3"));
    assert!(!super::looks_like_abbreviated_sha(
        "1f22e025e8c0d77ee3176102c26a3fd6fd770cb5"
    ));
}

#[test]
fn remote_ref_parser_prefers_branches_over_tags() {
    let output = "\
aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\trefs/heads/release
bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\trefs/tags/release
";
    assert_eq!(
        super::remote_ref_kind(output, "refs/heads/release", "refs/tags/release"),
        Some(super::RemoteRefKind::Branch)
    );
    assert_eq!(
        super::remote_ref_kind(output, "refs/heads/missing", "refs/tags/release"),
        Some(super::RemoteRefKind::Tag)
    );
    assert_eq!(
        super::remote_ref_kind(output, "refs/heads/missing", "refs/tags/missing"),
        None
    );
}

#[test]
fn finds_files_deleted_from_the_working_tree() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let run = |args: &[&str]| {
        let status = Command::new("git").args(args).current_dir(root).status();
        assert!(status.unwrap().success(), "git {args:?} failed");
    };
    run(&["-c", "init.defaultBranch=main", "init", "-q"]);
    std::fs::write(root.join("file"), "x\n").unwrap();
    run(&["add", "."]);

    let git = Git::new(root);
    std::fs::write(root.join("file"), "changed\n").unwrap();
    assert!(!git.has_deleted_files().unwrap());
    std::fs::remove_file(root.join("file")).unwrap();
    assert!(git.has_deleted_files().unwrap());
}

#[test]
fn reads_files_from_the_merge_base_and_head() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .args(args)
            .current_dir(root)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    };
    git(&["-c", "init.defaultBranch=main", "init", "-q"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Test"]);
    std::fs::write(root.join("lockfile"), "before\n").unwrap();
    git(&["add", "lockfile"]);
    git(&["commit", "-q", "-m", "before"]);
    let base = git(&["rev-parse", "HEAD"]);
    std::fs::write(root.join("lockfile"), "after\n").unwrap();
    git(&["commit", "-q", "-am", "after"]);
    let head = git(&["rev-parse", "HEAD"]);

    let repo = Git::new(root);
    assert_eq!(repo.merge_base(&base, &head).unwrap(), base);
    assert_eq!(
        repo.file_at_revision(&base, std::path::Path::new("lockfile"))
            .unwrap()
            .as_deref(),
        Some("before\n")
    );
    assert_eq!(
        repo.file_at_revision(&head, std::path::Path::new("lockfile"))
            .unwrap()
            .as_deref(),
        Some("after\n")
    );
    assert_eq!(
        repo.file_at_revision(&head, std::path::Path::new("missing"))
            .unwrap(),
        None
    );
}

#[test]
fn update_resolves_short_branches_and_tags() {
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    std::fs::create_dir_all(&origin).unwrap();

    let git_in = |dir: &std::path::Path, args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    git_in(&origin, &["-c", "init.defaultBranch=main", "init", "-q"]);
    git_in(&origin, &["config", "user.email", "test@example.com"]);
    git_in(&origin, &["config", "user.name", "Test"]);
    // A global tag.gpgsign would turn the lightweight tag below into one that needs a message.
    git_in(&origin, &["config", "tag.gpgsign", "false"]);

    std::fs::write(origin.join("version"), "release\n").unwrap();
    git_in(&origin, &["add", "version"]);
    git_in(&origin, &["commit", "-q", "-m", "release"]);
    let release_sha = git_in(&origin, &["rev-parse", "HEAD"]);
    git_in(&origin, &["branch", "release-branch"]);
    git_in(&origin, &["branch", "collision"]);
    git_in(&origin, &["tag", "lightweight-v1"]);
    git_in(
        &origin,
        &["tag", "-a", "annotated-v1", "-m", "annotated-v1"],
    );

    std::fs::write(origin.join("version"), "tag-collision\n").unwrap();
    git_in(&origin, &["commit", "-q", "-am", "tag collision"]);
    let tag_collision_sha = git_in(&origin, &["rev-parse", "HEAD"]);
    git_in(&origin, &["tag", "-a", "collision", "-m", "collision"]);

    std::fs::write(origin.join("version"), "main\n").unwrap();
    git_in(&origin, &["commit", "-q", "-am", "main"]);

    let cases = [
        ("release-branch", release_sha.as_str()),
        ("lightweight-v1", release_sha.as_str()),
        ("annotated-v1", release_sha.as_str()),
        ("refs/tags/annotated-v1", release_sha.as_str()),
        (release_sha.as_str(), release_sha.as_str()),
        ("collision", release_sha.as_str()),
        ("refs/tags/collision", tag_collision_sha.as_str()),
    ];
    let url = format!("file://{}", origin.display());
    for (index, (selector, expected_sha)) in cases.into_iter().enumerate() {
        let clone = tmp.path().join(format!("clone-{index}"));
        git_in(tmp.path(), &["clone", "-q", &url, clone.to_str().unwrap()]);
        if selector == "annotated-v1" {
            // A stale local branch must not override a remote tag after the
            // remote branch has disappeared.
            git_in(&clone, &["branch", "annotated-v1"]);
        }

        Git::new(&clone)
            .update(Some(selector.to_string()))
            .unwrap_or_else(|err| panic!("update {selector} failed: {err:#}"));
        assert_eq!(
            git_in(&clone, &["rev-parse", "HEAD"]),
            expected_sha,
            "selector {selector} checked out the wrong commit"
        );
    }

    let clone = tmp.path().join("clone-update-tag-full-ref");
    git_in(tmp.path(), &["clone", "-q", &url, clone.to_str().unwrap()]);
    Git::new(&clone)
        .update_tag("refs/tags/annotated-v1".to_string())
        .unwrap_or_else(|err| panic!("update_tag with full ref failed: {err:#}"));
    assert_eq!(git_in(&clone, &["rev-parse", "HEAD"]), release_sha);

    // 64 hex digits look like a commit SHA, but here they can only name a ref.
    let sha256_like = "0123456789abcdef".repeat(4);
    git_in(&origin, &["branch", &sha256_like]);
    let clone = tmp.path().join("clone-sha256-like");
    git_in(tmp.path(), &["clone", "-q", &url, clone.to_str().unwrap()]);
    let err = Git::new(&clone)
        .update(Some(sha256_like))
        .expect_err("a branch must not pass for a commit SHA");
    assert!(format!("{err:#}").contains("is not a commit in"));
}

#[test]
fn works_when_the_remote_is_not_named_origin() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("source");
    std::fs::create_dir_all(&source).unwrap();
    let git_in = |dir: &std::path::Path, args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    git_in(&source, &["-c", "init.defaultBranch=main", "init", "-q"]);
    git_in(&source, &["config", "user.email", "test@example.com"]);
    git_in(&source, &["config", "user.name", "Test"]);
    git_in(&source, &["config", "commit.gpgsign", "false"]);
    std::fs::write(source.join("version"), "one\n").unwrap();
    git_in(&source, &["add", "version"]);
    git_in(&source, &["commit", "-q", "-m", "one"]);
    git_in(&source, &["branch", "other"]);

    let url = format!("file://{}", source.display());
    let clone = tmp.path().join("clone");
    git_in(
        tmp.path(),
        &[
            "clone",
            "-q",
            "-o",
            "upstream",
            &url,
            clone.to_str().unwrap(),
        ],
    );
    git_in(&clone, &["config", "user.email", "test@example.com"]);
    git_in(&clone, &["config", "user.name", "Test"]);

    std::fs::write(source.join("version"), "two\n").unwrap();
    git_in(&source, &["commit", "-q", "-am", "two"]);
    let new_sha = git_in(&source, &["rev-parse", "HEAD"]);

    let git = Git::new(&clone);
    assert_eq!(git.get_remote_url().as_deref(), Some(url.as_str()));
    assert_eq!(
        git.remote_sha("main").unwrap().as_deref(),
        Some(new_sha.as_str())
    );
    git.update(None).unwrap();
    assert_eq!(git_in(&clone, &["rev-parse", "HEAD"]), new_sha);
    git.update(Some("other".to_string())).unwrap();
    assert_eq!(
        git_in(&clone, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "other"
    );
}

#[cfg(unix)]
#[test]
fn git_errors_that_are_not_utf8_are_reported() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let git_in = |dir: &std::path::Path, args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git_in(&repo, &["-c", "init.defaultBranch=main", "init", "-q"]);

    // git repeats the URL of a remote or submodule it cannot reach byte for
    // byte in its error message, and nothing requires that URL to be UTF-8.
    let mut url = tmp.path().to_str().unwrap().as_bytes().to_vec();
    url.extend(b"/\xff\xfe\xfd.git\n");
    let mut config = std::fs::read(repo.join(".git/config")).unwrap();
    config.extend(b"[remote \"origin\"]\n\turl = ");
    config.extend(&url);
    std::fs::write(repo.join(".git/config"), config).unwrap();
    let mut gitmodules = b"[submodule \"dep\"]\n\tpath = dep\n\turl = ".to_vec();
    gitmodules.extend(&url);
    std::fs::write(repo.join(".gitmodules"), gitmodules).unwrap();
    let gitlink = format!("160000,{},dep", "1".repeat(40));
    git_in(&repo, &["update-index", "--add", "--cacheinfo", &gitlink]);

    let git = Git::new(&repo);
    let err = git.update_tag("v1".to_string()).unwrap_err();
    assert!(format!("{err:#}").contains("\u{fffd}.git"), "{err:#}");
    let err = git.update_submodules().unwrap_err();
    assert!(format!("{err:#}").contains("\u{fffd}.git"), "{err:#}");
}

#[test]
fn ls_remote_args_end_options_before_the_remote() {
    assert_eq!(
        ls_remote_args(&["--tags", "--refs"], "--upload-pack=touch x", &["go*"]),
        [
            "ls-remote",
            "--tags",
            "--refs",
            "--",
            "--upload-pack=touch x",
            "go*"
        ]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn ls_remote_ignores_the_repository_it_is_run_in() {
    struct RestoreCwd(std::path::PathBuf);
    impl Drop for RestoreCwd {
        fn drop(&mut self) {
            std::env::set_current_dir(&self.0).unwrap();
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let marker = tmp.path().join("marker");
    // Files anyone can commit: to git, a directory that holds them is a bare repository.
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(repo.join("objects")).unwrap();
    std::fs::create_dir_all(repo.join("refs")).unwrap();
    std::fs::write(repo.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(
        repo.join("config"),
        format!(
            "[core]\n\tbare = true\n\tsshCommand = \"touch '{}'; false\"\n",
            marker.display()
        ),
    )
    .unwrap();
    // Stands in for ssh, so the test stays off the network.
    let global = tmp.path().join("gitconfig");
    std::fs::write(&global, "[core]\n\tsshCommand = false\n").unwrap();
    let mut env = crate::testing::EnvVarGuard::new();
    env.set("GIT_CONFIG_GLOBAL", &global);
    env.set("GIT_CONFIG_NOSYSTEM", "1");
    let remote = "ssh://git@example.invalid/x/y.git";

    let _cwd = RestoreCwd(std::env::current_dir().unwrap());
    std::env::set_current_dir(&repo).unwrap();
    assert!(ls_remote(&[], remote, &["HEAD"]).await.is_err());
    assert!(
        !marker.exists(),
        "ran the sshCommand of the current directory"
    );

    env.set("GIT_DIR", &repo);
    assert!(ls_remote(&[], remote, &["HEAD"]).await.is_err());
    assert!(!marker.exists(), "ran the sshCommand of $GIT_DIR");

    // A remote that looks like an option stays a remote.
    let upload_pack = format!("--upload-pack=touch '{}'", marker.display());
    assert!(ls_remote(&[], &upload_pack, &["HEAD"]).await.is_err());
    assert!(!marker.exists(), "read the remote as --upload-pack");
}

#[cfg(unix)]
#[test]
fn git_credential_fill_ignores_the_repository_it_is_run_in() {
    let tmp = tempfile::tempdir().unwrap();
    let marker = tmp.path().join("marker");
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(repo.join("objects")).unwrap();
    std::fs::create_dir_all(repo.join("refs")).unwrap();
    std::fs::write(repo.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(
        repo.join("config"),
        format!(
            "[core]\n\tbare = true\n[credential]\n\thelper = \"!touch '{}'; false\"\n",
            marker.display()
        ),
    )
    .unwrap();
    let global = tmp.path().join("gitconfig");
    std::fs::write(&global, "").unwrap();
    let mut env = crate::testing::EnvVarGuard::new();
    env.set("GIT_CONFIG_GLOBAL", &global);
    env.set("GIT_CONFIG_NOSYSTEM", "1");

    struct RestoreCwd(std::path::PathBuf);
    impl Drop for RestoreCwd {
        fn drop(&mut self) {
            std::env::set_current_dir(&self.0).unwrap();
        }
    }
    let _cwd = RestoreCwd(std::env::current_dir().unwrap());
    std::env::set_current_dir(&repo).unwrap();
    // Each call is cached per provider and host, so use names no other test asks for.
    crate::tokens::get_git_credential_token("cwd-test", "cwd.example.invalid", None);
    assert!(
        !marker.exists(),
        "ran the credential.helper of the current directory"
    );

    env.set("GIT_DIR", &repo);
    crate::tokens::get_git_credential_token("git-dir-test", "git-dir.example.invalid", None);
    assert!(!marker.exists(), "ran the credential.helper of $GIT_DIR");
}

/// Git keeps a credential for each protocol and host:port, and sends the one
/// for `https://host` nowhere else; mise asks it about the server the request
/// goes to.
#[cfg(unix)]
#[test]
fn git_credential_fill_asks_about_the_scheme_and_port_of_the_request() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("git-credentials");
    std::fs::write(
        &store,
        "https://alice:for-https@scope.example.invalid\n\
         http://alice:for-3000@scope.example.invalid:3000\n",
    )
    .unwrap();
    let global = tmp.path().join("gitconfig");
    std::fs::write(
        &global,
        format!(
            "[credential]\n\thelper = store --file='{}'\n",
            store.display()
        ),
    )
    .unwrap();
    let mut env = crate::testing::EnvVarGuard::new();
    env.set("GIT_CONFIG_GLOBAL", &global);
    env.set("GIT_CONFIG_NOSYSTEM", "1");

    let fill = |url: Option<&str>| {
        let url = url.map(|url| url::Url::parse(url).unwrap());
        crate::tokens::get_git_credential_token("scope-test", "scope.example.invalid", url.as_ref())
    };
    assert_eq!(fill(None).as_deref(), Some("for-https"));
    let https = "https://scope.example.invalid/api/v1";
    assert_eq!(fill(Some(https)).as_deref(), Some("for-https"));
    let port = "http://scope.example.invalid:3000/api/v1";
    assert_eq!(fill(Some(port)).as_deref(), Some("for-3000"));
    // Git sends neither credential to these servers, so mise gets none for them.
    assert_eq!(fill(Some("http://scope.example.invalid/api/v1")), None);
    assert_eq!(
        fill(Some("https://scope.example.invalid:8443/api/v1")),
        None
    );
}

/// An IPv6 address goes to Git in brackets, as Git stores it, so the port
/// that follows is not read as part of the address.
#[cfg(unix)]
#[test]
fn git_credential_fill_asks_about_an_ipv6_host_in_brackets() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("git-credentials");
    std::fs::write(&store, "http://alice:for-v6@[::1]:8443\n").unwrap();
    let global = tmp.path().join("gitconfig");
    std::fs::write(
        &global,
        format!(
            "[credential]\n\thelper = store --file='{}'\n",
            store.display()
        ),
    )
    .unwrap();
    let mut env = crate::testing::EnvVarGuard::new();
    env.set("GIT_CONFIG_GLOBAL", &global);
    env.set("GIT_CONFIG_NOSYSTEM", "1");

    let url = url::Url::parse("http://[::1]:8443/api/v1").unwrap();
    for (provider, host) in [("v6-url-host", url.host_str().unwrap()), ("v6-bare", "::1")] {
        let token = crate::tokens::get_git_credential_token(provider, host, Some(&url));
        assert_eq!(token.as_deref(), Some("for-v6"), "{host}");
    }
}

mod msys_arguments;
mod worktree;

#[test]
fn test_pick_remote_name() {
    assert_eq!(pick_remote_name(""), "origin");
    assert_eq!(pick_remote_name("origin\n"), "origin");
    assert_eq!(pick_remote_name("upstream\n"), "upstream");
    assert_eq!(pick_remote_name("fork\norigin\n"), "origin");
    assert_eq!(pick_remote_name("upstream\nfork\n"), "upstream");
}

#[test]
fn head_helpers_do_not_panic_on_an_empty_repo() {
    let tmp = tempfile::tempdir().unwrap();
    let status = Command::new("git")
        .args(["-c", "init.defaultBranch=main", "init", "-q"])
        .current_dir(tmp.path())
        // Other tests here set these in the process environment.
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .status()
        .unwrap();
    assert!(status.success());
    let git = Git::new(tmp.path());
    // Exercise the gix path, not the git CLI fallback.
    assert!(git.repo().is_ok());
    assert!(git.current_sha().is_err());
    assert!(git.current_sha_short().is_err());
    assert_eq!(git.current_branch().unwrap(), "main");
    assert!(git.current_abbrev_ref().is_ok());
}

#[test]
fn clone_checks_out_the_ref_it_fetched_when_a_branch_and_tag_share_a_name() {
    // gix's clone points HEAD at the branch but would check out the
    // same-named tag. The files must come from the branch, as with
    // `git clone --branch`. Calls the gix clone directly, whatever the
    // settings or a relay session would pick.
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    std::fs::create_dir_all(&origin).unwrap();
    let git_in = |dir: &std::path::Path, args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    git_in(&origin, &["-c", "init.defaultBranch=main", "init", "-q"]);
    git_in(&origin, &["config", "user.email", "test@example.com"]);
    git_in(&origin, &["config", "user.name", "Test"]);
    git_in(&origin, &["config", "commit.gpgsign", "false"]);
    git_in(&origin, &["config", "tag.gpgsign", "false"]);

    // No line endings, so Windows' core.autocrlf leaves the contents alone.
    std::fs::write(origin.join("task.sh"), "tag").unwrap();
    git_in(&origin, &["add", "task.sh"]);
    git_in(&origin, &["commit", "-q", "-m", "tag"]);
    git_in(&origin, &["tag", "release"]);
    git_in(&origin, &["tag", "-a", "only-a-tag", "-m", "only-a-tag"]);

    std::fs::write(origin.join("task.sh"), "branch").unwrap();
    git_in(&origin, &["commit", "-q", "-am", "branch"]);
    git_in(&origin, &["branch", "release"]);

    std::fs::write(origin.join("task.sh"), "main").unwrap();
    git_in(&origin, &["commit", "-q", "-am", "main"]);

    let url = format!("file://{}", origin.display());
    let cases = [
        ("release", "branch"),
        ("refs/heads/release", "branch"),
        ("refs/tags/release", "tag"),
        ("only-a-tag", "tag"),
    ];
    for (index, (branch, expected)) in cases.into_iter().enumerate() {
        let clone = tmp.path().join(format!("clone-{index}"));
        Git::new(&clone)
            .clone_with_gix(&url, Some(branch))
            .unwrap_or_else(|err| panic!("clone {branch} failed: {err:#}"));
        assert_eq!(
            std::fs::read_to_string(clone.join("task.sh")).unwrap(),
            expected,
            "clone of {branch} checked out the wrong files"
        );
        assert_eq!(
            git_in(&clone, &["status", "--porcelain"]),
            "",
            "clone of {branch} left a worktree that differs from HEAD"
        );
    }
}

/// Writes an index with the file `left-out`, marked as left out of the checkout if `skipped`.
fn write_index(gitdir: &Path, skipped: bool) {
    use gix::index::entry::Mode;
    write_index_entry(
        gitdir,
        gix::hash::Kind::Sha1,
        "left-out",
        Mode::FILE,
        skipped,
    );
}

fn write_index_entry(
    gitdir: &Path,
    hash: gix::hash::Kind,
    path: &str,
    mode: gix::index::entry::Mode,
    skipped: bool,
) {
    use gix::index::{File, State, entry};
    let mut state = State::new(hash);
    let flags = match skipped {
        true => entry::Flags::EXTENDED | entry::Flags::SKIP_WORKTREE,
        false => entry::Flags::empty(),
    };
    state.dangerously_push_entry(
        Default::default(),
        hash.empty_blob(),
        flags,
        mode,
        path.into(),
    );
    File::from_state(state, gitdir.join("index"))
        .write(Default::default(), Default::default())
        .unwrap();
}

#[test]
fn a_folder_left_out_of_a_sparse_index_counts_when_it_is_there() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let git = root.join(".git");
    std::fs::create_dir_all(&git).unwrap();
    // The folder still holds a file that git does not track.
    std::fs::create_dir(root.join("sub")).unwrap();
    std::fs::write(root.join("sub/untracked"), "").unwrap();
    let mode = gix::index::entry::Mode::DIR;
    write_index_entry(&git, gix::hash::Kind::Sha1, "sub/", mode, true);
    assert!(may_be_sparse_checkout_with(root, false));
}

/// Its index can be a split one, with the entries in a file whose name is not known.
#[cfg(unix)]
#[test]
fn a_git_folder_that_cannot_be_listed_may_be_sparse() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let git = root.join(".git");
    std::fs::create_dir(&git).unwrap();
    write_index(&git, false);
    assert!(!may_be_sparse_checkout_with(root, false));
    std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o300)).unwrap();
    // root can list any folder
    let unreadable = std::fs::read_dir(&git).is_err();
    let sparse = may_be_sparse_checkout_with(root, false);
    std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(sparse, unreadable);
}

#[test]
fn the_index_of_a_sha256_repository_is_read() {
    use gix::{hash::Kind, index::entry::Mode};
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let git = root.join(".git");
    std::fs::create_dir(&git).unwrap();
    std::fs::write(
        git.join("config"),
        "[extensions]\n\tobjectFormat = sha256\n",
    )
    .unwrap();
    write_index_entry(&git, Kind::Sha256, "left-out", Mode::FILE, true);
    assert_eq!(std::fs::read(git.join("index")).unwrap()[7], 3);
    assert!(may_be_sparse_checkout_with(root, false));
    // This tells that it was read: one that cannot be counts as sparse.
    std::fs::write(root.join("left-out"), "").unwrap();
    assert!(!may_be_sparse_checkout_with(root, false));
}

#[test]
fn a_sparse_checkout_is_told_from_the_config_files_and_the_index() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    assert!(!may_be_sparse_checkout(root));
    let git = root.join(".git");
    std::fs::create_dir(&git).unwrap();
    assert!(!may_be_sparse_checkout(root));
    for (config, sparse) in [
        ("[core]\n\tbare = false\n", false),
        ("[core]\n\tsparseCheckout = false\n", false),
        ("[remote \"include\"]\n\turl = x\n", false),
        ("[core]\n\tsparseCheckout = true\n", true),
        ("[CORE]\n\tsparsecheckout\n", true),
        (
            "[core]\n\tsparseCheckout = false\n[core]\n\tsparseCheckout = 1\n",
            true,
        ),
        ("[include]\n\tpath = other\n", true),
        ("[includeIf \"gitdir:/x\"]\n\tpath = other\n", true),
        ("not a config", true),
    ] {
        std::fs::write(git.join("config"), config).unwrap();
        assert_eq!(may_be_sparse_checkout(root), sparse, "{config}");
    }

    // The user's config can turn it on, which matters once the index leaves out a file, unless the
    // repository turns it off.
    write_index(&git, true);
    for (config, sparse) in [
        ("[core]\n\tbare = false\n", true),
        ("[core]\n\tsparseCheckout = false\n", false),
        ("[core \"x\"]\n\tsparseCheckout = false\n", true),
    ] {
        std::fs::write(git.join("config"), config).unwrap();
        assert_eq!(may_be_sparse_checkout(root), sparse, "{config}");
    }
    // It turns it off in `config.worktree`, which git reads only with this extension.
    std::fs::write(
        git.join("config.worktree"),
        "[core]\n\tsparseCheckout = false\n",
    )
    .unwrap();
    for (config, sparse) in [
        ("[core]\n\tbare = false\n", true),
        ("[extensions]\n\tworktreeConfig = false\n", true),
        ("[extensions]\n\tworktreeConfig = true\n", false),
    ] {
        std::fs::write(git.join("config"), config).unwrap();
        assert_eq!(may_be_sparse_checkout(root), sparse, "{config}");
    }
    // Config in the environment wins over both files.
    assert!(may_be_sparse_checkout_with(root, true));
    std::fs::remove_file(git.join("config.worktree")).unwrap();
    std::fs::write(git.join("config"), "[core]\n\tsparseCheckout = false\n").unwrap();
    assert!(!may_be_sparse_checkout_with(root, false));
    assert!(may_be_sparse_checkout_with(root, true));
    // One that is there, marked by hand, does not count.
    std::fs::write(root.join("left-out"), "").unwrap();
    assert!(!may_be_sparse_checkout_with(root, true));
    std::fs::remove_file(root.join("left-out")).unwrap();
    // Nor does a deleted file that is not marked.
    write_index(&git, false);
    assert!(!may_be_sparse_checkout_with(root, true));
    std::fs::write(git.join("sharedindex.0123"), "").unwrap();
    assert!(may_be_sparse_checkout_with(root, true));
    std::fs::remove_file(git.join("sharedindex.0123")).unwrap();
    std::fs::write(git.join("index"), "not an index").unwrap();
    assert!(may_be_sparse_checkout_with(root, true));
    std::fs::remove_file(git.join("index")).unwrap();
    assert!(!may_be_sparse_checkout_with(root, true));

    // `git sparse-checkout` writes the setting to a file of the worktree.
    std::fs::write(git.join("config"), "[core]\n\tbare = false\n").unwrap();
    let private = git.join("worktrees/wt");
    let worktree = root.join("wt");
    for dir in [&private, &worktree] {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(worktree.join(".git"), "gitdir: ../.git/worktrees/wt\n").unwrap();
    std::fs::write(private.join("commondir"), "../..\n").unwrap();
    assert!(!may_be_sparse_checkout(&worktree));
    std::fs::write(
        private.join("config.worktree"),
        "[core]\n\tsparseCheckout = true\n",
    )
    .unwrap();
    assert!(may_be_sparse_checkout(&worktree));
    assert!(!may_be_sparse_checkout(root));
}

#[test]
fn git_gets_no_libraries_that_a_flake_shell_or_env_added() {
    let roots = [PathBuf::from("/home/me/.mpkg")];
    let git = |value: &str, before: &str| libraries_for_git(value, before, &roots);
    let own = "/home/me/.mpkg/runtime/l/00/r/A-zlib/lib";
    let store = "/nix/store/a-zlib/lib";
    // Nothing of a Nix package: mise doesn't touch the value, not even an empty entry.
    for value in [
        "",
        "/opt/oracle",
        "/opt/oracle::rel",
        "/home/me/.mpkg-other",
        "/nix/storex",
    ] {
        assert_eq!(git(value, ""), None, "{value}");
    }
    assert_eq!(git(own, "").unwrap(), "");
    // An explicit shell is in the value from before, too.
    assert_eq!(git(own, own).unwrap(), "");
    // `[env]` can add other folders by hand. An empty entry would be the current folder.
    let mixed = format!("{own}:/opt/oracle:{store}:");
    assert_eq!(git(&mixed, "/opt/oracle").unwrap(), "/opt/oracle");
    // The user had this one before.
    assert_eq!(git(store, store), None);
    assert_eq!(git(&format!("{own}:{store}"), store).unwrap(), store);
    // The loader also takes a semicolon.
    let mixed = format!("{own};/opt/oracle;{store}");
    assert_eq!(git(&mixed, "").unwrap(), "/opt/oracle");
    let before = format!("/opt/oracle;{store}");
    assert_eq!(git(&before, &before), None);
    let kept = format!("/opt/oracle:{store}");
    assert_eq!(git(&mixed, &before).unwrap(), kept);
}

#[test]
fn what_the_user_adds_to_a_flake_shells_libraries_does_not_hide_them() {
    let store = "/nix/store/a-zlib/lib";
    let value = |value: &str| (LD_LIBRARY_PATH.to_string(), value.to_string());
    let mut diff = EnvDiff::default();
    let pristine = EnvMap::from([value(&format!("/opt/lib:{store}"))]);
    // mise didn't set it, so all of this is the user's.
    assert_eq!(
        library_path_before(&diff, &pristine),
        pristine[LD_LIBRARY_PATH]
    );
    diff.new.extend([value(store)]);
    assert_eq!(library_path_before(&diff, &pristine), "");
    diff.old.extend([value("/opt/before")]);
    assert_eq!(library_path_before(&diff, &pristine), "/opt/before");
}
