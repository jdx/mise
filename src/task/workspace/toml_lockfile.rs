//! Attributes changes to TOML lockfiles that list one `[[package]]` table per
//! resolved package (`Cargo.lock` and `uv.lock`) to the workspace projects
//! whose dependency closure contains a changed package.

use std::collections::{BTreeMap, BTreeSet};

use jdx_err::Result;

use super::{ProjectId, WorkspaceProjectGraph};

/// The packages of one parsed lockfile.
#[derive(Debug)]
pub(super) struct LockedPackages {
    /// Everything outside the package list. A change here cannot be attributed.
    other: toml::Table,
    /// Package entries keyed by an identity unique within the lockfile.
    packages: BTreeMap<String, LockedPackage>,
}

#[derive(Debug)]
struct LockedPackage {
    name: String,
    /// Whether the package is built from the workspace rather than a registry,
    /// git repository, or URL.
    local: bool,
    entry: toml::Value,
    dependencies: BTreeSet<String>,
}

/// One `[[package]]` table before its dependencies are resolved to keys.
pub(super) struct PackageEntry {
    pub key: String,
    pub name: String,
    pub local: bool,
    pub entry: toml::Value,
    pub dependencies: Vec<DependencyRef>,
}

/// A dependency reference that may omit the version or source when the name
/// alone is unambiguous within the lockfile.
pub(super) struct DependencyRef {
    pub name: String,
    pub version: Option<String>,
    pub source: Option<toml::Value>,
}

impl LockedPackages {
    /// Resolves each package's dependency references to package keys. Returns
    /// `None` when two packages share a key or a reference matches no package.
    pub(super) fn new(other: toml::Table, entries: Vec<PackageEntry>) -> Option<Self> {
        let mut by_name = BTreeMap::<&str, Vec<&PackageEntry>>::new();
        for entry in &entries {
            by_name.entry(&entry.name).or_default().push(entry);
        }
        let mut resolved = Vec::with_capacity(entries.len());
        for entry in &entries {
            let mut dependencies = BTreeSet::new();
            for dependency in &entry.dependencies {
                let matches = by_name
                    .get(dependency.name.as_str())?
                    .iter()
                    .filter(|candidate| {
                        dependency.version.as_deref().is_none_or(|wanted| {
                            candidate.entry.get("version").and_then(toml::Value::as_str)
                                == Some(wanted)
                        }) && dependency
                            .source
                            .as_ref()
                            .is_none_or(|wanted| candidate.entry.get("source") == Some(wanted))
                    })
                    .map(|candidate| candidate.key.clone())
                    .collect::<Vec<_>>();
                if matches.is_empty() {
                    return None;
                }
                // An ambiguous reference counts every candidate, which can only
                // select more projects.
                dependencies.extend(matches);
            }
            resolved.push(dependencies);
        }
        let mut packages = BTreeMap::new();
        for (entry, dependencies) in entries.into_iter().zip(resolved) {
            let package = LockedPackage {
                name: entry.name,
                local: entry.local,
                entry: entry.entry,
                dependencies,
            };
            if packages.insert(entry.key, package).is_some() {
                return None;
            }
        }
        Some(Self { other, packages })
    }

    /// Local packages that are projects of `provider`, by project ID. Returns
    /// `None` when two local packages map to the same project.
    fn members(
        &self,
        provider: &str,
        graph: &WorkspaceProjectGraph,
    ) -> Option<BTreeMap<ProjectId, String>> {
        let mut members = BTreeMap::new();
        for (key, package) in &self.packages {
            if !package.local {
                continue;
            }
            let Ok(id) = ProjectId::new(provider, &package.name) else {
                continue;
            };
            if graph.get(&id).is_some() && members.insert(id, key.clone()).is_some() {
                return None;
            }
        }
        Some(members)
    }

