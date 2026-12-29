//! Synthetic Linux builds and replay against a temporary, signed input store.
use super::*;
use crate::backend::nix_backend::flake::cache::Cache;
use base64::prelude::*;
use jdix_store::source::nar_from_files;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicUsize, Ordering};
use tempfile::TempDir;

pub(super) const MESSAGE: &str = "only the snapshot\n";

pub(super) fn exercise_build(
    with_dependency: bool,
    outputs: &str,
    expected_name: &str,
    requested: Option<&str>,
    go: Option<&go::Approvals>,
) -> Result<()> {
    let case = Fixture::new(with_dependency, outputs, requested, go.is_some())?;
    assert_eq!(case.name, expected_name);
    let local = case.local(go);
    case.check_build_permissions(local)?;
    let path = case.build(local)?;
    case.check_replay_scope(local)?;

    // Replay must work without either transport, even for an online cache miss.
    let mut warm = go::Approvals::new(&["example.org/Lib@v1.2.3".into()], None)?.unwrap();
    warm.fixture = Some(|url| panic!("unexpected offline download of {url}"));
    let local = case.local(go.map(|_| &warm));
    case.check_relocation(local, &path)?;
    case.check_pin(local)?;
    case.check_receipts_and_store(local)
}

fn snapshot(
    with_dependency: bool,
    outputs: &str,
    with_go: bool,
) -> Result<(TempDir, LocalFlake, ResolvedInstallable)> {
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
        FLAKE
            .replace("PACKAGE_OUTPUTS", outputs)
            .replace("WITH_GO", if with_go { "true" } else { "false" })
            .replace("GO_SHA256", &jdix_store::source::nar_hash(&nar))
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
    fs::write(project.path().join("message"), MESSAGE)?;
    let flake = LocalFlake::snapshot(&project.path().canonicalize()?, |_| true)?;
    fs::write(project.path().join("message"), "later edit\n")?;
    let pkg = flake.resolve_installable(
        &flake.fetch(no_fetch)?,
        "x86_64-linux",
        Installable::Package("default"),
    )?;
    Ok((project, flake, pkg))
}

fn module_inputs(pkg: &mut ResolvedInstallable) -> BTreeSet<String> {
    let mut module_keys = BTreeSet::new();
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
        module_keys.insert(jdix_lib::narinfo_path(&module.outputs["out"]).unwrap());
    }
    assert_eq!(module_keys.len(), 2);

    module_keys
}

// Keep the snapshot, edited checkout, private pin directory and signed inputs
// alive for the whole scenario. Local only borrows them for each operation.
struct Fixture {
    project: TempDir,
    root: TempDir,
    data: TempDir,
    flake: LocalFlake,
    pkg: ResolvedInstallable,
    name: String,
    expected: String,
    client: Client,
    files: BTreeMap<String, Vec<u8>>,
    selected: String,
    dependency_key: Option<String>,
    module_keys: BTreeSet<String>,
}

impl Fixture {
    fn new(
        with_dependency: bool,
        outputs: &str,
        requested: Option<&str>,
        with_go: bool,
    ) -> Result<Self> {
        let project = snapshot(with_dependency, outputs, with_go)?;
        Self::of(project, with_dependency, requested, with_go)
    }

    fn of(
        (project, flake, mut pkg): (TempDir, LocalFlake, ResolvedInstallable),
        with_dependency: bool,
        requested: Option<&str>,
        with_go: bool,
    ) -> Result<Self> {
        let module_keys = if with_go {
            module_inputs(&mut pkg)
        } else {
            BTreeSet::new()
        };
        let (client, files) = super::super::super::builder_fixture::inputs(&pkg.closure)?;
        let name = select(&pkg, requested)?.to_owned();
        let expected = if with_go {
            String::from_utf8(GO_MOD.to_vec())?
        } else if name == "dev" {
            format!("dev: {MESSAGE}")
        } else {
            MESSAGE.to_owned()
        };
        let selected = jdix_lib::narinfo_path(&pkg.closure.outputs()[&name]).unwrap();
        let helper = pkg
            .closure
            .derivations
            .iter()
            .find(|(_, d)| d.json["name"] == "local-helper");
        assert_eq!(helper.is_some(), with_dependency);
        let dependency_key =
            helper.map(|(_, d)| jdix_lib::narinfo_path(&d.outputs["out"]).unwrap());
        let private = || {
            tempfile::Builder::new()
                .permissions(fs::Permissions::from_mode(0o700))
                .tempdir()
        };
        Ok(Self {
            project,
            root: short_store_root()?,
            data: private()?,
            flake,
            pkg,
            name,
            expected,
            client,
            files,
            selected,
            dependency_key,
            module_keys,
        })
    }

