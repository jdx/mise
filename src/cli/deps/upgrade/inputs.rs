//! Local inputs a package manager can read while updating a project lockfile.
//! A Cargo workspace and its members may be siblings inside the same repository.
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use eyre::{Result, WrapErr, bail};
use toml::Value;

use super::ProjectLock;

impl ProjectLock {
    pub(in crate::cli) fn manifests(&self, repo: &Path) -> Result<Vec<PathBuf>> {
        let root = dunce::canonicalize(self.manifest.parent().expect("absolute manifest path"))?;
        let root = root.as_path();
        let mut files = vec![self.manifest.clone()];
        match self.command.program.as_str() {
            "cargo" => {
                for dir in root.ancestors().take_while(|d| d.starts_with(repo)) {
                    if let Some(path) = cargo_config(&dir.join(".cargo")) {
                        files.push(path);
                    }
                }
                local_manifests(&mut files, repo, cargo_paths)?;
            }
            "uv" => {
                files.extend(crate::task::workspace::uv::try_member_manifests(root)?);
                local_manifests(&mut files, repo, uv_paths)?;
                let config = root.join("uv.toml");
                if config.is_file() {
                    files.push(config);
                }
            }
            "aube" => {
                for name in ["aube-workspace.yaml", "pnpm-workspace.yaml"] {
                    let path = root.join(name);
                    if path.is_file() {
                        files.push(path);
                    }
                }
                let members = aube::embed::discover_workspace_packages(
                    root,
                    aube::embed::WorkspaceDiscoveryOptions::confined_to_root(),
                )
                .map_err(|err| eyre::eyre!("discovering aube workspace members: {err}"))?;
                files.extend(members.into_iter().map(|dir| dir.join("package.json")));
            }
            _ => unreachable!("only built-in package managers are discovered"),
        }
        Ok(files)
    }
}

fn read(path: &Path) -> Result<toml::Table> {
    // Never echo the contents of a config file, which can include credentials.
    std::fs::read_to_string(path)
        .wrap_err_with(|| format!("reading {}", path.display()))?
        .parse()
        .map_err(|_| eyre::eyre!("failed to parse {}", path.display()))
}

fn cargo_config(dir: &Path) -> Option<PathBuf> {
    ["config", "config.toml"]
        .map(|name| dir.join(name))
        .into_iter()
        .find(|file| file.is_file())
}

/// Cargo also reads ancestor and user config files outside the checkout.
/// Reject local resolution overrides that would not accompany the commit.
pub(super) fn check_cargo_config(root: &Path, repo: &Path, home: &Path) -> Result<()> {
    let dirs = root
        .ancestors()
        .map(|dir| dir.join(".cargo"))
        .chain([home.to_owned()]);
    for path in dirs.filter_map(|dir| cargo_config(&dir)) {
        if dunce::canonicalize(&path)?.starts_with(repo) {
            continue;
        }
        let config = read(&path)?;
        if ["patch", "paths", "source", "include"]
            .iter()
            .any(|key| config.contains_key(*key))
        {
            bail!(
                "Cargo resolution override outside the repository: {}",
                path.display()
            );
        }
    }
    Ok(())
}

fn local_manifests(
    files: &mut Vec<PathBuf>,
    repo: &Path,
    visit: fn(&toml::Table, &Path, &mut Vec<PathBuf>) -> Result<()>,
) -> Result<()> {
    let mut seen = BTreeSet::new();
    let mut index = 0;
    while index < files.len() {
        let path = &files[index];
        index += 1;
        let resolved =
            dunce::canonicalize(path).wrap_err_with(|| format!("checking {}", path.display()))?;
        if path.is_symlink() || !resolved.starts_with(repo) {
            bail!(
                "expected a regular project file inside the repository: {}",
                path.display()
            );
        }
        if !matches!(
            resolved.file_name().and_then(|f| f.to_str()),
            Some("Cargo.toml" | "pyproject.toml" | "config" | "config.toml")
        ) || !seen.insert(resolved.clone())
        {
            continue;
        }
        visit(
            &read(&resolved)?,
            resolved.parent().expect("absolute path"),
            files,
        )?;
    }
    Ok(())
}

fn values(value: Option<&Value>) -> impl Iterator<Item = &Value> {
    value
        .and_then(Value::as_table)
        .into_iter()
        .flat_map(|table| table.values())
}

fn cargo_paths(doc: &toml::Table, dir: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    let workspace = doc.get("workspace").and_then(Value::as_table);
    if let Some(ws) = workspace {
        let patterns = |key: &str| {
            ws.get(key)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
        };
        let excludes = patterns("exclude")
            .map(glob::Pattern::new)
            .collect::<Result<Vec<_>, _>>()?;
        for member in patterns("members") {
            let pattern = format!(
                "{}/{}",
                glob::Pattern::escape(&dir.to_string_lossy()),
                member
            );
            for member in glob::glob_with(
                &pattern,
                glob::MatchOptions {
                    require_literal_separator: true,
                    ..Default::default()
                },
            )? {
                let member = member?;
                let relative = member.strip_prefix(dir)?;
                if !excludes.iter().any(|p| p.matches_path(relative))
                    && member.join("Cargo.toml").is_file()
                {
                    files.push(member.join("Cargo.toml"));
                }
            }
        }
    }
    let tables = std::iter::once(doc)
        .chain(workspace)
        .chain(values(doc.get("target")).filter_map(Value::as_table));
    let deps = tables
        .flat_map(|t| {
            ["dependencies", "build-dependencies", "dev-dependencies"]
                .into_iter()
                .flat_map(|key| values(t.get(key)))
        })
        .chain(values(doc.get("patch")).flat_map(|v| values(Some(v))))
        .chain(values(doc.get("replace")));
    for dep in deps {
        if let Some(path) = dep.get("path").and_then(Value::as_str) {
            let base = if dir.ends_with(".cargo") {
                dir.parent().unwrap_or(dir)
            } else {
                dir
            };
            files.push(base.join(path).join("Cargo.toml"));
        }
    }
    Ok(())
}

fn uv_paths(doc: &toml::Table, dir: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    let sources = doc
        .get("tool")
        .and_then(|v| v.get("uv"))
        .and_then(|v| v.get("sources"));
    for value in values(sources) {
        let entries = value
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_else(|| std::slice::from_ref(value));
        for source in entries {
            if let Some(path) = source.get("path").and_then(Value::as_str) {
                let path = dir.join(path);
                if path.is_file() {
                    files.push(path);
                } else if path.join("pyproject.toml").is_file() {
                    files.push(path.join("pyproject.toml"));
                }
            }
        }
    }
    Ok(())
}