    /// The member's own entry plus every package it reaches, including other
    /// members. The project graph can miss a link the lockfile has (a path
    /// dependency redirected through `[patch]`, for example), so a dependent is
    /// selected from the lockfile rather than left to the graph.
    fn closure(&self, member: &str) -> BTreeSet<String> {
        let mut reachable = BTreeSet::new();
        let mut pending = vec![member.to_string()];
        while let Some(key) = pending.pop() {
            if !reachable.insert(key.clone()) {
                continue;
            }
            if let Some(package) = self.packages.get(&key) {
                pending.extend(package.dependencies.iter().cloned());
            }
        }
        reachable
    }
}

impl LockedPackages {
    /// What the environment of the local package `name` is locked from: its
    /// closure, plus the packages no local package reaches, which are locked
    /// for the whole workspace (see [`affected_projects`]), plus the packages the
    /// root's own requirements and dependency groups name, plus everything
    /// outside the package list except the workspace's member list. `None`
    /// when `name` is not exactly one local package.
    pub(super) fn local_view(&self, name: &str) -> Option<toml::Table> {
        let mut locals = self
            .packages
            .iter()
            .filter(|(_, package)| package.local && package.name == name);
        let (key, _) = locals.next()?;
        if locals.next().is_some() {
            return None;
        }
        let mut keys = self.closure(key);
        let mut reached = BTreeSet::new();
        for (key, package) in &self.packages {
            if package.local {
                reached.extend(self.closure(key));
            }
        }
        for key in self.packages.keys().filter(|key| !reached.contains(*key)) {
            keys.extend(self.closure(key));
        }
        // The workspace root's own requirements and dependency groups are installed into the
        // environment every member shares, whether or not a member also requires the package.
        let mut shared = Vec::new();
        if let Some(manifest) = self.other.get("manifest").and_then(toml::Value::as_table) {
            shared.extend(manifest.get("requirements").and_then(toml::Value::as_array));
            for group in manifest
                .get("dependency-groups")
                .and_then(toml::Value::as_table)
                .into_iter()
                .flat_map(toml::map::Map::values)
            {
                shared.extend(group.as_array());
            }
        }
        // A root with `[project]` has a package entry instead, and uv records its dependency
        // groups there. They go into the same shared environment, so the view keeps the groups
        // themselves too: an edit to a marker or specifier can leave every locked package as it was.
        let mut root_groups = Vec::new();
        for root in self.packages.values().filter(|package| {
            package.local
                && package
                    .entry
                    .get("source")
                    .and_then(toml::Value::as_table)
                    .is_some_and(|source| {
                        ["editable", "virtual", "directory"].iter().any(|kind| {
                            source.get(*kind).and_then(toml::Value::as_str) == Some(".")
                        })
                    })
        }) {
            // uv records each group's resolved requirements, markers included, under
            // `dev-dependencies` and the specifiers as written under `metadata.requires-dev`.
            let requested = root
                .entry
                .get("metadata")
                .and_then(|metadata| metadata.get("requires-dev"));
            let Some(groups) = root
                .entry
                .get("dev-dependencies")
                .and_then(toml::Value::as_table)
            else {
                root_groups.extend(requested.cloned());
                continue;
            };
            root_groups.push(toml::Value::Table(groups.clone()));
            root_groups.extend(requested.cloned());
            for group in groups.values() {
                shared.extend(group.as_array());
            }
        }
        for requirement in shared.into_iter().flatten() {
            let Some(name) = requirement.get("name").and_then(toml::Value::as_str) else {
                continue;
            };
            for key in self
                .packages
                .iter()
                .filter(|(_, package)| package.name == name)
                .map(|(key, _)| key)
            {
                keys.extend(self.closure(key));
            }
        }
        let mut view = self.other.clone();
        if let Some(toml::Value::Table(manifest)) = view.get_mut("manifest") {
            manifest.remove("members");
        }
        if !root_groups.is_empty() {
            view.insert(
                "root-dependency-groups".to_string(),
                toml::Value::Array(root_groups),
            );
        }
        view.insert(
            "package".to_string(),
            toml::Value::Array(
                keys.iter()
                    .filter_map(|key| self.packages.get(key))
                    .map(|package| package.entry.clone())
                    .collect(),
            ),
        );
        Some(view)
    }
}

