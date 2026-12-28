//! Programs that start a sandbox of their own, as nixpkgs' `buildFHSEnv` makes
//! them, in the sandbox of `mise nix dev`.
//!
//! None of them starts there: their Bubblewrap needs a `/tmp`, which that
//! sandbox lacks. Ubuntu's AppArmor rules also take the capabilities from
//! everything that `/usr/bin/bwrap` starts, so that no other Bubblewrap can
//! make its namespaces.
use std::path::Path;

/// What to say after `program` failed, if a package of the shell has such a
/// program. `inputs` are the shell's store objects. Another one can come first
/// on PATH, also through a hook, so this only says what to do if it was that.
pub(super) fn explain<'a>(
    program: &str,
    inputs: impl IntoIterator<Item = &'a Path>,
) -> Option<String> {
    is_fhs_program(program, inputs).then(|| {
        format!(
            "if this was the shell's {program} made with buildFHSEnv: it starts a sandbox of its \
             own, which does not work inside the sandbox of `mise nix dev`. Run it with `mise \
             exec --flake` instead"
        )
    })
}

/// Whether `program` is one that `buildFHSEnv` made: a link to its start
/// script, which is a package of its own.
fn is_fhs_program<'a>(program: &str, inputs: impl IntoIterator<Item = &'a Path>) -> bool {
    !program.contains('/')
        && inputs.into_iter().any(|input| {
            let link = input.join("bin").join(program).read_link();
            link.is_ok_and(|script| script.as_os_str().as_encoded_bytes().ends_with(b"-bwrap"))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    #[test]
    fn a_program_of_build_fhs_env_is_explained() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = |object: &str| {
            let object = tmp.path().join(object);
            fs::create_dir_all(object.join("bin")).unwrap();
            object
        };
        let (demo, other) = (bin("demo"), bin("other"));
        symlink("/nix/store/0-demo-bwrap", demo.join("bin/demo")).unwrap();
        symlink("/nix/store/0-other/bin/other", other.join("bin/other")).unwrap();
        fs::write(other.join("bin/file-bwrap"), "").unwrap();
        let explain = |program| explain(program, [&*other, &*demo]);
        let said = explain("demo").unwrap();
        assert!(said.starts_with("if this was the shell's demo"), "{said}");
        assert!(said.contains("`mise exec --flake`"), "{said}");
        for program in ["other", "file-bwrap", "missing", "./demo", "/bin/demo"] {
            assert_eq!(explain(program), None, "{program}");
        }
    }
}
