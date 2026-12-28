//! Programs that start a sandbox of their own, as nixpkgs' `buildFHSEnv` makes
//! them, in the sandbox of `mise nix dev`.
//!
//! None of them starts there: their Bubblewrap needs a `/tmp`, which that
//! sandbox lacks. Ubuntu's AppArmor rules also take the capabilities from
//! everything that `/usr/bin/bwrap` starts, so that no other Bubblewrap can
//! make its namespaces.
use jdix_nix_build::DevShellPlan;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// What to say after `program` failed in the shell of `plan`, if it is such a
/// program. This runs the shell's setup again, but only where one of its
/// packages has such a program, to see which one the shell finds.
pub(super) fn explain(program: &str, plan: &DevShellPlan) -> Option<String> {
    let inputs = Inputs(
        plan.inputs()
            .map(|object| (object.store_path.as_str(), object.path.as_path()))
            .collect(),
    );
    if !inputs.have_fhs_program(program) {
        return None;
    }
    let env = plan
        .capture_env()
        .inspect_err(|err| debug!("cannot tell which {program} the shell runs: {err}"))
        .ok()?;
    let path = env.variables.get("PATH")?;
    inputs.runs_fhs_program(program, path).then(|| {
        format!(
            "{program} starts a sandbox of its own (buildFHSEnv), which does not work inside the \
             sandbox of `mise nix dev`. Run it with `mise exec --flake` instead"
        )
    })
}

/// The shell's store objects: where the host has each store path.
struct Inputs<'a>(BTreeMap<&'a str, &'a Path>);

impl Inputs<'_> {
    /// Whether a package has a `program` that `buildFHSEnv` made.
    fn have_fhs_program(&self, program: &str) -> bool {
        !program.contains('/')
            && self.0.values().any(|input| {
                let link = input.join("bin").join(program).read_link();
                link.is_ok_and(|target| is_fhs_start(&target))
            })
    }

    /// Whether `program` is such a one where `path` has it first.
    fn runs_fhs_program(&self, program: &str, path: &str) -> bool {
        path.split(':')
            .filter_map(|dir| {
                let program = self.follow(PathBuf::from(dir))?.join(program);
                let meta = self.host(&program)?.symlink_metadata().ok()?;
                (!meta.is_dir()).then_some(program)
            })
            .next()
            .and_then(|program| self.follow(program))
            .is_some_and(|program| is_fhs_start(&program))
    }

    /// Where the host has `path`, a store path or something in it.
    fn host(&self, path: &Path) -> Option<PathBuf> {
        let rest = path.strip_prefix("/nix/store").ok()?;
        let mut parts = rest.components();
        let object = Path::new("/nix/store").join(parts.next()?);
        Some(self.0.get(object.to_str()?)?.join(parts.as_path()))
    }

    /// `path`, or what it leads to if it is a link. The host has no
    /// `/nix/store` to follow it in.
    fn follow(&self, mut path: PathBuf) -> Option<PathBuf> {
        for _ in 0..16 {
            let Ok(target) = self.host(&path)?.read_link() else {
                return Some(path);
            };
            path = path.parent()?.join(target);
        }
        None
    }
}

/// `buildFHSEnv` links a program to its start script, which is a package of
/// its own.
fn is_fhs_start(path: &Path) -> bool {
    path.parent() == Some(Path::new("/nix/store"))
        && path.as_os_str().as_encoded_bytes().ends_with(b"-bwrap")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    #[test]
    fn only_the_first_match_on_path_is_explained() {
        let tmp = tempfile::tempdir().unwrap();
        let names = ["demo", "other", "plain", "joined", "demo-bwrap"];
        let paths = names.map(|name| (format!("/nix/store/0-{name}"), tmp.path().join(name)));
        for (_, path) in &paths[..3] {
            fs::create_dir_all(path.join("bin")).unwrap();
        }
        let [demo, other, plain, joined, start] = paths.each_ref().map(|(_, path)| path);
        symlink("/nix/store/0-demo-bwrap", demo.join("bin/demo")).unwrap();
        symlink("/nix/store/0-plain/bin/other", other.join("bin/other")).unwrap();
        fs::write(other.join("bin/file-bwrap"), "").unwrap();
        fs::write(plain.join("bin/demo"), "").unwrap();
        // As an environment of a single package has it.
        fs::create_dir(joined).unwrap();
        symlink("/nix/store/0-demo/bin", joined.join("bin")).unwrap();
        fs::write(start, "").unwrap();
        let inputs = paths
            .iter()
            .map(|(name, path)| (name.as_str(), path.as_path()));
        let inputs = Inputs(inputs.collect());

        assert!(inputs.have_fhs_program("demo"));
        for program in ["other", "file-bwrap", "missing", "./demo", "/bin/demo"] {
            assert!(!inputs.have_fhs_program(program), "{program}");
        }
        let runs = |dirs: &[&str]| {
            let dirs = dirs.iter().map(|name| format!("/nix/store/0-{name}/bin"));
            let path = dirs.collect::<Vec<_>>().join(":");
            inputs.runs_fhs_program("demo", &path)
        };
        assert!(runs(&["other", "demo", "plain"]));
        assert!(runs(&["missing", "joined"]));
        // An ordinary program of the same name comes first.
        assert!(!runs(&["plain", "demo"]));
        assert!(!runs(&["other"]));
        assert!(!inputs.runs_fhs_program("demo", "/path-not-set"));
    }
}