/// Projects of `provider` whose locked dependencies differ between `before` and
/// `after`. Returns every project of `provider` when the change cannot be
/// attributed: either side is missing or unparseable, something outside the
/// package list changed, the set of workspace members changed, or a changed
/// package is one no member reaches.
pub(super) fn affected_projects(
    provider: &str,
    before: Option<&str>,
    after: Option<&str>,
    graph: &WorkspaceProjectGraph,
    parse: fn(&str) -> Option<LockedPackages>,
) -> Result<BTreeSet<ProjectId>> {
    let prefix = format!("{provider}:");
    let all_projects = graph
        .projects()
        .filter(|project| project.id.as_str().starts_with(&prefix))
        .map(|project| project.id.clone())
        .collect::<BTreeSet<_>>();
    let (Some(before), Some(after)) = (before, after) else {
        return Ok(all_projects);
    };
    let (Some(before), Some(after)) = (parse(before), parse(after)) else {
        return Ok(all_projects);
    };
    if before.other != after.other {
        return Ok(all_projects);
    }
    let (Some(before_members), Some(after_members)) = (
        before.members(provider, graph),
        after.members(provider, graph),
    ) else {
        return Ok(all_projects);
    };
    if before_members.is_empty() || !before_members.keys().eq(after_members.keys()) {
        return Ok(all_projects);
    }

    let changed = before
        .packages
        .keys()
        .chain(after.packages.keys())
        .filter(|key| {
            before.packages.get(*key).map(|package| &package.entry)
                != after.packages.get(*key).map(|package| &package.entry)
        })
        .cloned()
        .collect::<BTreeSet<_>>();
    let mut affected = BTreeSet::new();
    let mut before_reached = BTreeSet::new();
    let mut after_reached = BTreeSet::new();
    for (id, before_key) in &before_members {
        let before_closure = before.closure(before_key);
        let after_closure = after.closure(&after_members[id]);
        if !before_closure.is_disjoint(&changed) || !after_closure.is_disjoint(&changed) {
            affected.insert(id.clone());
        }
        before_reached.extend(before_closure);
        after_reached.extend(after_closure);
    }
    // A package no member reaches is locked for the workspace itself. uv lists
    // the dependency groups of a root without `[project]` under `[manifest]`
    // and installs them into the environment every member shares, so a change
    // to one has no narrower owner than the provider.
    let unowned = changed.iter().any(|key| {
        (before.packages.contains_key(key) && !before_reached.contains(key))
            || (after.packages.contains_key(key) && !after_reached.contains(key))
    });
    if unowned {
        return Ok(all_projects);
    }
    Ok(affected)
}

/// Parses `Cargo.lock`. Workspace members and other path packages have no
/// `source`.
pub(super) fn parse_cargo_lock(contents: &str) -> Option<LockedPackages> {
    let mut lockfile = toml::from_str::<toml::Table>(contents).ok()?;
    let packages = match lockfile.remove("package") {
        Some(toml::Value::Array(packages)) => packages,
        Some(_) => return None,
        None => Vec::new(),
    };
    let mut entries = Vec::new();
    for entry in packages {
        let table = entry.as_table()?;
        let name = table.get("name")?.as_str()?.to_string();
        let version = table.get("version")?.as_str()?;
        let source = match table.get("source") {
            Some(source) => Some(source.as_str()?),
            None => None,
        };
        let key = match source {
            Some(source) => format!("{name} {version} ({source})"),
            None => format!("{name} {version}"),
        };
        let dependencies = match table.get("dependencies") {
            Some(dependencies) => dependencies
                .as_array()?
                .iter()
                .map(|dependency| parse_cargo_dependency(dependency.as_str()?))
                .collect::<Option<Vec<_>>>()?,
            None => Vec::new(),
        };
        entries.push(PackageEntry {
            key,
            name,
            local: source.is_none(),
            dependencies,
            entry,
        });
    }
    LockedPackages::new(lockfile, entries)
}

