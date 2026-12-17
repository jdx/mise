use super::*;
use mise_pkg_nix_build::{Installable, LocalFlake};
use std::fs;

fn no_fetch(key: &str) -> io::Result<io::Empty> {
    panic!("unexpected download of {key}")
}

fn package(name: &str) -> Result<ResolvedInstallable> {
    let dir = tempfile::tempdir()?;
    fs::write(
        dir.path().join("flake.nix"),
        r#"{
      outputs = { self }: let pkg = outputs: derivation {
        inherit outputs;
        name = "long-package-name-to-leave-room-for-private-test-paths-01234567890123456789";
        builder = "/never-built";
        system = "x86_64-linux";
      }; in {
        packages.x86_64-linux.default = pkg [ "out" "dev" ];
        packages.x86_64-linux.single = pkg [ "bin" ];
        packages.x86_64-linux.multi = pkg [ "bin" "dev" ];
      };
    }"#,
    )?;
    let flake = LocalFlake::snapshot(&dir.path().canonicalize()?, |_| true)?;
    Ok(flake.resolve_installable(
        &flake.fetch(no_fetch)?,
        "x86_64-linux",
        Installable::Package(name),
    )?)
}

#[test]
fn output_selection_is_explicit_when_ambiguous() -> Result<()> {
    let pkg = package("default")?;
    assert_eq!(select(&pkg, None)?, "out");
    assert_eq!(select(&pkg, Some("dev"))?, "dev");
    assert!(select(&pkg, Some("unknown")).is_err());
    assert_eq!(select(&package("single")?, None)?, "bin");
    assert!(select(&package("multi")?, None).is_err());
    Ok(())
}

fn miss(_: &str) -> io::Result<io::Empty> {
    Err(io::Error::other(super::super::super::install::HttpStatus(
        reqwest::StatusCode::NOT_FOUND,
    )))
}

#[test]
fn local_build_requires_a_definite_miss_and_explicit_permission() -> Result<()> {
    let resolved = package("single")?;
    let root = tempfile::tempdir()?;
    let client = Client::default();
    let stage = |fetch: fn(&str) -> io::Result<io::Empty>| {
        output::stage(
            &resolved,
            "bin",
            root.path(),
            &client,
            false,
            fetch,
            |_, _| unreachable!(),
        )
    };
    let (prefix, path) = stage(miss)?;
    assert!(path.is_none());
    let store = fs::File::open(root.path().join("runtime/store"))?;
    assert!(matches!(
        store.try_lock(),
        Err(fs::TryLockError::WouldBlock)
    ));
    fs::File::open(root.path().join("runtime"))?.try_lock()?;
    drop(prefix);
    store.try_lock()?;
    drop(store);
    assert!(stage(|_| Err(io::ErrorKind::NotFound.into())).is_err());
    assert!(stage(|_| Err(io::ErrorKind::TimedOut.into())).is_err());
    assert!(stage(|_| Ok(io::empty())).is_err());
    let err = realize(&resolved, "bin", root.path(), &client, false, None, miss).unwrap_err();
    assert!(err.to_string().contains("--build-local"));
    Ok(())
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
#[ignore = "requires working Bubblewrap user namespaces and static /usr/bin/busybox"]
fn sandboxed_local_build_after_miss() -> Result<()> {
    use base64::prelude::*;
    use ed25519_dalek::{Signer, SigningKey};
    use mise_pkg_store::source::nar_from_files;
    use sha2::{Digest, Sha256};
    use std::collections::BTreeMap;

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
    let project = tempfile::tempdir()?;
    fs::write(
        project.path().join("flake.nix"),
        r#"{
      outputs = { self }: let
        system = "x86_64-linux";
        shellPkg = derivation { inherit system; name = "local-shell"; builder = "/unused"; };
        shell = "${shellPkg}/bin/sh";
        stdenv = derivation { inherit system shell; name = "local-stdenv"; builder = shell; };
      in {
        packages.x86_64-linux.default = derivation {
          inherit system stdenv;
          name = "synthetic-test-package";
          src = self;
          builder = shell;
          args = [ "-euc" ''
            test ! -e /usr/bin
            test ! -e /home
            test ! -e /etc/shadow
            test "$PWD" = /build
            IFS= read -r text < "$src/message"
            printf '%s\n' "$text" > "$out"
          '' ];
        };
      };
    }"#,
    )?;
    let message = "only the snapshot\n";
    fs::write(project.path().join("message"), message)?;
    let flake = LocalFlake::snapshot(&project.path().canonicalize()?, |_| true)?;
    fs::write(project.path().join("message"), "later edit\n")?;
    let pkg = flake.resolve_installable(
        &flake.fetch(no_fetch)?,
        "x86_64-linux",
        Installable::Package("default"),
    )?;
    let env = &pkg.closure.derivations[&pkg.closure.drv_path].json["env"];
    let shell = env["builder"]
        .as_str()
        .unwrap()
        .strip_suffix("/bin/sh")
        .unwrap();
    let stdenv = env["stdenv"].as_str().unwrap();
    let key = SigningKey::from_bytes(&[7; 32]);
    let public = BASE64_STANDARD.encode(key.verifying_key().as_bytes());
    let client = Client::new(&format!("test:{public}"))?;
    let mut files = BTreeMap::new();
    for (path, nar, refs) in [
        (
            shell,
            nar_from_files([("bin/sh", fs::read("/usr/bin/busybox")?.as_slice(), true)])?,
            "",
        ),
        (
            stdenv,
            nar_from_files([("setup", b"".as_slice(), false)])?,
            shell,
        ),
    ] {
        let hash = nar_hash(&nar);
        let size = nar.len();
        let sig = key.sign(format!("1;{path};{hash};{size};{refs}").as_bytes());
        let url = format!("nar/{}.nar", &hash[7..]);
        let info = format!(
            "StorePath: {path}\nURL: {url}\nCompression: none\nFileHash: {hash}\nFileSize: {size}\nNarHash: {hash}\nNarSize: {size}\nReferences: {}\nSig: test:{}\n",
            refs.trim_start_matches("/nix/store/"),
            BASE64_STANDARD.encode(sig.to_bytes())
        );
        files.insert(url, nar);
        files.insert(mise_pkg::narinfo_path(path).unwrap(), info.into_bytes());
    }
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let build = |fetch| {
        realize(
            &pkg,
            "out",
            root.path(),
            &client,
            false,
            Some(&flake),
            fetch,
        )
    };
    assert!(build(miss).is_err());
    let selected = mise_pkg::narinfo_path(&pkg.closure.outputs()["out"]).unwrap();
    let mut probes = 0;
    let path = realize(
        &pkg,
        "out",
        root.path(),
        &client,
        false,
        Some(&flake),
        |key| {
            if key == selected {
                probes += 1;
                return Err(miss(key).unwrap_err());
            }
            Ok(files[key].as_slice())
        },
    )?;
    assert_eq!(probes, 1);
    assert_eq!(fs::read_to_string(path)?, message);
    assert!(!project.path().join("result").exists());
    assert!(
        realize(
            &pkg,
            "out",
            root.path(),
            &client,
            true,
            Some(&flake),
            no_fetch
        )
        .is_err()
    );
    Ok(())
}
