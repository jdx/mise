//! Build one package of nixpkgs for a `nix:` tool, with a flake that mise writes. Everything
//! after that is what `mise nix build` does with a flake of the user.
use super::super::super::{admission::admit, nixpkgs::Source, status};
use super::super::{Evaluation, cache::Cache, dirs, ensure_enabled, project::Project};
use super::super::{Target, evaluate_project, generation, runtime};
use super::{Local, go, realize_held};
use crate::backend::nix_backend::roots::{self, NixRoot};
use crate::ui::progress_report::SingleReport;
use jdix_lib::nix::nixpkgs::Record;
use jdix_nix_build::{ClosureProfile, GoSettings, SourceCache};
use jdx_err::{Result, ensure};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// A package that evaluating `source` selected.
pub(in crate::backend::nix_backend) struct Package {
    pub(in crate::backend::nix_backend) source: Source,
    pub(in crate::backend::nix_backend) record: Record,
    /// The names of the unfree packages that it needs, itself included.
    pub(in crate::backend::nix_backend) unfree: Vec<String>,
}

/// The result of [super::build].
pub(in crate::backend::nix_backend) struct Built {
    pub(in crate::backend::nix_backend) path: PathBuf,
    cleanup: Option<PathBuf>,
    held: fs::File,
    inputs: PathBuf,
}

impl Built {
    /// The tool has a link to the build, or can't have one. Clean up what only the build needed.
    pub(in crate::backend::nix_backend) fn finish(self) {
        if let Err(err) = generation::mark_spent(&self.inputs) {
            debug!("keeping the inputs of {}: {err:#}", self.path.display());
        }
        // Cleanup needs the root to itself.
        drop(self.held);
        if let Some(root) = self.cleanup {
            super::clean_builds(&root);
        }
    }
}

/// Build as [super::build] does.
pub(in crate::backend::nix_backend) async fn build(
    package: Package,
    go_env: BTreeMap<String, String>,
    row: Arc<dyn SingleReport>,
) -> Result<Built> {
    ensure_enabled()?;
    ensure!(
        super::local_builds_enabled(false),
        super::no_local_builds_reason()
    );
    tokio::task::spawn_blocking(move || status::shown_in(row, || build_blocking(&package, &go_env)))
        .await?
}

fn build_blocking(package: &Package, go_env: &BTreeMap<String, String>) -> Result<Built> {
    let record = &package.record;
    // The environment of mise.toml first, as when mise runs Go.
    let go = go::Approvals::for_tool(GoSettings::from_vars(|name| {
        let set = go_env.get(name).map(OsString::from);
        set.or_else(|| std::env::var_os(name))
    })?);
    let project = write_flake(package)?;
    let permit = admit();
    evaluate_project(
        (&project, ""),
        Target::Package,
        evaluation(),
        |_| Ok(()),
        |selection, _, project, flake, (fetched, cache), ()| {
            // The build does not count as an evaluation.
            drop(permit);
            let resolved = selection.resolved();
            let closure = &resolved.closure;
            // The lockfile has what the first evaluation selected.
            ensure!(
                closure.drv_path == record.drv_path
                    && closure.outputs().get(&record.output) == Some(&record.store_path),
                "nixpkgs selects {} for the build, and {} for the tool",
                closure.drv_path,
                record.drv_path
            );
            let root = NixRoot::for_project(&project.root)?;
            let local = Local {
                snapshot: flake,
                project: &project.root,
                flake_dir: project.flake_bytes(),
                data: &dirs::DATA,
                go: Some(&go),
                trees: None,
                fetched,
                cache,
            };
            let inputs = local.generations(root.path(), (resolved, &record.output))?;
            let (path, cleanup, held) =
                realize_held((resolved, &record.output), root.path(), Some(local))?;
            Ok(Built {
                path,
                cleanup,
                held,
                inputs,
            })
        },
    )
}

fn evaluation() -> Evaluation {
    Evaluation {
        // Nobody was asked to trust it.
        profile: ClosureProfile::Standard,
        trusted: false,
        build_import: Vec::new(),
        local_builds: true,
        sandboxed: false,
        grants: None,
    }
}

