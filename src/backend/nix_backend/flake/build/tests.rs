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
