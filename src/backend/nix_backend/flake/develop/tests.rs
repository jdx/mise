use super::super::test_dir::TestDir;
use super::*;
use base64::prelude::*;
use ed25519_dalek::{Signer, SigningKey};
use jdix_nix_build::{GoSettings, Installable, check_sandbox};
use jdix_store::source::nar_from_files;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

#[test]
fn go_approvals_need_local_builds_and_one_reviewed_form() {
    let none = GoApprovals::default();
    none.validate(false).unwrap();
    none.validate(true).unwrap();
    let modules = GoApprovals {
        public_go_module: vec!["example.org/demo@v1.0.0".into()],
        public_go_sum: None,
    };
    modules.validate(true).unwrap();
    let error = modules.validate(false).unwrap_err().to_string();
    assert!(error.contains("require local builds"), "{error}");
    let sum = GoApprovals {
        public_go_module: Vec::new(),
        public_go_sum: Some("ab".repeat(32)),
    };
    sum.validate(true).unwrap();
    assert!(sum.validate(false).is_err());
    for digest in ["ab".repeat(31), "zz".repeat(32), String::new()] {
        let invalid = GoApprovals {
            public_go_sum: Some(digest),
            ..Default::default()
        };
        assert!(invalid.validate(true).is_err());
    }
    let both = GoApprovals {
        public_go_sum: sum.public_go_sum.clone(),
        ..modules
    };
    let error = both.validate(true).unwrap_err().to_string();
    assert!(error.contains("cannot be combined"), "{error}");
}

