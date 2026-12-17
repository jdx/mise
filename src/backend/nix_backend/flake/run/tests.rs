use super::*;
use base64::prelude::*;
use ed25519_dalek::{Signer, SigningKey};
use mise_pkg_nix_build::{Installable, LocalFlake};
use sha2::{Digest, Sha256};
use std::fs;
use std::os::unix::fs::PermissionsExt;

fn no_fetch(key: &str) -> io::Result<io::Empty> {
    panic!("unexpected download of {key}")
}

fn resolve_app(name: Option<&str>) -> Result<ResolvedInstallable> {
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
    Ok(local.resolve_installable(&inputs, "x86_64-linux", Installable::App(name))?)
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
    let offline = || stage(&resolved, &root, &client, true, no_fetch);
    assert!(offline().is_err());
    let first = stage(&resolved, &root, &client, false, |key| {
        if key == url {
            Ok(nar.as_slice())
        } else {
            assert_eq!(key, mise_pkg::narinfo_path(path).unwrap());
            Ok(info.as_bytes())
        }
    })?;
    let second = offline()?;
    assert_ne!(first.program, second.program);
    check_invocation(first, 0)?;
    check_invocation(second, 23)?;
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
        check_invocation(stage(&selection, &root, &client, true, no_fetch)?, 0)?;
    }
    // Reject a missing program after replay has populated the prefix.
    let mut missing = resolve_app(Some("demo"))?;
    missing.program = Some(format!("{path}/missing"));
    assert!(stage(&missing, &root, &client, true, no_fetch).is_err());
    assert_eq!(root.read_dir()?.count(), 1);
    let cache = root.join("runtime");
    let metadata = cache.join(format!(
        "{}.json",
        hex::encode(Sha256::digest(format!("output:{path}")))
    ));
    let original = fs::read_to_string(&metadata)?;
    fs::write(&metadata, original.replace("Sig: test:", "Sig: untrusted:"))?;
    assert!(offline().is_err());
    assert!(stage(&resolved, &root, &client, false, no_fetch).is_err());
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
    assert_eq!(root.read_dir()?.count(), 1);
    crate::file::remove_all(object)?;
    Ok(())
}

fn check_invocation(app: Staged, code: i32) -> Result<()> {
    let prefix = app._dir.path.clone();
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
    let result = command.env_clear().current_dir(&cwd).output();
    fs::set_permissions(&cwd, fs::Permissions::from_mode(0o700))?;
    let output = result?;
    drop(app);
    assert!(!prefix.try_exists()?);
    assert_eq!(output.status.code(), Some(code));
    assert_eq!(output.stdout, input.as_bytes());
    assert_eq!(output.stderr, b"two words; $HOME\n");
    assert_eq!(fs::read_dir(cwd)?.count(), 1);
    Ok(())
}
