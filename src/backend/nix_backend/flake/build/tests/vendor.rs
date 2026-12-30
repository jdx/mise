use super::*;
use crate::backend::nix_backend::flake::cache::Cache;
use base64::prelude::*;
use jdix_store::source::{nar_from_files, nar_hash};
use sha2::{Digest, Sha256};
use std::io::{Cursor, Write};
use std::os::unix::fs::PermissionsExt;

const VERSION: &str = "example.org/demo@v1.0.0";
const MODULE: &[u8] = b"module example.org/demo\n";
const ZIP_ENTRY: &str = "example.org/demo@v1.0.0/go.mod";

#[test]
fn vendor_flags_require_explicit_local_tool_and_module_approvals() {
    let mut options = BuildOptions {
        go_vendor: Some("vendor.drv".into()),
        ..Default::default()
    };
    assert!(options.validate().is_err());
    options.build_local = true;
    assert!(options.validate().is_err());
    options.go_toolchain = Some("toolchain".into());
    assert!(options.validate().is_err());
    options.public_go_module.push(VERSION.into());
    assert!(options.validate().is_ok());
    options.build_local = false;
    assert!(options.validate().is_err());
    options.build_local = true;
    options.go_vendor = None;
    assert!(options.validate().is_err());
}

#[test]
fn reviewed_sum_is_exclusive_and_bounded() -> Result<()> {
    let mut options = BuildOptions {
        build_local: true,
        public_go_sum: Some("ab".repeat(32)),
        ..Default::default()
    };
    assert!(options.validate().is_err());
    options.go_vendor = Some("vendor.drv".into());
    assert!(options.validate().is_err());
    options.go_toolchain = Some("tool".into());
    options.validate()?;
    options.public_go_module.push(VERSION.into());
    assert!(options.validate().is_err());
    options.public_go_module.clear();
    for invalid in ["".into(), "0".repeat(63), "g".repeat(64), "1".repeat(65)] {
        options.public_go_sum = Some(invalid);
        assert!(options.validate().is_err());
    }

    // A reviewed go.sum may approve far more versions than the command
    // line, up to a safety bound against resource exhaustion.
    let reviewed = |count: usize| -> Result<Option<go::Approvals>> {
        let project = tempfile::tempdir()?;
        fs::write(project.path().join("flake.nix"), "{}")?;
        let sums = (0..count)
            .map(|i| {
                format!(
                    "example.org/m{i} v1.0.0/go.mod h1:{}\n",
                    BASE64_STANDARD.encode([0; 32])
                )
            })
            .collect::<String>();
        fs::write(project.path().join("go.sum"), &sums)?;
        let snapshot = LocalFlake::snapshot(project.path(), |_| true)?;
        let options = BuildOptions {
            build_local: true,
            public_go_sum: Some(hex::encode(Sha256::digest(sums))),
            go_vendor: Some("vendor.drv".into()),
            go_toolchain: Some("tool".into()),
            ..Default::default()
        };
        options.validate()?;
        go::Approvals::for_snapshot(&snapshot, options)
    };
    let above_explicit = reviewed(129)?.unwrap();
    assert_eq!(above_explicit.versions.len(), 129);
    let error = reviewed(10_001).err().unwrap().to_string();
    assert!(error.contains("safety bound of 10000"), "{error}");
    // Explicit approvals keep their command-line limit.
    let args: Vec<_> = (0..129)
        .map(|i| format!("example.org/m{i}@v1.0.0"))
        .collect();
    let error = go::Approvals::new(&args, None).err().unwrap().to_string();
    assert!(
        error.contains("too many public Go module approvals"),
        "{error}"
    );
    Ok(())
}

