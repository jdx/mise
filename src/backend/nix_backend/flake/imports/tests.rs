use super::*;
use jdix_nix_build::Installable;
use std::fs;
use std::os::unix::fs::PermissionsExt;

#[test]
#[ignore = "requires working Bubblewrap user namespaces and static /usr/bin/busybox"]
fn approved_generator_replays_only_the_pinned_source_offline() -> Result<()> {
    let project = tempfile::tempdir()?;
    fs::write(
        project.path().join("flake.nix"),
        r#"{
      outputs = { self }: let
        system = "x86_64-linux";
        shellPkg = derivation { inherit system; name = "local-shell"; builder = "/unused"; };
        shell = "${shellPkg}/bin/sh";
        stdenv = derivation { inherit system shell; name = "local-stdenv"; builder = shell; };
        generated = derivation {
          inherit system stdenv;
          name = "generator";
          builder = shell;
          outputs = [ "dev" ];
          args = [ "-ec" "echo 42 > $dev" ];
        };
      in {
        packages.x86_64-linux.default = derivation {
          inherit system;
          name = "result-${toString (import generated.dev)}";
          builder = "/never-run";
        };
      };
    }"#,
    )?;
    let snapshot = LocalFlake::snapshot(project.path(), |_| true)?;
    let inputs = snapshot.fetch(|_| -> io::Result<io::Empty> { panic!("unlocked input") })?;
    let system = "x86_64-linux";
    let selection = Installable::Package("");
    let jdix_nix_build::EvaluationStep::NeedsOutput { producer, .. } =
        snapshot.plan_evaluation(&inputs, system, selection, &[], &[])?
    else {
        panic!("missing demand")
    };
    let request = format!("{}^dev", producer.drv_path);
    assert!(Generator::approve(&producer, &[], None).is_err());
    assert!(Generator::approve(&producer, &[format!("{}^out", producer.drv_path)], None).is_err());
    let (client, files) = super::super::builder_fixture::inputs(&producer)?;
    let private = || {
        tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
    };
    let root = private()?;
    let data = private()?;
    let plan = |offline: bool| {
        snapshot.resolve_with_imports_trusted(&inputs, system, selection, &[], |graph| {
            let approved = Generator::approve(graph, std::slice::from_ref(&request), None).unwrap();
            approved
                .load(
                    (project.path(), b""),
                    &snapshot,
                    (data.path(), root.path()),
                    (&client, super::super::fetches::none(), &inputs),
                    offline,
                    |key| {
                        assert!(!offline, "unexpected offline fetch of {key}");
                        if key == jdix_lib::narinfo_path(approved.logical).unwrap() {
                            return Err(io::Error::other(
                                super::super::super::install::HttpStatus(
                                    reqwest::StatusCode::NOT_FOUND,
                                ),
                            ));
                        }
                        Ok(files[key].as_slice())
                    },
                )
                .map_err(|err| BuildError::Invalid(format!("{err:#}")))
        })
    };
    let missing = plan(true).unwrap_err().to_string();
    assert!(
        missing.contains(&format!("missing pinned generated input for {request}")),
        "{missing}"
    );
    let result = plan(false)?;
    assert!(result.closure.drv_path.ends_with("-result-42.drv"));
    assert_eq!(result, plan(true)?);
    let pin = data
        .path()
        .join("nix-local-pins")
        .read_dir()?
        .map(|entry| entry.map(|entry| entry.path()))
        // Not the record beside it.
        .find(|path| path.as_ref().is_ok_and(|path| path.extension().is_none()))
        .unwrap()?;
    fs::write(pin, "corrupt")?;
    assert!(plan(true).is_err());
    assert_eq!(fs::read_dir(project.path())?.count(), 1);
    Ok(())
}

// Use the real approval, planning and replay paths with a private signing key.
pub(in super::super) fn git_generator(
    producer: &FlakeClosure,
    trees: &ShallowGitSources<'_>,
    approvals: &[String],
    project: &Path,
    snapshot: &LocalFlake,
    paths: (&Path, &Path),
    offline: bool,
) -> Result<(String, SourceSnapshot), BuildError> {
    let (client, files) = super::super::builder_fixture::inputs(producer)
        .map_err(|err| BuildError::Invalid(format!("{err:#}")))?;
    let inputs = snapshot.fetch(|_| -> io::Result<io::Empty> { panic!("unlocked input") })?;
    let load = |sources| -> Result<_> {
        let approved = Generator::approve(producer, approvals, sources)?;
        let key = jdix_lib::narinfo_path(approved.logical).unwrap();
        approved.load(
            (project, b""),
            snapshot,
            paths,
            (&client, super::super::fetches::none(), &inputs),
            offline,
            |k| {
                assert!(!offline, "unexpected generator download of {k}");
                if k == key {
                    return Err(io::Error::other(super::super::super::install::HttpStatus(
                        reqwest::StatusCode::NOT_FOUND,
                    )));
                }
                Ok(files[k].as_slice())
            },
        )
    };
    let source = load(Some(trees)).map_err(|err| BuildError::Invalid(format!("{err:#}")))?;
    if offline {
        // Keep the exact same producer and output approval. Dropping the
        // Git grants alone must prevent finding the generated input pin.
        let Err(denied) = load(None) else {
            panic!("replayed without Git approval");
        };
        assert!(
            denied
                .to_string()
                .contains("missing pinned generated input"),
            "{denied:#}"
        );
    }
    Ok(source)
}
