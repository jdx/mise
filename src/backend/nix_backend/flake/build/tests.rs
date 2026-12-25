use super::*;
use jdix_nix_build::{Installable, LocalFlake};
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
    let temp = tempfile::tempdir()?;
    // The store requires a canonical path, and macOS keeps TMPDIR behind /var.
    let root = temp.path().canonicalize()?;
    let client = Client::default();
    let stage = |fetch: fn(&str) -> io::Result<io::Empty>| {
        output::stage(
            &resolved,
            output::Purpose::Build("bin"),
            &root,
            &client,
            output::Lookup::Online,
            fetch,
        )
    };
    let (prefix, path) = stage(miss)?;
    assert!(path.is_none());
    let store = fs::File::open(root.join("runtime/store"))?;
    assert!(matches!(
        store.try_lock(),
        Err(fs::TryLockError::WouldBlock)
    ));
    fs::File::open(root.join("runtime"))?.try_lock()?;
    drop(prefix);
    store.try_lock()?;
    drop(store);
    assert!(stage(|_| Err(io::ErrorKind::NotFound.into())).is_err());
    assert!(stage(|_| Err(io::ErrorKind::TimedOut.into())).is_err());
    assert!(stage(|_| Ok(io::empty())).is_err());
    let err = realize(&resolved, "bin", &root, &client, false, None, miss).unwrap_err();
    assert!(err.to_string().contains(super::no_local_builds_reason()));
    Ok(())
}

/// Make the next replay restore the build from its receipt and store. Until
/// then, it reuses the output in the Nix root, checked by its pinned digest.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn forget_retained_build(data: &Path) -> Result<()> {
    let pins = data.join("nix-local-pins").read_dir()?;
    let pins = pins.collect::<io::Result<Vec<_>>>()?;
    let retained = |pin: &&fs::DirEntry| pin.path().extension().is_some_and(|ext| ext == "build");
    let pin = pins.iter().find(retained).expect("no retained build");
    Ok(fs::remove_file(pin.path())?)
}

// The relocated store path must fit the placeholder in the synthetic
// binary. A deep TMPDIR is fine for the project and receipts.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn short_store_root() -> io::Result<tempfile::TempDir> {
    use std::os::unix::fs::PermissionsExt;
    tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in("/tmp")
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
    let mut go = go::Approvals::new(&["example.org/Lib@v1.2.3".into()], None)?.unwrap();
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
mod sandbox;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use sandbox::exercise_build;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod vendor;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod shallow;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod app;