/// `input` has the locked input that the package uses then, too.
fn fixture(
    project: &Path,
    input: Option<&Cache>,
) -> Result<(LocalFlake, ResolvedInstallable, String, String)> {
    let output = nar_from_files([("modules.txt", MODULE, false)])?;
    let source = r#"{
        outputs = { self }: let
          system = "x86_64-linux";
          go = derivation { inherit system; name = "mock-go"; builder = "/unused"; };
          boot = derivation { inherit system; name = "boot"; builder = "/unused"; };
          shell = "${boot}/bin/sh";
          stdenv = derivation { inherit system shell; name = "stdenv"; builder = shell; };
          goModules = derivation {
            inherit system;
            name = "demo-go-modules";
            builder = "/unused";
            src = ./.;
            outputHash = "HASH";
            outputHashMode = "recursive";
            outputHashAlgo = "sha256";
            nativeBuildInputs = [ go ];
            modRoot = "./";
            CGO_ENABLED = "0";
            GOOS = "linux";
            GOARCH = "amd64";
            buildPhase = "go mod vendor";
          };
        in {
          packages.x86_64-linux.default = derivation {
            inherit system stdenv goModules;
            name = "demo-package";
            src = ./.;
            builder = shell;
            args = [ "-ec" ''
              IFS= read -r text < "$goModules/modules.txt"
              echo "$text" > "$out"
            '' ];
          };
        };
    }"#
    .replace("HASH", &nar_hash(&output));
    let source = match input {
        None => source,
        Some(cache) => {
            super::sandbox::lock_input(project, cache)?;
            source
                .replace(
                    "outputs = { self }:",
                    r#"inputs.data = { url = "github:example/data"; flake = false; };
                       outputs = { self, data }:"#,
                )
                .replace(
                    r#"echo "$text" >"#,
                    r#"test -f "${data}/message"; echo "$text" >"#,
                )
        }
    };
    fs::write(project.join("flake.nix"), source)?;
    let hash = |path: &str| {
        let digest = hex::encode(Sha256::digest(MODULE));
        BASE64_STANDARD.encode(Sha256::digest(format!("{digest}  {path}\n")))
    };
    fs::write(
        project.join("go.sum"),
        format!(
            "example.org/demo v1.0.0/go.mod h1:{}\nexample.org/demo v1.0.0 h1:{}\n",
            hash("go.mod"),
            hash(ZIP_ENTRY)
        ),
    )?;
    let flake = LocalFlake::snapshot(project, |_| true)?;
    let inputs = match input {
        None => flake.fetch(no_fetch)?,
        Some(cache) => crate::backend::nix_backend::flake::inputs::fetch(&flake, cache, true)?,
    };
    let pkg =
        flake.resolve_installable(&inputs, "x86_64-linux", Installable::Package("default"))?;
    let drvs = &pkg.closure.derivations;
    let vendor = drvs
        .keys()
        .find(|k| k.ends_with("-go-modules.drv"))
        .unwrap()
        .clone();
    let go = drvs
        .values()
        .find(|d| d.json["name"] == "mock-go")
        .unwrap()
        .outputs["out"]
        .clone();
    Ok((flake, pkg, vendor, go))
}

#[test]
fn reject_mismatched_vendor_tool_or_modules_before_cache_access() -> Result<()> {
    let project = tempfile::tempdir()?;
    let (flake, pkg, drv, tool) = fixture(project.path(), None)?;
    for (vendor, go, module) in [
        (&pkg.closure.drv_path, &tool, VERSION),
        (&drv, &pkg.closure.outputs()["out"], VERSION),
        (&drv, &tool, "example.org/demo@v1.0.1"),
    ] {
        let approvals = go::Approvals::new(&[module.into()], Some((vendor.clone(), go.clone())))?;
        let local = Local {
            snapshot: &flake,
            trees: None,
            project: project.path(),
            flake_dir: b"",
            data: project.path(),
            go: approvals.as_ref(),
            fetched: crate::backend::nix_backend::flake::fetches::none(),
            cache: crate::backend::nix_backend::flake::cache::none(),
        };
        assert!(
            realize(
                &pkg,
                "out",
                project.path(),
                &Client::default(),
                false,
                Some(local),
                no_fetch
            )
            .is_err()
        );
    }
    Ok(())
}

