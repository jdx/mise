//! What to tell the user if a local build can't have a source from a Git server.
use super::lock::shown;
use jdix_nix_build::{BuildError, FlakeClosure};
use jdx_err::Report;

const REFS: &str = "/info/refs?service=git-upload-pack";
const PACK: &str = "/git-upload-pack";

/// `error` of a local build of `closure`, with the package and the source if a Git server is
/// why there is none.
pub(super) fn explain(error: BuildError, closure: &FlakeClosure) -> Report {
    let source = match &error {
        BuildError::Fetch { url, .. } => {
            let Some(repo) = url.strip_suffix(REFS).or_else(|| url.strip_suffix(PACK)) else {
                return error.into();
            };
            // A submodule, a Git dependency of a Cargo.lock or a redirect has no
            // derivation of its own.
            source_of(closure, repo).unwrap_or_else(|| shown(repo))
        }
        BuildError::Fixed { drv, reason } if reason.contains("git server") => name(drv),
        BuildError::Unsupported(text) if text.contains("git server") => {
            let drv = text.strip_prefix("fixed-output derivation ");
            match drv.and_then(|text| text.split_once(": ")) {
                Some((drv, _)) => name(drv),
                None => return error.into(),
            }
        }
        _ => return error.into(),
    };
    let package = name(&closure.drv_path);
    Report::from(error).wrap_err(format!(
        "{package} needs the Git source {source}, which no cache has and mise could not get. \
         mise asks only public HTTPS servers for it, without a login. Check that the repository \
         and the commit are still there and public. If the server has a problem, try again later"
    ))
}

/// The name of the derivation that gets the repository at `url`, which has no secrets.
fn source_of(closure: &FlakeClosure, url: &str) -> Option<String> {
    let (drv, _) = closure.derivations.iter().find(|(_, drv)| {
        let urls = [&drv.json["structuredAttrs"]["url"], &drv.json["env"]["url"]];
        urls.iter().any(|of| {
            let of = of.as_str().map(|of| of.trim_end_matches('/'));
            of.is_some_and(|of| jdix_core::redact::url(of) == url)
        })
    })?;
    Some(name(drv))
}

/// `zig-clap-b7e3348` for `/nix/store/<hash>-zig-clap-b7e3348.drv`.
fn name(drv: &str) -> String {
    let file = drv.rsplit('/').next().unwrap_or(drv);
    let name = file.split_once('-').map_or(file, |(_, name)| name);
    shown(name.strip_suffix(".drv").unwrap_or(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use jdix_nix_build::{Installable, LocalFlake};
    use jdx_err::Result;
    use std::io;

    fn closure() -> Result<FlakeClosure> {
        let project = tempfile::tempdir()?;
        std::fs::write(
            project.path().join("flake.nix"),
            r#"{ outputs = _: {
              packages.x86_64-linux.default = let
                source = derivation {
                  name = "zig-clap-b7e3348"; system = "x86_64-linux"; builder = "/none";
                  url = "https://user:hunter2@git.example/zig-clap.git";
                  outputHashMode = "recursive";
                  outputHash = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
                };
              in derivation {
                name = "omp-1.0"; system = "x86_64-linux"; builder = "/none"; inherit source;
              };
            }; }"#,
        )?;
        let root = LocalFlake::snapshot(&project.path().canonicalize()?, |_| true)?;
        let cache = super::super::cache::Cache::new(project.path().join("inputs"))?;
        let inputs = super::super::inputs::fetch(&root, &cache, true)?;
        let package = Installable::Package("default");
        let resolved = root.resolve_installable(&inputs, "x86_64-linux", package)?;
        Ok(resolved.closure)
    }

    #[test]
    fn a_git_failure_names_the_package_and_the_source() -> Result<()> {
        let closure = closure()?;
        let fetch = |url: &str| BuildError::Fetch {
            url: jdix_core::redact::url(url),
            source: io::Error::other("404 Not Found"),
        };
        let drv = "00000000000000000000000000000000-zig-clap-b7e3348.drv";
        let refused = "git server error: upload-pack: not our ref";
        let no_v2 = "git server does not support protocol version 2";
        for (error, source) in [
            (
                fetch("https://user:hunter2@git.example/zig-clap.git/git-upload-pack"),
                "zig-clap-b7e3348",
            ),
            (
                fetch("https://git.example/sub/info/refs?service=git-upload-pack"),
                "https://git.example/sub",
            ),
            (
                BuildError::Fixed {
                    drv: drv.into(),
                    reason: refused.into(),
                },
                "zig-clap-b7e3348",
            ),
            (
                BuildError::Unsupported(format!("fixed-output derivation {drv}: {no_v2}")),
                "zig-clap-b7e3348",
            ),
        ] {
            let cause = error.to_string();
            let text = format!("{:#}", explain(error, &closure));
            let start = format!("omp-1.0 needs the Git source {source}, ");
            assert!(text.starts_with(&start), "{text}");
            assert!(text.contains("still there and public"), "{text}");
            assert!(text.contains(&cause), "{text}");
            assert!(!text.contains("hunter2"), "{text}");
        }
        // Everything else stays as it is.
        let mismatch: fn() -> BuildError = || BuildError::Fixed {
            drv: "source.drv".into(),
            reason: "hash mismatch".into(),
        };
        for error in [mismatch, fetch_archive] {
            let text = error().to_string();
            assert_eq!(explain(error(), &closure).to_string(), text);
        }
        Ok(())
    }

    fn fetch_archive() -> BuildError {
        BuildError::Fetch {
            url: "https://git.example/a.tar.gz".into(),
            source: io::Error::other("404 Not Found"),
        }
    }
}
