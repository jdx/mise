use super::*;
use jdix_nix_build::Installable;
use std::fs;
use std::os::unix::fs::PermissionsExt;

fn permits(approvals: &[String]) -> Permits<'_> {
    Permits {
        approvals,
        refusal: None,
        refused: RefCell::default(),
    }
}

fn no_download(url: &str) -> io::Result<Box<dyn Read>> {
    panic!("unexpected download of {url}")
}

fn not_cached() -> io::Error {
    io::Error::other(super::super::super::install::HttpStatus(
        reqwest::StatusCode::NOT_FOUND,
    ))
}

fn private() -> io::Result<tempfile::TempDir> {
    tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
}

/// A flake whose package reads two pinned files, the second one named by the first, or
/// another kind of output.
struct Pinned {
    project: tempfile::TempDir,
    data: tempfile::TempDir,
    root: tempfile::TempDir,
    snapshot: LocalFlake,
}

impl Pinned {
    fn new() -> Result<Self> {
        let project = tempfile::tempdir()?;
        let [one, two] = ["two", "last"].map(|text| hex::encode(Sha256::digest(text)));
        let flake = r#"{
          outputs = { self }: let
            system = "x86_64-linux";
            hashed = name: hash: more: derivation ({
              inherit name;
              system = "builtin";
              builder = "builtin:fetchurl";
              url = "https://files.example.org/${name}";
              outputHashMode = "flat";
              outputHashAlgo = "sha256";
              outputHash = hash;
            } // more);
            one = hashed "one" "ONE" { };
            two = hashed (builtins.readFile one) "TWO" { };
            result = file: derivation {
              inherit system;
              name = "result-${builtins.readFile file}";
              builder = "/never-run";
            };
          in {
            packages.x86_64-linux = {
              files = result two;
              builder = result (hashed "one" "ONE" { inherit system; builder = "/own"; });
              http = result (hashed "one" "ONE" { url = "http://files.example.org/one"; });
              sha1 = result (hashed "one" "SHA1" { outputHashAlgo = "sha1"; });
              md5 = result (hashed "one" "MD5" { outputHashAlgo = "md5"; });
              program = result (hashed "one" "NAR" { outputHashMode = "recursive"; executable = true; });
              generated = result (derivation { inherit system; name = "made"; builder = "/own"; });
            };
          };
        }"#;
        // The Nix archive of an executable file with "two".
        let mut nar = Vec::new();
        for field in [
            "nix-archive-1",
            "(",
            "type",
            "regular",
            "executable",
            "",
            "contents",
            "two",
            ")",
        ] {
            nar.extend((field.len() as u64).to_le_bytes());
            nar.extend(field.as_bytes());
            nar.resize(nar.len().next_multiple_of(8), 0);
        }
        let flake = flake
            .replace("SHA1", &"0".repeat(40))
            .replace("MD5", &"0".repeat(32));
        let flake = flake.replace("NAR", &hex::encode(Sha256::digest(nar)));
        let flake = flake.replace("ONE", &one).replace("TWO", &two);
        fs::write(project.path().join("flake.nix"), flake)?;
        Ok(Self {
            snapshot: LocalFlake::snapshot(project.path(), |_| true)?,
            project,
            data: private()?,
            root: private()?,
        })
    }

    /// The name of the package `output`. `download` gets the pinned files.
    fn resolve(
        &self,
        output: &str,
        permits: &Permits<'_>,
        offline: bool,
        download: impl Fn(&str) -> io::Result<Box<dyn Read>>,
    ) -> Result<String> {
        let inputs = self
            .snapshot
            .fetch(|_| -> io::Result<io::Empty> { panic!("unlocked input") })?;
        let selection = Installable::Package(output);
        let resolved = self.snapshot.resolve_with_imports_trusted(
            &inputs,
            "x86_64-linux",
            selection,
            &[],
            |producer| {
                let load = || {
                    Generator::approve(producer, permits, None)?.load(
                        (self.project.path(), b""),
                        &self.snapshot,
                        (self.data.path(), self.root.path()),
                        (&Client::default(), super::super::fetches::none(), &inputs),
                        offline,
                        (
                            |key: &str| -> io::Result<io::Empty> {
                                assert!(!offline, "unexpected offline request for {key}");
                                Err(not_cached())
                            },
                            &download,
                        ),
                    )
                };
                load().map_err(|err| BuildError::Invalid(format!("{err:#}")))
            },
        )?;
        let (_, name) = resolved.closure.drv_path.split_once('-').unwrap();
        Ok(name.to_owned())
    }

    fn refusal(&self, output: &str, permits: &Permits<'_>) -> String {
        let error = self.resolve(output, permits, false, no_download);
        format!("{:#}", error.unwrap_err())
    }
}

