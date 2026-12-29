use super::*;
use std::os::unix::fs::PermissionsExt;

fn commit(root: &Path) -> Result<()> {
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "snapshot"])
}

fn resolve(snapshot: &LocalFlake) -> Result<String> {
    let inputs = snapshot.fetch(|_| -> io::Result<io::Empty> { panic!("unexpected download") })?;
    let closure = snapshot.closure(&inputs, "x86_64-linux", "default")?;
    Ok(closure.drv_path)
}

#[test]
fn nested_flake_uses_only_the_indexed_ancestor_snapshot() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    git(root, &["init", "-q"])?;
    let nested = root.join("examples/child");
    fs::create_dir_all(&nested)?;
    fs::write(root.join("flake.nix"), "{ outputs = { self }: {}; }")?;
    fs::write(root.join("message"), "indexed")?;
    fs::write(
        nested.join("flake.nix"),
        r#"{
        inputs.parent.url = "path:../..";
        outputs = { self, parent }: {
          packages.x86_64-linux.default = derivation {
            system = "x86_64-linux"; builder = "/never";
            name = builtins.readFile (parent + "/message");
          };
        };
    }"#,
    )?;
    let lock = r#"{"version":7,"root":"root","nodes":{"root":{"inputs":{"parent":"p"}},"p":{"original":{"type":"path","path":"../.."},"locked":{"type":"path","path":"../.."},"parent":[]}}}"#;
    fs::write(nested.join("flake.lock"), lock)?;
    commit(root)?;
    let snapshot = discover(&nested, false)?.snapshot(ClosureProfile::Standard)?;
    fs::write(root.join("message"), "later")?;
    assert!(resolve(&snapshot)?.ends_with("-indexed.drv"));
    let explicit = discover(&nested, true)?.snapshot(ClosureProfile::Standard)?;
    assert!(resolve(&explicit).is_err());
    git(root, &["rm", "--cached", "message"])?;
    assert!(resolve(&discover(&nested, false)?.snapshot(ClosureProfile::Standard)?).is_err());
    Ok(())
}

// A normal absorbed child and an embedded grandchild. No submodule
// commands or transport are needed even when constructing the fixture.
fn recursive(root: &Path) -> Result<()> {
    recursive_with_link(root, "value")
}

fn recursive_with_link(root: &Path, target: &str) -> Result<()> {
    git(root, &["init", "-q"])?;
    fs::write(
        root.join("flake.nix"),
        r#"{
        inputs.self.submodules = true;
        outputs = {self}: { packages.x86_64-linux.default = derivation {
            system = "x86_64-linux"; builder = "/never";
            name = builtins.readFile ./lib/nested/link;
            rev = self.rev;
            src = self;
        }; };
    }"#,
    )?;
    fs::write(
        root.join(".gitmodules"),
        "[submodule \"lib\"]\npath = lib\nurl = https://invalid.example/lib\n",
    )?;
    let child = root.join("lib");
    let nested = child.join("nested");
    fs::create_dir_all(&nested)?;
    fs::create_dir(root.join(".git/modules"))?;
    git(
        &child,
        &["init", "-q", "--separate-git-dir=../.git/modules/lib"],
    )?;
    git(&nested, &["init", "-q"])?;
    fs::write(nested.join("value"), "verified")?;
    symlink(target, nested.join("link"))?;
    commit(&nested)?;
    fs::write(child.join("plain"), "original")?;
    fs::write(child.join(".gitattributes"), "plain filter=unsafe\n")?;
    commit(&child)?;
    commit(root)?;
    git(&child, &["config", "filter.unsafe.clean", "touch ran; cat"])?;
    git(&child, &["config", "core.fsmonitor", "touch ran"])?;
    Ok(())
}

