use super::*;
use mise_pkg_nix_build::AppProgram;
use mise_pkg_store::source::nar_from_files;
use std::process::Command;

const FLAKE: &str = r#"{
  outputs = { self }: let
    system = "x86_64-linux";
    boot = derivation { inherit system; name = "shell"; builder = "/unused"; };
    shell = "${boot}/bin/sh";
    stdenv = derivation { inherit system shell; name = "stdenv"; builder = shell; };
    tools = derivation { inherit system stdenv; name = "tools"; builder = shell; };
    package = derivation {
      inherit system stdenv tools;
      builder = shell;
      name = "local-app";
      outputs = [ "out" "bin" ];
      args = [ "-ec" ''
        echo data > "$out"
        printf '%s\n' '#!/bin/sh' 'test "$1" = "--literal" || exit 21' 'exit 42' > "$bin"
        "$tools/bin/chmod" +x "$bin"
      '' ];
    };
  in {
    apps.x86_64-linux.demo = { type = "app"; program = "${package.bin}"; };
  };
}"#;

#[test]
#[ignore = "requires working Bubblewrap user namespaces and static /usr/bin/busybox"]
fn local_app_selects_the_executable_output_and_replays_privately() -> Result<()> {
    let project = tempfile::tempdir()?;
    fs::write(project.path().join("flake.nix"), FLAKE)?;
    let snapshot = LocalFlake::snapshot(project.path(), |_| true)?;
    let resolved = snapshot.resolve_installable(
        &snapshot.fetch(no_fetch)?,
        "x86_64-linux",
        Installable::App(Some("demo")),
    )?;
    let graph = &resolved.closure;
    let app = AppProgram::new(&resolved)?;
    assert_eq!(app.output(), "bin");
    let tools = graph.derivations[&graph.drv_path].json["env"]["tools"]
        .as_str()
        .unwrap();
    let busybox = fs::read("/usr/bin/busybox")?;
    let nar = nar_from_files([("bin/chmod", busybox.as_slice(), true)])?;
    let (client, files) =
        super::super::super::builder_fixture::inputs_with(graph, Some((tools, nar, "")))?;
    let data = short_store_root()?;
    let root = short_store_root()?;
    let local = Local {
        project: project.path(),
        snapshot: &snapshot,
        data: data.path(),
        dependencies: &Default::default(),
        go: None,
        trees: None,
    };
    let path = mise_pkg::narinfo_path(app.store_path()).unwrap();
    let fetch = |key: &str| {
        if key == path {
            return Err(miss(key).unwrap_err());
        }
        Ok(files[key].as_slice())
    };
    let purpose = output::Purpose::Run(&app);
    // Reject invalid approvals before a signed cache hit could launch the app.
    let invalid = Local {
        dependencies: &["*".into()].into(),
        ..local
    };
    for offline in [false, true] {
        let Err(error) = stage(
            &resolved,
            purpose,
            root.path(),
            &client,
            offline,
            Some(invalid),
            no_fetch,
        ) else {
            panic!("invalid dependency approval accepted");
        };
        assert!(
            format!("{error:#}").contains("--build-dependency"),
            "{error:#}"
        );
    }
    let prepare = |offline, permission| {
        stage(
            &resolved,
            purpose,
            root.path(),
            &client,
            offline,
            permission,
            |key| {
                assert!(!offline, "unexpected fetch {key}");
                fetch(key)
            },
        )
    };
    assert!(prepare(false, None).is_err());
    assert!(prepare(true, Some(local)).is_err());
    let denied = stage::<io::Empty>(
        &resolved,
        purpose,
        root.path(),
        &client,
        false,
        Some(local),
        |_| Err(io::ErrorKind::PermissionDenied.into()),
    );
    assert!(denied.is_err());
    let mut previous = None;
    for offline in [false, true] {
        let (dir, program) = prepare(offline, Some(local))?;
        assert!(!dir.retained);
        assert!(program.starts_with(&dir.path));
        assert_ne!(previous.as_ref(), Some(&program));
        let status = Command::new(&program)
            .env_clear()
            .current_dir(project.path())
            .arg("--literal")
            .status()?;
        assert_eq!(status.code(), Some(42));
        drop(dir);
        assert!(!program.exists());
        previous = Some(program);
        assert!(prepare(true, None).is_err());
    }
    // Replay must recheck the selected path, even for the same derivation.
    let mut changed = resolved.clone();
    changed.program = Some(format!("{}/not-an-executable", app.store_path()));
    let invalid = AppProgram::new(&changed)?;
    assert!(
        stage(
            &changed,
            output::Purpose::Run(&invalid),
            root.path(),
            &client,
            true,
            Some(local),
            no_fetch
        )
        .is_err()
    );
    Ok(())
}

mod sandbox;