/// Parses a `Cargo.lock` dependency: `name`, `name version`, or
/// `name version (source)`.
fn parse_cargo_dependency(dependency: &str) -> Option<DependencyRef> {
    let mut parts = dependency.splitn(3, ' ');
    let name = parts.next().filter(|name| !name.is_empty())?.to_string();
    let version = parts.next().map(str::to_string);
    let source = match parts.next() {
        Some(source) => Some(toml::Value::String(
            source.strip_prefix('(')?.strip_suffix(')')?.to_string(),
        )),
        None => None,
    };
    Some(DependencyRef {
        name,
        version,
        source,
    })
}

/// Parses `uv.lock`. Workspace members and other local projects have an
/// `editable`, `virtual`, or `directory` source.
pub(super) fn parse_uv_lock(contents: &str) -> Option<LockedPackages> {
    let mut lockfile = toml::from_str::<toml::Table>(contents).ok()?;
    let packages = match lockfile.remove("package") {
        Some(toml::Value::Array(packages)) => packages,
        Some(_) => return None,
        None => Vec::new(),
    };
    let mut entries = Vec::new();
    for entry in packages {
        let table = entry.as_table()?;
        let name = table.get("name")?.as_str()?.to_string();
        let version = table.get("version").and_then(toml::Value::as_str);
        let source = table.get("source");
        let local = source
            .and_then(toml::Value::as_table)
            .is_some_and(|source| {
                ["editable", "virtual", "directory"]
                    .iter()
                    .any(|kind| source.contains_key(*kind))
            });
        let key = format!(
            "{name} {} {}",
            version.unwrap_or_default(),
            source.map(ToString::to_string).unwrap_or_default()
        );
        let mut dependencies = Vec::new();
        if let Some(list) = table.get("dependencies") {
            dependencies.extend(parse_uv_dependencies(list)?);
        }
        for field in ["optional-dependencies", "dev-dependencies"] {
            let Some(groups) = table.get(field) else {
                continue;
            };
            for list in groups.as_table()?.values() {
                dependencies.extend(parse_uv_dependencies(list)?);
            }
        }
        entries.push(PackageEntry {
            key,
            name,
            local,
            dependencies,
            entry,
        });
    }
    LockedPackages::new(lockfile, entries)
}

