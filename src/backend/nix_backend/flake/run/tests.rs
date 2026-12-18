mod interrupt;
mod worker;

use super::super::build;
use super::*;
use base64::prelude::*;
use ed25519_dalek::{Signer, SigningKey};
use mise_pkg_nix_build::{Installable, LocalFlake};
use sha2::{Digest, Sha256};
use std::fs;
use std::os::unix::fs::PermissionsExt;

#[cfg(target_os = "linux")]
mod reuse;

// Synthetic app fixtures use a single private directory for both locks.
fn run_app(command: Command, dir: &mut Prefix) -> Result<ExitStatus> {
    let root = dir.path.parent().unwrap();
    let guard = roots::NixRoot::test_guard(root, root)?;
    super::run_app(command, dir, &guard)
}

fn no_fetch(key: &str) -> io::Result<io::Empty> {
    panic!("unexpected download of {key}")
}

fn resolve_app(name: Option<&str>) -> Result<ResolvedInstallable> {
    resolve(Installable::App(name))
}

fn resolve(selection: Installable<'_>) -> Result<ResolvedInstallable> {
    let project = tempfile::tempdir()?;
    fs::write(
        project.path().join("flake.nix"),
        r#"
        { outputs = { self }:
          let d = derivation {
            name = "long-output-for-private-test-prefix-on-darwin-and-linux-01234567890123456789";
            system = "x86_64-linux";
            builder = "/never-run";
            outputs = [ "out" "bin" ];
          };
          pkg = d.bin // { meta.mainProgram = "file"; pname = throw "mainProgram wins"; };
          in {
            apps.x86_64-linux.demo = { type = "app"; program = "${d.bin}/bin/file"; };
            packages.x86_64-linux.demo = throw "app wins";
            apps.x86_64-linux.missing = { type = "app"; program = "${d.bin}/missing"; };
            apps.x86_64-linux.broken = { type = "app"; };
            packages.x86_64-linux.broken = pkg;
            packages.x86_64-linux.default = pkg;
            packages.x86_64-linux.tool = pkg;
            legacyPackages.x86_64-linux.tool = throw "package wins";
            legacyPackages.x86_64-linux.legacy = pkg;
            defaultPackage.x86_64-linux = throw "default package wins";
          };
        }
    "#,
    )?;
    let local = LocalFlake::snapshot(&project.path().canonicalize()?, |_| true)?;
    let inputs = local.fetch(no_fetch)?;
    Ok(local.resolve_installable(&inputs, "x86_64-linux", selection)?)
}

// One synthetic executable with a predictable exit code. Sign the exact
// output selected by the evaluator, with no production transport or keys.
fn archive() -> Vec<u8> {
    let script = r#"#!/bin/sh
[ "$#" -eq 3 ] && [ "$1" = --flag ] && [ "$2" = 'two words; $HOME' ] || exit 41
IFS= read -r text < "$3" || exit 42
printf '%s\n' "$text"
printf '%s\n' "$2" >&2
exit "$text"
"#;
    let mut nar = Vec::new();
    for token in [
        "nix-archive-1",
        "(",
        "type",
        "directory",
        "entry",
        "(",
        "name",
        "bin",
        "node",
        "(",
        "type",
        "directory",
        "entry",
        "(",
        "name",
        "file",
        "node",
        "(",
        "type",
        "regular",
        "executable",
        "",
        "contents",
        script,
        ")",
        ")",
        ")",
        ")",
        ")",
    ] {
        nar.extend_from_slice(&(token.len() as u64).to_le_bytes());
        nar.extend_from_slice(token.as_bytes());
        nar.resize(nar.len().next_multiple_of(8), 0);
    }
    nar
}

struct Cache {
    client: Client,
    files: std::collections::BTreeMap<String, Vec<u8>>,
}

