//! Check the resolved graph without compiling dependencies or running build scripts.
use super::{DepsCommand, ProjectLock, probe};
use jdx_err::{Result, WrapErr, bail};
use semver::Version;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Deserialize)]
struct Metadata {
    packages: Vec<ResolvedPackage>,
    resolve: Resolve,
}

#[derive(Deserialize)]
struct Resolve {
    nodes: Vec<Node>,
}

#[derive(Deserialize)]
struct Node {
    id: String,
}

#[derive(Deserialize)]
struct ResolvedPackage {
    id: String,
    #[serde(flatten)]
    package: Package,
}

#[derive(Deserialize)]
struct Graph {
    #[serde(rename = "package")]
    packages: Vec<Package>,
}

#[derive(Deserialize)]
struct Package {
    name: String,
    version: String,
    source: Option<String>,
    rust_version: Option<String>,
}

impl Package {
    fn identity(&self) -> (&str, &str, Option<&str>, Option<&str>) {
        let source = self.source.as_deref();
        // Lockfile v4 encodes Git refs differently from metadata. The
        // repository and resolved commit identify the code in either form.
        if let Some(git) = source.filter(|s| s.starts_with("git+"))
            && let Some((url, commit)) = git.rsplit_once('#')
            && !commit.is_empty()
        {
            let repo = url.split_once('?').map_or(url, |(repo, _)| repo);
            return (&self.name, &self.version, Some(repo), Some(commit));
        }
        (&self.name, &self.version, source, None)
    }
}

fn version(value: &str) -> Result<Version> {
    let full = format!(
        "{value}{}",
        ".0".repeat(2usize.saturating_sub(value.matches('.').count()))
    );
    Ok(Version::parse(&full)?)
}

fn check(before: &Graph, after: &Metadata, supported: &str) -> Result<()> {
    let old: BTreeSet<_> = before.packages.iter().map(Package::identity).collect();
    let limit = version(supported)?;
    let mut incompatible = Vec::new();
    // Cargo filters the resolve graph for the host. Its package list may
    // still describe dependencies exclusive to another target.
    let active: BTreeSet<_> = after.resolve.nodes.iter().map(|node| &node.id).collect();
    for ResolvedPackage { id, package } in &after.packages {
        if !active.contains(id) {
            continue;
        }
        if package.source.is_some()
            && !old.contains(&package.identity())
            && let Some(required) = &package.rust_version
            && version(required)? > limit
        {
            incompatible.push(format!(
                "{}@{} requires Rust {required}",
                package.name, package.version
            ));
        }
    }
    if !incompatible.is_empty() {
        bail!(
            "Cargo update is incompatible with Rust {supported}: {}. Upgrade Rust or constrain the dependency versions before opening a pull request",
            incompatible.join(", ")
        );
    }
    Ok(())
}

pub(super) fn verify(
    lock: &ProjectLock,
    cmd: &DepsCommand,
    env: &BTreeMap<String, String>,
    remove: &BTreeSet<String>,
    before: &str,
) -> Result<()> {
    let dir = lock.manifest.parent().expect("absolute manifest path");
    let current = std::fs::read_to_string(&lock.lockfile)?;
    if before == current {
        return Ok(());
    }
    let old: Graph = toml::from_str(before)?;
    let new: Graph = toml::from_str(&current)?;
    let identities: BTreeSet<_> = old.packages.iter().map(Package::identity).collect();
    if !new
        .packages
        .iter()
        .any(|p| p.source.is_some() && !identities.contains(&p.identity()))
    {
        return Ok(());
    }
    let output = probe(cmd, env, remove, dir, &["--version", "--verbose"])?;
    let info = String::from_utf8_lossy(&output.stdout);
    let field = |key: &str| info.lines().find_map(|line| line.strip_prefix(key));
    let Some(host) = field("host: ") else {
        // A custom Cargo wrapper may not report its host.
        warn!("cannot check Rust compatibility: cargo did not report its host");
        return Ok(());
    };
    let declared = crate::cli::upgrade_groups::condition::rust_version(dir)?;
    let Some(supported) = declared
        .as_deref()
        .or_else(|| field("release: ").and_then(|r| r.split('-').next()))
    else {
        warn!("cannot check Rust compatibility: no rust-version or Cargo release");
        return Ok(());
    };
    let output = probe(
        cmd,
        env,
        remove,
        dir,
        &[
            "metadata",
            "--locked",
            "--format-version",
            "1",
            "--filter-platform",
            host,
        ],
    )?;
    if !output.status.success() {
        bail!(
            "checking Rust compatibility with cargo metadata failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let graph = serde_json::from_slice(&output.stdout).wrap_err("reading cargo metadata")?;
    check(&old, &graph, supported)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn git_identity_uses_the_locked_commit_across_ref_encodings() {
        let package = |source: &str| Package {
            name: "lib".into(),
            version: "1".into(),
            source: Some(source.into()),
            rust_version: None,
        };
        let locked = package("git+https://example.org/lib?branch=a%2Fb#123");
        assert_eq!(
            locked.identity(),
            package("git+https://example.org/lib?branch=a/b#123").identity()
        );
        assert_ne!(
            locked.identity(),
            package("git+https://example.org/lib?branch=a/b#456").identity()
        );
    }

    #[test]
    fn checks_new_dependencies_and_leaves_existing_requirements_alone() {
        let before: Graph =
            toml::from_str("[[package]]\nname='old'\nversion='1'\nsource='registry'").unwrap();
        let after: Metadata = serde_json::from_str(
            r#"{"resolve":{"nodes":[{"id":"old"},{"id":"local"},{"id":"new"},{"id":"child"}]},"packages":[
          {"id":"other","name":"windows-only","version":"1","source":"registry","rust_version":"1.99"},
          {"id":"old","name":"old","version":"1","source":"registry","rust_version":"1.99"},
          {"id":"local","name":"local","version":"1","rust_version":"1.99"},
          {"id":"new","name":"new","version":"2","source":"registry","rust_version":"1.97"},
          {"id":"child","name":"child","version":"1","source":"registry","rust_version":"1.96.1"}
        ]}"#,
        )
        .unwrap();
        check(&before, &after, "1.97.0").unwrap();
        let error = check(&before, &after, "1.94").unwrap_err().to_string();
        assert!(error.contains("new@2 requires Rust 1.97"));
        assert!(error.contains("child@1 requires Rust 1.96.1"));
        assert!(!error.contains("1.99"));
    }
}
