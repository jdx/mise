use super::*;

#[test]
fn plumbing_isolates_user_config_and_keeps_the_scratch_index() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = GitPlumbing::new(tmp.path().join("shadow.git"));
    let index = tmp.path().join("scratch-index");
    let work_tree = tmp.path().join("tree");
    let cmd = repo
        .command(
            &PlumbingCall::new(["write-tree"])
                .work_tree(&work_tree)
                .index_file(&index),
        )
        .unwrap();
    let envs: HashMap<_, _> = cmd
        .get_envs()
        .map(|(k, v)| (k.to_os_string(), v.map(|v| v.to_os_string())))
        .collect();
    // sanitize_git_command strips GIT_INDEX_FILE; the call sets it afterwards
    assert_eq!(
        envs.get(OsStr::new("GIT_INDEX_FILE")).cloned().flatten(),
        Some(index.into_os_string())
    );
    assert_eq!(
        envs.get(OsStr::new("GIT_DIR")).cloned(),
        Some(None),
        "GIT_DIR must be removed rather than inherited"
    );
    assert_eq!(
        envs.get(OsStr::new("GIT_CONFIG_NOSYSTEM"))
            .cloned()
            .flatten(),
        Some(OsString::from("1"))
    );
    assert_eq!(
        envs.get(OsStr::new("GIT_CONFIG_GLOBAL")).cloned().flatten(),
        Some(OsString::from("/dev/null"))
    );
    for variable in ["GIT_CONFIG_COUNT", "GIT_CONFIG_PARAMETERS"] {
        assert_eq!(envs.get(OsStr::new(variable)), Some(&None));
    }
    let args: Vec<String> = cmd
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert!(
        args.iter().any(|arg| arg.starts_with("--git-dir=")),
        "{args:?}"
    );
    assert!(
        args.iter().any(|arg| arg.starts_with("--work-tree=")),
        "{args:?}"
    );
    assert_eq!(args.last().map(String::as_str), Some("write-tree"));
}

#[test]
fn init_bare_is_idempotent_and_ignores_global_config() {
    if plumbing_binary().is_none() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let repo = GitPlumbing::new(tmp.path().join("shadow.git"));
    assert!(!repo.exists());
    repo.init_bare().unwrap();
    assert!(repo.exists());
    repo.init_bare().unwrap();
    let hooks = repo
        .output_str(PlumbingCall::new(["config", "--get", "gc.auto"]))
        .unwrap();
    assert_eq!(hooks, "0");
    // a global hooksPath or filter must not reach the shadow repository
    let global = repo
        .output_unchecked(PlumbingCall::new([
            "config",
            "--global",
            "--get",
            "core.hooksPath",
        ]))
        .unwrap();
    assert!(!global.status.success() || global.stdout.is_empty());
}

#[test]
fn network_commands_override_hooks_with_a_private_directory() {
    if plumbing_binary().is_none() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let repo = GitPlumbing::new(temp.path().join("network.git"));
    repo.init_bare().unwrap();
    repo.run(PlumbingCall::new([
        "config",
        "core.hooksPath",
        "untrusted-hooks",
    ]))
    .unwrap();
    let internal = repo
        .output_str(PlumbingCall::new(["config", "--get", "core.hooksPath"]))
        .unwrap();
    assert!(Path::new(&internal).is_dir());
    assert_eq!(std::fs::read_dir(&internal).unwrap().count(), 0);
    let out = repo
        .network_output(PlumbingCall::new(["config", "--get", "core.hooksPath"]))
        .unwrap();
    assert!(out.status.success());
    let hooks = String::from_utf8(out.stdout).unwrap();
    let hooks = Path::new(hooks.trim());
    assert!(hooks.is_absolute());
    assert_ne!(hooks, Path::new("/dev/null"));
    assert!(
        !hooks.exists(),
        "temporary hooks directory was not cleaned up"
    );
}

