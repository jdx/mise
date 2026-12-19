use super::*;
use base64::prelude::*;
use ed25519_dalek::{Signer, SigningKey};
use mise_pkg_nix_build::Installable;
use mise_pkg_store::source::nar_from_files;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

#[test]
fn snapshot_limit_excludes_only_the_root() -> Result<()> {
    use mise_pkg_store::source::{LargeSource, nar_hash};

    let limit = mise_pkg_nix_build::DevShellPlan::MAX_SNAPSHOT_ENTRIES;
    let files: Vec<_> = (0..limit).map(|i| format!("dir/{i}")).collect();
    // The nested directory counts as one entry.
    for count in [limit - 1, limit] {
        let nar = nar_from_files(
            files[..count]
                .iter()
                .map(|name| (name.as_str(), b"".as_slice(), false)),
        )?;
        let source = LargeSource::verify(&nar, &nar_hash(&nar))?;
        assert_eq!(source.entries().count(), count + 2);
        assert_eq!(check_snapshot_size(&source).is_ok(), count < limit);
    }
    Ok(())
}

fn no_fetch(key: &str) -> io::Result<io::Empty> {
    panic!("unexpected download of {key}")
}

fn nar_hash(nar: &[u8]) -> String {
    let hash = Sha256::digest(nar);
    let alphabet = b"0123456789abcdfghijklmnpqrsvwxyz";
    let mut encoded = String::from("sha256:");
    for digit in (0..52).rev() {
        let mut value = 0;
        for bit in (digit * 5..digit * 5 + 5).rev() {
            let byte = hash.get(bit / 8).copied().unwrap_or(0);
            value = (value << 1) | ((byte >> (bit % 8)) & 1);
        }
        encoded.push(alphabet[value as usize] as char);
    }
    encoded
}

fn sign(
    files: &mut BTreeMap<String, Vec<u8>>,
    key: &SigningKey,
    path: &str,
    nar: Vec<u8>,
    reference: &str,
) {
    let hash = nar_hash(&nar);
    let size = nar.len();
    let signature = key.sign(format!("1;{path};{hash};{size};{reference}").as_bytes());
    let sig = BASE64_STANDARD.encode(signature.to_bytes());
    let url = format!("nar/{}.nar", &hash[7..]);
    let name = reference.strip_prefix("/nix/store/").unwrap();
    let info = format!(
        "StorePath: {path}\nURL: {url}\nCompression: none\nFileHash: {hash}\nFileSize: {size}\nNarHash: {hash}\nNarSize: {size}\nReferences: {name}\nSig: fixture:{sig}\n"
    );
    files.insert(mise_pkg::narinfo_path(path).unwrap(), info.into_bytes());
    files.insert(url, nar);
}

// Pack only the system Bash, its loader and shared libraries. The kernel
// invokes the loader directly for this wrapper, so no /usr or /lib mount
// or host Nix installation is needed inside the sandbox.
fn bash(path: &str) -> Result<Vec<u8>> {
    let wrapper = format!("#!{path}/ld {path}/bash\nexec {path}/ld {path}/bash \"$@\"\n");
    let libs = Command::new("/usr/bin/ldd")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .arg("/bin/bash")
        .output()?;
    ensure!(libs.status.success(), "cannot inspect system Bash");
    let mut files = BTreeMap::from([
        ("bash", fs::read("/bin/bash")?),
        ("bin/sh", wrapper.into_bytes()),
    ]);
    let lines = std::str::from_utf8(&libs.stdout)?;
    for lib in lines.split_whitespace().filter(|s| s.starts_with('/')) {
        let name = lib.rsplit('/').next().unwrap();
        files.insert(
            if name.starts_with("ld-") { "ld" } else { name },
            fs::read(lib)?,
        );
    }
    ensure!(files.contains_key("ld"), "expected glibc loader");
    Ok(nar_from_files(
        files
            .iter()
            .map(|(&name, data)| (name, data.as_slice(), true)),
    )?)
}

#[test]
fn signed_develop_runs_replays_offline_and_rejects_tampering() -> Result<()> {
    if let Err(err) = check_sandbox() {
        eprintln!("skipping development command because Bubblewrap is unavailable: {err}");
        return Ok(());
    }
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().canonicalize()?;
    let checkout = root.join("project");
    let cwd = checkout.join("sub dir");
    fs::create_dir_all(&cwd)?;
    fs::write(cwd.join("message"), "project data\n")?;
    let system = super::super::system()?;
    fs::write(
        checkout.join("flake.nix"),
        r#"{
      outputs = { self }:
        let
          system = "SYSTEM";
          boot = derivation { name = "boot"; inherit system; builder = "/never"; };
          shell = "${boot}/bin/sh";
          stdenv = derivation { name = "stdenv"; inherit system shell; builder = shell; };
        in {
          devShells.SYSTEM.default = derivation {
            name = "dev"; inherit system stdenv; builder = shell;
            LD_LIBRARY_PATH = boot;
            shellHook = ''
              [[ $READY == yes && $(<message) == 'project data' ]] || exit 80
              [[ ! -e stop ]] || exit 81
              if [[ -w . ]]; then
                printf hooked > generated || exit 82
              fi
              export FROM_HOOK='two words; $(exit 88)'
            '';
          };
        };
    }"#
        .replace("SYSTEM", system),
    )?;
    let project = Project::discover(&checkout, true, |_| Ok(()))?;
    let snapshot = LocalFlake::snapshot(&checkout, |_| true)?;
    let inputs = snapshot.fetch(no_fetch)?;
    let resolved = snapshot.resolve_installable(&inputs, system, Installable::DevShell(None))?;
    let closure = &resolved.closure;
    let env = &closure.derivations[&closure.drv_path].json["env"];
    let boot = env["LD_LIBRARY_PATH"].as_str().unwrap();
    let stdenv = env["stdenv"].as_str().unwrap();
    let key = SigningKey::from_bytes(&[42; 32]);
    let client = Client::new(&format!(
        "fixture:{}",
        BASE64_STANDARD.encode(key.verifying_key().to_bytes())
    ))?;
    let mut files = BTreeMap::new();
    sign(&mut files, &key, boot, bash(boot)?, boot);
    let setup = nar_from_files([("setup", b"export READY=yes\n".as_slice(), false)])?;
    sign(&mut files, &key, stdenv, setup, boot);

    let session = Session {
        resolved: &resolved,
        project: &project,
        snapshot: &snapshot,
        root: &root,
        cwd: &cwd,
        options: DevelopOptions::default(),
    };
    let script = r#"