    fn local<'a>(&'a self, go: Option<&'a go::Approvals>) -> Local<'a> {
        Local {
            snapshot: &self.flake,
            trees: None,
            project: self.project.path(),
            flake_dir: b"",
            data: self.data.path(),
            go,
            fetched: crate::backend::nix_backend::flake::fetches::none(),
            cache: crate::backend::nix_backend::flake::cache::none(),
        }
    }

    fn online<R: Read>(
        &self,
        local: Local<'_>,
        fetch: impl Fn(&str) -> io::Result<R> + Sync,
    ) -> Result<PathBuf> {
        realize(
            &self.pkg,
            &self.name,
            self.root.path(),
            &self.client,
            false,
            Some(local),
            fetch,
        )
    }

    fn offline(&self, local: Local<'_>) -> Result<PathBuf> {
        realize(
            &self.pkg,
            &self.name,
            self.root.path(),
            &self.client,
            true,
            Some(local),
            no_fetch,
        )
    }

    fn check_build_permissions(&self, local: Local<'_>) -> Result<()> {
        // A miss of everything, sources included, cannot be built.
        assert!(self.online(local, miss).is_err());
        let Some(dependency) = &self.dependency_key else {
            return Ok(());
        };
        let fetch = |key: &str| {
            if key == self.selected {
                return Err(miss(key).unwrap_err());
            }
            Ok(self.files[key].as_slice())
        };
        // Only a confirmed HTTP 404 permits building the dependency.
        assert!(
            self.online(local, |key| {
                if key == dependency {
                    return Err(io::ErrorKind::NotFound.into());
                }
                fetch(key)
            })
            .is_err()
        );
        Ok(())
    }

    fn build(&self, local: Local<'_>) -> Result<PathBuf> {
        let probes = AtomicUsize::new(0);
        let path = self.online(local, |key| {
            if self.dependency_key.as_deref() == Some(key) || self.module_keys.contains(key) {
                return Err(miss(key).unwrap_err());
            }
            if key == self.selected {
                probes.fetch_add(1, Ordering::Relaxed);
                return Err(miss(key).unwrap_err());
            }
            Ok(self.files[key].as_slice())
        })?;
        assert_eq!(probes.into_inner(), 1);
        assert_eq!(fs::read_to_string(&path)?, self.expected);
        assert!(!self.project.path().join("result").exists());
        Ok(path)
    }

    fn check_replay_scope(&self, local: Local<'_>) -> Result<()> {
        if self.dependency_key.is_some() {
            let mut bytes = local.project.as_os_str().as_bytes().to_vec();
            *bytes.iter_mut().find(|b| **b == 0xff).unwrap() = 0xfe;
            let other = Path::new(std::ffi::OsStr::from_bytes(&bytes));
            assert_eq!(other.to_string_lossy(), local.project.to_string_lossy());
            assert!(
                self.offline(Local {
                    project: other,
                    ..local
                })
                .is_err()
            );
        }
        if self.name == "dev" && self.pkg.closure.outputs().contains_key("out") {
            assert!(
                realize(
                    &self.pkg,
                    "out",
                    self.root.path(),
                    &self.client,
                    true,
                    Some(local),
                    no_fetch
                )
                .is_err()
            );
        }
        if local.go.is_some() {
            // A superset still authorizes this module, but must select a different pin.
            for args in [
                vec![],
                vec!["example.org/Lib@v1.2.4".into()],
                vec![
                    "example.org/Lib@v1.2.3".into(),
                    "example.org/extra@v1.0.0".into(),
                ],
            ] {
                let changed = go::Approvals::new(&args, None)?;
                assert!(self.offline(self.local(changed.as_ref())).is_err());
            }
        }
        Ok(())
    }