#[test]
fn copying_into_another_object_format_keeps_refs_and_rewrites_messages() {
    if plumbing_binary().is_none() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let source = GitPlumbing::new(temp.path().join("sha1.git"));
    source.create_bare(Some("sha1")).unwrap();
    let nested = "a".repeat(40);
    let blob = source
        .output_str(PlumbingCall::new(["hash-object", "-w", "--stdin"]).stdin(b"hello\n"))
        .unwrap();
    let tree = source
        .output_str(PlumbingCall::new(["mktree"]).stdin(
            format!("100644 blob {blob}\tfile\n160000 commit {nested}\tnested\n").as_bytes(),
        ))
        .unwrap();
    let first = source
        .output_str(PlumbingCall::new(["commit-tree", &tree, "-m", "first"]))
        .unwrap();
    let second = source
        .output_str(PlumbingCall::new([
            "commit-tree",
            &tree,
            "-p",
            &first,
            "-m",
            &format!("points at {first}"),
        ]))
        .unwrap();
    for (name, oid) in [
        ("refs/heads/main", &second),
        ("refs/remotes/origin/setup", &first),
        ("refs/loose/blob", &blob),
        ("refs/loose/tree", &tree),
    ] {
        source
            .run(PlumbingCall::new(["update-ref", name, oid]))
            .unwrap();
    }

    let dest = GitPlumbing::new(temp.path().join("sha256.git"));
    dest.create_bare(Some("sha256")).unwrap();
    let map = source
        .copy_into(&dest, |message, map| {
            let mut text = String::from_utf8_lossy(message).to_string();
            for (old, new) in map {
                text = text.replace(old, new);
            }
            text.into_bytes()
        })
        .unwrap();
    assert_eq!(dest.object_format().unwrap(), "sha256");
    assert_eq!(gitlink_id(&map[&second], "sha1").len(), 40);
    for old in [&first, &second, &blob, &tree] {
        assert_eq!(map[old.as_str()].len(), 64, "{old} was not mapped");
    }
    let head = dest
        .output_str(PlumbingCall::new(["rev-parse", "refs/heads/main"]))
        .unwrap();
    assert_eq!(head, map[&second]);
    assert_eq!(
        dest.output_str(PlumbingCall::new([
            "rev-parse",
            "refs/remotes/origin/setup"
        ]))
        .unwrap(),
        map[&first]
    );
    assert_eq!(
        dest.output_str(PlumbingCall::new(["log", "-1", "--format=%s", &head]))
            .unwrap(),
        format!("points at {}", map[&first])
    );
    assert_eq!(
        dest.output_str(PlumbingCall::new(["rev-parse", &format!("{head}:nested")]))
            .unwrap(),
        gitlink_id(&nested, "sha256")
    );
    assert_eq!(
        dest.output_str(PlumbingCall::new(["rev-parse", "refs/loose/tree"]))
            .unwrap(),
        dest.output_str(PlumbingCall::new([
            "rev-parse",
            &format!("{head}^{{tree}}")
        ]))
        .unwrap()
    );
    assert_eq!(
        dest.output(PlumbingCall::new(["cat-file", "blob", "refs/loose/blob"]))
            .unwrap(),
        b"hello\n"
    );
}

#[test]
fn copying_keeps_raw_gitlink_paths_and_survives_empty_directories() {
    if plumbing_binary().is_none() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let source = GitPlumbing::new(temp.path().join("sha1.git"));
    source.create_bare(Some("sha1")).unwrap();
    let mktree = |listing: &[u8]| {
        source
            .output_str(PlumbingCall::new(["mktree", "-z"]).stdin(listing))
            .unwrap()
    };
    let blob = source
        .output_str(PlumbingCall::new(["hash-object", "-w", "--stdin"]).stdin(b"hello\n"))
        .unwrap();
    let empty = mktree(b"");
    let dir = mktree(format!("100644 blob {blob}\tfile\0").as_bytes());
    // directories that hold no file, at any depth
    let nested = mktree(format!("040000 tree {empty}\tinner\0").as_bytes());
    let mut listing = format!(
        "040000 tree {dir}\tdir\0040000 tree {empty}\tempty\0040000 tree {nested}\tnested\0"
    )
    .into_bytes();
    // a gitlink whose name is not UTF-8
    listing.extend_from_slice(format!("160000 commit {}\tn", "a".repeat(40)).as_bytes());
    listing.extend_from_slice(b"\xffst\0");
    let tree = mktree(&listing);
    let commit = source
        .output_str(PlumbingCall::new(["commit-tree", &tree, "-m", "first"]))
        .unwrap();
    source
        .run(PlumbingCall::new([
            "update-ref",
            "refs/heads/main",
            &commit,
        ]))
        .unwrap();

    let dest = GitPlumbing::new(temp.path().join("sha256.git"));
    dest.create_bare(Some("sha256")).unwrap();
    let map = source
        .copy_into(&dest, |message, _| message.to_vec())
        .unwrap();
    let copied = dest
        .output(PlumbingCall::new([
            "ls-tree",
            "-z",
            "--name-only",
            "refs/heads/main",
        ]))
        .unwrap();
    let names: Vec<&[u8]> = copied
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
        .collect();
    // fast-import cannot store an empty directory, which holds no file
    assert_eq!(names, [&b"dir"[..], &b"n\xffst"[..]]);
    for old in [&tree, &dir, &blob] {
        assert_eq!(map[old.as_str()].len(), 64, "{old} was not mapped");
    }
    assert_eq!(
        dest.output_str(PlumbingCall::new(["rev-parse", "refs/heads/main:dir"]))
            .unwrap(),
        map[&dir]
    );
}