/// What Git has after a clone or pull without submodules, and edited files.
#[test]
fn submodule_errors_say_what_to_run() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?.join("a project");
    fs::create_dir(&root)?;
    recursive(&root)?;
    let error = || {
        let result = discover(&root, false).and_then(|p| p.snapshot(ClosureProfile::Standard));
        format!("{:#}", result.err().expect("the snapshot must fail"))
    };
    let update = |dir: &Path| {
        let dir = dir.display();
        format!("Run `git -C '{dir}' submodule update --init --recursive --checkout`")
    };
    let (child, away) = (root.join("lib"), root.join("away"));

    // The repository that has the submodule, which can be one itself.
    let nested = child.join("nested");
    fs::rename(&nested, &away)?;
    for checked_out in ["missing", "empty"] {
        if checked_out == "empty" {
            fs::create_dir(&nested)?;
        }
        let error = error();
        assert!(error.contains("lib/nested is not checked out"), "{error}");
        assert!(error.contains(&update(&child)), "{error}");
    }
    fs::remove_dir(&nested)?;
    fs::rename(&away, &nested)?;

    // Something else in its place is no unfinished checkout.
    fs::rename(&child, &away)?;
    fs::write(&child, "a file")?;
    assert!(error().contains("replaced Git submodule"), "{}", error());
    fs::remove_file(&child)?;
    fs::rename(&away, &child)?;

    fs::write(root.join("flake.nix"), "{ inputs.self.submodules = true; }")?;
    assert!(error().contains("is committed"), "{}", error());
    git(&root, &["add", "flake.nix"])?;
    assert!(error().contains("is committed"), "{}", error());
    git(&root, &["reset", "-q", "--hard"])?;

    fs::write(nested.join("value"), "newer")?;
    commit(&nested)?;
    let error = error();
    assert!(error.contains("differs from gitlink"), "{error}");
    assert!(error.contains(&update(&child)), "{error}");
    Ok(())
}

#[test]
fn recursive_gitlinks_require_clean_index_and_snapshot_bytes() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    recursive(root)?;
    let child = root.join("lib");
    let nested = child.join("nested");
    let capture = || discover(root, false)?.snapshot(ClosureProfile::Standard);
    let snapshot = capture()?;
    assert!(resolve(&snapshot)?.ends_with("-verified.drv"));
    for dir in [root, &child, &nested] {
        fs::write(dir.join("untracked"), "private")?;
    }
    assert_eq!(capture()?.nar_hash(), snapshot.nar_hash());
    assert!(!child.join("ran").exists());
    let source = snapshot.source()?;
    assert!(source.file(".gitmodules").is_ok());
    assert!(source.file("lib/.git").is_err());
    assert!(source.file("lib/nested/.git/HEAD").is_err());

    let modules = fs::read(root.join(".gitmodules"))?;
    fs::write(root.join(".gitmodules"), "dirty")?;
    assert!(capture().is_err());
    fs::write(root.join(".gitmodules"), modules)?;
    fs::remove_file(child.join("plain"))?;
    assert!(capture().is_err());
    fs::write(child.join("plain"), "original")?;
    capture()?;
    let file = nested.join("value");
    fs::write(&file, "dirty")?;
    assert!(capture().is_err());
    fs::write(&file, "verified")?;
    fs::set_permissions(&file, fs::Permissions::from_mode(0o755))?;
    assert!(capture().is_err());
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644))?;
    fs::remove_file(nested.join("link"))?;
    symlink("../plain", nested.join("link"))?;
    assert!(capture().is_err());
    fs::remove_file(nested.join("link"))?;
    symlink("value", nested.join("link"))?;
    capture()?;

    // HEAD and worktree match. Only the index has changed.
    fs::write(&file, "staged")?;
    git(&nested, &["add", "value"])?;
    fs::write(&file, "verified")?;
    assert!(capture().is_err());
    git(&nested, &["add", "value"])?;
    capture()?;
    // A different commit with an identical tree is still the wrong gitlink.
    git(&nested, &["commit", "--allow-empty", "-qm", "different"])?;
    assert!(capture().is_err());
    Ok(())
}