impl Cache {
    fn signed(path: &str) -> Result<Self> {
        let key = SigningKey::from_bytes(&[7; 32]);
        let public = BASE64_STANDARD.encode(key.verifying_key().as_bytes());
        let client = Client::new(&format!("test:{public}"))?;
        let nar = archive();
        let hash = "sha256:0mjfyd1a8ylsn9nskpphbl05karas80r81lbx1s3agp5kdk4rxin";
        let size = nar.len();
        let sig = key.sign(format!("1;{path};{hash};{size};").as_bytes());
        let url = format!("nar/{}.nar", &hash[7..]);
        let info = format!(
            "StorePath: {path}\nURL: {url}\nCompression: none\nFileHash: {hash}\n\
         FileSize: {size}\nNarHash: {hash}\nNarSize: {size}\nReferences: \nSig: test:{}\n",
            BASE64_STANDARD.encode(sig.to_bytes())
        );
        let files = std::collections::BTreeMap::from([
            (url, nar),
            (mise_pkg::narinfo_path(path).unwrap(), info.into_bytes()),
        ]);
        Ok(Self { client, files })
    }

    fn fetch(&self, key: &str) -> io::Result<&[u8]> {
        Ok(&self.files[key])
    }
}

#[test]
fn signed_app_replays_offline_and_rejects_tampering() -> Result<()> {
    let temp = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let root = temp.path().canonicalize()?;
    let resolved = resolve_app(Some("tool"))?;
    assert_eq!(resolved.closure.attribute, "packages.x86_64-linux.tool");
    assert!(resolve_app(Some("broken")).is_err());
    let path = &resolved.closure.outputs()["bin"];
    let signed = Cache::signed(path)?;
    let client = &signed.client;
    let offline = || stage(&resolved, &root, client, true, None, no_fetch);
    assert!(offline().is_err());
    let first = stage(&resolved, &root, client, false, None, |key| {
        signed.fetch(key)
    })?;
    #[cfg(target_os = "linux")]
    sandbox_program(&resolved, &root, client, true, None, no_fetch)?;
    let second = offline()?;
    assert_ne!(first.program, second.program);
    check_invocation(first, 0)?;
    check_invocation(second, 23)?;
    // A fresh evaluation for build can use a receipt created by run.
    let package = resolve(Installable::Package("tool"))?;
    let built = build::realize(&package, "bin", &root, client, true, None, no_fetch)?;
    assert!(built.join("bin/file").is_file());
    assert!(built.starts_with(&root));
    // A real app and package fallbacks share only the signed output.
    // Each replay checks its own program against a fresh relocation.
    for (name, attribute) in [
        (Some("demo"), "apps.x86_64-linux.demo"),
        (Some("legacy"), "legacyPackages.x86_64-linux.legacy"),
        (None, "packages.x86_64-linux.default"),
    ] {
        let selection = resolve_app(name)?;
        assert_eq!(selection.closure.attribute, attribute);
        assert_eq!(selection.program, resolved.program);
        check_invocation(stage(&selection, &root, client, true, None, no_fetch)?, 0)?;
    }
    // Reject a missing program after replay has populated the prefix.
    let mut missing = resolve_app(Some("demo"))?;
    missing.program = Some(format!("{path}/missing"));
    assert!(stage(&missing, &root, client, true, None, no_fetch).is_err());
    assert_eq!(root.read_dir()?.count(), 2);
    let cache = root.join("runtime");
    let metadata = cache.join(format!(
        "{}.json",
        hex::encode(Sha256::digest(format!("output:{path}")))
    ));
    let original = fs::read_to_string(&metadata)?;
    // Even an authentic receipt copied under the wrong output must fail.
    let other = &package.closure.outputs()["out"];
    let wrong_key = hex::encode(Sha256::digest(format!("output:{other}")));
    fs::copy(&metadata, cache.join(format!("{wrong_key}.json")))?;
    assert!(build::realize(&package, "out", &root, client, true, None, no_fetch).is_err());
    fs::write(&metadata, original.replace("Sig: test:", "Sig: untrusted:"))?;
    assert!(offline().is_err());
    assert!(stage(&resolved, &root, client, false, None, no_fetch).is_err());
    assert!(build::realize(&package, "bin", &root, client, false, None, no_fetch).is_err());
    fs::write(&metadata, original)?;
    let object = cache
        .join("store")
        .join(path.strip_prefix("/nix/store/").unwrap());
    let file = object.join("bin/file");
    let permissions = file.metadata()?.permissions();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o700))?;
    fs::write(&file, "tampered")?;
    fs::set_permissions(&file, permissions)?;
    assert!(offline().is_err());
    assert_eq!(root.read_dir()?.count(), 2);
    assert!(build::realize(&package, "bin", &root, client, true, None, no_fetch).is_err());
    crate::file::remove_all(root)?;
    Ok(())
}