fn serve(url: &str) -> io::Result<Box<dyn Read>> {
    match url {
        "https://files.example.org/one" => Ok(Box::new(&b"two"[..])),
        "https://files.example.org/two" => Ok(Box::new(&b"last"[..])),
        _ => panic!("unexpected download of {url}"),
    }
}

#[test]
fn pinned_files_need_no_approval_and_replay_offline() -> Result<()> {
    let flake = Pinned::new()?;
    let missing = flake.resolve("files", &permits(&[]), true, no_download);
    let missing = format!("{:#}", missing.unwrap_err());
    assert!(
        missing.contains("-one.drv^out in offline mode"),
        "{missing}"
    );

    // What doesn't have the pinned hash is not kept.
    let wrong = |_: &str| -> io::Result<Box<dyn Read>> { Ok(Box::new(&b"other"[..])) };
    let error = flake.resolve("files", &permits(&[]), false, wrong);
    let error = format!("{:#}", error.unwrap_err());
    assert!(error.contains("hash mismatch"), "{error}");
    assert!(
        flake
            .resolve("files", &permits(&[]), true, no_download)
            .is_err()
    );

    let name = flake.resolve("files", &permits(&[]), false, serve)?;
    assert_eq!(name, "result-last.drv");
    for offline in [false, true] {
        let again = flake.resolve("files", &permits(&[]), offline, no_download)?;
        assert_eq!(again, name);
    }

    // Not even a file that is here already.
    let refusal = Permits {
        approvals: &[],
        refusal: Some("no"),
        refused: RefCell::default(),
    };
    let error = flake.refusal("files", &refusal);
    assert!(error.contains("-one.drv^out', but no"), "{error}");
    Ok(())
}

#[test]
fn only_a_pinned_file_needs_no_approval() -> Result<()> {
    let flake = Pinned::new()?;
    // The request in the error that names the option.
    let request = |output| {
        let error = flake.refusal(output, &permits(&[]));
        let request = advice::unapproved_import(&error);
        request.unwrap_or_else(|| panic!("{error}")).to_owned()
    };
    assert!(request("generated").ends_with("-made.drv^out"));
    let program = request("program");

    // No option helps here, so none is named.
    for (output, why) in [
        ("builder", "can't download it without its own builder ("),
        ("http", "can't download it (/nix/store/"),
        (
            "sha1",
            "doesn't accept SHA-1 for a download. In the flake, give it a SHA-256 hash",
        ),
        (
            "md5",
            "doesn't accept MD5 for a download. In the flake, give it a SHA-256 hash",
        ),
    ] {
        let error = flake.refusal(output, &permits(&[]));
        assert!(error.contains(why), "{error}");
        assert!(advice::unapproved_import(&error).is_none(), "{error}");
    }

    // jdix downloads this one too, so its approval is enough. Its hash isn't that of the file.
    let name = flake.resolve("program", &permits(&[program]), false, serve)?;
    assert_eq!(name, "result-two.drv");
    // The next one needs the approval again.
    assert!(request("program").ends_with("-one.drv^out"));
    Ok(())
}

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
    assert!(Generator::approve(&producer, &permits(&[]), None).is_err());
    assert!(
        Generator::approve(
            &producer,
            &permits(&[format!("{}^out", producer.drv_path)]),
            None
        )
        .is_err()
    );
    let (client, files) = super::super::builder_fixture::inputs(&producer)?;
    let root = private()?;
    let data = private()?;
    let plan = |offline: bool| {
        snapshot.resolve_with_imports_trusted(&inputs, system, selection, &[], |graph| {
            let approved =
                Generator::approve(graph, &permits(std::slice::from_ref(&request)), None).unwrap();
            approved
                .load(
                    (project.path(), b""),
                    &snapshot,
                    (data.path(), root.path()),
                    (&client, super::super::fetches::none(), &inputs),
                    offline,
                    (
                        |key: &str| {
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
                        no_download,
                    ),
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
        let approved = Generator::approve(producer, &permits(approvals), sources)?;
        let key = jdix_lib::narinfo_path(approved.logical).unwrap();
        approved.load(
            (project, b""),
            snapshot,
            paths,
            (&client, super::super::fetches::none(), &inputs),
            offline,
            (
                |k: &str| {
                    assert!(!offline, "unexpected generator download of {k}");
                    if k == key {
                        return Err(io::Error::other(super::super::super::install::HttpStatus(
                            reqwest::StatusCode::NOT_FOUND,
                        )));
                    }
                    Ok(files[k].as_slice())
                },
                no_download,
            ),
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