    fn check_relocation(&self, local: Local<'_>, path: &Path) -> Result<()> {
        // Never grant permission to an ordinary build or trust an old relocation.
        assert!(
            realize(
                &self.pkg,
                &self.name,
                self.root.path(),
                &self.client,
                true,
                None,
                no_fetch
            )
            .is_err()
        );
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        fs::write(path, "tampered")?;
        // A modified retained prefix must fail closed rather than silently relocating.
        assert!(self.offline(local).is_err());
        // Removing the damaged retained prefix allows a fresh offline relocation from the store.
        let retained_dir = path.parent().and_then(Path::parent).unwrap();
        crate::file::remove_all(retained_dir)?;
        let fresh = self.offline(local)?;
        assert_ne!(fresh, path);
        assert_eq!(fs::read_to_string(fresh)?, self.expected);
        // The retained build does not depend on the keys that signed its inputs.
        // Restoring checks those signatures again, with the current keys.
        let other_keys = Client::default();
        let replay_with_other_keys = || {
            realize(
                &self.pkg,
                &self.name,
                self.root.path(),
                &other_keys,
                true,
                Some(local),
                no_fetch,
            )
        };
        assert_eq!(
            fs::read_to_string(replay_with_other_keys()?)?,
            self.expected
        );
        forget_retained_build(self.data.path())?;
        assert!(replay_with_other_keys().is_err());
        let online = self.online(local, miss)?;
        assert_eq!(fs::read_to_string(online)?, self.expected);
        assert!(self.online(local, |_| Ok(io::empty())).is_err());
        let changed = LocalFlake::snapshot(&local.project.canonicalize()?, |_| true)?;
        assert!(
            self.offline(Local {
                snapshot: &changed,
                ..local
            })
            .is_err()
        );
        Ok(())
    }

    fn check_pin(&self, local: Local<'_>) -> Result<()> {
        let replay = || self.offline(local);
        // The pin of the receipt, not of the retained build beside it.
        let pin = fs::read_dir(self.data.path().join("nix-local-pins"))?
            .map(|entry| Ok(entry?.path()))
            .find(|path: &io::Result<_>| path.as_ref().is_ok_and(|path| path.extension().is_none()))
            .unwrap()?;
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
        Ok(())
    }

    fn check_receipts_and_store(&self, local: Local<'_>) -> Result<()> {
        let replay = || self.offline(local);
        // A corrupt signed receipt must never redirect to a valid local pin.
        let logical = &self.pkg.closure.outputs()[&self.name];
        let signed = self.root.path().join("runtime").join(format!(
            "{}.json",
            hex::encode(Sha256::digest(format!("output:{logical}")))
        ));
        fs::write(&signed, "invalid")?;
        assert!(replay().is_err());
        fs::remove_file(signed)?;
        let receipt = walkdir::WalkDir::new(self.root.path().join("runtime/local"))
            .into_iter()
            .flatten()
            .find(|entry| entry.file_name() == "receipt")
            .unwrap();
        let original = fs::read(receipt.path())?;
        fs::write(receipt.path(), "{}")?;
        assert!(replay().is_err());
        fs::write(receipt.path(), original)?;
        // Damage the signed dependency store. The retained build does not read
        // it, but a valid pin alone cannot authorize restoring from it.
        let store = receipt.path().parent().unwrap().join("store");
        let shell_file = walkdir::WalkDir::new(store)
            .into_iter()
            .flatten()
            .find(|entry| entry.file_name() == "sh" && entry.file_type().is_file())
            .unwrap();
        fs::set_permissions(shell_file.path(), fs::Permissions::from_mode(0o600))?;
        fs::write(shell_file.path(), "corrupted")?;
        assert_eq!(fs::read_to_string(replay()?)?, self.expected);
        forget_retained_build(self.data.path())?;
        assert!(replay().is_err());
        Ok(())
    }
}

const FLAKE: &str = r#"{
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
    }"#;

/// Leave the retained build at `path` as a mise with another version of the
/// relocation did: with other contents, and with `version` recorded, if any.
fn relocated_before(data: &Path, path: &Path, version: Option<u32>) -> Result<()> {
    use crate::backend::nix_backend::flake::generation::hash_prefix_tree;
    let pins = data.join("nix-local-pins").read_dir()?;
    let pins = pins
        .map(|pin| Ok(pin?.path()))
        .collect::<io::Result<Vec<_>>>()?;
    let pin = |extension: &str| {
        let mut pins = pins.iter();
        pins.find(|pin| pin.extension().is_some_and(|e| e == extension))
            .unwrap()
    };
    let mode = fs::metadata(path)?.permissions();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    fs::write(path, "as before\n")?;
    fs::set_permissions(path, mode)?;
    let digest = hash_prefix_tree(path.parent().unwrap())?;
    let mut bytes = fs::read(pin("build"))?;
    // Between the id and a name that relocation shortened.
    let id = crate::backend::nix_backend::roots::ID_LEN;
    bytes[id..id + 32].copy_from_slice(&digest);
    fs::write(pin("build"), bytes)?;
    match version {
        Some(version) => fs::write(
            pin("transform"),
            [&digest[..], &version.to_le_bytes()].concat(),
        )?,
        None => fs::remove_file(pin("transform"))?,
    }
    Ok(())
}