#[test]
fn missing_or_replaced_gitlinks_never_trigger_fallback() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    recursive(root)?;
    let capture = || discover(root, false)?.snapshot(ClosureProfile::Standard);
    fs::rename(root.join("lib"), root.join("moved"))?;
    assert!(capture().is_err());
    symlink("moved", root.join("lib"))?;
    assert!(capture().is_err());
    fs::remove_file(root.join("lib"))?;
    fs::create_dir(root.join("lib"))?;
    assert!(capture().is_err());
    fs::write(root.join("lib/.git"), "gitdir: ../.git\n")?;
    assert!(capture().is_err());
    // The ordinary snapshot still suppresses gitlinks.
    fs::write(root.join("flake.nix"), "{ outputs = { self }: {}; }")?;
    assert_eq!(capture()?.source()?.read_dir("lib")?.count(), 0);
    Ok(())
}

#[test]
fn both_git_snapshots_use_the_selected_manifest_budget() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    recursive(root)?;
    // Cross the standard 2^20 token limit without exceeding the 3 MiB
    // per-file limit. Parentheses keep the number of list elements small.
    let path = root.join("flake.nix");
    let items = "((((((((1)))))))) ".repeat(1 << 16);
    let manifest = fs::read_to_string(&path)?.replace(
        "outputs = {self}:",
        &format!("outputs = {{self}}: let unused = [ {items} ]; in"),
    );
    fs::write(path, manifest)?;
    git(root, &["add", "flake.nix"])?;
    git(root, &["commit", "-qm", "large manifest"])?;
    let project = discover(root, false)?;
    let Err(err) = project.snapshot(ClosureProfile::Standard) else {
        panic!("standard profile accepted a large manifest");
    };
    assert!(format!("{err:#}").contains("evaluator limits"), "{err:#}");
    let snapshot = project.snapshot(ClosureProfile::Nixpkgs)?;
    assert!(resolve(&snapshot)?.ends_with("-verified.drv"));
    Ok(())
}

#[test]
fn nested_tracked_symlink_cannot_read_above_the_source_root() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("project");
    fs::create_dir(&root)?;
    fs::write(temp.path().join("outside"), "external")?;
    recursive_with_link(&root, "../../../outside")?;
    let snapshot = discover(&root, false)?.snapshot(ClosureProfile::Standard)?;
    let err = resolve(&snapshot).unwrap_err();
    assert!(
        err.to_string().contains("invalid virtual source path"),
        "{err:#}"
    );
    Ok(())
}

#[test]
fn nested_gitdir_cannot_redirect_to_another_object_database() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("project");
    fs::create_dir(&root)?;
    recursive(&root)?;
    let capture = || discover(&root, false)?.snapshot(ClosureProfile::Standard);
    let expected = capture()?.nar_hash().to_owned();
    // Absorb the grandchild under its immediate parent, just as Git does.
    let marker = root.join("lib/nested/.git");
    let modules = root.join(".git/modules/lib/modules");
    fs::create_dir(&modules)?;
    let gitdir = modules.join("nested");
    fs::rename(&marker, &gitdir)?;
    fs::write(&marker, "gitdir: ../../.git/modules/lib/modules/nested\n")?;
    assert_eq!(capture()?.nar_hash(), expected);

    // Keep the original objects available. Borrowing them from another
    // directory would satisfy every hash and still cross the boundary.
    let objects = gitdir.join("objects");
    let outside = temp.path().join("outside");
    fs::rename(&objects, &outside)?;
    fs::create_dir_all(objects.join("info"))?;
    let alternates = objects.join("info/alternates");
    fs::write(&alternates, outside.as_os_str().as_bytes())?;
    assert!(capture().is_err());
    fs::remove_file(&alternates)?;
    fs::remove_dir(objects.join("info"))?;
    fs::remove_dir(&objects)?;
    symlink(&outside, &objects)?;
    assert!(capture().is_err());
    fs::remove_file(&objects)?;
    fs::rename(&outside, &objects)?;
    assert_eq!(capture()?.nar_hash(), expected);

    fs::rename(&gitdir, &outside)?;
    symlink(&outside, &gitdir)?;
    assert!(capture().is_err());
    Ok(())
}
