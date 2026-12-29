use super::super::super::{builder_fixture, cache::Cache, shallow::Grants};
use super::*;
use base64::prelude::*;
use jdix_nix_build::ShallowGitCache;
use std::os::unix::fs::PermissionsExt;

// Synthetic Git pack of a single file named language containing "grammar".
// Both endpoints are purely local fixture identities with identical bytes.
const PACK: &str = concat!(
    "UEFDSwAAAAIAAAADmAp4nJXLTQrCMBCG4X1OMXtB8tPYCCKuvMck/QYDjZU4lR5fRC/gu3h3j3aABF6G",
    "4JItOYScfcQxJXuIXIR5iI5HP0kUMbzqbel0rZuuHXRSPPWCjdtjxr7eXzzX6UxutL9o97kpS2tVFf9L",
    "I19g3oHFNFikAnicMzQwMDMxUchJzEsvTUxPZViZcuB0F9+Xgu+35PxTl6d9KBM5Ug4A9rAPjTd4nEsv",
    "SszNTSwCAAuYAujon3ZgyNGgmWcbQr9zqRxXPY323w=="
);
const REV: &str = "d6b78079710d6e09ea023168cdce20d8ae37f340";
const HASH: &str = "sha256-NGp+16yPvXOzPttCekCw1fTXtQ+h8msg2H274w5rI44=";

fn fixture(project: &Path) -> Result<(LocalFlake, [String; 2])> {
    let flake = r#"{
      outputs = { self }: let
        system = "x86_64-linux";
        boot = derivation { name = "boot"; inherit system; builder = "/never"; };
        shell = "${boot}/bin/sh";
        stdenv = derivation { name = "stdenv"; inherit system shell; builder = shell; };
        tree = repo: builtins.fetchTree {
          type = "git"; url = "https://codeberg.org/example/${repo}";
          rev = "REV"; ref = "HEAD"; shallow = true;
        };
      in { packages.x86_64-linux.default = derivation {
          name = "grammar";
          inherit system stdenv;
          src = tree "first";
          second = (tree "second").shortRev;
          builder = shell;
          args = [ "-ec" ''read -r value < "$src/language" || test "$value" = grammar
                          printf '"%s"' "$value" > "$out"'' ];
      };
      packages.x86_64-linux.combined = derivation {
          inherit system stdenv;
          name = "combined";
          builder = shell;
          value = import self.packages.x86_64-linux.default;
          args = [ "-ec" ''printf 'imported %s' "$value" > "$out"'' ];
      }; };
    }"#
    .replace("REV", REV);
    fs::write(project.join("flake.nix"), flake)?;
    let root = LocalFlake::snapshot(project, |_| true)?;
    let pins = ["first","second"].map(|repo| format!("root={},url=https://codeberg.org/example/{repo},rev={REV},lastModified=1700000000,narHash={HASH}",root.nar_hash()));
    Ok((root, pins))
}

fn evaluate(root: &LocalFlake, cache: &Cache, pins: &[String]) -> Result<Selection> {
    let grants = Grants::parse(pins)?.unwrap();
    grants.check_root(root)?;
    let inputs = root.fetch(no_fetch)?;
    Ok(Selection::Git(root.resolve_with_sources_trusted(
        &inputs,
        "x86_64-linux",
        Installable::Package("default"),
        grants.policy(cache),
        grants.transport(true),
        |_, _| panic!("unexpected import"),
    )?))
}

fn seed(cache: &Cache, pins: &[String], pack: &[u8]) -> Result<()> {
    let grants = Grants::parse(pins)?.unwrap();
    for pin in grants.policy(cache).grants {
        ShallowGitCache::store(cache, pin, pack)?;
    }
    Ok(())
}

#[test]
fn require_all_and_only_approved_trees_even_on_warm_hits() -> Result<()> {
    let project = tempfile::tempdir()?;
    let (snapshot, pins) = fixture(project.path())?;
    let dir = tempfile::tempdir()?;
    let cache = Cache::new(dir.path().join("cache"))?;
    let mut options = BuildOptions {
        allow_shallow_git: pins.to_vec(),
        ..Default::default()
    };
    assert!(options.validate().is_err());
    options.build_local = true;
    options.validate()?;
    options.public_go_module.push("example.org/mod@v1".into());
    assert!(options.validate().is_err());
    options.public_go_module.clear();
    options.public_go_sum = Some("00".repeat(32));
    options.go_vendor = Some("vendor.drv".into());
    options.go_toolchain = Some("toolchain".into());
    assert!(options.validate().is_err());
    assert!(evaluate(&snapshot, &cache, &pins).is_err());
    seed(&cache, &pins, &BASE64_STANDARD.decode(PACK)?)?;
    let selection = evaluate(&snapshot, &cache, &pins)?;
    assert!(selection.build_trees(2)?.is_some());
    assert!(evaluate(&snapshot, &cache, &pins[..1]).is_err());
    let [a, b] = pins;
    assert!(
        evaluate(
            &snapshot,
            &cache,
            &[a.replace(REV, &"a".repeat(40)), b.clone()]
        )
        .is_err()
    );
    let extra = [a.clone(), b, a.replace("first", "extra")];
    assert!(evaluate(&snapshot, &cache, &extra)?.build_trees(3).is_err());
    seed(&cache, &extra[..1], b"broken")?;
    assert!(evaluate(&snapshot, &cache, &extra[..2]).is_err());
    Ok(())
}