/// The flake of one package, in a folder of its own that stays: finished builds are recorded
/// for it.
fn write_flake(package: &Package) -> Result<Project> {
    let record = &package.record;
    let text = flake_text(record, &package.unfree)?;
    let input = package.source.flake_input()?;
    let mut key = Sha256::new();
    for part in [&text, &input.lock] {
        key.update((part.len() as u64).to_le_bytes());
        key.update(part);
    }
    roots::prepare_data()?;
    let parent = dirs::DATA.canonicalize()?.join(generation::TOOLS);
    runtime::private_dir(&parent)?;
    let dir = parent.join(hex::encode(key.finalize()));
    runtime::private_dir(&dir)?;
    // The same every time, so nobody ever reads another content.
    for (name, text) in [("flake.nix", &text), ("flake.lock", &input.lock)] {
        write(&parent, &dir.join(name), text)?;
    }
    if let Some((hash, archive)) = &input.archive {
        // Checked against the hash when it is read.
        Cache::new(dirs::CACHE.join("nix-inputs"))?.store(hash, archive)?;
    }
    Project::own(&dir)
}

fn write(parent: &Path, path: &Path, text: &str) -> Result<()> {
    use std::io::Write;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(text.as_bytes())?;
    file.persist(path)?;
    Ok(())
}

/// Import nixpkgs exactly as the selection of the tool does.
fn flake_text(record: &Record, unfree: &[String]) -> Result<String> {
    // The selection has checked them all. They go into a string here, so check again.
    let plain = |text: &str| {
        !text.is_empty()
            && text
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_+-'.".contains(&b))
    };
    ensure!(
        plain(&record.system) && plain(&record.attr) && unfree.iter().all(|name| plain(name)),
        "invalid nixpkgs attribute"
    );
    // Without one, the text stays as earlier versions wrote it: finished builds belong to it.
    let config = if unfree.is_empty() {
        "{ }".to_owned()
    } else {
        format!(
            "{{ allowUnfreePredicate = pkg: builtins.elem \
             (pkg.pname or (builtins.parseDrvName pkg.name).name) [ \"{}\" ]; }}",
            unfree.join("\" \"")
        )
    };
    Ok(format!(
        r#"# Written by mise to build nix:{attr}.
{{
  inputs.nixpkgs = {{ url = "github:NixOS/nixpkgs"; flake = false; }};
  outputs = {{ nixpkgs, ... }}: {{
    packages.{system}.default =
      (import nixpkgs {{ system = "{system}"; config = {config}; overlays = [ ]; }})."{path}";
  }};
}}
"#,
        attr = record.attr,
        system = record.system,
        path = record.attr.replace('.', "\".\""),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(attr: &str) -> Record {
        Record {
            source_nar_hash: String::new(),
            system: "x86_64-linux".into(),
            attr: attr.into(),
            output: "out".into(),
            version: "1".into(),
            drv_path: String::new(),
            store_path: String::new(),
        }
    }

    /// Nobody trusts the code of nixpkgs, so it may not even name a pinned file to download.
    #[test]
    fn a_tool_uses_no_output_during_evaluation() {
        let refusal = evaluation().refusal();
        assert!(refusal.unwrap().contains("for a `nix:` tool"));
    }

    #[test]
    fn the_flake_selects_only_a_plain_attribute() {
        let text = flake_text(&record("python3Packages.pip"), &[]).unwrap();
        assert!(
            text.contains(r#"config = { }; overlays = [ ]; })."python3Packages"."pip";"#),
            "{text}"
        );
        for attr in ["", "a\"b", "a${b}", "a b", "a\nb", "a\\b"] {
            assert!(flake_text(&record(attr), &[]).is_err(), "{attr:?}");
            let unfree = ["a".into(), attr.into()];
            assert!(flake_text(&record("a"), &unfree).is_err(), "{attr:?}");
        }
    }

    #[test]
    fn the_flake_allows_only_the_named_unfree_packages() {
        let text = flake_text(&record("a"), &["a".into(), "b-c".into()]).unwrap();
        assert!(
            text.contains(r#".name) [ "a" "b-c" ]; }; overlays"#),
            "{text}"
        );
        assert!(!text.contains("allowUnfree ="), "{text}");
    }
}