/// Take `tree` away for as long as `run` takes.
fn without<T>(tree: &Path, run: impl FnOnce() -> T) -> Result<T> {
    let mode = fs::metadata(tree)?.permissions();
    fs::set_permissions(tree, fs::Permissions::from_mode(0o700))?;
    let away = tree.with_extension("away");
    fs::rename(tree, &away)?;
    let result = run();
    fs::rename(away, tree)?;
    fs::set_permissions(tree, mode)?;
    Ok(result)
}

#[test]
#[ignore = "requires working Bubblewrap user namespaces and static /usr/bin/busybox"]
fn a_build_that_another_version_relocated_is_relocated_again_once() -> Result<()> {
    let case = Fixture::new(true, r#"[ "out" ]"#, None, false)?;
    let local = case.local(None);
    let mut path = case.build(local)?;
    assert_eq!(case.offline(local)?, path);
    for version in [Some(jdix_relocate::TRANSFORM_VERSION - 1), None] {
        relocated_before(case.data.path(), &path, version)?;
        let again = case.offline(local)?;
        assert_ne!(again, path);
        assert_eq!(fs::read_to_string(&again)?, case.expected);
        // Links to the earlier one still work, and the next run takes the new.
        assert_eq!(fs::read_to_string(&path)?, "as before\n");
        assert_eq!(case.offline(local)?, again);
        assert_eq!(case.online(local, miss)?, again);
        path = again;
    }

    relocated_before(case.data.path(), &path, None)?;
    let copies = || io::Result::Ok(case.root.path().read_dir()?.count());
    let before = copies()?;
    let kept = |result: Result<PathBuf>| -> Result<()> {
        assert_eq!(result?, path);
        assert_eq!(fs::read_to_string(&path)?, "as before\n");
        assert_eq!(copies()?, before);
        Ok(())
    };
    let work = walkdir::WalkDir::new(case.root.path().join("runtime/local"))
        .into_iter()
        .flatten()
        .find(|entry| entry.file_name() == "receipt")
        .unwrap();
    let work = work.path().parent().unwrap();
    let child = |dir: &str, name: &str| -> Result<PathBuf> {
        let entries = work.join(dir).read_dir()?;
        let entries = entries.collect::<io::Result<Vec<_>>>()?;
        let named = |entry: &&fs::DirEntry| entry.file_name().to_string_lossy().ends_with(name);
        Ok(entries.iter().find(named).unwrap().path())
    };
    // An original is gone, from the signed cache or built here.
    let shell = child("store", "-local-shell")?;
    kept(without(&shell, || case.offline(local))?)?;
    kept(without(&shell, || case.online(local, miss))?)?;
    kept(without(&child("builds", "")?, || case.offline(local))?)?;
    // Without a record, the new copy would only take up space.
    let pins = case.data.path().join("nix-local-pins");
    let pin = pins.read_dir()?.flatten().map(|entry| entry.path());
    let pin = pin.filter(|path| path.extension().is_none());
    let pin = pin.collect::<Vec<_>>().pop().unwrap();
    let blocked = pin.with_extension("transform");
    fs::create_dir_all(blocked.join("entry"))?;
    let err = format!("{:#}", case.offline(local).unwrap_err());
    assert!(err.contains(&format!("delete {}", pin.display())), "{err}");
    assert!(
        err.contains(&format!("could not write {}", blocked.display())),
        "{err}"
    );
    assert_eq!(copies()?, before);
    fs::remove_dir_all(blocked)?;
    // A damaged one, or one that no trusted key signed, is an error.
    let file = shell.join("bin/sh");
    let (contents, mode) = (fs::read(&file)?, fs::metadata(&file)?.permissions());
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600))?;
    fs::write(&file, "damaged")?;
    assert!(case.offline(local).is_err());
    let replace = |contents: &[u8]| -> Result<()> {
        fs::write(&file, contents)?;
        fs::set_permissions(&file, mode.clone())?;
        let modified = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1);
        Ok(fs::File::open(&file)?.set_modified(modified)?)
    };
    replace(&contents)?;
    let untrusted = realize(
        &case.pkg,
        &case.name,
        case.root.path(),
        &Client::default(),
        true,
        Some(local),
        no_fetch,
    );
    assert!(untrusted.is_err());
    // So is an earlier build that changed since.
    let output = fs::metadata(&path)?.permissions();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    fs::write(&path, "changed")?;
    fs::set_permissions(&path, output.clone())?;
    assert!(case.offline(local).is_err());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    fs::write(&path, "as before\n")?;
    fs::set_permissions(&path, output)?;
    // With everything back, it is made again.
    let again = case.offline(local)?;
    assert_eq!(fs::read_to_string(&again)?, case.expected);
    assert_eq!(case.offline(local)?, again);
    Ok(())
}