#[test]
#[ignore = "requires working Bubblewrap user namespaces and static /usr/bin/busybox"]
fn cold_git_build_rechecks_both_pins_before_offline_replay() -> Result<()> {
    let project = tempfile::tempdir()?;
    let (snapshot, mut pins) = fixture(project.path())?;
    let private = || {
        tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
    };
    let root = short_store_root()?;
    let data = private()?;
    let cache = Cache::new(data.path().join("inputs"))?;
    seed(&cache, &pins, &BASE64_STANDARD.decode(PACK)?)?;
    for offline in [false, true] {
        let selection = evaluate(&snapshot, &cache, &pins)?;
        let trees = selection.build_trees(pins.len())?;
        let pkg = selection.resolved();
        let local = Local {
            snapshot: &snapshot,
            project: project.path(),
            flake_dir: b"",
            data: data.path(),
            go: None,
            trees: trees.as_ref(),
            fetched: crate::backend::nix_backend::flake::fetches::none(),
            cache: crate::backend::nix_backend::flake::cache::none(),
        };
        let shell = fs::read("/usr/bin/busybox")?;
        assert_eq!(
            build_git(pkg, root.path(), local, &shell, offline)?,
            br#""grammar""#
        );
        pins.reverse();
    }
    Ok(())
}

fn build_git(
    pkg: &ResolvedInstallable,
    root: &Path,
    local: Local<'_>,
    shell: &[u8],
    offline: bool,
) -> Result<Vec<u8>> {
    let (client, files) = builder_fixture::inputs_for_shell(&pkg.closure, None, shell)?;
    let key = jdix_lib::narinfo_path(&pkg.closure.outputs()["out"]).unwrap();
    let path = realize(pkg, "out", root, &client, offline, Some(local), |k| {
        assert!(!offline, "unexpected download");
        if k == key {
            return Err(miss(k).unwrap_err());
        }
        Ok(files[k].as_slice())
    })?;

    assert!(
        realize(
            pkg,
            "out",
            root,
            &client,
            true,
            Some(Local {
                trees: None,
                ..local
            }),
            no_fetch
        )
        .is_err()
    );
    Ok(fs::read(path)?)
}

#[test]
#[ignore = "requires working Bubblewrap user namespaces and static /usr/bin/busybox"]
fn reviewed_git_generator_and_consumer_replay_offline() -> Result<()> {
    use super::super::super::imports::tests::git_generator;

    let project = tempfile::tempdir()?;
    let (snapshot, pins) = fixture(project.path())?;
    let data = short_store_root()?;
    let root = short_store_root()?;
    let cache = Cache::new(data.path().join("inputs"))?;
    let pack = BASE64_STANDARD.decode(PACK)?;
    seed(&cache, &pins, &pack)?;
    // Review the generator separately from the package that imports it.
    let generator = evaluate(&snapshot, &cache, &pins)?;
    let request = format!("{}^out", generator.resolved().closure.drv_path);
    let inputs = snapshot.fetch(no_fetch)?;
    let resolve = |pins: &[String], approvals: &[String], offline| -> Result<_> {
        let grants = Grants::parse(pins)?.unwrap();
        grants.check_root(&snapshot)?;
        Ok(Selection::Git(snapshot.resolve_with_sources_trusted(
            &inputs,
            "x86_64-linux",
            Installable::Package("combined"),
            grants.policy(&cache),
            |_| -> io::Result<io::Empty> { panic!("unexpected Git download") },
            |producer, trees| {
                git_generator(
                    producer,
                    trees,
                    approvals,
                    project.path(),
                    &snapshot,
                    (data.path(), root.path()),
                    offline,
                )
            },
        )?))
    };
    let approved = std::slice::from_ref(&request);
    let shell = fs::read("/usr/bin/busybox")?;
    for offline in [false, true] {
        let selection = resolve(&pins, approved, offline)?;
        let trees = selection.build_trees(pins.len())?;
        let pkg = selection.resolved();
        let local = Local {
            snapshot: &snapshot,
            project: project.path(),
            flake_dir: b"",
            data: data.path(),
            go: None,
            trees: trees.as_ref(),
            fetched: crate::backend::nix_backend::flake::fetches::none(),
            cache: crate::backend::nix_backend::flake::cache::none(),
        };
        assert_eq!(
            build_git(pkg, root.path(), local, &shell, offline)?,
            b"imported grammar"
        );
    }

    let Err(denied) = resolve(&pins, &[request.replace("^out", "^dev")], true) else {
        panic!("replayed with the wrong generator output");
    };
    assert!(denied.to_string().contains(&request), "{denied:#}");
    // Supply the same pack under a changed grant so a cache miss cannot
    // account for rejection. The commit must still match the reviewed time.
    let changed = pins.map(|pin| pin.replace("1700000000", "1700000001"));
    seed(&cache, &changed, &pack)?;
    let Err(mismatch) = resolve(&changed, approved, true) else {
        panic!("replayed with the wrong Git timestamp");
    };
    assert!(
        mismatch.to_string().contains("lastModified mismatch"),
        "{mismatch:#}"
    );
    Ok(())
}
