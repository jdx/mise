use super::*;
use crate::backend::nix_backend::flake::{builder_fixture, run::launch_sandboxed};

fn app_fixture(project: &Path, suffix: &str) -> Result<(LocalFlake, ResolvedInstallable)> {
    fs::write(
        project.join("flake.nix"),
        FLAKE.replace("${package.bin}", &format!("${{package.bin}}{suffix}")),
    )?;
    let snapshot = LocalFlake::snapshot(project, |_| true)?;
    let resolved = snapshot.resolve_installable(
        &snapshot.fetch(no_fetch)?,
        "x86_64-linux",
        Installable::App(Some("demo")),
    )?;
    Ok((snapshot, resolved))
}

#[test]
fn sandbox_validates_before_cache_and_never_builds_on_transport_or_integrity_errors() -> Result<()>
{
    let project = tempfile::tempdir()?;
    let (snapshot, resolved) = app_fixture(project.path(), "/bin/demo")?;
    let root = short_store_root()?;
    let data = short_store_root()?;
    let local = Local {
        snapshot: &snapshot,
        project: project.path(),
        flake_dir: b"",
        data: data.path(),
        go: None,
        trees: None,
        fetched: crate::backend::nix_backend::flake::fetches::none(),
        cache: crate::backend::nix_backend::flake::cache::none(),
    };
    let app = AppProgram::new(&resolved)?;
    let nar = nar_from_files([("bin/demo", b"never executed".as_slice(), true)])?;
    let (client, files) = builder_fixture::inputs_for_shell(
        &resolved.closure,
        Some((app.store_path(), nar, "")),
        b"unused",
    )?;
    let check = |selection: &ResolvedInstallable, policy, offline| {
        sandbox_program(
            selection,
            root.path(),
            &client,
            offline,
            Some(policy),
            no_fetch,
        )
    };
    let mut invalid = resolved.clone();
    invalid.program = Some(format!("{}/../escape", app.store_path()));
    assert!(check(&invalid, local, false).is_err());
    assert!(!root.path().join("runtime").exists());
    let attempt = |fetch: fn(&str) -> io::Result<io::Empty>| {
        sandbox_program(&resolved, root.path(), &client, false, Some(local), fetch)
    };
    assert!(attempt(|_| Err(io::ErrorKind::NotFound.into())).is_err());
    assert!(attempt(|_| Err(io::ErrorKind::TimedOut.into())).is_err());
    assert!(attempt(|_| Ok(io::empty())).is_err());
    assert!(!data.path().join("nix-local-pins").exists());

    // A signed root with a missing archive is not a root miss.
    assert!(
        sandbox_program(&resolved, root.path(), &client, false, Some(local), |key| {
            if key.ends_with(".narinfo") {
                Ok(files[key].as_slice())
            } else {
                Err(miss(key).unwrap_err())
            }
        })
        .is_err()
    );
    assert!(!data.path().join("nix-local-pins").exists());

    // Never fall through to a local
    // pin on signature failure, even with explicit builder permission.
    sandbox_program(&resolved, root.path(), &client, false, Some(local), |key| {
        Ok(files[key].as_slice())
    })?;
    check(&resolved, local, true)?;
    assert!(
        sandbox_program(
            &resolved,
            root.path(),
            &Client::default(),
            true,
            Some(local),
            no_fetch
        )
        .is_err()
    );
    assert!(!data.path().join("nix-local-pins").exists());
    Ok(())
}

// The static fixture copies itself to the selected file output. Only the
// builder gets output variables. The app must see its original store path.
const PROGRAM: &str = r#"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>
int main(int argc, char **argv) {
    const char *bin = getenv("bin");
    if (bin) {
        FILE *in = fopen("/proc/self/exe", "rb"), *out = fopen(bin, "wb");
        if (!in || !out || !getenv("out") || mkdir(getenv("out"), 0755)) return 1;
        int c;
        while ((c = fgetc(in)) != EOF) if (fputc(c, out) == EOF) return 2;
        return ferror(in) || fclose(out) || chmod(bin, 0755);
    }
    if (argc != 4 || strcmp(argv[0], argv[1]) || strcmp(argv[2], "$(exit 99)")) return 3;
    if (access(argv[3], F_OK) == 0 || access("/usr/bin", F_OK) == 0 || access(argv[0], W_OK) == 0) return 4;
    char cwd[128];
    if (!getcwd(cwd, sizeof cwd) || strcmp(cwd, "/tmp") || !getenv("HOME") || strcmp(getenv("HOME"), "/tmp")) return 5;
    return 42;
}
"#;