#[test]
#[ignore = "requires working Bubblewrap user namespaces and static /usr/bin/busybox"]
fn vendor_after_404_then_replay_offline() -> Result<()> {
    exercise_vendor(false, false)?;
    exercise_vendor(true, false)?;
    exercise_vendor(false, true)
}

fn exercise_vendor(by_sum: bool, with_input: bool) -> Result<()> {
    let private = || {
        tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
    };
    let project = private()?;
    let data = private()?;
    let root = short_store_root()?;
    let root = root.path();
    let inputs = tempfile::tempdir()?;
    let cache = Cache::new(inputs.path().join("inputs"))?;
    let (flake, pkg, drv, tool) = fixture(project.path(), with_input.then_some(&cache))?;
    let closure = &pkg.closure;
    let shell = closure.derivations[&closure.drv_path].json["env"]["builder"]
        .as_str()
        .unwrap();
    let script = format!(
        r#"#!{shell}
set -eu
test "$1 $2 $3" = "mod vendor -o"
test -f /proxy/example.org/demo/@v/v1.0.0.mod
test -f /proxy/example.org/demo/@v/v1.0.0.zip
"${{0%/*}}/mkdir" "$4"
echo 'module example.org/demo' > "$4/modules.txt"
"#
    );
    let nar = nar_from_files([
        ("bin/go", script.as_bytes(), true),
        ("bin/mkdir", fs::read("/usr/bin/busybox")?.as_slice(), true),
    ])?;
    let (client, files) = super::super::super::builder_fixture::inputs_with(
        closure,
        Some((&tool, nar, shell.strip_suffix("/bin/sh").unwrap())),
    )?;
    let pair = (drv.clone(), tool.clone());
    let digest = hex::encode(Sha256::digest(fs::read(project.path().join("go.sum"))?));
    let approve = |sum: bool| {
        let options = BuildOptions {
            build_local: true,
            go_vendor: Some(drv.clone()),
            go_toolchain: Some(tool.clone()),
            public_go_sum: sum.then(|| digest.clone()),
            public_go_module: if sum {
                Vec::new()
            } else {
                vec![VERSION.into()]
            },
            ..Default::default()
        };
        options.validate()?;
        go::Approvals::for_snapshot(&flake, options)
    };
    // Even if the working tree changes, neither preflight nor replay may
    // substitute its go.sum for the one in this immutable snapshot.
    fs::write(project.path().join("go.sum"), "private.invalid/never")?;
    let approvals = approve(by_sum)?.unwrap();
    let local = Local {
        snapshot: &flake,
        trees: None,
        project: project.path(),
        flake_dir: b"",
        data: data.path(),
        go: Some(&approvals),
        fetched: crate::backend::nix_backend::flake::fetches::none(),
        cache: &cache,
    };
    let key = jdix_lib::narinfo_path(&closure.derivations[&drv].outputs["out"]).unwrap();
    let (dir, hit) = output::stage(
        &pkg,
        output::Purpose::Build("out"),
        root,
        &client,
        output::Lookup::Online,
        miss,
    )?;
    assert!(hit.is_none());
    let running = || {
        fs::read_dir(root.join("runtime/store"))
            .unwrap()
            .flatten()
            .any(|e| {
                e.file_name()
                    .as_encoded_bytes()
                    .starts_with(b".mise-running-")
            })
    };
    assert!(!running());
    for error in [io::ErrorKind::TimedOut, io::ErrorKind::NotFound] {
        let result = local.realize(
            local.prepare(&pkg, "out")?,
            root,
            &client,
            &dir,
            false,
            (
                |url: &str| -> io::Result<io::Empty> {
                    assert_eq!(url, key);
                    Err(error.into())
                },
                no_fetch,
            ),
        );
        assert!(result.is_err());
        assert!(!running());
    }
    let mut requests = Vec::new();
    let report = local.realize(
        local.prepare(&pkg, "out")?,
        root,
        &client,
        &dir,
        false,
        (
            |url: &str| {
                if url == key {
                    return Err(miss(url).unwrap_err());
                }
                Ok(files[url].as_slice())
            },
            |url: &str| {
                assert!(running());
                requests.push(url.to_owned());
                if url.ends_with(".mod") {
                    return Ok(Cursor::new(MODULE.to_vec()));
                }
                let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
                zip.start_file(ZIP_ENTRY, zip::write::SimpleFileOptions::default())?;
                zip.write_all(MODULE)?;
                Ok(Cursor::new(zip.finish()?.into_inner()))
            },
        ),
    )?;
    assert_eq!(
        requests,
        [
            "https://proxy.golang.org/example.org/demo/@v/v1.0.0.mod",
            "https://proxy.golang.org/example.org/demo/@v/v1.0.0.zip"
        ]
    );
    assert!(!running());
    assert_eq!(
        fs::read(output::selected(&report, &closure.outputs()["out"])?)?,
        MODULE
    );
    drop(dir);
    let replay = |go| {
        realize(
            &pkg,
            "out",
            root,
            &client,
            true,
            Some(Local { go, ..local }),
            no_fetch,
        )
    };
    let different = go::Approvals::new(
        &[VERSION.into(), "example.org/extra@v1.0.0".into()],
        Some(pair),
    )?;
    assert!(replay(different.as_ref()).is_err());
    let ordinary = go::Approvals::new(&[VERSION.into()], None)?;
    assert!(replay(ordinary.as_ref()).is_err());
    let switched = approve(!by_sum)?;
    assert!(replay(switched.as_ref()).is_err());
    let repeated = approve(by_sum)?;
    assert_eq!(fs::read(replay(repeated.as_ref())?)?, MODULE);
    // Restored again, with the input if it uses one.
    forget_retained_build(data.path())?;
    assert_eq!(fs::read(replay(repeated.as_ref())?)?, MODULE);
    let vendor_file = walkdir::WalkDir::new(root.join("runtime/local"))
        .into_iter()
        .flatten()
        .find(|entry| entry.file_name() == "modules.txt")
        .unwrap();
    fs::set_permissions(vendor_file.path(), fs::Permissions::from_mode(0o600))?;
    fs::write(vendor_file.path(), "tampered")?;
    // The retained build does not read the vendor tree, but restoring does.
    assert_eq!(fs::read(replay(Some(&approvals))?)?, MODULE);
    forget_retained_build(data.path())?;
    assert!(replay(Some(&approvals)).is_err());
    Ok(())
}