[[ $READY == yes && ! -v shellHook && ! -v FROM_HOOK && $PWD == '/workspace/sub dir' && ! -w . ]]
[[ $(<message) == 'project data' && $# == 4 && $1 == '--flag' && $2 == 'two words; $(exit 88)' && -z $3 ]]
exit "$4"
"#;
    let mut argv = [
        "/bin/sh",
        "-ec",
        script,
        "bash",
        "--flag",
        "two words; $(exit 88)",
        "",
        "0",
    ]
    .map(str::to_owned);
    assert!(session.run(&argv, &client, true, no_fetch).is_err());
    let first = session.run(&argv, &client, false, |k| Ok(files[k].as_slice()))?;
    assert!(first.success(), "{first}");
    drop(files);
    assert!(
        session
            .run(&argv, &Client::default(), true, no_fetch)
            .is_err()
    );
    argv[7] = "23".into();
    assert_eq!(
        session.run(&argv, &client, true, no_fetch)?.code(),
        Some(23)
    );
    // Reuse the same signed receipt. Hook consent belongs to this call only.
    let hooked = Session {
        options: DevelopOptions {
            shell_hook: true,
            ..Default::default()
        },
        ..session
    };
    let mut opted_in = argv.clone();
    opted_in[2] = r#"[[ -n $shellHook && $FROM_HOOK == "$2" && $# == 4 && -z $3 ]]"#.into();
    assert!(hooked.run(&opted_in, &client, true, no_fetch)?.success());
    fs::write(cwd.join("stop"), "")?;
    assert_eq!(hooked.run(&argv, &client, true, no_fetch)?.code(), Some(81));
    assert_eq!(
        session.run(&argv, &client, true, no_fetch)?.code(),
        Some(23)
    );
    // The live checkout now has a stop file. Each snapshot must start
    // from the original evaluated source and discard the command's edits.
    let copy = Session {
        options: DevelopOptions {
            snapshot: true,
            ..Default::default()
        },
        ..session
    };
    let copy_hooked = Session {
        options: DevelopOptions {
            snapshot: true,
            shell_hook: true,
        },
        ..session
    };
    let mut writable = argv.clone();
    writable[2] = r#"
[[ $PWD == '/workspace/sub dir' && ! -e stop && ! -e generated && ! -v FROM_HOOK ]]
[[ $(<message) == 'project data' && $2 == 'two words; $(exit 88)' && -z $3 ]]
printf edited > message
printf temporary > generated
exit "$4"
"#
    .into();
    assert_eq!(
        copy.run(&writable, &client, true, no_fetch)?.code(),
        Some(23)
    );
    opted_in[2] = r#"[[ $(<generated) == hooked && $FROM_HOOK == "$2" ]]"#.into();
    assert!(
        copy_hooked
            .run(&opted_in, &client, true, no_fetch)?
            .success()
    );
    assert_eq!(
        copy.run(&writable, &client, true, no_fetch)?.code(),
        Some(23)
    );
    assert_eq!(
        session.run(&argv, &client, true, no_fetch)?.code(),
        Some(23)
    );
    assert_eq!(fs::read_to_string(cwd.join("message"))?, "project data\n");
    assert!(!cwd.join("generated").exists());
    let missing = checkout.join("new");
    fs::create_dir(&missing)?;
    let excluded = Session {
        cwd: &missing,
        ..copy
    };
    let error = excluded
        .run(&writable, &client, true, no_fetch)
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("missing from the flake snapshot")
    );
    let limit = mise_pkg_nix_build::DevShellPlan::MAX_SNAPSHOT_ENTRIES;
    for i in 0..=limit {
        fs::write(missing.join(i.to_string()), "")?;
    }
    let large = LocalFlake::snapshot(&checkout, |_| true)?;
    let oversized = Session {
        snapshot: &large,
        ..copy_hooked
    };
    let error = oversized.run(&argv, &client, true, no_fetch).unwrap_err();
    assert!(error.to_string().contains(&format!("at most {limit}")));
    assert!(!fs::read_dir(root.join("runtime/store"))?.any(|entry| {
        entry
            .unwrap()
            .file_name()
            .as_encoded_bytes()
            .starts_with(b".mise-running-")
    }));
    let file = root
        .join("runtime/store")
        .join(stdenv.strip_prefix("/nix/store/").unwrap())
        .join("setup");
    let mode = fs::metadata(&file)?.permissions();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600))?;
    fs::write(&file, "export READY=bad\n")?;
    fs::set_permissions(&file, mode)?;
    assert!(session.run(&argv, &client, true, no_fetch).is_err());
    assert!(session.run(&argv, &client, false, no_fetch).is_err());
    assert!(hooked.run(&argv, &client, true, no_fetch).is_err());
    assert!(copy_hooked.run(&opted_in, &client, true, no_fetch).is_err());
    crate::file::remove_all(root.join("runtime"))?;
    Ok(())
}
