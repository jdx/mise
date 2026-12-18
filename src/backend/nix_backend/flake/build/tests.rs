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
        packages.x86_64-linux.headers = (pkg [ "out" "dev" ]).dev;
        packages.x86_64-linux.invalid = (pkg [ "out" ]) // { outputName = throw "broken"; };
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
fn output_selection_respects_the_flake_unless_explicitly_overridden() -> Result<()> {
    let pkg = package("default")?;
    assert_eq!(select(&pkg, None)?, "out");
    assert_eq!(select(&pkg, Some("dev"))?, "dev");
    assert!(select(&pkg, Some("unknown")).is_err());
    assert_eq!(select(&package("single")?, None)?, "bin");
    assert_eq!(select(&package("multi")?, None)?, "bin");
    let headers = package("headers")?;
    assert_eq!(select(&headers, None)?, "dev");
    assert_eq!(select(&headers, Some("out"))?, "out");
    let invalid = package("invalid")?;
    assert!(
        select(&invalid, None)
            .unwrap_err()
            .to_string()
            .contains("Select --output from [out]")
    );
    assert_eq!(select(&invalid, Some("out"))?, "out");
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
            output::Purpose::Build("bin"),
            root.path(),
            &client,
            output::Lookup::Online,
            fetch,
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
    exercise_build(false, r#"[ "out" ]"#, "out", None, None)?;
    exercise_build(true, r#"[ "dev" ]"#, "dev", None, None)?;
    exercise_build(false, r#"[ "dev" "out" ]"#, "dev", None, None)?;
    exercise_build(false, r#"[ "out" "dev" ]"#, "dev", Some("dev"), None)
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
#[ignore = "requires working Bubblewrap user namespaces and static /usr/bin/busybox"]
fn sandboxed_public_go_module_build_and_replay() -> Result<()> {
    let mut go = go::Approvals::new(&["example.org/Lib@v1.2.3".into()])?.unwrap();
    go.fixture = Some(|url| {
        use std::io::Write;
        assert_eq!(
            url,
            "https://proxy.golang.org/example.org/!lib/@v/v1.2.3.zip"
        );
        let mut zip = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
        zip.start_file(
            "example.org/Lib@v1.2.3/go.mod",
            zip::write::SimpleFileOptions::default(),
        )?;
        zip.write_all(GO_MOD)?;
        Ok(zip.finish()?.into_inner())
    });
    exercise_build(false, r#"[ "out" ]"#, "out", None, Some(&go))
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const GO_MOD: &[u8] = b"module example.org/Lib\n";

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn exercise_build(
    with_dependency: bool,
    outputs: &str,
    expected_name: &str,
    requested: Option<&str>,
    go: Option<&go::Approvals>,
) -> Result<()> {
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
    use std::os::unix::ffi::OsStrExt;
    let project = if with_dependency {
        tempfile::Builder::new()
            .prefix(std::ffi::OsStr::from_bytes(b"project-\xff"))
            .tempdir()?
    } else {
        tempfile::tempdir()?
    };
    // Two recursive pins of the same ZIP yield distinct fixed store paths.
    let nar = nar_from_files([("go.mod", GO_MOD, false)])?;
    fs::write(
        project.path().join("flake.nix"),
        r#"{
      outputs = { self }: let
        system = "x86_64-linux";
        shellPkg = derivation { inherit system; name = "local-shell"; builder = "/unused"; };
        shell = "${shellPkg}/bin/sh";
        stdenv = derivation { inherit system shell; name = "local-stdenv"; builder = shell; };
        goModule = outputHash: derivation {
          inherit system;
          name = "Lib_v1.2.3";
          goPackagePath = "example.org/Lib";
          version = "v1.2.3";
          inherit outputHash;
          outputHashMode = "recursive";
          builder = "${shellPkg}/bin/bash";
          args = [ "-e" "/nix/store/44444444444444444444444444444444-source-stdenv.sh"
                        "/nix/store/q76cvp13zqrwsa3mg29zxf3171f15w2s-fetch.sh" ];
        };
      in {
        packages.x86_64-linux.default = derivation {
          inherit system stdenv;
          name = "synthetic-test-package";
          outputs = PACKAGE_OUTPUTS;
          src = self;
          modules = if WITH_GO then [ (goModule "GO_SHA256") (goModule "GO_SHA512") ] else [];
          helper = if WITH_DEPENDENCY then derivation {
            inherit system stdenv;
            name = "local-helper";
            builder = shell;
            args = [ "-ec" "echo trusted > $out" ];
          } else "";
          builder = shell;
          args = [ "-euc" ''
            if [ -n "$helper" ]; then
              IFS= read -r value < "$helper"
              test "$value" = trusted
            fi
            test ! -e /usr/bin
            test ! -e /home
            test ! -e /etc/shadow
            test "$PWD" = /build
            IFS= read -r text < "$src/message"
            if [ -n "$modules" ]; then
              set -- $modules
              test "$#" = 2
              test "$1" != "$2"
              IFS= read -r text < "$1/go.mod"
              IFS= read -r other < "$2/go.mod"
              test "$text" = "$other"
            fi
            for output in $outputs; do
              case "$output" in
                out) printf '%s\n' "$text" > "$out" ;;
                dev) printf 'dev: %s\n' "$text" > "$dev" ;;
              esac
            done
          '' ];
        };
      };
    }"#
        .replace("PACKAGE_OUTPUTS", outputs)
        .replace("WITH_GO", if go.is_some() { "true" } else { "false" })
        .replace("GO_SHA256", &mise_pkg_store::source::nar_hash(&nar))
        .replace(
            "GO_SHA512",
            &format!(
                "sha512-{}",
                BASE64_STANDARD.encode(sha2::Sha512::digest(&nar))
            ),
        )
        .replace(
            "WITH_DEPENDENCY",
            if with_dependency { "true" } else { "false" },
        ),
    )?;
    let message = "only the snapshot\n";
    fs::write(project.path().join("message"), message)?;
    let flake = LocalFlake::snapshot(&project.path().canonicalize()?, |_| true)?;
    fs::write(project.path().join("message"), "later edit\n")?;
    let mut pkg = flake.resolve_installable(
        &flake.fetch(no_fetch)?,
        "x86_64-linux",
        Installable::Package("default"),
    )?;
    let mut module_keys = std::collections::BTreeSet::new();
    if go.is_some() {
        // Supply the script identities as source inputs without fetching or
        // executing gomod2nix. Plain string literals carry no Nix context.
        for module in pkg
            .closure
            .derivations
            .values_mut()
            .filter(|d| d.json["name"] == "Lib_v1.2.3")
        {
            let scripts = module.json["args"].as_array().unwrap()[1..]
                .iter()
                .map(|v| {
                    v.as_str()
                        .unwrap()
                        .strip_prefix("/nix/store/")
                        .unwrap()
                        .to_owned()
                })
                .collect::<Vec<_>>();
            module.json["inputs"]["srcs"] = serde_json::json!(scripts);
            module_keys.insert(mise_pkg::narinfo_path(&module.outputs["out"]).unwrap());
        }
        assert_eq!(module_keys.len(), 2);
    }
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
    let data = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let local = Local {
        snapshot: &flake,
        project: project.path(),
        data: data.path(),
        go,
        dependencies: &Default::default(),
    };
    let name = select(&pkg, requested)?;
    assert_eq!(name, expected_name);
    let expected = if go.is_some() {
        String::from_utf8(GO_MOD.to_vec())?
    } else if name == "dev" {
        format!("dev: {message}")
    } else {
        message.to_owned()
    };
    let build = |fetch| realize(&pkg, name, root.path(), &client, false, Some(local), fetch);
    assert!(build(miss).is_err());
    let selected = mise_pkg::narinfo_path(&pkg.closure.outputs()[name]).unwrap();
    let helper = pkg
        .closure
        .derivations
        .iter()
        .find(|(_, d)| d.json["name"] == "local-helper");
    assert_eq!(helper.is_some(), with_dependency);
    let dependencies = helper.iter().map(|(drv, _)| (*drv).clone()).collect();
    let unapproved = local;
    let local = Local {
        dependencies: &dependencies,
        ..local
    };
    let dependency_key = helper.and_then(|(_, d)| mise_pkg::narinfo_path(&d.outputs["out"]));
    if let Some(ref dependency) = dependency_key {
        let fetch = |key: &str| {
            if key == selected || key == dependency {
                return Err(miss(key).unwrap_err());
            }
            Ok(files[key].as_slice())
        };
        let error = realize(
            &pkg,
            name,
            root.path(),
            &client,
            false,
            Some(unapproved),
            fetch,
        )
        .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains(helper.unwrap().0.as_str()), "{message}");
        assert!(message.contains("--build-dependency"), "{message}");
        assert!(
            message.contains("Signed outputs require all references in the signed cache"),
            "{message}"
        );
        assert!(
            realize(
                &pkg,
                name,
                root.path(),
                &client,
                false,
                Some(local),
                |key| {
                    if key == dependency {
                        return Err(io::ErrorKind::NotFound.into());
                    }
                    fetch(key)
                }
            )
            .is_err()
        );
    }
    let mut probes = 0;
    let path = realize(
        &pkg,
        name,
        root.path(),
        &client,
        false,
        Some(local),
        |key| {
            if dependency_key.as_deref() == Some(key) || module_keys.contains(key) {
                return Err(miss(key).unwrap_err());
            }
            if key == selected {
                probes += 1;
                return Err(miss(key).unwrap_err());
            }
            Ok(files[key].as_slice())
        },
    )?;
    assert_eq!(probes, 1);
    assert_eq!(fs::read_to_string(&path)?, expected);
    assert!(!project.path().join("result").exists());
    if with_dependency {
        assert!(
            realize(
                &pkg,
                name,
                root.path(),
                &client,
                true,
                Some(unapproved),
                no_fetch
            )
            .is_err()
        );
    }
    if name == "dev" && pkg.closure.outputs().contains_key("out") {
        assert!(
            realize(
                &pkg,
                "out",
                root.path(),
                &client,
                true,
                Some(local),
                no_fetch
            )
            .is_err()
        );
    }
    if with_dependency {
        let mut bytes = project.path().as_os_str().as_bytes().to_vec();
        *bytes.iter_mut().find(|b| **b == 0xff).unwrap() = 0xfe;
        let other = Path::new(std::ffi::OsStr::from_bytes(&bytes));
        assert_eq!(other.to_string_lossy(), project.path().to_string_lossy());
        let alternate = Local {
            project: other,
            ..local
        };
        assert!(
            realize(
                &pkg,
                name,
                root.path(),
                &client,
                true,
                Some(alternate),
                no_fetch
            )
            .is_err()
        );
    }
    if go.is_some() {
        // A superset still authorizes this module, but must select a different pin.
        for args in [
            vec![],
            vec!["example.org/Lib@v1.2.4".into()],
            vec![
                "example.org/Lib@v1.2.3".into(),
                "example.org/extra@v1.0.0".into(),
            ],
        ] {
            let changed = go::Approvals::new(&args)?;
            let other = Local {
                go: changed.as_ref(),
                ..local
            };
            assert!(
                realize(
                    &pkg,
                    name,
                    root.path(),
                    &client,
                    true,
                    Some(other),
                    no_fetch
                )
                .is_err()
            );
        }
    }
    let mut warm = go::Approvals::new(&["example.org/Lib@v1.2.3".into()])?.unwrap();
    warm.fixture = Some(|url| panic!("unexpected offline download of {url}"));
    let local = Local {
        go: go.map(|_| &warm),
        ..local
    };
    let replay = || {
        realize(
            &pkg,
            name,
            root.path(),
            &client,
            true,
            Some(local),
            no_fetch,
        )
    };
    // Never grant permission to an ordinary build or trust an old relocation.
    assert!(realize(&pkg, name, root.path(), &client, true, None, no_fetch).is_err());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    fs::write(&path, "tampered")?;
    let fresh = replay()?;
    assert_ne!(fresh, path);
    assert_eq!(fs::read_to_string(fresh)?, expected);
    assert!(
        realize(
            &pkg,
            name,
            root.path(),
            &Client::default(),
            true,
            Some(local),
            no_fetch
        )
        .is_err()
    );
    let online = realize(&pkg, name, root.path(), &client, false, Some(local), miss)?;
    assert_eq!(fs::read_to_string(online)?, expected);
    assert!(
        realize(
            &pkg,
            name,
            root.path(),
            &client,
            false,
            Some(local),
            |_| Ok(io::empty())
        )
        .is_err()
    );
    let changed = LocalFlake::snapshot(&project.path().canonicalize()?, |_| true)?;
    let different = Local {
        snapshot: &changed,
        ..local
    };
    assert!(
        realize(
            &pkg,
            name,
            root.path(),
            &client,
            true,
            Some(different),
            no_fetch
        )
        .is_err()
    );
    let pin = fs::read_dir(data.path().join("nix-local-pins"))?
        .next()
        .unwrap()?
        .path();
    let bytes = fs::read(&pin)?;
    fs::remove_file(&pin)?;
    assert!(replay().is_err());
    fs::write(&pin, &bytes)?;
    fs::set_permissions(&pin, fs::Permissions::from_mode(0o644))?;
    assert!(replay().is_err());
    fs::set_permissions(&pin, fs::Permissions::from_mode(0o600))?;
    let mut corrupted = bytes.clone();
    *corrupted.last_mut().unwrap() ^= 1;
    fs::write(&pin, corrupted)?;
    assert!(replay().is_err());
    fs::write(&pin, bytes)?;
    replay()?;
    // A corrupt signed receipt must never redirect to a valid local pin.
    let logical = &pkg.closure.outputs()[name];
    let signed = root.path().join("runtime").join(format!(
        "{}.json",
        hex::encode(Sha256::digest(format!("output:{logical}")))
    ));
    fs::write(&signed, "invalid")?;
    assert!(replay().is_err());
    fs::remove_file(signed)?;
    let receipt = walkdir::WalkDir::new(root.path().join("runtime/local"))
        .into_iter()
        .flatten()
        .find(|entry| entry.file_name() == "receipt")
        .unwrap();
    let original = fs::read(receipt.path())?;
    fs::write(receipt.path(), "{}")?;
    assert!(replay().is_err());
    fs::write(receipt.path(), original)?;
    // Damage the signed dependency store. A valid pin alone cannot authorize reuse.
    let store = receipt.path().parent().unwrap().join("store");
    let shell_file = walkdir::WalkDir::new(store)
        .into_iter()
        .flatten()
        .find(|entry| entry.file_name() == "sh" && entry.file_type().is_file())
        .unwrap();
    fs::set_permissions(shell_file.path(), fs::Permissions::from_mode(0o600))?;
    fs::write(shell_file.path(), "corrupted")?;
    assert!(replay().is_err());
    Ok(())
}