// In processes of their own, as a signal is for all builds of a process.
#[test]
#[ignore = "requires working Bubblewrap user namespaces and static /usr/bin/busybox"]
fn a_signal_ends_vendoring_and_leaves_nothing() -> Result<()> {
    const TASK: &str = "MISE_TEST_INTERRUPTED_VENDORING";
    if let Ok(when) = std::env::var(TASK) {
        return interrupt_vendoring(&when);
    }
    for when in ["download", "SIGINT", "SIGTERM"] {
        let output = std::process::Command::new(std::env::current_exe()?)
            .args(["a_signal_ends_vendoring_and_leaves_nothing", "--ignored"])
            .env(TASK, when)
            .output()?;
        assert!(output.status.success(), "{when}: {output:?}");
    }
    Ok(())
}

fn interrupt_vendoring(when: &str) -> Result<()> {
    use mise_util::cancel;
    let private = || {
        tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
    };
    let (project, data) = (private()?, private()?);
    let root = short_store_root()?;
    let root = root.path();
    let (flake, pkg, drv, tool) = fixture(project.path(), None)?;
    let closure = &pkg.closure;
    let shell = closure.derivations[&closure.drv_path].json["env"]["builder"]
        .as_str()
        .unwrap();
    let script = format!("#!{shell}\ntrap '' INT TERM\nwhile :; do :; done\n");
    let nar = nar_from_files([("bin/go", script.as_bytes(), true)])?;
    let (client, files) = super::super::super::builder_fixture::inputs_with(
        closure,
        Some((&tool, nar, shell.strip_suffix("/bin/sh").unwrap())),
    )?;
    let approvals = go::Approvals::new(&[VERSION.into()], Some((drv.clone(), tool)))?;
    let local = Local {
        snapshot: &flake,
        trees: None,
        project: project.path(),
        flake_dir: b"",
        data: data.path(),
        go: approvals.as_ref(),
        fetched: crate::backend::nix_backend::flake::fetches::none(),
        cache: crate::backend::nix_backend::flake::cache::none(),
    };
    let vendored = jdix_lib::narinfo_path(&closure.derivations[&drv].outputs["out"]).unwrap();
    let (dir, _) = output::stage(
        &pkg,
        output::Purpose::Build("out"),
        root,
        &client,
        output::Lookup::Online,
        miss,
    )?;
    // The arguments of the sandbox name the root.
    let runs = || {
        let path = root.to_str().unwrap();
        fs::read_dir("/proc").unwrap().flatten().any(|entry| {
            fs::read(entry.path().join("cmdline")).is_ok_and(|args| {
                let args = String::from_utf8_lossy(&args);
                args.contains(path) && args.contains("vendor")
            })
        })
    };
    let started = std::sync::Mutex::new(None);
    let result = std::thread::scope(|scope| {
        if when != "download" {
            scope.spawn(|| {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
                // The build has to end in any case. Without a start, the test fails after it.
                while std::time::Instant::now() < deadline {
                    if runs() {
                        *started.lock().unwrap() = Some(std::time::Instant::now());
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                match when {
                    // As mise's handler for Ctrl+C.
                    "SIGINT" => drop(cancel::mark()),
                    _ => nix::sys::signal::raise(nix::sys::signal::Signal::SIGTERM).unwrap(),
                }
            });
        }
        local.realize(
            local.prepare(&pkg, "out")?,
            root,
            &client,
            &dir,
            false,
            (
                |url: &str| {
                    if url == vendored {
                        return Err(miss(url).unwrap_err());
                    }
                    Ok(files[url].as_slice())
                },
                |url: &str| {
                    if when == "download" {
                        *started.lock().unwrap() = Some(std::time::Instant::now());
                        cancel::mark();
                    }
                    crate::backend::nix_backend::install::check_wanted()?;
                    if url.ends_with(".mod") {
                        return Ok(Cursor::new(MODULE.to_vec()));
                    }
                    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
                    zip.start_file(ZIP_ENTRY, zip::write::SimpleFileOptions::default())?;
                    zip.write_all(MODULE)?;
                    Ok(Cursor::new(zip.finish()?.into_inner()))
                },
            ),
        )
    });
    let Err(error) = result else {
        panic!("it was not interrupted");
    };
    let error = format!("{error:#}");
    let started = started
        .into_inner()
        .unwrap()
        .expect("the program did not start");
    assert!(started.elapsed().as_secs() < 5, "{error}");
    assert!(mise_util::wind_down::interrupted(), "{error}");
    assert!(!runs(), "{error}");
    let names = |dir: &Path| -> Result<Vec<_>> {
        let names = fs::read_dir(dir)?.map(|entry| Ok(entry?.file_name()));
        names.collect()
    };
    let store = names(&root.join("runtime/store"))?;
    let marked = |name: &std::ffi::OsString| name.to_string_lossy().starts_with(".mise-running-");
    assert!(!store.iter().any(marked), "{error}");
    for build in fs::read_dir(root.join("runtime/local"))? {
        assert!(names(&build?.path())?.is_empty(), "{error}");
    }
    Ok(())
}