/// Lock the input `data`, which has [MESSAGE] and is only in `cache`.
pub(super) fn lock_input(project: &Path, cache: &Cache) -> Result<()> {
    use jdix_nix_build::SourceCache;
    let nar = nar_from_files([("message", MESSAGE.as_bytes(), false)])?;
    let hash = jdix_store::source::nar_hash(&nar);
    cache.store(&hash, &nar)?;
    let source = serde_json::json!({"type": "github", "owner": "example", "repo": "data"});
    let mut locked = source.clone();
    locked["rev"] = "a".repeat(40).into();
    locked["lastModified"] = 1_000_000_000.into();
    locked["narHash"] = hash.into();
    let lock = serde_json::json!({
        "version": 7,
        "root": "root",
        "nodes": {
            "root": {"inputs": {"data": "data"}},
            "data": {"original": source, "locked": locked, "flake": false},
        },
    });
    fs::write(project.join("flake.lock"), lock.to_string())?;
    Ok(())
}

/// A build that uses the whole tree of a locked input, which only `cache` has.
fn with_input(cache: &Cache) -> Result<Fixture> {
    let project = tempfile::tempdir()?;
    let flake = FLAKE
        .replace(
            "outputs = { self }:",
            r#"inputs.data = { url = "github:example/data"; flake = false; };
               outputs = { self, data }:"#,
        )
        .replace("src = self;", "src = data;")
        .replace("PACKAGE_OUTPUTS", r#"[ "out" ]"#)
        .replace("WITH_GO", "false")
        .replace("WITH_DEPENDENCY", "false");
    fs::write(project.path().join("flake.nix"), flake)?;
    lock_input(project.path(), cache)?;
    let flake = LocalFlake::snapshot(&project.path().canonicalize()?, |_| true)?;
    let inputs = crate::backend::nix_backend::flake::inputs::fetch(&flake, cache, true)?;
    let pkg =
        flake.resolve_installable(&inputs, "x86_64-linux", Installable::Package("default"))?;
    Fixture::of((project, flake, pkg), false, None, false)
}

#[test]
#[ignore = "requires working Bubblewrap user namespaces and static /usr/bin/busybox"]
fn relocating_again_without_a_needed_input_keeps_the_earlier_build() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cache = Cache::new(dir.path().join("inputs"))?;
    let empty = Cache::new(dir.path().join("empty"))?;
    let case = with_input(&cache)?;
    let cached = Local {
        cache: &cache,
        ..case.local(None)
    };
    let gone = Local {
        cache: &empty,
        ..cached
    };
    let path = case.build(cached)?;
    relocated_before(case.data.path(), &path, None)?;
    assert_eq!(case.offline(gone)?, path);
    // A cached one is used, online too.
    let again = case.online(cached, miss)?;
    assert_ne!(again, path);
    assert_eq!(fs::read_to_string(&again)?, case.expected);
    assert_eq!(case.offline(gone)?, again);
    // Without the input too, a damaged original is an error.
    relocated_before(case.data.path(), &again, None)?;
    let shell = walkdir::WalkDir::new(case.root.path().join("runtime/local"))
        .into_iter()
        .flatten()
        .find(|entry| entry.path().ends_with("bin/sh"))
        .unwrap();
    fs::set_permissions(shell.path(), fs::Permissions::from_mode(0o600))?;
    fs::write(shell.path(), "damaged")?;
    assert!(case.offline(gone).is_err());
    Ok(())
}