#[test]
fn snapshot_limit_excludes_only_the_root() -> Result<()> {
    use jdix_store::source::{LargeSource, nar_hash};

    let limit = jdix_nix_build::DevShellPlan::MAX_SNAPSHOT_ENTRIES;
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
    files.insert(jdix_lib::narinfo_path(path).unwrap(), info.into_bytes());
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
    let tmp = TestDir::new()?;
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
    let flake_lock = r#"{"nodes":{"root":{}},"root":"root","version":7}"#;
    fs::write(checkout.join("flake.lock"), flake_lock)?;
    let project = Project::discover(&checkout, true, |_, _| Ok(()))?;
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

    let cache = super::super::cache::Cache::new(root.join("inputs"))?;
    let fetched =
        super::super::fetches::locked(&cache, super::super::fetches::Mode::new(true, true));
    let session = Session {
        libraries: None,
        resolved: &resolved,
        fetched: &fetched,
        cache: &cache,
        go: None,
        data: &root.join("data"),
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
    check_project_packages(&session, &client)?;
    assert_eq!(fs::read_to_string(checkout.join("flake.lock"))?, flake_lock);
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
            ..Default::default()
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
    let limit = jdix_nix_build::DevShellPlan::MAX_SNAPSHOT_ENTRIES;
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

fn check_project_packages(session: &Session<'_>, client: &Client) -> Result<()> {
    use crate::config::config_file::{self, ConfigFile, mise_toml::MiseToml};
    use crate::packages;
    use crate::platform::Platform;
    use confique::Layer;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let config = runtime.block_on(Config::get())?;
    let _guard = crate::test::SettingsGuard::lock();
    let mut settings = crate::config::settings::SettingsPartial::empty();
    settings.experimental = Some(true);
    Settings::reset(Some(settings));
    let project = &session.project.root;
    let path = project.join("mise.toml");
    let view = |text: &str| -> Result<_> {
        fs::write(&path, text)?;
        config_file::trust(project)?;
        let file: Arc<dyn ConfigFile> = Arc::new(MiseToml::from_str(text, &path)?);
        Ok(config.with_config_files([(path.clone(), file)].into()))
    };
    let private = TestDir::new()?;
    let parent = private.path().canonicalize()?;
    let mut env = crate::test::EnvVarGuard::new();
    env.set("MISE_NIX_ROOT", &parent);
    let (pin, sri, group_client) = packages::install_shell_group(&parent)?;
    let libraries = |view: &Config| {
        let root = NixRoot::for_project(project)?;
        assert_eq!(root.path(), parent);
        packages::develop_libraries(view, project, root.path(), &group_client)
    };
    let task = "[tasks.test]\npackages = { 'nix:task' = '*' }\nrun = 'exit 99'";
    let task_only = view(task)?;
    assert!(libraries(&task_only).is_err());
    let active = view(&format!("[packages]\n'nix:demo' = 'edge'\n{task}"))?;
    assert!(libraries(&active).is_err());

    let source = parent.join("source.nar");
    env.set("MISE_NIXPKGS_NAR", &source)
        .set("MISE_NIXPKGS_NAR_HASH", &sri)
        .set("LD_LIBRARY_PATH", "/ambient")
        .set("PKG_CONFIG_PATH", "/ambient");
    let mut lock = crate::lockfile::Lockfile::default();
    let platform = Platform::current().to_key();
    let lock_path = project.join("mise.lock");
    let groups = lock
        .native_packages_mut()
        .entry(platform.clone())
        .or_default();
    groups.insert("task:test".into(), pin.clone());
    lock.write(&lock_path)?;
    assert!(libraries(&active).is_err());
    lock.native_packages_mut()
        .get_mut(&platform)
        .unwrap()
        .insert("project".into(), pin);
    lock.write(&lock_path)?;
    let prior = fs::read(&lock_path)?;
    // Exercise the install planner against this exact declaration and pin.
    // The signed fixture is warm. Remove the NAR before consuming the group.
    let scope = packages::Scope::project(&active)?.unwrap();
    let plan = runtime.block_on(packages::Plan::prepare(
        &active,
        vec![scope],
        packages::Mode::Locked,
    ))?;
    assert!(!plan.pending_install()?);
    runtime.block_on(plan.install())?;
    fs::remove_file(&source)?;
    let stale = view("[packages]\n'nix:demo' = 'other'")?;
    assert!(libraries(&stale).is_err());
    let active = view(&format!("[packages]\n'nix:demo' = 'edge'\n{task}"))?;
    let group = libraries(&active)?;
    let mixed = Session {
        libraries: Some(&group),
        ..*session
    };
    let script = r#"
[[ ! -v FROM_HOOK && ! -v shellHook && $LD_LIBRARY_PATH != /ambient ]]
[[ $(<"$PKG_CONFIG_PATH/demo.pc") == fixture ]]
dev=${CMAKE_PREFIX_PATH%%:*}
out=${CMAKE_PREFIX_PATH#*:}
[[ $dev == /nix/store/* && $out == /nix/store/* ]]
[[ -f $dev/include/zlib.h && -f $out/lib/libz.a && ! -w $dev && ! -e $1/task-secret ]]
"#;
    fs::write(parent.join("task-secret"), "hidden")?;
    let mut argv = ["/bin/sh", "-ec", script, "sh", parent.to_str().unwrap()].map(str::to_owned);
    assert!(mixed.run(&argv, client, true, no_fetch)?.success());
    argv[2] = "[[ ! -v PKG_CONFIG_PATH && ! -v CMAKE_PREFIX_PATH ]]".into();
    assert!(session.run(&argv, client, true, no_fetch)?.success());
    assert_eq!(prior, fs::read(lock_path)?);
    let prefix = fs::read_dir(&parent)?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| p.join(".mise-package").is_file())
        .unwrap();
    assert!(fs::File::open(&prefix)?.try_lock().is_err());
    drop(group);
    fs::File::open(&prefix)?.try_lock()?;
    fs::write(prefix.join("changed"), "tampered")?;
    assert!(libraries(&active).is_err());
    Ok(())
}

// A gomod2nix-style module the shell uses, with the reviewed fetcher's
// script identities as plain strings. Nothing ever runs them.
const GO_FLAKE: &str = r#"{
  outputs = { self }:
    let
      system = "SYSTEM";
      boot = derivation { name = "boot"; inherit system; builder = "/never"; };
      shell = "${boot}/bin/sh";
      stdenv = derivation { name = "stdenv"; inherit system shell; builder = shell; };
      module = derivation {
        inherit system;
        name = "Lib_v1.2.3";
        goPackagePath = "example.org/Lib";
        version = "v1.2.3";
        outputHash = "GO_SHA256";
        outputHashMode = "recursive";
        builder = "${boot}/bin/bash";
        args = [ "-e" "/nix/store/44444444444444444444444444444444-source-stdenv.sh"
                      "/nix/store/q76cvp13zqrwsa3mg29zxf3171f15w2s-fetch.sh" ];
      };
    in {
      devShells.SYSTEM.default = derivation {
        name = "dev"; inherit system stdenv module; builder = shell;
        LD_LIBRARY_PATH = boot;
      };
    };
}"#;
const GO_MOD: &[u8] = b"module example.org/Lib\n";
static GO_DOWNLOADS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn go_module_zip(url: &str) -> io::Result<Vec<u8>> {
    use std::io::Write;
    assert_eq!(
        url,
        "https://proxy.golang.org/example.org/!lib/@v/v1.2.3.zip"
    );
    GO_DOWNLOADS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let mut zip = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
    zip.start_file(
        "example.org/Lib@v1.2.3/go.mod",
        zip::write::SimpleFileOptions::default(),
    )?;
    zip.write_all(GO_MOD)?;
    Ok(zip.finish()?.into_inner())
}

#[test]
fn local_shell_downloads_an_approved_go_module_and_replays_offline() -> Result<()> {
    if let Err(err) = check_sandbox() {
        eprintln!("skipping development command because Bubblewrap is unavailable: {err}");
        return Ok(());
    }
    let tmp = TestDir::new()?;
    let root = tmp.path().canonicalize()?;
    let checkout = root.join("project");
    fs::create_dir_all(&checkout)?;
    let system = super::super::system()?;
    let nar = nar_from_files([("go.mod", GO_MOD, false)])?;
    fs::write(
        checkout.join("flake.nix"),
        GO_FLAKE
            .replace("SYSTEM", system)
            .replace("GO_SHA256", &jdix_store::source::nar_hash(&nar)),
    )?;
    fs::write(
        checkout.join("flake.lock"),
        r#"{"nodes":{"root":{}},"root":"root","version":7}"#,
    )?;
    let project = Project::discover(&checkout, true, |_, _| Ok(()))?;
    let snapshot = LocalFlake::snapshot(&checkout, |_| true)?;
    let inputs = snapshot.fetch(no_fetch)?;
    let mut resolved =
        snapshot.resolve_installable(&inputs, system, Installable::DevShell(None))?;
    // Declare the fetcher's scripts as sources, as the evaluated gomod2nix
    // derivation does. Plain string literals carry no Nix context.
    for module in resolved
        .closure
        .derivations
        .values_mut()
        .filter(|d| d.json["name"] == "Lib_v1.2.3")
    {
        let scripts: Vec<_> = module.json["args"].as_array().unwrap()[1..]
            .iter()
            .map(|v| {
                v.as_str()
                    .unwrap()
                    .strip_prefix("/nix/store/")
                    .unwrap()
                    .to_owned()
            })
            .collect();
        module.json["inputs"]["srcs"] = serde_json::json!(scripts);
    }
    let closure = &resolved.closure;
    let env = &closure.derivations[&closure.drv_path].json["env"];
    let boot = env["LD_LIBRARY_PATH"].as_str().unwrap();
    let stdenv = env["stdenv"].as_str().unwrap();
    let key = SigningKey::from_bytes(&[42; 32]);
    let client = Client::new(&format!(
        "fixture:{}",
        BASE64_STANDARD.encode(key.verifying_key().to_bytes())
    ))?;
    // The signed cache has everything but the module.
    let mut files = BTreeMap::new();
    sign(&mut files, &key, boot, bash(boot)?, boot);
    let setup = nar_from_files([("setup", b"export READY=yes\n".as_slice(), false)])?;
    sign(&mut files, &key, stdenv, setup, boot);
    let cache = |k: &str| -> io::Result<&[u8]> {
        files
            .get(k)
            .map(Vec::as_slice)
            .ok_or_else(|| io::ErrorKind::NotFound.into())
    };

    // Local pins live outside the project and the Nix root.
    let pins = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let data = pins.path().canonicalize()?;
    let input_cache = super::super::cache::Cache::new(root.join("inputs"))?;
    let fetched =
        super::super::fetches::locked(&input_cache, super::super::fetches::Mode::new(true, true));
    let mut approved = go::Approvals::new(&["example.org/Lib@v1.2.3".into()], None)?.unwrap();
    approved.fixture = Some(go_module_zip);
    let mut revoked = go::Approvals::new(&["example.org/Lib@v1.2.4".into()], None)?.unwrap();
    revoked.fixture = Some(go_module_zip);
    let unapproved = Session {
        libraries: None,
        resolved: &resolved,
        fetched: &fetched,
        cache: &input_cache,
        go: None,
        data: &data,
        project: &project,
        snapshot: &snapshot,
        root: &root,
        cwd: &checkout,
        options: DevelopOptions {
            build_local: true,
            ..Default::default()
        },
    };
    let session = Session {
        go: Some(&approved),
        ..unapproved
    };
    let argv = [
        "/bin/sh",
        "-ec",
        r#"[[ $READY == yes && $(<"$module/go.mod") == 'module example.org/Lib' ]]"#,
    ]
    .map(str::to_owned);

    // Without an approval the module is neither planned nor requested.
    let error = unapproved.run(&argv, &client, false, cache).unwrap_err();
    assert!(
        format!("{error:?}").contains("requires host approval"),
        "{error:?}"
    );
    let wrong = Session {
        go: Some(&revoked),
        ..unapproved
    };
    assert!(wrong.run(&argv, &client, false, cache).is_err());
    assert_eq!(GO_DOWNLOADS.load(std::sync::atomic::Ordering::SeqCst), 0);

    // Nor if the user or the project calls it private, whatever the other one says.
    let settings = |private: &str| GoSettings::new("", private, "");
    let private = || settings("example.org/*");
    let other_proxy = GoSettings::new("https://goproxy.example", "", "");
    for (user, own, reason) in [
        (private(), settings(""), "GOPRIVATE says that"),
        (
            settings("example.net"),
            private(),
            "GOPRIVATE in mise.toml says that",
        ),
        (settings(""), other_proxy, "GOPROXY in mise.toml names"),
    ] {
        let mut refused = go::Approvals::for_flake_with(user, own);
        refused.fixture = Some(go_module_zip);
        let refused = Session {
            go: Some(&refused),
            ..unapproved
        };
        let error = refused.run(&argv, &client, false, cache).unwrap_err();
        assert!(format!("{error:?}").contains(reason), "{error:?}");
    }
    assert_eq!(GO_DOWNLOADS.load(std::sync::atomic::Ordering::SeqCst), 0);

    // Approved: download the module once, then run in the shell.
    assert!(session.run(&argv, &client, false, cache)?.success());
    assert_eq!(GO_DOWNLOADS.load(std::sync::atomic::Ordering::SeqCst), 1);
    // Offline replay with the same approval needs no transport at all.
    assert!(session.run(&argv, &client, true, no_fetch)?.success());
    // Online, the pinned build is restored under the same approval
    // without asking the signed cache again.
    let unasked = |k: &str| -> io::Result<&[u8]> {
        Err(io::Error::other(format!("asked the signed cache for {k}")))
    };
    assert!(session.run(&argv, &client, false, unasked)?.success());
    // Offline without it, or with another one, fails closed.
    for other in [&unapproved, &wrong] {
        let error = other.run(&argv, &client, true, no_fetch).unwrap_err();
        assert!(format!("{error:?}").contains("offline"), "{error:?}");
    }
    assert_eq!(GO_DOWNLOADS.load(std::sync::atomic::Ordering::SeqCst), 1);

    // A public module needs no approval. The finished build is used offline, also after
    // the module became private: nothing is sent for it.
    let mut public = go::Approvals::for_flake_with(settings("example.net"), settings(""));
    public.fixture = Some(go_module_zip);
    let public = Session {
        go: Some(&public),
        ..unapproved
    };
    assert!(public.run(&argv, &client, false, cache)?.success());
    assert_eq!(GO_DOWNLOADS.load(std::sync::atomic::Ordering::SeqCst), 1);
    let now_private = go::Approvals::for_flake_with(private(), private());
    let now_private = Session {
        go: Some(&now_private),
        ..unapproved
    };
    assert!(now_private.run(&argv, &client, true, no_fetch)?.success());
    assert!(now_private.run(&argv, &client, false, unasked)?.success());
    assert_eq!(GO_DOWNLOADS.load(std::sync::atomic::Ordering::SeqCst), 1);

    // After an edit, the last build is used, if the hash of its module is right.
    let edited = |text: &str| -> Result<LocalFlake> {
        fs::write(checkout.join("notes"), text)?;
        Ok(LocalFlake::snapshot(&checkout, |_| true)?)
    };
    let after = |snapshot: &LocalFlake| {
        let session = Session {
            snapshot,
            ..session
        };
        session.run(&argv, &client, false, cache)
    };
    assert!(after(&edited("one")?)?.success());
    assert_eq!(GO_DOWNLOADS.load(std::sync::atomic::Ordering::SeqCst), 1);
    for module in built(&root, "Lib_v1.2.3") {
        overwrite(&module.join("go.mod"), "module example.org/Other")?;
    }
    assert!(after(&edited("two")?)?.success());
    assert_eq!(GO_DOWNLOADS.load(std::sync::atomic::Ordering::SeqCst), 2);
    Ok(())
}

/// The outputs called `name` of all local builds in `root`.
fn built(root: &Path, name: &str) -> Vec<std::path::PathBuf> {
    let end = format!("-{name}");
    let found: Vec<_> = walkdir::WalkDir::new(root.join("runtime/local"))
        .into_iter()
        .flatten()
        .map(|entry| entry.into_path())
        .filter(|path| {
            let is_output = |dir: &Path| dir.file_name() == Some("builds".as_ref());
            path.to_string_lossy().ends_with(&end) && path.ancestors().nth(2).is_some_and(is_output)
        })
        .collect();
    assert!(!found.is_empty(), "no output {name}");
    found
}

/// With another length or not, the mode and the times are as before.
fn overwrite(path: &Path, text: &str) -> Result<()> {
    let meta = fs::metadata(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    fs::write(path, text)?;
    fs::File::options()
        .write(true)
        .open(path)?
        .set_modified(meta.modified()?)?;
    fs::set_permissions(path, meta.permissions())?;
    Ok(())
}

// Each run of a builder here makes another output, which shows whether it ran again.
const OWN_FLAKE: &str = r#"{
  outputs = { self }:
    let
      system = "SYSTEM";
      boot = derivation { name = "boot"; inherit system; builder = "/never"; };
      shell = "${boot}/bin/sh";
      stdenv = derivation { name = "stdenv"; inherit system shell; builder = shell; };
      make = name: text: derivation {
        inherit name system stdenv;
        builder = shell;
        LD_LIBRARY_PATH = boot;
        args = [ "-ec" "read -r id </proc/sys/kernel/random/uuid; echo ${text} $id >$out" ];
      };
    in {
      devShells.SYSTEM.default = derivation {
        name = "dev"; inherit system stdenv; builder = shell;
        LD_LIBRARY_PATH = boot;
        one = make "own-one" "one";
        two = make "own-two" "two";
      };
      devShells.SYSTEM.other = derivation {
        name = "dev-other"; inherit system stdenv; builder = shell;
        LD_LIBRARY_PATH = boot;
        one = make "own-one" "one";
        two = make "own-two" "two";
      };
      packages.SYSTEM.one = make "own-one" "one";
      packages.SYSTEM.three = make "own-three" "three";
    };
}"#;

/// A project with [OWN_FLAKE].
struct Own {
    _dirs: [tempfile::TempDir; 2],
    root: std::path::PathBuf,
    data: std::path::PathBuf,
    checkout: std::path::PathBuf,
    flake: String,
    key: SigningKey,
    client: Client,
    input_cache: super::super::cache::Cache,
    edits: std::sync::atomic::AtomicU32,
    /// [Session::local_keys] of the last [Self::enter].
    keys: std::sync::Mutex<[String; 2]>,
}

impl Own {
    /// `None` if nothing can be built here.
    fn new() -> Result<Option<Self>> {
        if let Err(err) = check_sandbox() {
            eprintln!("skipping development command because Bubblewrap is unavailable: {err}");
            return Ok(None);
        }
        let private = || {
            tempfile::Builder::new()
                .permissions(fs::Permissions::from_mode(0o700))
                .tempdir()
        };
        let dirs = [private()?, private()?];
        let root = dirs[0].path().canonicalize()?;
        let data = dirs[1].path().canonicalize()?;
        // For the cleanup.
        fs::write(root.join(".mise-data"), data.as_os_str().as_encoded_bytes())?;
        let checkout = root.join("project");
        fs::create_dir_all(&checkout)?;
        let flake = OWN_FLAKE.replace("SYSTEM", super::super::system()?);
        fs::write(
            checkout.join("flake.lock"),
            r#"{"nodes":{"root":{}},"root":"root","version":7}"#,
        )?;
        let key = SigningKey::from_bytes(&[42; 32]);
        let own = Self {
            client: Client::new(&format!(
                "fixture:{}",
                BASE64_STANDARD.encode(key.verifying_key().to_bytes())
            ))?,
            input_cache: super::super::cache::Cache::new(root.join("inputs"))?,
            _dirs: dirs,
            root,
            data,
            checkout,
            flake,
            key,
            edits: Default::default(),
            keys: Default::default(),
        };
        own.write(&own.flake)?;
        Ok(Some(own))
    }

    fn write(&self, flake: &str) -> io::Result<()> {
        fs::write(self.checkout.join("flake.nix"), flake)
    }

    /// Change a file that no derivation depends on.
    fn edit(&self) -> io::Result<()> {
        let edit = (self.edits).fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        fs::write(self.checkout.join("notes"), edit.to_string())
    }

    /// [OWN_FLAKE] with another derivation for `one`.
    fn changed(&self) -> String {
        let changed = self
            .flake
            .replace(r#""own-one" "one""#, r#""own-one" "new""#);
        assert_ne!(changed, self.flake);
        changed
    }

    /// The file with the ID of the last forced build.
    fn forced(&self) -> Result<std::path::PathBuf> {
        let local = self.root.join("runtime/local");
        let mut found = fs::read_dir(local)?
            .map(|entry| entry.map(|entry| entry.path()))
            .filter(|path| {
                !path
                    .as_ref()
                    .is_ok_and(|path| path.extension() != Some("forced".as_ref()))
            });
        Ok(found.next().unwrap()?)
    }

    /// The pin of a build.
    fn pin(&self, key: &str) -> std::path::PathBuf {
        self.data.join("nix-local-pins").join(key)
    }

    /// Change a field of the records of which mise made the builds.
    fn set_makers(&self, field: &str, value: &str) -> Result<()> {
        self.edit_makers(|maker| {
            maker.insert(field.to_owned(), value.into()).unwrap();
        })
    }

    fn remove_from_makers(&self, field: &str) -> Result<()> {
        self.edit_makers(|maker| {
            maker.remove(field).unwrap();
        })
    }

    fn edit_makers(
        &self,
        edit: impl Fn(&mut serde_json::Map<String, serde_json::Value>),
    ) -> Result<()> {
        for entry in fs::read_dir(self.data.join("nix-local-pins"))? {
            let path = entry?.path();
            if path.extension() == Some(super::super::generation::MAKER.as_ref()) {
                let mut maker: serde_json::Value = serde_json::from_slice(&fs::read(&path)?)?;
                edit(maker.as_object_mut().unwrap());
                fs::write(&path, maker.to_string())?;
            }
        }
        Ok(())
    }

    /// What the signed cache has: the shell and the setup script that `closure` needs.
    fn signed(&self, closure: &jdix_nix_build::FlakeClosure) -> Result<BTreeMap<String, Vec<u8>>> {
        let env = &closure.derivations[&closure.drv_path].json["env"];
        let boot = env["LD_LIBRARY_PATH"].as_str().unwrap();
        let mut files = BTreeMap::new();
        sign(&mut files, &self.key, boot, bash(boot)?, boot);
        let setup = nar_from_files([("setup", b"export READY=yes\n".as_slice(), false)])?;
        let stdenv = env["stdenv"].as_str().unwrap();
        sign(&mut files, &self.key, stdenv, setup, boot);
        Ok(files)
    }

    /// What the package `name` has, with the project as it is now.
    fn package(&self, name: &str) -> Result<String> {
        self.package_while(name, || {})
    }

    /// [Self::package], with a call of `meanwhile` after mise looked for earlier builds.
    fn package_while(&self, name: &str, meanwhile: impl Fn() + Sync) -> Result<String> {
        let once = std::sync::Once::new();
        let snapshot = LocalFlake::snapshot(&self.checkout, |_| true)?;
        let resolved = snapshot.resolve_installable(
            &snapshot.fetch(no_fetch)?,
            super::super::system()?,
            Installable::Package(name),
        )?;
        let files = self.signed(&resolved.closure)?;
        let path = super::super::build::realize(
            &resolved,
            "out",
            &self.root,
            &self.client,
            false,
            Some(super::super::build::Local {
                snapshot: &snapshot,
                project: &self.checkout,
                flake_dir: b"",
                data: &self.data,
                go: None,
                trees: None,
                fetched: super::super::fetches::none(),
                cache: super::super::cache::none(),
            }),
            |key| {
                let missing = || {
                    let status = reqwest::StatusCode::NOT_FOUND;
                    io::Error::other(super::super::super::install::HttpStatus(status))
                };
                let file = files.get(key).map(Vec::as_slice).ok_or_else(missing)?;
                once.call_once(&meanwhile);
                Ok(file)
            },
        )?;
        Ok(fs::read_to_string(path)?)
    }

    /// What the shell has in `one` and `two`, with the project as it is now.
    fn enter(&self, rebuild: bool, offline: bool) -> Result<[String; 2]> {
        self.enter_shell(None, rebuild, offline)
    }

    /// [Self::enter] for the shell `name`.
    fn enter_shell(&self, name: Option<&str>, rebuild: bool, offline: bool) -> Result<[String; 2]> {
        let project = Project::discover(&self.checkout, true, |_, _| Ok(()))?;
        let snapshot = LocalFlake::snapshot(&self.checkout, |_| true)?;
        let inputs = snapshot.fetch(no_fetch)?;
        let resolved = snapshot.resolve_installable(
            &inputs,
            super::super::system()?,
            Installable::DevShell(name),
        )?;
        let closure = &resolved.closure;
        let env = &closure.derivations[&closure.drv_path].json["env"];
        let files = self.signed(closure)?;
        let mode = super::super::fetches::Mode::new(true, true);
        let fetched = super::super::fetches::locked(&self.input_cache, mode);
        let session = Session {
            libraries: None,
            resolved: &resolved,
            fetched: &fetched,
            cache: &self.input_cache,
            go: None,
            data: &self.data,
            project: &project,
            snapshot: &snapshot,
            root: &self.root,
            cwd: &self.checkout,
            options: DevelopOptions {
                build_local: true,
                rebuild,
                ..Default::default()
            },
        };
        *self.keys.lock().unwrap() = session.local_keys()?.map(hex::encode);
        let cache = |k: &str| -> io::Result<&[u8]> {
            let file = files.get(k).map(Vec::as_slice);
            file.ok_or_else(|| io::ErrorKind::NotFound.into())
        };
        let (plan, _lease, _) = session.plan(&self.client, offline, cache)?;
        let read = |name: &str| -> Result<String> {
            let path = env[name].as_str().unwrap();
            let object = plan.inputs().find(|object| object.store_path == path);
            Ok(fs::read_to_string(&object.unwrap().path)?)
        };
        Ok([read("one")?, read("two")?])
    }
}

#[test]
fn an_edit_builds_only_what_changed_or_is_damaged() -> Result<()> {
    let Some(own) = Own::new()? else {
        return Ok(());
    };
    let first = own.enter(false, false)?;
    assert!(first[0].starts_with("one ") && first[1].starts_with("two "));
    assert_eq!(own.enter(false, false)?, first);
    for offline in [false, true] {
        own.edit()?;
        assert_eq!(own.enter(false, offline)?, first);
    }
    // They all use the same build.
    assert_eq!(built(&own.root, "own-one").len(), 1);

    // A changed file with the same size and time, and a missing one. Only that is built.
    overwrite(
        &built(&own.root, "own-one")[0],
        &first[0].replace("one", "bad"),
    )?;
    let error = format!("{:?}", own.enter(false, true).unwrap_err());
    assert!(error.contains("To replace it, delete "), "{error}");
    let second = own.enter(false, false)?;
    assert!(second[0].starts_with("one ") && second[0] != first[0]);
    assert_eq!(second[1], first[1]);
    assert_eq!(own.enter(false, true)?, second);
    for copy in built(&own.root, "own-two") {
        fs::remove_file(copy)?;
    }
    own.edit()?;
    let third = own.enter(false, false)?;
    assert!(third[1].starts_with("two ") && third[1] != first[1]);
    assert_eq!(third[0], second[0]);

    // Another derivation is another build.
    let changed = own.changed();
    own.write(&changed)?;
    let fourth = own.enter(false, false)?;
    assert!(fourth[0].starts_with("new "));
    assert_eq!(fourth[1], third[1]);
    // Each has its own.
    own.write(&own.flake)?;
    assert_eq!(own.enter(false, true)?, third);
    own.write(&changed)?;

    // Everything again, only if asked to.
    let forced = own.enter(true, false)?;
    assert!(forced[0] != fourth[0] && forced[1] != fourth[1]);
    assert_eq!(own.enter(false, true)?, forced);
    own.edit()?;
    assert_eq!(own.enter(false, false)?, forced);
    // Also for the project as it was before, which had its own build.
    own.write(&own.flake)?;
    let before = own.enter(false, false)?;
    assert!(before[0].starts_with("one ") && before[0] != third[0]);
    assert_eq!(before[1], forced[1]);
    own.write(&changed)?;
    assert_eq!(own.enter(false, true)?, forced);
    // It needs what is not there.
    assert!(own.enter(true, true).is_err());
    assert_eq!(own.enter(false, true)?, forced);

    // What another version of mise built is used until the next edit, as it always was.
    own.set_makers("version", "2026.1.0")?;
    assert_eq!(own.enter(false, false)?, forced);
    own.edit()?;
    assert!(own.enter(false, true).is_err());
    let last = own.enter(false, false)?;
    assert!(last[0] != forced[0] && last[1] != forced[1]);
    own.edit()?;
    assert_eq!(own.enter(false, false)?, last);
    Ok(())
}

#[test]
fn packages_and_shells_of_a_project_take_over_each_others_builds() -> Result<()> {
    let Some(own) = Own::new()? else {
        return Ok(());
    };
    // The package first, then the shell.
    let one = own.package("one")?;
    assert!(one.starts_with("one "));
    let shell = own.enter(false, false)?;
    assert_eq!(shell[0], one);
    // The package after an edit, and one that no shell needs.
    let three = own.package("three")?;
    own.edit()?;
    assert_eq!(own.package("one")?, one);
    assert_eq!(own.package("three")?, three);

    // Another derivation is built.
    own.write(&own.changed())?;
    let changed = own.enter(false, false)?;
    assert!(changed[0].starts_with("new ") && changed[1] == shell[1]);
    // The shell first, then the package.
    assert_eq!(own.package("one")?, changed[0]);
    own.write(&own.flake)?;

    // No copy that was altered is taken, and one of another version of mise isn't either.
    for copy in built(&own.root, "own-one") {
        overwrite(&copy, &fs::read_to_string(&copy)?.replace("one", "bad"))?;
    }
    own.edit()?;
    let second = own.package("one")?;
    assert!(second.starts_with("one ") && second != one);
    own.set_makers("version", "2026.1.0")?;
    own.edit()?;
    let third = own.package("one")?;
    assert!(third.starts_with("one ") && third != second);

    // A shell that is built again takes nothing. A package keeps its build until the next
    // edit, and then has the new one.
    let forced = own.enter(true, false)?;
    assert!(forced[0].starts_with("one ") && forced[0] != third);
    assert_eq!(own.package("one")?, third);
    own.edit()?;
    assert_eq!(own.package("one")?, forced[0]);
    Ok(())
}

#[test]
fn shells_of_a_project_take_over_each_others_builds() -> Result<()> {
    let Some(own) = Own::new()? else {
        return Ok(());
    };
    let first = own.enter_shell(Some("other"), false, false)?;
    assert_eq!(own.enter(false, false)?, first);
    Ok(())
}

#[test]
fn a_forced_build_is_not_undone_through_another_shell() -> Result<()> {
    let Some(own) = Own::new()? else {
        return Ok(());
    };
    let old = own.enter_shell(Some("other"), false, false)?;
    own.enter(false, false)?;
    // Another state of the shell is built again.
    own.write(&own.changed())?;
    let forced = own.enter(true, false)?;
    own.write(&own.flake)?;
    // The other shell keeps its own build, but nobody takes from it.
    assert_eq!(own.enter_shell(Some("other"), false, true)?, old);
    let package = own.package("one")?;
    assert!(package.starts_with("one ") && package != old[0]);
    assert_eq!(own.enter(false, false)?, [package, forced[1].clone()]);

    // Nor does it take from its own old one when it changes, or others would have that from it.
    own.write(&own.changed())?;
    assert_eq!(own.enter_shell(Some("other"), false, false)?[1], forced[1]);
    Ok(())
}

#[test]
fn a_build_that_ran_during_a_forced_one_is_not_taken() -> Result<()> {
    let Some(own) = Own::new()? else {
        return Ok(());
    };
    let old = own.package("one")?;
    own.edit()?;
    let during = own.package_while("one", || {
        own.enter(true, false).unwrap();
    })?;
    assert_eq!(during, old);
    let forced = own.enter(false, false)?;
    assert_ne!(forced[0], old);
    own.edit()?;
    assert_eq!(own.package("one")?, forced[0]);
    Ok(())
}

/// Also after a kill before the forced build was published, and if the ID is damaged.
#[test]
fn builds_are_only_taken_with_the_id_of_the_last_forced_one() -> Result<()> {
    let Some(own) = Own::new()? else {
        return Ok(());
    };
    let old = own.enter(true, false)?;
    let path = own.forced()?;
    let id = fs::read_to_string(&path)?;
    let mut last = own.package("one")?;
    assert_eq!(last, old[0]);

    // The kill, after the ID was written.
    fs::write(&path, "a".repeat(id.len()))?;
    own.edit()?;
    // The shell keeps its build.
    assert_eq!(own.enter(false, true)?, old);
    let new = own.package("one")?;
    assert!(new.starts_with("one ") && new != last);
    last = new;
    own.edit()?;
    assert_eq!(own.package("one")?, last);

    // With an ID that is damaged or can't be read, nothing is shared, also not between two
    // builds that both found it so.
    for damage in ["", "a", &"a".repeat(id.len() + 1), &"/".repeat(id.len())] {
        fs::write(&path, damage)?;
        for _ in 0..2 {
            own.edit()?;
            let new = own.package("one")?;
            assert!(new.starts_with("one ") && new != last, "{damage:?}");
            last = new;
        }
    }
    fs::remove_file(&path)?;
    fs::create_dir(&path)?;
    own.edit()?;
    assert_ne!(own.package("one")?, last);
    fs::remove_dir(&path)?;

    // The next forced build repairs it. A record without an ID is of a build before that.
    fs::write(&path, "damaged")?;
    let forced = own.enter(true, false)?;
    own.edit()?;
    assert_eq!(own.package("one")?, forced[0]);
    own.remove_from_makers("forced")?;
    own.edit()?;
    let new = own.package("one")?;
    assert!(new.starts_with("one ") && new != forced[0]);
    Ok(())
}

/// mise 2026.12.23 and older put the sources in the key, and recorded no version.
#[test]
fn a_build_of_an_older_mise_is_used_until_the_next_edit() -> Result<()> {
    let Some(own) = Own::new()? else {
        return Ok(());
    };
    // A build stays where it was made. With a pin there, even of one that is gone, the old
    // key is used for the new one.
    assert!(own.enter(false, true).is_err());
    let [pin, old_pin] = own.keys.lock().unwrap().clone().map(|key| own.pin(&key));
    super::runtime::private_dir(old_pin.parent().unwrap())?;
    fs::write(&old_pin, [b'a'; 16 + 32])?;
    fs::set_permissions(&old_pin, fs::Permissions::from_mode(0o600))?;
    let first = own.enter(false, false)?;
    fs::remove_file(old_pin.with_extension(super::super::generation::MAKER))?;

    assert_eq!(own.enter(false, true)?, first);
    assert_eq!(own.enter(false, false)?, first);
    assert!(!pin.exists());

    // Its sandbox was another one.
    own.edit()?;
    assert!(own.enter(false, true).is_err());
    let second = own.enter(false, false)?;
    assert!(second[0] != first[0] && second[1] != first[1]);
    assert!(pin.exists() && old_pin.exists());
    own.edit()?;
    assert_eq!(own.enter(false, true)?, second);
    Ok(())
}

/// Such a build of the project as it was before an edit isn't used after `--force` either.
#[test]
fn a_forced_build_also_replaces_those_of_an_older_mise() -> Result<()> {
    // mise 2026.12.21 and older didn't record either what a build was made from.
    for has_origin in [true, false] {
        let Some(own) = Own::new()? else {
            return Ok(());
        };
        assert!(own.enter(false, true).is_err());
        let old_key = own.keys.lock().unwrap()[1].clone();
        let old_pin = own.pin(&old_key);
        super::runtime::private_dir(old_pin.parent().unwrap())?;
        fs::write(&old_pin, [b'a'; 16 + 32])?;
        fs::set_permissions(&old_pin, fs::Permissions::from_mode(0o600))?;
        let first = own.enter(false, false)?;
        fs::remove_file(old_pin.with_extension(super::super::generation::MAKER))?;
        if !has_origin {
            let builds = own.root.join("runtime/local").join(&old_key);
            fs::remove_file(builds.join(super::super::generation::Origin::FILE))?;
        }

        own.write(&own.changed())?;
        let forced = own.enter(true, false)?;
        assert_ne!(forced[1], first[1]);
        own.write(&own.flake)?;
        assert!(own.enter(false, true).is_err());
        let last = own.enter(false, false)?;
        assert!(last[0].starts_with("one ") && last[0] != first[0]);
        assert_eq!(last[1], forced[1]);
        assert_eq!(own.enter(false, true)?, last);
        // A shell can still run from it.
        let old = built(&own.root, "own-one")
            .into_iter()
            .map(fs::read_to_string);
        assert!(old.flatten().any(|one| one == first[0]));
    }
    Ok(())
}

/// As after a kill between the writes of the record and of the pin.
#[test]
fn a_build_without_its_record_is_made_again() -> Result<()> {
    let Some(own) = Own::new()? else {
        return Ok(());
    };
    let first = own.enter(false, false)?;
    own.set_makers("id", &"b".repeat(16))?;
    assert!(own.enter(false, true).is_err());
    let second = own.enter(false, false)?;
    assert!(second[0] != first[0] && second[1] != first[1]);
    assert_eq!(own.enter(false, true)?, second);

    let pin = own.pin(&own.keys.lock().unwrap()[0]);
    fs::remove_file(pin.with_extension(super::super::generation::MAKER))?;
    own.edit()?;
    assert!(own.enter(false, true).is_err());
    let third = own.enter(false, false)?;
    assert!(third[0] != second[0] && third[1] != second[1]);
    Ok(())
}

#[test]
fn a_failed_build_does_not_make_the_cleanup_remove_the_one_in_use() -> Result<()> {
    let Some(own) = Own::new()? else {
        return Ok(());
    };
    own.enter(false, false)?;
    let unused = own.keys.lock().unwrap()[0].clone();
    let changed = own.changed();
    own.write(&changed)?;
    let current = own.enter(false, false)?;
    let used = own.keys.lock().unwrap()[0].clone();
    let dir = |key: &str| own.root.join("runtime/local").join(key);
    let hour = std::time::Duration::from_secs(60 * 60);
    for (key, ago) in [(&unused, 72 * hour), (&used, hour)] {
        let time = std::time::SystemTime::now() - ago;
        let times = fs::FileTimes::new().set_accessed(time).set_modified(time);
        fs::File::open(dir(key).join(".origin.json"))?.set_times(times)?;
        let id = fs::read(own.pin(key))?[..16].to_vec();
        let receipt = dir(key).join(String::from_utf8(id)?).join("receipt");
        fs::File::open(receipt)?.set_times(times)?;
    }

    own.write(&changed.replace("echo ${text} $id >$out", "exit 1"))?;
    assert!(own.enter(false, false).is_err());
    own.write(&changed)?;
    super::super::output::builds::remove_finished_now(&own.root, &own.data)?;
    assert!(!dir(&unused).exists() && dir(&used).exists());
    assert_eq!(own.enter(false, true)?, current);
    Ok(())
}