fn parse_uv_dependencies(list: &toml::Value) -> Option<Vec<DependencyRef>> {
    list.as_array()?
        .iter()
        .map(|dependency| {
            let table = dependency.as_table()?;
            let version = match table.get("version") {
                Some(version) => Some(version.as_str()?.to_string()),
                None => None,
            };
            Some(DependencyRef {
                name: table.get("name")?.as_str()?.to_string(),
                version,
                source: table.get("source").cloned(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use tempfile::tempdir;

    use super::super::WorkspaceProvider;
    use super::super::cargo::CargoWorkspaceProvider;
    use super::super::uv::UvWorkspaceProvider;
    use super::*;

    fn write(path: &Path, contents: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, contents).unwrap();
    }

    fn ids(ids: &[&str]) -> BTreeSet<ProjectId> {
        ids.iter().map(|id| id.parse().unwrap()).collect()
    }

    fn affected(
        provider: &dyn WorkspaceProvider,
        graph: &WorkspaceProjectGraph,
        lockfile: &str,
        before: Option<&str>,
        after: Option<&str>,
    ) -> Option<BTreeSet<ProjectId>> {
        graph
            .affected_projects_for_lockfile(&[provider], Path::new(lockfile), before, after)
            .unwrap()
    }

    fn cargo_graph(root: &Path) -> WorkspaceProjectGraph {
        write(
            &root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/*\"]\n",
        );
        for (name, extra) in [
            ("app", "core = { path = \"../core\" }\n"),
            ("core", ""),
            ("other", ""),
        ] {
            write(
                &root.join(format!("crates/{name}/Cargo.toml")),
                &format!(
                    "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n[dependencies]\n{extra}"
                ),
            );
        }
        WorkspaceProjectGraph::discover(&CargoWorkspaceProvider, root).unwrap()
    }

    const CARGO_LOCK: &str = r#"version = 4

[[package]]
name = "app"
version = "0.1.0"
dependencies = ["core", "serde"]

[[package]]
name = "core"
version = "0.1.0"
dependencies = ["itoa 1.0.0", "ryu"]

[[package]]
name = "itoa"
version = "0.4.0"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "itoa"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "other"
version = "0.1.0"
dependencies = ["itoa 0.4.0"]

[[package]]
name = "ryu"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "serde"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
dependencies = ["ryu"]
"#;

    #[test]
    fn cargo_lock_selects_members_that_reach_a_changed_package() {
        let temp = tempdir().unwrap();
        let graph = cargo_graph(temp.path());
        let provider = CargoWorkspaceProvider;
        let check = |after: &str| {
            affected(
                &provider,
                &graph,
                "Cargo.lock",
                Some(CARGO_LOCK),
                Some(after),
            )
        };

        let serde = CARGO_LOCK.replace(
            "name = \"serde\"\nversion = \"1.0.0\"",
            "name = \"serde\"\nversion = \"1.0.1\"",
        );
        assert_eq!(check(&serde), Some(ids(&["cargo:app"])));

        // `app` reaches itoa 1.0.0 through `core`.
        let itoa = CARGO_LOCK
            .replace("\"itoa 1.0.0\"", "\"itoa 1.0.1\"")
            .replace("version = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n\n[[package]]\nname = \"other\"", "version = \"1.0.1\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n\n[[package]]\nname = \"other\"");
        assert_eq!(check(&itoa), Some(ids(&["cargo:app", "cargo:core"])));

        // ryu is reached from `core` directly and from `app` through serde.
        let ryu = CARGO_LOCK.replace(
            "name = \"ryu\"\nversion = \"1.0.0\"",
            "name = \"ryu\"\nversion = \"1.0.0\"\nchecksum = \"abc\"",
        );
        assert_eq!(check(&ryu), Some(ids(&["cargo:app", "cargo:core"])));

        assert_eq!(check(CARGO_LOCK), Some(BTreeSet::new()));
    }

    #[test]
    fn cargo_lock_falls_back_to_every_project_when_ambiguous() {
        let temp = tempdir().unwrap();
        let graph = cargo_graph(temp.path());
        let provider = CargoWorkspaceProvider;
        let all = Some(ids(&["cargo:app", "cargo:core", "cargo:other"]));

        assert_eq!(affected(&provider, &graph, "Cargo.lock", None, None), all);
        assert_eq!(
            affected(&provider, &graph, "Cargo.lock", None, Some(CARGO_LOCK)),
            all
        );
        assert_eq!(
            affected(
                &provider,
                &graph,
                "Cargo.lock",
                Some(CARGO_LOCK),
                Some("not toml [")
            ),
            all
        );
        let version = CARGO_LOCK.replace("version = 4", "version = 3");
        assert_eq!(
            affected(
                &provider,
                &graph,
                "Cargo.lock",
                Some(CARGO_LOCK),
                Some(&version)
            ),
            all
        );
        let removed_member = CARGO_LOCK.replace(
            "name = \"other\"\nversion = \"0.1.0\"\ndependencies = [\"itoa 0.4.0\"]",
            "name = \"other\"\nversion = \"0.1.0\"\nsource = \"git+https://example.com/other\"",
        );
        assert_eq!(
            affected(
                &provider,
                &graph,
                "Cargo.lock",
                Some(CARGO_LOCK),
                Some(&removed_member)
            ),
            all
        );
        let dangling = CARGO_LOCK.replace("\"core\", \"serde\"", "\"core\", \"missing\"");
        assert_eq!(
            affected(
                &provider,
                &graph,
                "Cargo.lock",
                Some(CARGO_LOCK),
                Some(&dangling)
            ),
            all
        );
        assert_eq!(
            affected(&provider, &graph, "crates/app/Cargo.lock", None, None),
            None
        );
    }

    fn uv_graph(root: &Path) -> WorkspaceProjectGraph {
        write(
            &root.join("pyproject.toml"),
            "[project]\nname = \"workspace-root\"\nversion = \"0.1.0\"\n[tool.uv.workspace]\nmembers = [\"packages/*\"]\n",
        );
        for name in ["app", "lib"] {
            write(
                &root.join(format!("packages/{name}/pyproject.toml")),
                &format!("[project]\nname = \"{name}\"\nversion = \"0.1.0\"\n"),
            );
        }
        WorkspaceProjectGraph::discover(&UvWorkspaceProvider, root).unwrap()
    }

    const UV_LOCK: &str = r#"version = 1
revision = 3
requires-python = ">=3.12"

[manifest]
members = ["app", "lib", "workspace-root"]

[[package]]
name = "app"
version = "0.1.0"
source = { editable = "packages/app" }
dependencies = [
    { name = "lib" },
    { name = "requests" },
]

[package.optional-dependencies]
test = [{ name = "pytest" }]

[[package]]
name = "lib"
version = "0.1.0"
source = { editable = "packages/lib" }

[[package]]
name = "pytest"
version = "8.0.0"
source = { registry = "https://pypi.org/simple" }

[[package]]
name = "requests"
version = "2.32.0"
source = { registry = "https://pypi.org/simple" }
dependencies = [{ name = "urllib3" }]

[[package]]
name = "ruff"
version = "0.5.0"
source = { registry = "https://pypi.org/simple" }

[[package]]
name = "urllib3"
version = "2.2.0"
source = { registry = "https://pypi.org/simple" }

[[package]]
name = "workspace-root"
version = "0.1.0"
source = { virtual = "." }

[package.dev-dependencies]
dev = [{ name = "ruff" }]

[package.metadata.requires-dev]
dev = [{ name = "ruff", specifier = ">=0.5" }]
"#;

    #[test]
    fn uv_lock_selects_members_that_reach_a_changed_package() {
        let temp = tempdir().unwrap();
        let graph = uv_graph(temp.path());
        let provider = UvWorkspaceProvider;
        let check =
            |after: &str| affected(&provider, &graph, "uv.lock", Some(UV_LOCK), Some(after));

        let ruff = UV_LOCK.replace("version = \"0.5.0\"", "version = \"0.6.0\"");
        assert_eq!(check(&ruff), Some(ids(&["uv:workspace-root"])));

        let urllib3 = UV_LOCK.replace("version = \"2.2.0\"", "version = \"2.2.1\"");
        assert_eq!(check(&urllib3), Some(ids(&["uv:app"])));

        let pytest = UV_LOCK.replace("version = \"8.0.0\"", "version = \"8.1.0\"");
        assert_eq!(check(&pytest), Some(ids(&["uv:app"])));

        let manifest = UV_LOCK.replace(
            "members = [\"app\", \"lib\", \"workspace-root\"]",
            "members = [\"app\", \"lib\", \"workspace-root\"]\nconstraints = [{ name = \"urllib3\", specifier = \"<3\" }]",
        );
        assert_eq!(
            check(&manifest),
            Some(ids(&["uv:app", "uv:lib", "uv:workspace-root"]))
        );
        assert_eq!(
            affected(
                &provider,
                &graph,
                "uv.lock",
                Some(UV_LOCK),
                Some("[[package]]\nname = 1\n")
            ),
            Some(ids(&["uv:app", "uv:lib", "uv:workspace-root"]))
        );
        assert_eq!(
            affected(&provider, &graph, "packages/app/uv.lock", None, None),
            None
        );
    }

    #[test]
    fn uv_lock_view_keeps_the_dependency_groups_of_a_root_with_a_project() {
        let names = |lock: &str, member: &str| {
            parse_uv_lock(lock).unwrap().local_view(member).unwrap()["package"]
                .as_array()
                .unwrap()
                .iter()
                .map(|package| package["name"].as_str().unwrap().to_string())
                .collect::<BTreeSet<_>>()
        };
        // Only the root's `dev` group reaches ruff.
        assert!(names(UV_LOCK, "lib").contains("ruff"));
        // Still kept when another member reaches it too.
        let shared = UV_LOCK.replace(
            "    { name = \"requests\" },\n]",
            "    { name = \"requests\" },\n    { name = \"ruff\" },\n]",
        );
        assert_ne!(shared, UV_LOCK);
        assert!(names(&shared, "lib").contains("ruff"));
        // A member's own optional dependencies stay its own.
        assert!(!names(UV_LOCK, "lib").contains("pytest"));
        // A new specifier or marker on a root group changes the view even when the
        // locked packages stay the same.
        let view = |lock: &str| parse_uv_lock(lock).unwrap().local_view("lib").unwrap();
        for edited in [
            UV_LOCK.replace(
                "dev = [{ name = \"ruff\", specifier = \">=0.5\" }]",
                "dev = [{ name = \"ruff\", specifier = \">=0.6\" }]",
            ),
            UV_LOCK.replace(
                "dev = [{ name = \"ruff\" }]",
                "dev = [{ name = \"ruff\", marker = \"sys_platform == 'linux'\" }]",
            ),
        ] {
            assert_ne!(edited, UV_LOCK);
            assert_ne!(view(&edited), view(UV_LOCK));
        }
    }

    /// A root without `[project]` has no package entry: uv lists its dependency
    /// groups under `[manifest]`, and nothing in the package list refers to them.
    const UV_LOCK_VIRTUAL_ROOT: &str = r#"version = 1
revision = 3
requires-python = ">=3.12"

[manifest]
members = ["app", "lib"]

[manifest.dependency-groups]
dev = [{ name = "pytest", specifier = "==9.2.0" }]

[[package]]
name = "app"
version = "0.1.0"
source = { editable = "packages/app" }
dependencies = [{ name = "requests" }]

[[package]]
name = "lib"
version = "0.1.0"
source = { editable = "packages/lib" }

[[package]]
name = "pygments"
version = "2.19.0"
source = { registry = "https://pypi.org/simple" }

[[package]]
name = "pytest"
version = "9.2.0"
source = { registry = "https://pypi.org/simple" }
dependencies = [{ name = "pygments" }]

[[package]]
name = "requests"
version = "2.32.0"
source = { registry = "https://pypi.org/simple" }
"#;

    #[test]
    fn uv_lock_selects_every_member_for_a_package_only_the_root_locks() {
        let temp = tempdir().unwrap();
        write(
            &temp.path().join("pyproject.toml"),
            "[tool.uv.workspace]\nmembers = [\"packages/*\"]\n[dependency-groups]\ndev = [\"pytest==9.2.0\"]\n",
        );
        for name in ["app", "lib"] {
            write(
                &temp.path().join(format!("packages/{name}/pyproject.toml")),
                &format!("[project]\nname = \"{name}\"\nversion = \"0.1.0\"\n"),
            );
        }
        let graph = WorkspaceProjectGraph::discover(&UvWorkspaceProvider, temp.path()).unwrap();
        let provider = UvWorkspaceProvider;
        let check = |before: &str, after: &str| {
            affected(&provider, &graph, "uv.lock", Some(before), Some(after))
        };
        let all = Some(ids(&["uv:app", "uv:lib"]));

        // Reached only through the root's `dev` group.
        let pygments = UV_LOCK_VIRTUAL_ROOT.replace("2.19.0", "2.20.0");
        assert_eq!(check(UV_LOCK_VIRTUAL_ROOT, &pygments), all);
        // Dropped from the lockfile, so only the earlier side has it.
        let dropped = UV_LOCK_VIRTUAL_ROOT
            .replace("dependencies = [{ name = \"pygments\" }]\n", "")
            .replace(
                "[[package]]\nname = \"pygments\"\nversion = \"2.19.0\"\nsource = { registry = \"https://pypi.org/simple\" }\n\n",
                "",
            );
        assert_eq!(check(UV_LOCK_VIRTUAL_ROOT, &dropped), all);
        assert_eq!(check(&dropped, UV_LOCK_VIRTUAL_ROOT), all);

        // A package a member reaches is still attributed to that member.
        let requests = UV_LOCK_VIRTUAL_ROOT.replace("2.32.0", "2.33.0");
        assert_eq!(
            check(UV_LOCK_VIRTUAL_ROOT, &requests),
            Some(ids(&["uv:app"]))
        );
        assert_eq!(
            check(UV_LOCK_VIRTUAL_ROOT, UV_LOCK_VIRTUAL_ROOT),
            Some(BTreeSet::new())
        );
    }
}