/// jdix doesn't use an object of the cache that has another hash than its
/// derivation pins, and goes on to build it instead.
#[test]
#[ignore = "requires working Bubblewrap user namespaces and static /usr/bin/busybox"]
fn an_original_with_another_hash_than_pinned_is_an_error() -> Result<()> {
    for recipe in [
        // Nothing can run this.
        r#"builder = "/unused";"#,
        // This one needs what the finished build never looked up.
        r#"inherit stdenv;
           builder = shell;
           args = [ "-c" "exit 1" ];
           other = derivation { inherit system; name = "other"; builder = "/unused"; };"#,
    ] {
        exercise_wrong_pin(recipe)?;
    }
    Ok(())
}

fn exercise_wrong_pin(recipe: &str) -> Result<()> {
    let nar = nar_from_files([("message", MESSAGE.as_bytes(), false)])?;
    let cached = jdix_store::source::nar_hash(&nar);
    let pin = jdix_store::source::nar_hash(b"other");
    let source = format!(
        r#"src = derivation {{
             inherit system;
             name = "pinned";
             {recipe}
             outputHashMode = "recursive";
             outputHash = "{pin}";
           }};"#
    );
    let flake = FLAKE
        .replace("src = self;", &source)
        .replace("PACKAGE_OUTPUTS", r#"[ "out" ]"#)
        .replace("WITH_GO", "false")
        .replace("WITH_DEPENDENCY", "false");
    let project = tempfile::tempdir()?;
    fs::write(project.path().join("flake.nix"), flake)?;
    let flake = LocalFlake::snapshot(&project.path().canonicalize()?, |_| true)?;
    let pkg = flake.resolve_installable(
        &flake.fetch(no_fetch)?,
        "x86_64-linux",
        Installable::Package("default"),
    )?;
    let mut case = Fixture::of((project, flake, pkg), false, None, false)?;
    let mut drvs = case.pkg.closure.derivations.iter();
    let (pinned, drv) = drvs.find(|(_, drv)| drv.json["name"] == "pinned").unwrap();
    let pinned = pinned.clone();
    let (_, files) = super::super::super::builder_fixture::inputs_with(
        &case.pkg.closure,
        Some((&drv.outputs["out"], nar, "")),
    )?;
    case.files = files;
    // An older jdix did not compare the two, so it is as if they were the same.
    let pin_as = |case: &mut Fixture, hash: &str| {
        let drv = case.pkg.closure.derivations.get_mut(&pinned).unwrap();
        drv.json["env"]["outputHash"] = hash.into();
        drv.json["outputs"]["out"]["hash"] = hash.into();
    };
    pin_as(&mut case, &cached);
    let path = case.build(case.local(None))?;
    relocated_before(case.data.path(), &path, None)?;
    pin_as(&mut case, &pin);
    let work = walkdir::WalkDir::new(case.root.path().join("runtime/local"));
    let shell = work
        .into_iter()
        .flatten()
        .find(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .ends_with("-local-shell")
        })
        .unwrap();
    let refused = || -> Result<()> {
        for result in [
            case.offline(case.local(None)),
            case.online(case.local(None), miss),
        ] {
            let err = format!("{:#}", result.unwrap_err());
            assert!(err.contains("hash mismatch"), "{err}");
        }
        Ok(())
    };
    refused()?;
    // A missing file doesn't hide it.
    without(shell.path(), refused)?
}