#[test]
#[ignore = "requires Bubblewrap user namespaces and cc with static libc"]
fn sandbox_local_app_replays_without_relocation_or_writer_locks() -> Result<()> {
    let project = tempfile::tempdir()?;
    let (snapshot, resolved) = app_fixture(project.path(), "")?;
    let app = AppProgram::new(&resolved)?;
    let compiler = tempfile::tempdir()?;
    fs::write(compiler.path().join("fixture.c"), PROGRAM)?;
    assert!(
        Command::new("cc")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .current_dir(compiler.path())
            .args(["-static", "-s", "fixture.c", "-o", "fixture"])
            .status()?
            .success()
    );
    let binary = fs::read(compiler.path().join("fixture"))?;
    let tools = resolved.closure.derivations[&resolved.closure.drv_path].json["env"]["tools"]
        .as_str()
        .unwrap();
    let nar = nar_from_files([("bin/chmod", binary.as_slice(), true)])?;
    let (client, files) =
        builder_fixture::inputs_for_shell(&resolved.closure, Some((tools, nar, "")), &binary)?;
    let root = short_store_root()?;
    let data = short_store_root()?;
    let local = Local {
        snapshot: &snapshot,
        project: project.path(),
        flake_dir: b"",
        data: data.path(),
        go: None,
        trees: None,
        fetched: crate::backend::nix_backend::flake::fetches::none(),
        cache: crate::backend::nix_backend::flake::cache::none(),
    };
    let target = jdix_lib::narinfo_path(app.store_path()).unwrap();
    let prepare = |offline| {
        sandbox_program(
            &resolved,
            root.path(),
            &client,
            offline,
            Some(local),
            |key| {
                assert!(!offline, "unexpected transport {key}");
                if key == target {
                    return Err(miss(key).unwrap_err());
                }
                Ok(files[key].as_slice())
            },
        )
    };
    assert!(prepare(true).is_err());
    assert!(sandbox_program(&resolved, root.path(), &client, false, None, miss).is_err());
    let runtime = root.path().join("runtime");
    let store = fs::File::open(runtime.join("store"))?;
    for offline in [false, true] {
        let (program, lease) = prepare(offline)?;
        let generations = fs::read_dir(runtime.join("local"))?.next().unwrap()?.path();
        fs::File::open(&runtime)?.try_lock()?;
        fs::File::open(generations)?.try_lock()?;
        assert!(matches!(
            store.try_lock(),
            Err(fs::TryLockError::WouldBlock)
        ));
        let status = launch_sandboxed(
            program,
            lease,
            vec![
                app.store_path().into(),
                "$(exit 99)".into(),
                project.path().join("flake.nix").display().to_string(),
            ],
        )?;
        assert_eq!(status.code(), Some(42));
        store.try_lock()?;
        store.unlock()?;
        assert!(sandbox_program(&resolved, root.path(), &client, true, None, no_fetch).is_err());
    }
    // A valid pin cannot turn an online outage or invalid metadata into permission
    // to use the local result.
    for failure in [io::ErrorKind::TimedOut, io::ErrorKind::NotFound] {
        assert!(
            sandbox_program(&resolved, root.path(), &client, false, Some(local), |_| {
                Err::<io::Empty, _>(failure.into())
            })
            .is_err()
        );
    }
    assert!(
        sandbox_program(&resolved, root.path(), &client, false, Some(local), |_| {
            Ok(b"invalid narinfo".as_slice())
        })
        .is_err()
    );
    prepare(true)?;
    let mut changed = resolved.clone();
    changed.program = Some(format!("{}/missing", app.store_path()));
    assert!(sandbox_program(&changed, root.path(), &client, true, Some(local), no_fetch).is_err());
    let pin = fs::read_dir(data.path().join("nix-local-pins"))?
        .map(|entry| entry.map(|entry| entry.path()))
        // Not the record beside it.
        .find(|path| path.as_ref().is_ok_and(|path| path.extension().is_none()))
        .unwrap()?;
    fs::write(pin, b"tamper")?;
    assert!(prepare(true).is_err());
    Ok(())
}