#[test]
fn build_then_run_rechecks_program_and_ignores_modified_destination() -> Result<()> {
    // Even a signed package cannot authorize an absent app program.
    let temp = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let root = temp.path().canonicalize()?;
    let package = resolve(Installable::Package("tool"))?;
    let resolved = resolve_app(Some("demo"))?;
    let signed = Cache::signed(&package.closure.outputs()["bin"])?;
    let client = &signed.client;
    let offline = || stage(&resolved, &root, client, true, None, no_fetch);
    let built = build::realize(&package, "bin", &root, client, false, None, |key| {
        signed.fetch(key)
    })?;
    let file = built.join("bin/file");
    assert!(file.is_file());
    fs::set_permissions(&file, fs::Permissions::from_mode(0o700))?;
    fs::write(&file, "tampered")?;
    let invalid = resolve_app(Some("missing"))?;
    assert!(stage(&invalid, &root, client, true, None, no_fetch).is_err());
    check_invocation(offline()?, 0)?;
    let restored = build::realize(&package, "bin", &root, client, true, None, no_fetch);
    if output::retained::supported(built.parent().unwrap()) {
        assert!(restored.is_err());
        assert_eq!(root.read_dir()?.count(), 2);
    } else {
        let restored = restored?;
        assert_ne!(built, restored);
        assert!(fs::read_to_string(restored.join("bin/file"))?.starts_with("#!/bin/sh"));
        assert_eq!(root.read_dir()?.count(), 3);
    }
    assert_eq!(fs::read_to_string(file)?, "tampered");
    crate::file::remove_all(root)?;
    Ok(())
}

fn check_invocation(mut app: Staged, code: i32) -> Result<()> {
    let prefix = app.dir.path.clone();
    fs::set_permissions(
        app.program.parent().unwrap(),
        fs::Permissions::from_mode(0o555),
    )?;
    let project = tempfile::tempdir()?;
    let cwd = project.path().join("subdir");
    fs::create_dir(&cwd)?;
    let input = format!("{code}\n");
    fs::write(cwd.join("input.json"), &input)?;
    let mut command = app.command(vec![
        "--flag".into(),
        "two words; $HOME".into(),
        "input.json".into(),
    ]);
    // The production command inherits cwd. Simulate invoking mise in a
    // read-only subdirectory without changing the test process's cwd.
    assert!(command.get_current_dir().is_none());
    fs::set_permissions(&cwd, fs::Permissions::from_mode(0o555))?;
    use std::io::Read;
    let (mut stdout, out) = io::pipe()?;
    let (mut stderr, err) = io::pipe()?;
    command
        .env_clear()
        .current_dir(&cwd)
        .stdout(out)
        .stderr(err);
    let result = run_app(command, &mut app.dir);
    fs::set_permissions(&cwd, fs::Permissions::from_mode(0o700))?;
    let status = result?;
    let mut output = Vec::new();
    stdout.read_to_end(&mut output)?;
    let mut errors = Vec::new();
    stderr.read_to_end(&mut errors)?;
    drop(app);
    assert!(!prefix.try_exists()?);
    assert_eq!(status.code(), Some(code));
    assert_eq!(output, input.as_bytes());
    assert_eq!(errors, b"two words; $HOME\n");
    assert_eq!(fs::read_dir(cwd)?.count(), 1);
    Ok(())
}