#[test]
#[ignore = "requires working Bubblewrap user namespaces and static /usr/bin/busybox"]
fn a_finished_build_is_used_while_the_cache_gives_no_answer() -> Result<()> {
    let case = Fixture::new(true, r#"[ "out" ]"#, None, false)?;
    let local = case.local(None);
    let requests = AtomicUsize::new(0);
    let status = |code| {
        let code = reqwest::StatusCode::from_u16(code).unwrap();
        io::Error::other(super::super::super::super::install::HttpStatus(code))
    };
    let answers = |local, code: u16| {
        requests.store(0, Ordering::Relaxed);
        realize(
            &case.pkg,
            &case.name,
            case.root.path(),
            &case.client,
            false,
            local,
            |_| {
                requests.fetch_add(1, Ordering::Relaxed);
                Err::<io::Empty, _>(status(code))
            },
        )
    };
    let refused = |local, code| format!("{:#}", answers(local, code).unwrap_err());
    // Nothing is finished yet, and an outage must not start a build.
    let error = refused(Some(local), 503);
    assert!(
        error.contains("503") && !error.contains("finished"),
        "{error}"
    );

    let path = case.build(local)?;
    for code in [408, 429, 500, 503] {
        assert_eq!(answers(Some(local), code)?, path);
        assert_eq!(requests.load(Ordering::Relaxed), 1);
        // --no-build
        assert!(refused(None, code).contains(&code.to_string()));
    }
    for code in [302, 400, 401, 403] {
        let error = refused(Some(local), code);
        assert!(error.contains(&code.to_string()) && !error.contains("finished"));
    }
    // One that is not signed as it has to be.
    let unsigned = case.online(local, |_| Ok(&b"<html>"[..]));
    assert!(!format!("{:#}", unsigned.unwrap_err()).contains("finished"));

    // Also from the receipt and the store, which are checked in full.
    forget_retained_build(case.data.path())?;
    let path = answers(Some(local), 503)?;
    assert_eq!(fs::read_to_string(&path)?, case.expected);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
    fs::write(&path, "changed")?;
    let error = refused(Some(local), 503);
    for part in ["503", "can't be used instead", "was modified"] {
        assert!(error.contains(part), "{error}");
    }
    Ok(())
}

/// Asks a server on this machine, so that the errors are those of a real connection.
#[test]
#[ignore = "requires working Bubblewrap user namespaces and static /usr/bin/busybox"]
fn an_answer_that_stalls_is_none_and_one_that_ends_early_is_wrong() -> Result<()> {
    use std::io::Write;
    let case = Fixture::new(false, r#"[ "out" ]"#, None, false)?;
    let local = case.local(None);
    let path = case.build(local)?;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    let _entered = runtime.enter();
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(1))
        .build()?;
    const HEAD: &str = "HTTP/1.1 200 OK\r\nContent-Length: 90\r\n\r\n";
    for (answer, stalls) in [
        (HEAD.to_owned(), true),
        (format!("{HEAD}StorePath: /nix"), true),
        (HEAD.to_owned(), false),
        (format!("{HEAD}StorePath: /nix"), false),
        // All of it, but no narinfo.
        (format!("{HEAD}{}", "x".repeat(90)), true),
    ] {
        let complete = answer.ends_with('x') && !answer.ends_with("nix");
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}/a.narinfo", listener.local_addr()?);
        let (done, wait) = std::sync::mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.read(&mut [0; 4096]);
            stream.write_all(answer.as_bytes()).unwrap();
            if stalls {
                let _ = wait.recv();
            }
        });
        let used = case.online(local, |_| {
            super::super::super::super::install::send(client.get(&url))
        });
        drop(done);
        server.join().unwrap();
        if stalls && !complete {
            assert_eq!(used?, path);
        } else {
            let error = format!("{:#}", used.unwrap_err());
            assert!(!error.contains("finished build"), "{error}");
        }
    }
    Ok(())
}

/// The finished build needs an input that is gone. It is not downloaded, as with --offline.
#[test]
#[ignore = "requires working Bubblewrap user namespaces and static /usr/bin/busybox"]
fn without_an_answer_no_input_is_downloaded() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cache = Cache::new(dir.path().join("inputs"))?;
    let empty = Cache::new(dir.path().join("empty"))?;
    let mut case = with_input(&cache)?;
    let out = case.pkg.closure.outputs()["out"].clone();
    case.pkg.program = Some(format!("{out}/bin/app"));
    let cached = Local {
        cache: &cache,
        ..case.local(None)
    };
    let gone = Local {
        cache: &empty,
        ..cached
    };
    case.build(cached)?;
    forget_retained_build(case.data.path())?;
    let outage = |_: &str| {
        let status = super::super::super::super::install::HttpStatus(
            reqwest::StatusCode::SERVICE_UNAVAILABLE,
        );
        Err::<io::Empty, _>(io::Error::other(status))
    };
    let build = case.online(gone, outage).map(|_| ());
    let sandbox = sandbox_program(
        &case.pkg,
        case.root.path(),
        &case.client,
        false,
        Some(gone),
        outage,
    )
    .map(|_| ());
    for result in [build, sandbox] {
        let error = format!("{:#}", result.unwrap_err());
        for part in [
            "can't be used instead",
            "missing locked flake input in offline mode",
        ] {
            assert!(error.contains(part), "{error}");
        }
    }
    Ok(())
}