#[test]
fn tracked_app_preserves_exit_status_and_arguments() -> Result<()> {
    let mut command = workers::command("/bin/sh");
    command.args([
        "-c",
        r#"test "$1" = 'two words' && exit 42"#,
        "sh",
        "two words",
    ]);
    let root = tempfile::tempdir()?;
    let cache = runtime::Runtime::open(root.path(), "test")?;
    let mut dir = Prefix::new(root.path(), &cache.lease)?;
    drop(cache);
    assert_eq!(run_app(command, &mut dir)?.code(), Some(42));
    let path = dir.path.clone();
    drop(dir);
    assert!(!path.exists());
    assert_eq!(fs::read_dir(root.path().join("runtime/store"))?.count(), 0);
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn sandbox_receipts_recheck_the_current_program_and_signatures_offline() -> Result<()> {
    let temp = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let root = temp.path().canonicalize()?;
    let resolved = resolve_app(Some("demo"))?;
    let path = &resolved.closure.outputs()["bin"];
    let signed = Cache::signed(path)?;
    let client = &signed.client;
    assert!(sandbox_program(&resolved, &root, client, true, None, no_fetch).is_err());
    let store = root.join("runtime/store");
    let (_, lease) = sandbox_program(&resolved, &root, client, false, None, |key| {
        signed.fetch(key)
    })?;
    let active = lease.before_launch()?;
    let (_, replay) = sandbox_program(
        &resolve_app(Some("tool"))?,
        &root,
        client,
        true,
        None,
        no_fetch,
    )?;
    let reader = fs::File::open(&store)?;
    active.finish()?;
    drop(lease);
    assert!(matches!(
        reader.try_lock(),
        Err(fs::TryLockError::WouldBlock)
    ));
    drop(replay);
    reader.try_lock()?;
    drop(reader);
    assert!(
        sandbox_program(
            &resolve_app(Some("missing"))?,
            &root,
            client,
            true,
            None,
            no_fetch
        )
        .is_err()
    );
    check_invocation(stage(&resolved, &root, client, true, None, no_fetch)?, 0)?;
    assert!(sandbox_program(&resolved, &root, &Client::default(), false, None, no_fetch).is_err());
    Ok(())
}

#[test]
fn replay_keeps_store_leased_until_command_or_build_finishes() -> Result<()> {
    use std::fs::{File, TryLockError};
    let temp = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let root = temp.path().canonicalize()?;
    let resolved = resolve_app(Some("demo"))?;
    let signed = Cache::signed(&resolved.closure.outputs()["bin"])?;
    let package = resolve(Installable::Package("tool"))?;
    let path = root.join("runtime/store");
    let check_busy = || -> Result<()> {
        assert!(matches!(
            File::open(&path)?.try_lock(),
            Err(TryLockError::WouldBlock)
        ));
        Ok(())
    };
    let mut first = stage(&resolved, &root, &signed.client, false, None, |key| {
        check_busy().map_err(|e| io::Error::other(e.to_string()))?;
        signed.fetch(key)
    })?;
    check_busy()?;
    let active = first.dir.lease.before_launch()?;
    let mut second = stage(&resolved, &root, &signed.client, true, None, no_fetch)?;
    active.finish()?;
    // Synthetic program rejects the missing arguments. A nonzero exit
    // still confirms completion and releases only this invocation.
    assert_eq!(
        run_app(first.command(vec![]), &mut first.dir)?.code(),
        Some(41)
    );
    drop(first);
    check_busy()?;
    second.program = root.join("missing");
    assert!(run_app(second.command(vec![]), &mut second.dir).is_err());
    drop(second);
    File::open(&path)?.try_lock()?;
    assert_eq!(fs::read_dir(&path)?.count(), 1);
    let built = build::realize(&package, "bin", &root, &signed.client, true, None, no_fetch)?;
    assert!(built.join("bin/file").exists());
    File::open(&path)?.try_lock()?;
    crate::file::remove_all(root)?;
    Ok(())
}

// A launch error reported before the supervisor's completion byte must not
// reach the CLI as an exit status, even when the files are kept.
#[cfg(target_os = "linux")]
#[test]
fn launch_errors_are_not_exit_statuses() {
    use std::os::unix::process::ExitStatusExt;
    let err = launched(ExitStatus::from_raw(-nix::libc::ENOENT)).unwrap_err();
    assert_eq!(
        err.downcast_ref::<io::Error>().map(io::Error::kind),
        Some(io::ErrorKind::NotFound)
    );
    assert_eq!(
        launched(ExitStatus::from_raw(42 << 8)).unwrap().code(),
        Some(42)
    );
}
