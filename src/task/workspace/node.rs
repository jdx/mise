use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use aube::embed::{ManifestError, PackageJson, WorkspaceDiscoveryOptions};
use jdx_err::{Context, Result};
use mise_util::yaml::{self, Value};
use serde::Deserialize;

use crate::config::config_file::diagnostic;
use crate::config::{avoids_network_shares, skip_config_on_share, skip_workspace_glob_on_share};
use crate::task::task_source_checker::expand_glob_braces;

use super::{
    ProjectId, WorkspaceDiscoveryContext, WorkspaceProject, WorkspaceProjectGraph,
    WorkspaceProvenance, WorkspaceProvider, WorkspaceTask, WorkspaceTaskSuggestions,
};

const PACKAGE_JSON: &str = "package.json";
/// `workspace_source` of a project found with no declared workspace.
const STANDALONE_SOURCE: &str = "config_roots";
const PNPM_LOCKFILE: &str = "pnpm-lock.yaml";
const PNPM_WORKSPACE: &str = "pnpm-workspace.yaml";
const AUBE_WORKSPACE: &str = "aube-workspace.yaml";
const SHARED_LOCKFILES: [&str; 5] = [
    "package-lock.json",
    "npm-shrinkwrap.json",
    "yarn.lock",
    "bun.lock",
    "bun.lockb",
];
const TURBO_JSON: &str = "turbo.json";

/// Discovers Node projects from npm, pnpm, Yarn, and Bun workspace definitions.
#[derive(Debug, Default)]
pub struct NodeWorkspaceProvider {
    /// Package directories, relative to the workspace root, to read along with
    /// the root when the repository declares no Node workspace. `None` requires
    /// a declared workspace.
    standalone: Option<Vec<PathBuf>>,
}

struct Package {
    root: PathBuf,
    manifest: PackageJson,
    id: ProjectId,
    package_manager: Option<String>,
}

struct WorkspaceDefinition {
    source: &'static str,
    package_manager: Option<String>,
    root_manifest: Option<PackageJson>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct TurboJson {
    tasks: BTreeMap<String, TurboTask>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct TurboTask {
    inputs: Option<Vec<String>>,
    outputs: Option<Vec<String>>,
    cache: Option<bool>,
    #[serde(rename = "dependsOn")]
    depends_on: Option<Vec<String>>,
}

#[derive(Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
struct PnpmLockfile {
    importers: BTreeMap<String, Value>,
    packages: BTreeMap<String, Value>,
    snapshots: BTreeMap<String, Value>,
    #[serde(rename = "time")]
    _time: Value,
    #[serde(flatten)]
    other: BTreeMap<String, Value>,
}

impl WorkspaceProvider for NodeWorkspaceProvider {
    fn id(&self) -> &str {
        "node"
    }

    fn root_manifests(&self) -> &[&str] {
        &[PACKAGE_JSON, PNPM_WORKSPACE, AUBE_WORKSPACE]
    }

    fn discover(&self, workspace_root: &Path) -> Result<Vec<WorkspaceProject>> {
        let context = WorkspaceDiscoveryContext::new();
        self.discover_with_context(workspace_root, &context)
    }

    fn discover_with_context(
        &self,
        workspace_root: &Path,
        context: &WorkspaceDiscoveryContext,
    ) -> Result<Vec<WorkspaceProject>> {
        let Some(definition) = self.definition(workspace_root, context)? else {
            return match &self.standalone {
                Some(dirs) => self.standalone_projects(workspace_root, dirs, context),
                None => Ok(Vec::new()),
            };
        };
        let canonical_root = context.canonicalize(workspace_root).wrap_err_with(|| {
            format!(
                "failed to resolve Node workspace root {}",
                workspace_root.display()
            )
        })?;
        if members_lead_to_share(workspace_root, context) {
            return Ok(Vec::new());
        }
        let turbo = read_turbo_json(workspace_root, context)?;
        let mut roots = aube::embed::discover_workspace_packages(
            &canonical_root,
            WorkspaceDiscoveryOptions::confined_to_root(),
        )
        .map_err(|error| {
            let details = error.to_string();
            let details = match linked_root_file_to_hide(workspace_root, &canonical_root, &details)
            {
                Some(path) => format!("{}: {}", path.display(), diagnostic::LINKED_DETAILS_HIDDEN),
                None => details,
            };
            jdx_err::err!(
                "failed to discover Node workspace packages under {}: {details}",
                workspace_root.display()
            )
        })?
        .into_iter()
        .filter_map(|root| {
            let relative = match root.strip_prefix(&canonical_root) {
                Ok(relative) if relative.as_os_str().is_empty() => PathBuf::from("."),
                Ok(relative) => relative.to_path_buf(),
                Err(_) => {
                    return Some(Err(jdx_err::err!(
                        "Node workspace package {} is outside workspace root {}",
                        root.display(),
                        canonical_root.display()
                    )));
                }
            };
            if relative
                .components()
                .any(|component| component.as_os_str() == ".git")
            {
                None
            } else {
                Some(Ok(relative))
            }
        })
        .collect::<Result<BTreeSet<_>>>()?;
        let mut root_manifest = definition.root_manifest.clone();
        if root_manifest.is_none() {
            let root_manifest_path = workspace_root.join(PACKAGE_JSON);
            root_manifest = context
                .is_file(&root_manifest_path)
                .then(|| read_package_json_if_valid(context, &root_manifest_path))
                .transpose()?
                .flatten();
        }
        if root_manifest
            .as_ref()
            .and_then(|manifest| manifest.name.as_ref())
            .is_some()
        {
            roots.insert(PathBuf::from("."));
        }

        let packages = roots
            .into_iter()
            .map(|root| {
                let manifest_path = workspace_root.join(&root).join(PACKAGE_JSON);
                let manifest = if root == Path::new(".") {
                    match root_manifest.clone() {
                        Some(manifest) => manifest,
                        None => read_package_json(context, &manifest_path, workspace_root)?,
                    }
                } else {
                    read_package_json(context, &manifest_path, workspace_root)?
                };
                let name = manifest.name.as_deref().ok_or_else(|| {
                    jdx_err::err!(
                        "Node workspace package at {} is missing the package.json \"name\" field",
                        root.display()
                    )
                })?;
                let id = ProjectId::new(self.id(), name)?;
                Ok(Package {
                    root,
                    manifest,
                    id,
                    package_manager: definition.package_manager.clone(),
                })
            })
            .collect::<Result<Vec<_>>>()?;

        Ok(workspace_projects(
            packages,
            definition.source,
            turbo.as_ref(),
            workspace_root,
        ))
    }

    fn discover_project_tasks(
        &self,
        workspace_root: &Path,
        project_root: &Path,
    ) -> Result<BTreeMap<String, WorkspaceTask>> {
        let context = WorkspaceDiscoveryContext::new();
        self.discover_project_tasks_with_context(workspace_root, project_root, &context)
    }

    fn discover_project_tasks_with_context(
        &self,
        workspace_root: &Path,
        project_root: &Path,
        context: &WorkspaceDiscoveryContext,
    ) -> Result<BTreeMap<String, WorkspaceTask>> {
        let definition = self.definition(workspace_root, context)?;
        if definition.is_none() && self.standalone.is_none() {
            return Ok(BTreeMap::new());
        }
        let source = project_root.join(PACKAGE_JSON);
        let manifest_path = workspace_root.join(&source);
        if !context.is_file(&manifest_path) {
            return Ok(BTreeMap::new());
        }
        let Some(manifest) = read_package_json_if_valid(context, &manifest_path)? else {
            return Ok(BTreeMap::new());
        };
        let package_manager = match definition {
            Some(definition) => definition.package_manager,
            None => standalone_package_manager(workspace_root, project_root, &manifest, context),
        };
        let turbo = read_turbo_json(workspace_root, context)?;
        Ok(workspace_tasks(
            &manifest,
            package_manager.as_deref().unwrap_or("npm"),
            &source,
            turbo.as_ref(),
            workspace_root,
        ))
    }

    fn affected_projects_for_lockfile(
        &self,
        lockfile_path: &Path,
        before: Option<&str>,
        after: Option<&str>,
        graph: &WorkspaceProjectGraph,
    ) -> Result<Option<BTreeSet<ProjectId>>> {
        // Without a workspace the root lockfile locks only the root package.
        if lockfile_path == Path::new(PNPM_LOCKFILE) && !is_standalone(graph) {
            return Ok(Some(pnpm_affected_projects(before, after, graph)?));
        }
        Ok(None)
    }
}

impl NodeWorkspaceProvider {
    /// Also reads `package.json` in the workspace root and in `dirs` when the
    /// repository declares no Node workspace, for `task.auto_infer`.
    pub(crate) fn with_standalone_packages(dirs: Vec<PathBuf>) -> Self {
        Self {
            standalone: Some(dirs),
        }
    }

    /// The declared workspace, if any. With no workspace required, a root
    /// manifest that cannot be read must not hide the other packages;
    /// [`Self::standalone_projects`] reports it.
    fn definition(
        &self,
        workspace_root: &Path,
        context: &WorkspaceDiscoveryContext,
    ) -> Result<Option<WorkspaceDefinition>> {
        match workspace_definition(workspace_root, context) {
            Err(error) if self.standalone.is_some() => {
                debug!("no Node workspace definition: {error:#}");
                Ok(None)
            }
            definition => definition,
        }
    }

    /// Projects for a repository with no declared workspace. Nothing says these
    /// directories form one, so a package that cannot be a project is skipped
    /// rather than failing the others.
    fn standalone_projects(
        &self,
        workspace_root: &Path,
        dirs: &[PathBuf],
        context: &WorkspaceDiscoveryContext,
    ) -> Result<Vec<WorkspaceProject>> {
        let roots = std::iter::once(Path::new("."))
            .chain(dirs.iter().map(PathBuf::as_path))
            .map(|dir| {
                if dir.as_os_str().is_empty() {
                    PathBuf::from(".")
                } else {
                    dir.to_path_buf()
                }
            })
            .collect::<BTreeSet<_>>();
        let mut packages: Vec<Package> = Vec::new();
        for root in roots {
            let manifest_path = workspace_root.join(&root).join(PACKAGE_JSON);
            if !context.is_file(&manifest_path) {
                continue;
            }
            let manifest = match read_package_json(context, &manifest_path, workspace_root) {
                Ok(manifest) => manifest,
                Err(error) => {
                    warn!("{error:#}");
                    continue;
                }
            };
            let Some(name) = manifest.name.as_deref() else {
                // A root manifest often holds only tooling, so say nothing
                // unless there are scripts to miss.
                if !manifest.scripts.is_empty() {
                    warn!(
                        "not inferring tasks from {}: it has no \"name\"",
                        manifest_path.display()
                    );
                }
                continue;
            };
            let id = match ProjectId::new(self.id(), name) {
                Ok(id) => id,
                Err(error) => {
                    warn!(
                        "not inferring tasks from {}: {error:#}",
                        manifest_path.display()
                    );
                    continue;
                }
            };
            if let Some(other) = packages.iter().find(|package| package.id == id) {
                warn!(
                    "not inferring tasks from {}: {} already uses the name {name:?}",
                    manifest_path.display(),
                    other.root.join(PACKAGE_JSON).display()
                );
                continue;
            }
            let package_manager =
                standalone_package_manager(workspace_root, &root, &manifest, context);
            packages.push(Package {
                root,
                manifest,
                id,
                package_manager,
            });
        }
        if packages.is_empty() {
            return Ok(Vec::new());
        }
        let turbo = read_turbo_json(workspace_root, context)?;
        Ok(workspace_projects(
            packages,
            STANDALONE_SOURCE,
            turbo.as_ref(),
            workspace_root,
        ))
    }
}

/// With no workspace, each package installs on its own, so its `packageManager`
/// field and lockfile come before the root's.
fn standalone_package_manager(
    workspace_root: &Path,
    project_root: &Path,
    manifest: &PackageJson,
    context: &WorkspaceDiscoveryContext,
) -> Option<String> {
    let configured = |manifest: &PackageJson| {
        manifest
            .extra
            .get("packageManager")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    };
    detect_package_manager(
        &workspace_root.join(project_root),
        configured(manifest),
        context,
    )
    .or_else(|| {
        let root_manifest_path = workspace_root.join(PACKAGE_JSON);
        let root_manifest = context
            .is_file(&root_manifest_path)
            .then(|| read_package_json_if_valid(context, &root_manifest_path))
            .and_then(Result::ok)
            .flatten();
        detect_package_manager(
            workspace_root,
            root_manifest.as_ref().and_then(configured),
            context,
        )
    })
}

/// Builds projects, with an edge wherever a package depends on another by name.
fn workspace_projects(
    packages: Vec<Package>,
    workspace_source: &str,
    turbo: Option<&TurboJson>,
    workspace_root: &Path,
) -> Vec<WorkspaceProject> {
    let project_ids = packages
        .iter()
        .filter_map(|package| {
            let name = package.manifest.name.clone()?;
            Some((name, package.id.clone()))
        })
        .collect::<BTreeMap<_, _>>();

    packages
        .into_iter()
        .map(|package| {
            let Package {
                root,
                manifest,
                id,
                package_manager,
            } = package;
            let dependencies = manifest
                .all_dependencies()
                .map(|(name, _)| name)
                .chain(manifest.optional_dependencies.keys().map(String::as_str))
                .chain(manifest.peer_dependencies.keys().map(String::as_str))
                .filter_map(|name| project_ids.get(name).cloned())
                .filter(|dependency| dependency != &id)
                .collect();
            let source = root.join(PACKAGE_JSON);
            let mut project = WorkspaceProject::new(id, root);
            project.standalone = workspace_source == STANDALONE_SOURCE;
            project.dependencies = dependencies;
            project.provenance = WorkspaceProvenance {
                provider: Some("node".to_string()),
                source: Some(source.clone()),
            };
            project.dependency_provenance = project
                .dependencies
                .iter()
                .cloned()
                .map(|dependency| {
                    (
                        dependency,
                        WorkspaceProvenance {
                            provider: Some("node".to_string()),
                            source: Some(source.clone()),
                        },
                    )
                })
                .collect();
            project
                .metadata
                .insert("workspace_source".to_string(), workspace_source.to_string());
            if let Some(package_manager) = &package_manager {
                project
                    .metadata
                    .insert("package_manager".to_string(), package_manager.clone());
            }
            project.tasks = workspace_tasks(
                &manifest,
                package_manager.as_deref().unwrap_or("npm"),
                &source,
                turbo,
                workspace_root,
            );
            project
        })
        .collect()
}

/// Member `package.json` files of the pnpm or aube workspace rooted at
/// `workspace_root`, from the `packages` globs of `aube-workspace.yaml` or
/// `pnpm-workspace.yaml`.
///
/// Returns an empty list when the root has neither file or the members cannot
/// be discovered. The root manifest is not included.
pub fn workspace_member_manifests(workspace_root: &Path) -> Vec<PathBuf> {
    let context = WorkspaceDiscoveryContext::new();
    if ![AUBE_WORKSPACE, PNPM_WORKSPACE]
        .iter()
        .any(|name| context.is_file(&workspace_root.join(name)))
    {
        return Vec::new();
    }
    if members_lead_to_share(workspace_root, &context) {
        return Vec::new();
    }
    let Ok(canonical_root) = context.canonicalize(workspace_root) else {
        return Vec::new();
    };
    let Ok(roots) = aube::embed::discover_workspace_packages(
        &canonical_root,
        WorkspaceDiscoveryOptions::confined_to_root(),
    ) else {
        return Vec::new();
    };
    let mut manifests = roots
        .into_iter()
        .filter_map(|root| {
            root.strip_prefix(&canonical_root)
                .ok()
                .map(Path::to_path_buf)
        })
        .filter(|relative| {
            !relative.as_os_str().is_empty()
                && !relative
                    .components()
                    .any(|component| component.as_os_str() == ".git")
        })
        .map(|relative| workspace_root.join(relative).join(PACKAGE_JSON))
        .collect::<Vec<_>>();
    manifests.sort();
    manifests
}

/// Node projects selected by a change to a lockfile that cannot be attributed
/// to a single package. A named root project owns every file outside the
/// packages, so without this a change would select only the root and skip the
/// packages that depend on it. This never reads the lockfile, so binary
/// lockfiles such as `bun.lockb` are fine. Callers should still treat the path
/// as an ordinary changed path so `global_inputs` keeps applying to it.
pub fn shared_lockfile_projects(
    lockfile_path: &Path,
    graph: &WorkspaceProjectGraph,
) -> Option<BTreeSet<ProjectId>> {
    let has_root_project = graph
        .projects()
        .any(|project| project.root == Path::new(".") && project.id.as_str().starts_with("node:"));
    (has_root_project
        && !is_standalone(graph)
        && SHARED_LOCKFILES
            .iter()
            .any(|lockfile| lockfile_path == Path::new(lockfile)))
    .then(|| node_project_ids(graph))
}

fn is_standalone(graph: &WorkspaceProjectGraph) -> bool {
    graph.projects().any(|project| project.standalone)
}

fn pnpm_affected_projects(
    before: Option<&str>,
    after: Option<&str>,
    graph: &WorkspaceProjectGraph,
) -> Result<BTreeSet<ProjectId>> {
    let all_projects = node_project_ids(graph);
    let (Some(before), Some(after)) = (before, after) else {
        return Ok(all_projects);
    };
    let (Some((before_env, before)), Some((after_env, after))) =
        (read_pnpm_lockfile(before), read_pnpm_lockfile(after))
    else {
        return Ok(all_projects);
    };
    // A new pnpm version or config dependency can change how any project builds.
    if before_env != after_env
        || before.importers.is_empty()
        || after.importers.is_empty()
        || before.other != after.other
    {
        return Ok(all_projects);
    }

    let before_package_keys = package_keys(&before);
    let after_package_keys = package_keys(&after);
    let changed_nodes = before_package_keys
        .union(&after_package_keys)
        .filter(|key| package_node(&before, key) != package_node(&after, key))
        .cloned()
        .collect::<BTreeSet<_>>();
    let importer_roots = before
        .importers
        .keys()
        .chain(after.importers.keys())
        .cloned()
        .collect::<BTreeSet<_>>();
    let projects_by_root = graph
        .projects()
        .filter(|project| project.id.as_str().starts_with("node:"))
        .map(|project| (project.root.clone(), project.id.clone()))
        .collect::<BTreeMap<_, _>>();
    let mut affected = BTreeSet::new();
    for importer_root in importer_roots {
        let old = before.importers.get(&importer_root);
        let new = after.importers.get(&importer_root);
        let importer_changed = old != new;
        let (Ok(old_packages), Ok(new_packages)) = (
            old.map(|importer| reachable_packages(importer, &before, &before_package_keys))
                .transpose(),
            new.map(|importer| reachable_packages(importer, &after, &after_package_keys))
                .transpose(),
        ) else {
            return Ok(all_projects);
        };
        let resolution_changed = old_packages
            .iter()
            .chain(&new_packages)
            .any(|packages| !packages.is_disjoint(&changed_nodes));
        if !importer_changed && !resolution_changed {
            continue;
        }

        let root = if importer_root.is_empty() || importer_root == "." {
            PathBuf::from(".")
        } else {
            PathBuf::from(&importer_root)
        };
        let Some(project) = projects_by_root.get(&root) else {
            return Ok(all_projects);
        };
        affected.insert(project.clone());
    }
    Ok(affected)
}

/// Splits `pnpm-lock.yaml` into pnpm's env lockfile, if it has one, and the
/// project lockfile. pnpm 11 and later can write the env lockfile, which locks
/// pnpm itself and the config dependencies, as a first YAML document. `None`
/// when the file does not parse or has no project lockfile.
fn read_pnpm_lockfile(content: &str) -> Option<(Option<PnpmLockfile>, PnpmLockfile)> {
    let mut documents = yaml::from_lockfile_str::<PnpmLockfile>(content).ok()?;
    let project = documents.pop()?;
    let env = documents.pop();
    // Only an env lockfile has these keys, so here no project lockfile followed it.
    let env_only = project.importers.values().any(|importer| {
        importer.get("configDependencies").is_some()
            || importer.get("packageManagerDependencies").is_some()
    });
    (documents.is_empty() && !env_only).then_some((env, project))
}

fn node_project_ids(graph: &WorkspaceProjectGraph) -> BTreeSet<ProjectId> {
    graph
        .projects()
        .filter(|project| project.id.as_str().starts_with("node:"))
        .map(|project| project.id.clone())
        .collect()
}

fn package_keys(lockfile: &PnpmLockfile) -> BTreeSet<String> {
    lockfile
        .packages
        .keys()
        .chain(lockfile.snapshots.keys())
        .cloned()
        .collect()
}

fn package_node<'a>(
    lockfile: &'a PnpmLockfile,
    key: &str,
) -> (Option<&'a Value>, Option<&'a Value>) {
    (package_metadata(lockfile, key), lockfile.snapshots.get(key))
}

/// The `packages` entry behind a package or snapshot key. pnpm v9 appends the
/// resolved peers to snapshot keys (`foo@1.0.0(react@18.0.0)`) but keeps the
/// integrity hash and other metadata under `foo@1.0.0`. Older lockfiles keep the
/// suffix in `packages` too, so the exact key comes first.
fn package_metadata<'a>(lockfile: &'a PnpmLockfile, mut key: &str) -> Option<&'a Value> {
    loop {
        if let Some(metadata) = lockfile.packages.get(key) {
            return Some(metadata);
        }
        key = strip_trailing_group(key)?;
    }
}

/// `key` without its last parenthesized group, which may itself nest groups.
fn strip_trailing_group(key: &str) -> Option<&str> {
    let mut depth = 0_usize;
    for (index, byte) in key.bytes().enumerate().rev() {
        match byte {
            b')' => depth += 1,
            b'(' => depth = depth.checked_sub(1)?,
            _ => {}
        }
        if depth == 0 {
            return (byte == b'(').then(|| &key[..index]);
        }
    }
    None
}

fn reachable_packages(
    importer: &Value,
    lockfile: &PnpmLockfile,
    available: &BTreeSet<String>,
) -> Result<BTreeSet<String>> {
    let mut pending = dependency_package_keys(importer, available)?;
    let mut reachable = BTreeSet::new();
    while let Some(package) = pending.pop() {
        if !reachable.insert(package.clone()) {
            continue;
        }
        if let Some(node) = lockfile
            .snapshots
            .get(&package)
            .or_else(|| lockfile.packages.get(&package))
        {
            pending.extend(dependency_package_keys(node, available)?);
        }
    }
    Ok(reachable)
}

fn dependency_package_keys(node: &Value, available: &BTreeSet<String>) -> Result<Vec<String>> {
    let mut packages = Vec::new();
    for field in ["dependencies", "devDependencies", "optionalDependencies"] {
        let Some(dependencies) = node.get(field).and_then(Value::as_mapping) else {
            continue;
        };
        for (name, value) in dependencies {
            let Some(name) = name.as_str() else {
                continue;
            };
            let version = value
                .as_str()
                .or_else(|| value.get("version").and_then(Value::as_str));
            let Some(version) = version else {
                jdx_err::bail!("pnpm lockfile dependency {name:?} has no resolvable version");
            };
            packages.extend(resolve_package_keys(name, version, available)?);
        }
    }
    Ok(packages)
}

fn resolve_package_keys(
    name: &str,
    version: &str,
    available: &BTreeSet<String>,
) -> Result<Vec<String>> {
    // A linked directory's dependencies are not in this lockfile. A `file:`
    // one has a snapshot like any other package, so it is followed below.
    if ["link:", "workspace:"]
        .iter()
        .any(|prefix| version.starts_with(prefix))
    {
        return Ok(Vec::new());
    }
    let mut candidates = Vec::new();
    if let Some(alias) = version.strip_prefix("npm:") {
        candidates.extend([alias.to_string(), format!("/{alias}")]);
    } else {
        candidates.extend([
            version.to_string(),
            format!("{name}@{version}"),
            format!("/{name}@{version}"),
            format!("/{name}/{version}"),
        ]);
    }
    // A key is a candidate itself or the candidate with its peers in parentheses.
    // Both are looked up by range: a scan of every key for every dependency takes
    // minutes on a large lockfile.
    let packages = candidates
        .into_iter()
        .flat_map(|candidate| {
            let exact = available.get(&candidate);
            let prefix = format!("{candidate}(");
            let with_peers = available
                .range(prefix.clone()..)
                .take_while(move |package| package.starts_with(&prefix));
            exact.into_iter().chain(with_peers).cloned()
        })
        .collect::<BTreeSet<_>>();
    if !packages.is_empty() {
        return Ok(packages.into_iter().collect());
    }
    jdx_err::bail!("pnpm lockfile dependency {name:?} at {version:?} has no package snapshot")
}

fn workspace_tasks(
    manifest: &PackageJson,
    package_manager: &str,
    source: &Path,
    turbo: Option<&TurboJson>,
    workspace_root: &Path,
) -> BTreeMap<String, WorkspaceTask> {
    manifest
        .scripts
        .iter()
        .map(|(name, script)| {
            let mut command = vec![package_manager, "run", name];
            // npm needs `--` to forward flags to the script. pnpm, Yarn and Bun
            // forward them without it, and pnpm and Yarn 2+ would hand the `--`
            // itself to the script.
            if package_manager == "npm" {
                command.push("--");
            }
            let command = shell_words::join(command);
            (
                name.clone(),
                WorkspaceTask {
                    command,
                    description: script.clone(),
                    source: source.to_path_buf(),
                    provenance: WorkspaceProvenance {
                        provider: Some("node".to_string()),
                        source: Some(source.to_path_buf()),
                    },
                    suggestions: turbo
                        .and_then(|turbo| turbo.task(manifest.name.as_deref(), name))
                        .map(|task| task.suggestions(workspace_root))
                        .unwrap_or_default(),
                },
            )
        })
        .collect()
}

impl TurboJson {
    fn task(&self, package: Option<&str>, task: &str) -> Option<&TurboTask> {
        package
            .and_then(|package| self.tasks.get(&format!("{package}#{task}")))
            .or_else(|| self.tasks.get(task))
    }
}

impl TurboTask {
    fn suggestions(&self, workspace_root: &Path) -> WorkspaceTaskSuggestions {
        let supported_patterns = |patterns: &Option<Vec<String>>| {
            patterns
                .as_ref()
                .filter(|patterns| patterns.iter().all(|pattern| !pattern.contains('$')))
                .cloned()
        };
        let inputs = supported_patterns(&self.inputs)
            .filter(|patterns| !patterns.is_empty())
            .unwrap_or_default();
        let outputs = supported_patterns(&self.outputs);
        let depends = self
            .depends_on
            .as_ref()
            .filter(|dependencies| {
                dependencies.iter().all(|dependency| {
                    let task = dependency.strip_prefix('^').unwrap_or(dependency);
                    !task.is_empty() && !task.contains('#') && !task.contains('$')
                })
            })
            .cloned();
        let provenance = || WorkspaceProvenance {
            provider: Some("node".to_string()),
            source: Some(PathBuf::from(TURBO_JSON)),
        };

        WorkspaceTaskSuggestions {
            provenance: super::WorkspaceTaskSuggestionProvenance {
                inputs: (!inputs.is_empty()).then(provenance),
                outputs: outputs.as_ref().map(|_| provenance()),
                cache: self.cache.map(|_| provenance()),
                depends: depends.as_ref().map(|_| provenance()),
            },
            inputs,
            outputs,
            cache: self.cache,
            depends,
            config_sources: vec![workspace_root.join(TURBO_JSON)],
        }
    }
}

fn read_turbo_json(
    workspace_root: &Path,
    context: &WorkspaceDiscoveryContext,
) -> Result<Option<TurboJson>> {
    let path = workspace_root.join(TURBO_JSON);
    if !context.is_file(&path) {
        return Ok(None);
    }
    let contents = match context.read_to_string(&path) {
        Ok(contents) => contents,
        Err(error) => {
            warn!("failed to read optional {}: {error}", path.display());
            return Ok(None);
        }
    };
    // turbo reads turbo.json as JSONC
    match mise_util::structured_merge::from_jsonc_str(&contents) {
        Ok(turbo) => Ok(Some(turbo)),
        Err(error) => {
            warn!(
                "failed to parse optional {}: {}",
                path.display(),
                diagnostic::hide_linked_details_below(error, &path, workspace_root)
            );
            Ok(None)
        }
    }
}

/// Whether safe mode must keep aube from discovering the members, as one of the files it reads at
/// the root or the way to a member leads to a network share. aube follows every link it comes to,
/// so no member is known then. This warns about what leads there.
fn members_lead_to_share(workspace_root: &Path, context: &WorkspaceDiscoveryContext) -> bool {
    if !avoids_network_shares() {
        return false;
    }
    let manifests = [AUBE_WORKSPACE, PNPM_WORKSPACE, PACKAGE_JSON]
        .into_iter()
        .chain(aube::embed::host().workspace_yaml)
        .map(|name| workspace_root.join(name))
        .collect::<BTreeSet<_>>();
    // Each of them is asked, for its warning.
    let linked = manifests
        .iter()
        .filter(|path| skip_config_on_share(path))
        .count();
    if linked > 0 {
        return true;
    }
    // From every file, whichever one aube uses.
    let mut patterns = Vec::new();
    for path in manifests.iter().filter(|path| context.is_file(path)) {
        let Ok(contents) = context.read_to_string(path) else {
            continue;
        };
        if path.ends_with(PACKAGE_JSON) {
            if let Ok(manifest) = PackageJson::parse(path, contents.to_string())
                && let Some(workspaces) = &manifest.workspaces
            {
                patterns.extend_from_slice(workspaces.patterns());
            }
            continue;
        }
        if contents.trim().is_empty() {
            continue;
        }
        match yaml::from_str::<Value>(&contents) {
            Ok(workspace) => {
                if let Some(packages) = workspace.get("packages").and_then(Value::as_sequence) {
                    patterns.extend(packages.iter().filter_map(|p| p.as_str().map(String::from)));
                }
            }
            // aube has a parser of its own, which may read it.
            Err(_) => {
                warn!(
                    "ignoring the Node workspace: cannot read {}",
                    path.display()
                );
                return true;
            }
        }
    }
    patterns
        .iter()
        .filter(|pattern| !pattern.starts_with('!'))
        .any(|pattern| match expand_glob_braces(pattern) {
            Ok(patterns) => patterns.iter().any(|pattern| {
                skip_workspace_glob_on_share(workspace_root, &format!("{pattern}/{PACKAGE_JSON}"))
            }),
            // aube may still find a meaning, and a way to a share, in it.
            Err(error) => {
                warn!("ignoring the Node workspace: cannot check {pattern:?}: {error:#}");
                true
            }
        })
}

/// The root file whose name must stand in for aube's discovery error, when that error may
/// quote a file reached through a link.
///
/// aube reads the workspace files at the root itself, under `canonical_root`, and its message
/// starts with the path of the file it could not read or parse, then quotes it. The details are
/// hidden when that path is a linked file, or when the message names none of the root files and
/// one of them is linked. A message about the project's own file is kept whole, with its line and
/// column, even when another root file is linked.
fn linked_root_file_to_hide(
    workspace_root: &Path,
    canonical_root: &Path,
    message: &str,
) -> Option<PathBuf> {
    let files = aube::embed::host()
        .workspace_yaml
        .into_iter()
        .chain([PNPM_WORKSPACE, PACKAGE_JSON])
        .map(|name| {
            let at = message.find(&canonical_root.join(name).display().to_string());
            (workspace_root.join(name), at)
        })
        .collect::<Vec<_>>();
    let linked = |path: &PathBuf| !diagnostic::may_quote(path);
    // The file the message names first is the one that failed. A path that comes later is
    // only quoted from it, so it says nothing about which file the error is about.
    if let Some((path, _)) = files
        .iter()
        .filter_map(|(path, at)| at.map(|at| (path, at)))
        .min_by_key(|(_, at)| *at)
    {
        return linked(path).then(|| path.clone());
    }
    files.into_iter().map(|(path, _)| path).find(linked)
}

fn workspace_definition(
    workspace_root: &Path,
    context: &WorkspaceDiscoveryContext,
) -> Result<Option<WorkspaceDefinition>> {
    let pnpm_workspace_path = workspace_root.join(PNPM_WORKSPACE);
    if context.is_file(&pnpm_workspace_path) {
        return Ok(Some(WorkspaceDefinition {
            source: PNPM_WORKSPACE,
            package_manager: Some("pnpm".to_string()),
            root_manifest: None,
        }));
    }

    let root_manifest_path = workspace_root.join(PACKAGE_JSON);
    let root_manifest = context
        .is_file(&root_manifest_path)
        .then(|| read_package_json_if_valid(context, &root_manifest_path))
        .transpose()?
        .flatten();
    let Some(root_manifest) = root_manifest else {
        return Ok(None);
    };
    let Some(workspaces) = root_manifest.workspaces.as_ref() else {
        return Ok(None);
    };
    if workspaces.patterns().is_empty() {
        return Ok(None);
    }
    let package_manager = detect_package_manager(
        workspace_root,
        root_manifest
            .extra
            .get("packageManager")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string),
        context,
    );
    Ok(Some(WorkspaceDefinition {
        source: PACKAGE_JSON,
        package_manager,
        root_manifest: Some(root_manifest),
    }))
}

/// Reads the `package.json` at `path`, found under `root`: a parse error hides the file's
/// text when `path` or a directory between `root` and it is a link.
fn read_package_json(
    context: &WorkspaceDiscoveryContext,
    path: &Path,
    root: &Path,
) -> Result<PackageJson> {
    let contents = context.read_to_string(path).map_err(|error| {
        jdx_err::err!(
            "failed to read Node package manifest {}: {error}",
            path.display()
        )
    })?;
    PackageJson::parse(path, contents.to_string()).map_err(|error| {
        jdx_err::err!(
            "failed to parse Node package manifest {}: {}",
            path.display(),
            diagnostic::hide_linked_details_below(error, path, root)
        )
    })
}

fn read_package_json_if_valid(
    context: &WorkspaceDiscoveryContext,
    path: &Path,
) -> Result<Option<PackageJson>> {
    let contents = context.read_to_string(path).map_err(|error| {
        jdx_err::err!(
            "failed to read Node package manifest {}: {error}",
            path.display()
        )
    })?;
    match PackageJson::parse(path, contents.to_string()) {
        Ok(manifest) => Ok(Some(manifest)),
        Err(ManifestError::Parse(_)) => Ok(None),
        Err(error) => Err(jdx_err::err!(
            "failed to read Node package manifest {}: {error}",
            path.display()
        )),
    }
}

fn detect_package_manager(
    workspace_root: &Path,
    configured: Option<String>,
    context: &WorkspaceDiscoveryContext,
) -> Option<String> {
    configured
        .as_deref()
        .map(|value| value.split_once('@').map_or(value, |(name, _)| name))
        .filter(|manager| matches!(*manager, "npm" | "pnpm" | "yarn" | "bun"))
        .map(str::to_string)
        .or_else(|| {
            [
                ("bun", ["bun.lock", "bun.lockb"].as_slice()),
                ("pnpm", ["pnpm-lock.yaml"].as_slice()),
                ("yarn", ["yarn.lock"].as_slice()),
                (
                    "npm",
                    ["package-lock.json", "npm-shrinkwrap.json"].as_slice(),
                ),
            ]
            .into_iter()
            .find_map(|(manager, lockfiles)| {
                lockfiles
                    .iter()
                    .any(|lockfile| context.is_file(&workspace_root.join(lockfile)))
                    .then(|| manager.to_string())
            })
        })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::*;
    use crate::task::workspace::WorkspaceProjectOverride;

    fn write(path: &Path, contents: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, contents).unwrap();
    }

    fn project_summary(projects: &[WorkspaceProject]) -> Vec<(&str, &Path, Option<&str>)> {
        projects
            .iter()
            .map(|project| {
                (
                    project.id.as_str(),
                    project.root.as_path(),
                    project.metadata.get("package_manager").map(String::as_str),
                )
            })
            .collect()
    }

    fn pnpm_graph(root: &Path) -> WorkspaceProjectGraph {
        write(&root.join(PNPM_WORKSPACE), "packages:\n  - packages/*\n");
        write(&root.join(PACKAGE_JSON), r#"{"name":"root"}"#);
        write(&root.join("packages/app/package.json"), r#"{"name":"app"}"#);
        write(&root.join("packages/lib/package.json"), r#"{"name":"lib"}"#);
        WorkspaceProjectGraph::discover(&NodeWorkspaceProvider::default(), root).unwrap()
    }

    fn affected_from_pnpm_lockfile(
        graph: &WorkspaceProjectGraph,
        before: &str,
        after: &str,
    ) -> BTreeSet<ProjectId> {
        graph
            .affected_projects_for_lockfile(
                &[&NodeWorkspaceProvider::default()],
                Path::new(PNPM_LOCKFILE),
                Some(before),
                Some(after),
            )
            .unwrap()
            .unwrap()
    }

    #[test]
    fn standalone_packages_need_no_workspace() {
        let temp = tempdir().unwrap();
        write(
            &temp.path().join(PACKAGE_JSON),
            r#"{"name":"root","scripts":{"build":"tsc"}}"#,
        );
        write(
            &temp.path().join("packages/app/package.json"),
            r#"{"name":"app","dependencies":{"lib":"file:../lib"}}"#,
        );
        write(&temp.path().join("packages/app/pnpm-lock.yaml"), "");
        write(
            &temp.path().join("packages/lib/package.json"),
            r#"{"name":"lib","packageManager":"yarn@4.0.0"}"#,
        );
        write(
            &temp.path().join("packages/copy/package.json"),
            r#"{"name":"lib"}"#,
        );
        write(&temp.path().join("packages/unnamed/package.json"), "{}");
        write(&temp.path().join("packages/broken/package.json"), "{");
        write(&temp.path().join("package-lock.json"), "{}");
        let dirs = ["app", "broken", "copy", "lib", "missing", "unnamed"]
            .map(|name| Path::new("packages").join(name))
            .to_vec();

        assert!(
            NodeWorkspaceProvider::default()
                .discover(temp.path())
                .unwrap()
                .is_empty()
        );
        let projects = NodeWorkspaceProvider::with_standalone_packages(dirs)
            .discover(temp.path())
            .unwrap();

        assert_eq!(
            project_summary(&projects),
            vec![
                ("node:root", Path::new("."), Some("npm")),
                ("node:app", Path::new("packages/app"), Some("pnpm")),
                ("node:lib", Path::new("packages/copy"), Some("npm")),
            ]
        );
        assert_eq!(projects[0].tasks["build"].command, "npm run build --");
        assert!(
            projects[1]
                .dependencies
                .contains(&"node:lib".parse().unwrap())
        );
    }

    #[test]
    fn standalone_root_lockfiles_belong_to_the_root_alone() {
        let temp = tempdir().unwrap();
        write(&temp.path().join(PACKAGE_JSON), r#"{"name":"root"}"#);
        write(&temp.path().join("app/package.json"), r#"{"name":"app"}"#);
        let provider = NodeWorkspaceProvider::with_standalone_packages(vec!["app".into()]);
        let replaced = WorkspaceProjectOverride {
            metadata: Some(BTreeMap::new()),
            ..Default::default()
        };
        let graph = WorkspaceProjectGraph::discover(&provider, temp.path())
            .unwrap()
            .with_overrides(&BTreeMap::from([
                ("node:app".to_string(), replaced.clone()),
                ("node:root".to_string(), replaced),
            ]))
            .unwrap();

        assert_eq!(
            shared_lockfile_projects(Path::new("package-lock.json"), &graph),
            None
        );
        assert_eq!(
            graph
                .affected_projects_for_lockfile(&[&provider], Path::new(PNPM_LOCKFILE), None, None)
                .unwrap(),
            None
        );
    }

    #[test]
    fn standalone_skips_only_the_unusable_manifests() {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join(PACKAGE_JSON), [0xff, 0xfe]).unwrap();
        write(&temp.path().join("app/package.json"), r#"{"name":"app"}"#);
        write(&temp.path().join("blank/package.json"), r#"{"name":" "}"#);

        let projects =
            NodeWorkspaceProvider::with_standalone_packages(vec!["app".into(), "blank".into()])
                .discover(temp.path())
                .unwrap();

        assert_eq!(
            project_summary(&projects),
            vec![("node:app", Path::new("app"), None)]
        );
    }

    #[test]
    fn declared_workspace_ignores_standalone_directories() {
        let temp = tempdir().unwrap();
        write(
            &temp.path().join(PACKAGE_JSON),
            r#"{"name":"root","workspaces":["packages/*"]}"#,
        );
        write(
            &temp.path().join("tools/cli/package.json"),
            r#"{"name":"cli"}"#,
        );

        let projects = NodeWorkspaceProvider::with_standalone_packages(vec!["tools/cli".into()])
            .discover(temp.path())
            .unwrap();

        assert_eq!(
            project_summary(&projects),
            vec![("node:root", Path::new("."), None)]
        );
    }

    #[test]
    fn lists_workspace_member_manifests() {
        let temp = tempdir().unwrap();
        write(
            &temp.path().join(PNPM_WORKSPACE),
            "packages:\n  - packages/*\n  - '!packages/skip'\n",
        );
        write(&temp.path().join(PACKAGE_JSON), r#"{"name":"root"}"#);
        write(
            &temp.path().join("packages/app/package.json"),
            r#"{"name":"app"}"#,
        );
        write(
            &temp.path().join("packages/skip/package.json"),
            r#"{"name":"skip"}"#,
        );
        assert_eq!(
            workspace_member_manifests(temp.path()),
            vec![temp.path().join("packages/app/package.json")]
        );
        assert!(workspace_member_manifests(&temp.path().join("packages/app")).is_empty());
    }

    #[test]
    fn lists_aube_workspace_member_manifests() {
        let temp = tempdir().unwrap();
        write(
            &temp.path().join(AUBE_WORKSPACE),
            "packages:\n  - packages/*\n",
        );
        write(&temp.path().join(PACKAGE_JSON), r#"{"name":"root"}"#);
        write(
            &temp.path().join("packages/app/package.json"),
            r#"{"name":"app"}"#,
        );
        assert_eq!(
            workspace_member_manifests(temp.path()),
            vec![temp.path().join("packages/app/package.json")]
        );
    }

    #[test]
    fn pnpm_lockfile_changes_are_attributed_to_changed_importers() {
        let temp = tempdir().unwrap();
        let graph = pnpm_graph(temp.path());
        let before = r#"
lockfileVersion: '9.0'
importers:
  packages/app:
    dependencies:
      foo: {specifier: ^1.0.0, version: 1.0.0}
  packages/lib:
    dependencies:
      bar: {specifier: ^1.0.0, version: 1.0.0}
packages:
  foo@1.0.0: {}
  bar@1.0.0: {}
snapshots:
  foo@1.0.0: {}
  bar@1.0.0: {}
"#;
        let after = before
            .replace(
                "foo: {specifier: ^1.0.0, version: 1.0.0}",
                "foo: {specifier: ^2.0.0, version: 2.0.0}",
            )
            .replace("foo@1.0.0", "foo@2.0.0");

        assert_eq!(
            affected_from_pnpm_lockfile(&graph, before, &after),
            BTreeSet::from([ProjectId::new("node", "app").unwrap()])
        );
    }

    #[test]
    fn pnpm_time_metadata_does_not_force_workspace_wide_fallback() {
        let temp = tempdir().unwrap();
        let graph = pnpm_graph(temp.path());
        let before = r#"
lockfileVersion: '9.0'
importers:
  packages/app:
    dependencies:
      foo: {specifier: ^1.0.0, version: 1.0.0}
  packages/lib:
    dependencies:
      bar: {specifier: ^1.0.0, version: 1.0.0}
packages:
  foo@1.0.0: {}
  bar@1.0.0: {}
snapshots:
  foo@1.0.0: {}
  bar@1.0.0: {}
time:
  foo@1.0.0: '2026-01-01T00:00:00.000Z'
"#;
        let after = before
            .replace(
                "foo: {specifier: ^1.0.0, version: 1.0.0}",
                "foo: {specifier: ^2.0.0, version: 2.0.0}",
            )
            .replace("foo@1.0.0", "foo@2.0.0")
            .replace("2026-01-01", "2026-02-01");

        assert_eq!(
            affected_from_pnpm_lockfile(&graph, before, &after),
            BTreeSet::from([ProjectId::new("node", "app").unwrap()])
        );
    }

    #[test]
    fn pnpm_lockfile_changes_follow_transitive_resolutions() {
        let temp = tempdir().unwrap();
        let graph = pnpm_graph(temp.path());
        let before = r#"
lockfileVersion: '9.0'
importers:
  packages/app:
    dependencies:
      foo: {specifier: ^1.0.0, version: 1.0.0}
  packages/lib:
    dependencies:
      bar: {specifier: ^1.0.0, version: 1.0.0}
packages:
  foo@1.0.0: {}
  bar@1.0.0: {}
  transitive@1.0.0: {}
snapshots:
  foo@1.0.0:
    dependencies:
      transitive: 1.0.0
  bar@1.0.0: {}
  transitive@1.0.0: {}
"#;
        let after = before
            .replace("transitive: 1.0.0", "transitive: 2.0.0")
            .replace("transitive@1.0.0", "transitive@2.0.0");

        assert_eq!(
            affected_from_pnpm_lockfile(&graph, before, &after),
            BTreeSet::from([ProjectId::new("node", "app").unwrap()])
        );
    }

    #[test]
    fn pnpm_lockfile_changes_include_peer_qualified_snapshots() {
        let temp = tempdir().unwrap();
        let graph = pnpm_graph(temp.path());
        let before = r#"
lockfileVersion: '9.0'
importers:
  packages/app:
    dependencies:
      foo: {specifier: ^1.0.0, version: 1.0.0}
  packages/lib: {}
packages:
  foo@1.0.0: {}
snapshots:
  foo@1.0.0(peer@1.0.0): {}
"#;
        let after = before.replace("peer@1.0.0", "peer@2.0.0");

        assert_eq!(
            affected_from_pnpm_lockfile(&graph, before, &after),
            BTreeSet::from([ProjectId::new("node", "app").unwrap()])
        );
    }

    #[test]
    fn pnpm_lockfile_changes_include_metadata_of_peer_qualified_snapshots() {
        let temp = tempdir().unwrap();
        let graph = pnpm_graph(temp.path());
        // pnpm v9 keeps `resolution` under `name@version`, while the importer and
        // the snapshot carry the peer suffix. A local path may contain
        // parentheses of its own, which are not part of that suffix.
        let before = r#"
lockfileVersion: '9.0'
importers:
  packages/app:
    dependencies:
      foo: {specifier: 1.0.0, version: 1.0.0(peer@1.0.0(other@1.0.0))(more@1.0.0)}
  packages/lib:
    dependencies:
      bar: {specifier: 1.0.0, version: 1.0.0}
packages:
  foo@1.0.0:
    resolution: {integrity: sha512-oldFoo}
  bar@1.0.0:
    resolution: {integrity: sha512-oldBar}
  local@file:vendor/(group)/local:
    resolution: {type: directory, directory: vendor/old}
snapshots:
  foo@1.0.0(peer@1.0.0(other@1.0.0))(more@1.0.0): {}
  bar@1.0.0:
    dependencies:
      local: local@file:vendor/(group)/local(peer@1.0.0)
  local@file:vendor/(group)/local(peer@1.0.0): {}
"#;

        for (old, new, project) in [
            ("sha512-oldFoo", "sha512-newFoo", "app"),
            ("vendor/old", "vendor/new", "lib"),
        ] {
            assert_eq!(
                affected_from_pnpm_lockfile(&graph, before, &before.replace(old, new)),
                BTreeSet::from([ProjectId::new("node", project).unwrap()]),
                "{old}"
            );
        }
    }

    #[test]
    fn ambiguous_pnpm_lockfile_changes_fall_back_to_all_node_projects() {
        let temp = tempdir().unwrap();
        let graph = pnpm_graph(temp.path());
        let before = r#"
lockfileVersion: '9.0'
settings:
  autoInstallPeers: true
importers:
  packages/app: {}
  packages/lib: {}
"#;
        let after = before.replace("autoInstallPeers: true", "autoInstallPeers: false");

        assert_eq!(
            affected_from_pnpm_lockfile(&graph, before, &after),
            BTreeSet::from([
                ProjectId::new("node", "app").unwrap(),
                ProjectId::new("node", "lib").unwrap(),
                ProjectId::new("node", "root").unwrap(),
            ])
        );
        assert_eq!(
            affected_from_pnpm_lockfile(&graph, "not: [valid", before),
            graph.projects().map(|project| project.id.clone()).collect()
        );
    }

    #[test]
    fn pnpm_lockfile_changes_follow_file_dependencies() {
        let temp = tempdir().unwrap();
        let graph = pnpm_graph(temp.path());
        let before = r#"
lockfileVersion: '9.0'
importers:
  packages/app:
    dependencies:
      local: {specifier: file:../../vendor/local, version: file:vendor/local}
  packages/lib: {}
packages:
  local@file:vendor/local: {}
  transitive@1.0.0: {}
snapshots:
  local@file:vendor/local:
    dependencies:
      transitive: 1.0.0
  transitive@1.0.0: {}
"#;
        let after = before
            .replace("transitive: 1.0.0", "transitive: 2.0.0")
            .replace("transitive@1.0.0", "transitive@2.0.0");

        assert_eq!(
            affected_from_pnpm_lockfile(&graph, before, &after),
            BTreeSet::from([ProjectId::new("node", "app").unwrap()])
        );
    }

    #[test]
    fn pnpm_env_document_selects_every_project_only_when_it_changes() {
        let temp = tempdir().unwrap();
        let graph = pnpm_graph(temp.path());
        let env = r#"---
lockfileVersion: '9.0'
importers:
  .:
    configDependencies: {}
    packageManagerDependencies:
      pnpm: {specifier: 12.0.0, version: 12.0.0}
packages:
  pnpm@12.0.0: {}
snapshots:
  pnpm@12.0.0: {}
"#;
        let project = r#"
lockfileVersion: '9.0'
importers:
  packages/app:
    dependencies:
      foo: {specifier: ^1.0.0, version: 1.0.0}
  packages/lib: {}
packages:
  foo@1.0.0: {}
snapshots:
  foo@1.0.0: {}
"#;
        let updated = project
            .replace("^1.0.0, version: 1.0.0", "^2.0.0, version: 2.0.0")
            .replace("foo@1.0.0", "foo@2.0.0");
        let documents = |env: &str, project: &str| format!("{env}\n---\n{project}");
        let before = documents(env, project);
        let after = documents(env, &updated);
        let app = BTreeSet::from([ProjectId::new("node", "app").unwrap()]);
        let all = graph
            .projects()
            .map(|project| project.id.clone())
            .collect::<BTreeSet<_>>();

        assert_eq!(affected_from_pnpm_lockfile(&graph, &before, &after), app);
        // A CRLF checkout of the same documents.
        assert_eq!(
            affected_from_pnpm_lockfile(&graph, &before, &after.replace('\n', "\r\n")),
            app
        );
        // The pnpm version changed, or the env document came or went.
        let new_env = env.replace("12.0.0", "12.1.0");
        for changed in [
            documents(&new_env, project),
            documents(&new_env, &updated),
            updated.clone(),
            env.to_string(),
        ] {
            assert_eq!(
                affected_from_pnpm_lockfile(&graph, &before, &changed),
                all,
                "{changed}"
            );
        }
        // Without a project lockfile there is nothing to attribute.
        assert_eq!(affected_from_pnpm_lockfile(&graph, env, &new_env), all);
    }

    #[test]
    fn pnpm_dependencies_without_versions_fall_back_to_all_node_projects() {
        let temp = tempdir().unwrap();
        let graph = pnpm_graph(temp.path());
        let before = r#"
lockfileVersion: '9.0'
importers:
  packages/app:
    dependencies:
      foo: {specifier: ^1.0.0}
  packages/lib: {}
packages:
  foo@1.0.0: {}
snapshots:
  foo@1.0.0: {}
"#;
        let after = before.replace("foo@1.0.0", "foo@2.0.0");

        assert_eq!(
            affected_from_pnpm_lockfile(&graph, before, &after),
            graph.projects().map(|project| project.id.clone()).collect()
        );
    }

    #[test]
    fn shared_lockfiles_select_every_node_project_only_with_a_root_project() {
        let temp = tempdir().unwrap();
        write(
            &temp.path().join(PACKAGE_JSON),
            r#"{"name":"root","workspaces":["packages/*"]}"#,
        );
        write(
            &temp.path().join("packages/app/package.json"),
            r#"{"name":"app"}"#,
        );
        let graph = WorkspaceProjectGraph::discover(&NodeWorkspaceProvider::default(), temp.path())
            .unwrap();

        for lockfile in SHARED_LOCKFILES {
            assert_eq!(
                shared_lockfile_projects(Path::new(lockfile), &graph),
                Some(node_project_ids(&graph)),
                "{lockfile}"
            );
        }
        assert_eq!(
            shared_lockfile_projects(Path::new("packages/app/yarn.lock"), &graph),
            None
        );

        write(
            &temp.path().join(PACKAGE_JSON),
            r#"{"workspaces":["packages/*"]}"#,
        );
        let graph = WorkspaceProjectGraph::discover(&NodeWorkspaceProvider::default(), temp.path())
            .unwrap();
        assert_eq!(
            shared_lockfile_projects(Path::new("yarn.lock"), &graph),
            None
        );
    }

    #[test]
    fn node_provider_ignores_other_lockfiles() {
        let temp = tempdir().unwrap();
        let graph = pnpm_graph(temp.path());

        assert_eq!(
            graph
                .affected_projects_for_lockfile(
                    &[&NodeWorkspaceProvider::default()],
                    Path::new("Cargo.lock"),
                    Some(""),
                    Some(""),
                )
                .unwrap(),
            None
        );
    }

    #[test]
    fn infers_package_scripts_as_workspace_tasks() {
        let temp = tempdir().unwrap();
        write(
            &temp.path().join(PACKAGE_JSON),
            r#"{"packageManager":"pnpm@10.0.0","workspaces":["packages/*"]}"#,
        );
        write(
            &temp.path().join("packages/app/package.json"),
            r#"{"name":"@scope/app","scripts":{"build":"vite build","test:unit":"vitest"}}"#,
        );

        let projects = NodeWorkspaceProvider::default()
            .discover(temp.path())
            .unwrap();
        let project = &projects[0];

        assert_eq!(
            project.tasks.get("build"),
            Some(&WorkspaceTask {
                command: "pnpm run build".to_string(),
                description: "vite build".to_string(),
                source: PathBuf::from("packages/app/package.json"),
                provenance: WorkspaceProvenance {
                    provider: Some("node".to_string()),
                    source: Some(PathBuf::from("packages/app/package.json")),
                },
                suggestions: WorkspaceTaskSuggestions::default(),
            })
        );
        assert_eq!(
            project
                .tasks
                .get("test:unit")
                .map(|task| task.command.as_str()),
            Some("pnpm run test:unit")
        );
    }

    #[test]
    fn imports_authoritative_turbo_task_suggestions() {
        let temp = tempdir().unwrap();
        write(
            &temp.path().join(PACKAGE_JSON),
            r#"{"packageManager":"pnpm@10.0.0","workspaces":["packages/*"]}"#,
        );
        write(
            &temp.path().join("packages/app/package.json"),
            r#"{"name":"@scope/app","scripts":{"build":"vite build"}}"#,
        );
        write(
            &temp.path().join(TURBO_JSON),
            r#"{
                "tasks": {
                    "build": {
                        "inputs": ["src/**", "package.json"],
                        "outputs": ["dist/**"],
                        "cache": true,
                        "dependsOn": ["^build", "prepare"]
                    }
                }
            }"#,
        );

        let projects = NodeWorkspaceProvider::default()
            .discover(temp.path())
            .unwrap();
        let suggestions = &projects[0].tasks["build"].suggestions;

        assert_eq!(suggestions.inputs, ["src/**", "package.json"]);
        assert_eq!(
            suggestions
                .outputs
                .as_ref()
                .map(|outputs| outputs.iter().map(String::as_str).collect::<Vec<_>>()),
            Some(vec!["dist/**"])
        );
        assert_eq!(suggestions.cache, Some(true));
        assert_eq!(
            suggestions
                .depends
                .as_ref()
                .map(|depends| { depends.iter().map(String::as_str).collect::<Vec<_>>() }),
            Some(vec!["^build", "prepare"])
        );
        assert_eq!(suggestions.config_sources, [temp.path().join(TURBO_JSON)]);
        assert_eq!(
            suggestions.provenance.inputs,
            Some(WorkspaceProvenance {
                provider: Some("node".to_string()),
                source: Some(PathBuf::from(TURBO_JSON)),
            })
        );
        assert_eq!(
            suggestions.provenance.outputs,
            suggestions.provenance.inputs
        );
        assert_eq!(suggestions.provenance.cache, suggestions.provenance.inputs);
        assert_eq!(
            suggestions.provenance.depends,
            suggestions.provenance.inputs
        );
    }

    #[test]
    fn reads_turbo_json_with_comments() {
        let temp = tempdir().unwrap();
        write(
            &temp.path().join(PACKAGE_JSON),
            r#"{"packageManager":"pnpm@10.0.0","workspaces":["packages/*"]}"#,
        );
        write(
            &temp.path().join("packages/app/package.json"),
            r#"{"name":"app","scripts":{"build":"vite build"}}"#,
        );
        write(
            &temp.path().join(TURBO_JSON),
            r#"{
                "$schema": "https://turborepo.com/schema.json",
                // turbo accepts comments in turbo.json
                "tasks": {
                    /* build output */
                    "build": { "outputs": ["dist/**"] }
                }
            }"#,
        );

        let projects = NodeWorkspaceProvider::default()
            .discover(temp.path())
            .unwrap();
        let suggestions = &projects[0].tasks["build"].suggestions;

        assert_eq!(
            suggestions
                .outputs
                .as_ref()
                .map(|outputs| outputs.iter().map(String::as_str).collect::<Vec<_>>()),
            Some(vec!["dist/**"])
        );
    }

    #[test]
    fn invalid_turbo_json_does_not_remove_package_scripts() {
        for contents in ["{", r#"{"tasks":{"build":{"cache":"yes"}}}"#] {
            let temp = tempdir().unwrap();
            write(
                &temp.path().join(PACKAGE_JSON),
                r#"{"packageManager":"pnpm@10.0.0","workspaces":["packages/*"]}"#,
            );
            write(
                &temp.path().join("packages/app/package.json"),
                r#"{"name":"app","scripts":{"build":"vite build"}}"#,
            );
            write(&temp.path().join(TURBO_JSON), contents);

            let projects = NodeWorkspaceProvider::default()
                .discover(temp.path())
                .unwrap();
            let task = &projects[0].tasks["build"];

            assert_eq!(task.command, "pnpm run build");
            assert_eq!(task.suggestions, WorkspaceTaskSuggestions::default());
        }
    }

    #[test]
    fn leaves_unsupported_turbo_suggestion_fields_unset() {
        let task: TurboTask = serde_json::from_str(
            r#"{
                "inputs": ["$TURBO_DEFAULT$", "src/**"],
                "outputs": ["$TURBO_ROOT$/dist/**"],
                "dependsOn": ["other-package#build"],
                "cache": false
            }"#,
        )
        .unwrap();

        let suggestions = task.suggestions(Path::new("/workspace"));

        assert!(suggestions.inputs.is_empty());
        assert!(suggestions.outputs.is_none());
        assert!(suggestions.depends.is_none());
        assert_eq!(suggestions.cache, Some(false));
    }

    #[test]
    fn root_overrides_reload_package_scripts() {
        let temp = tempdir().unwrap();
        write(
            &temp.path().join(PACKAGE_JSON),
            r#"{"packageManager":"pnpm@10.0.0","workspaces":["packages/*"]}"#,
        );
        write(
            &temp.path().join("packages/app/package.json"),
            r#"{"name":"app","scripts":{"old":"old command"}}"#,
        );
        write(
            &temp.path().join("overrides/app/package.json"),
            r#"{"name":"app","scripts":{"new":"new command"}}"#,
        );
        let overrides = BTreeMap::from([(
            "node:app".to_string(),
            super::super::WorkspaceProjectOverride {
                root: Some("overrides/app".into()),
                ..Default::default()
            },
        )]);

        let graph = super::super::WorkspaceProjectGraph::discover_all_with_overrides(
            &[&NodeWorkspaceProvider::default()],
            temp.path(),
            &overrides,
        )
        .unwrap();
        let project = graph.get(&ProjectId::new("node", "app").unwrap()).unwrap();

        assert_eq!(project.root, Path::new("overrides/app"));
        assert_eq!(project.provenance, WorkspaceProvenance::default());
        assert!(!project.tasks.contains_key("old"));
        assert_eq!(
            project.tasks.get("new"),
            Some(&WorkspaceTask {
                command: "pnpm run new".to_string(),
                description: "new command".to_string(),
                source: PathBuf::from("overrides/app/package.json"),
                provenance: WorkspaceProvenance {
                    provider: Some("node".to_string()),
                    source: Some(PathBuf::from("overrides/app/package.json")),
                },
                suggestions: WorkspaceTaskSuggestions::default(),
            })
        );
    }

    #[test]
    fn root_overrides_without_valid_manifests_have_no_scripts() {
        let temp = tempdir().unwrap();
        write(
            &temp.path().join(PACKAGE_JSON),
            r#"{"workspaces":["packages/*"]}"#,
        );
        write(
            &temp.path().join("packages/app/package.json"),
            r#"{"name":"app","scripts":{"old":"old command"}}"#,
        );
        let overrides = BTreeMap::from([(
            "node:app".to_string(),
            super::super::WorkspaceProjectOverride {
                root: Some("overrides/app".into()),
                ..Default::default()
            },
        )]);

        let discover = || {
            super::super::WorkspaceProjectGraph::discover_all_with_overrides(
                &[&NodeWorkspaceProvider::default()],
                temp.path(),
                &overrides,
            )
            .unwrap()
        };

        assert!(
            discover()
                .get(&ProjectId::new("node", "app").unwrap())
                .unwrap()
                .tasks
                .is_empty()
        );

        write(&temp.path().join("overrides/app/package.json"), "{");
        assert!(
            discover()
                .get(&ProjectId::new("node", "app").unwrap())
                .unwrap()
                .tasks
                .is_empty()
        );
    }

    #[test]
    fn discovers_package_json_workspaces_for_npm_yarn_and_bun() {
        for manager in ["npm", "yarn", "bun"] {
            let temp = tempdir().unwrap();
            write(
                &temp.path().join(PACKAGE_JSON),
                &format!(r#"{{"packageManager":"{manager}@1.0.0","workspaces":["packages/*"]}}"#),
            );
            write(
                &temp.path().join("packages/app/package.json"),
                r#"{"name":"@scope/app"}"#,
            );
            write(
                &temp.path().join("packages/lib/package.json"),
                r#"{"name":"lib"}"#,
            );

            let projects = NodeWorkspaceProvider::default()
                .discover(temp.path())
                .unwrap();

            assert_eq!(
                project_summary(&projects),
                vec![
                    ("node:@scope/app", Path::new("packages/app"), Some(manager)),
                    ("node:lib", Path::new("packages/lib"), Some(manager)),
                ]
            );
            assert!(projects.iter().all(|project| {
                project.metadata.get("workspace_source").map(String::as_str) == Some(PACKAGE_JSON)
            }));
        }
    }

    #[test]
    fn supports_yarn_object_workspace_syntax() {
        let temp = tempdir().unwrap();
        write(
            &temp.path().join(PACKAGE_JSON),
            r#"{"workspaces":{"packages":["apps/*"],"nohoist":["**/react"]}}"#,
        );
        write(
            &temp.path().join("apps/web/package.json"),
            r#"{"name":"web"}"#,
        );

        let projects = NodeWorkspaceProvider::default()
            .discover(temp.path())
            .unwrap();

        assert_eq!(
            project_summary(&projects),
            vec![("node:web", Path::new("apps/web"), None)]
        );
    }

    #[test]
    fn includes_a_named_root_package_for_every_package_manager() {
        for manager in ["npm", "yarn", "bun"] {
            let temp = tempdir().unwrap();
            write(
                &temp.path().join(PACKAGE_JSON),
                &format!(
                    r#"{{"name":"root","packageManager":"{manager}@1.0.0","workspaces":["packages/*"],"scripts":{{"build":"tsc"}}}}"#
                ),
            );
            write(
                &temp.path().join("packages/app/package.json"),
                r#"{"name":"app"}"#,
            );

            let projects = NodeWorkspaceProvider::default()
                .discover(temp.path())
                .unwrap();

            assert_eq!(
                project_summary(&projects),
                vec![
                    ("node:root", Path::new("."), Some(manager)),
                    ("node:app", Path::new("packages/app"), Some(manager)),
                ]
            );
            let separator = if manager == "npm" { " --" } else { "" };
            assert_eq!(
                projects[0].tasks["build"].command,
                format!("{manager} run build{separator}")
            );
        }
    }

    #[test]
    fn supports_string_workspace_syntax() {
        let temp = tempdir().unwrap();
        write(
            &temp.path().join(PACKAGE_JSON),
            r#"{"workspaces":"packages/*"}"#,
        );
        write(
            &temp.path().join("packages/app/package.json"),
            r#"{"name":"app"}"#,
        );

        let projects = NodeWorkspaceProvider::default()
            .discover(temp.path())
            .unwrap();

        assert_eq!(
            project_summary(&projects),
            vec![("node:app", Path::new("packages/app"), None)]
        );
    }

    #[test]
    fn pnpm_workspace_takes_precedence_and_supports_exclusions() {
        let temp = tempdir().unwrap();
        write(
            &temp.path().join(PACKAGE_JSON),
            r#"{"name":"root","workspaces":["ignored/*"]}"#,
        );
        write(
            &temp.path().join(PNPM_WORKSPACE),
            "packages:\n  - packages/*\n  - '!packages/private'\n",
        );
        write(
            &temp.path().join("ignored/app/package.json"),
            r#"{"name":"ignored"}"#,
        );
        write(
            &temp.path().join("packages/app/package.json"),
            r#"{"name":"app"}"#,
        );
        write(
            &temp.path().join("packages/private/package.json"),
            r#"{"name":"private"}"#,
        );

        let projects = NodeWorkspaceProvider::default()
            .discover(temp.path())
            .unwrap();

        assert_eq!(
            project_summary(&projects),
            vec![
                ("node:root", Path::new("."), Some("pnpm")),
                ("node:app", Path::new("packages/app"), Some("pnpm")),
            ]
        );
        assert_eq!(
            projects[1]
                .metadata
                .get("workspace_source")
                .map(String::as_str),
            Some(PNPM_WORKSPACE)
        );
    }

    #[test]
    fn full_glob_patterns_ignore_installed_dependencies() {
        let temp = tempdir().unwrap();
        write(
            &temp.path().join(PACKAGE_JSON),
            r#"{"workspaces":["{apps,packages}/**","!**/excluded/**"]}"#,
        );
        write(
            &temp.path().join("apps/web/package.json"),
            r#"{"name":"web"}"#,
        );
        write(
            &temp.path().join("packages/app/package.json"),
            r#"{"name":"app"}"#,
        );
        write(
            &temp.path().join("packages/excluded/test/package.json"),
            r#"{"name":"excluded"}"#,
        );
        write(
            &temp
                .path()
                .join("packages/app/node_modules/transitive/package.json"),
            r#"{"name":"transitive"}"#,
        );

        let projects = NodeWorkspaceProvider::default()
            .discover(temp.path())
            .unwrap();

        assert_eq!(
            project_summary(&projects),
            vec![
                ("node:web", Path::new("apps/web"), None),
                ("node:app", Path::new("packages/app"), None),
            ]
        );
    }

    #[test]
    fn workspace_discovery_does_not_honor_dot_ignore_files() {
        let temp = tempdir().unwrap();
        write(
            &temp.path().join(PACKAGE_JSON),
            r#"{"workspaces":["packages/*"]}"#,
        );
        write(&temp.path().join(".ignore"), "packages/ignored\n");
        write(
            &temp.path().join("packages/ignored/package.json"),
            r#"{"name":"ignored"}"#,
        );

        let projects = NodeWorkspaceProvider::default()
            .discover(temp.path())
            .unwrap();

        assert_eq!(
            project_summary(&projects),
            vec![("node:ignored", Path::new("packages/ignored"), None)]
        );
    }

    #[test]
    fn workspace_discovery_excludes_git_metadata() {
        let temp = tempdir().unwrap();
        write(&temp.path().join(PACKAGE_JSON), r#"{"workspaces":["**"]}"#);
        write(
            &temp.path().join("packages/app/package.json"),
            r#"{"name":"app"}"#,
        );
        write(
            &temp.path().join(".git/objects/example/package.json"),
            r#"{"name":"git-object"}"#,
        );

        let projects = NodeWorkspaceProvider::default()
            .discover(temp.path())
            .unwrap();

        assert_eq!(
            project_summary(&projects),
            vec![("node:app", Path::new("packages/app"), None)]
        );
    }

    #[test]
    fn pnpm_skips_an_unnamed_root_package() {
        let temp = tempdir().unwrap();
        write(&temp.path().join(PACKAGE_JSON), r#"{"private":true}"#);
        write(&temp.path().join(PNPM_WORKSPACE), "packages: []\n");

        let projects = NodeWorkspaceProvider::default()
            .discover(temp.path())
            .unwrap();

        assert!(projects.is_empty());
    }

    #[test]
    fn pnpm_discovery_does_not_require_a_valid_root_manifest() {
        let temp = tempdir().unwrap();
        write(&temp.path().join(PACKAGE_JSON), "{");
        write(
            &temp.path().join(PNPM_WORKSPACE),
            "packages:\n  - packages/*\n",
        );
        write(
            &temp.path().join("packages/app/package.json"),
            r#"{"name":"app"}"#,
        );

        let projects = NodeWorkspaceProvider::default()
            .discover(temp.path())
            .unwrap();

        assert_eq!(
            project_summary(&projects),
            vec![("node:app", Path::new("packages/app"), Some("pnpm"))]
        );
    }

    #[test]
    fn pnpm_root_package_parse_errors_do_not_panic() {
        let temp = tempdir().unwrap();
        write(&temp.path().join(PACKAGE_JSON), "{");
        write(&temp.path().join(PNPM_WORKSPACE), "packages:\n  - .\n");

        let error = NodeWorkspaceProvider::default()
            .discover(temp.path())
            .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("failed to parse Node package manifest")
        );
    }

    #[test]
    fn ignores_an_invalid_root_manifest_without_a_workspace_definition() {
        let temp = tempdir().unwrap();
        write(&temp.path().join(PACKAGE_JSON), "{");

        let projects = NodeWorkspaceProvider::default()
            .discover(temp.path())
            .unwrap();

        assert!(projects.is_empty());
    }

    #[test]
    fn detects_pnpm_from_its_lockfile() {
        let temp = tempdir().unwrap();
        write(
            &temp.path().join(PACKAGE_JSON),
            r#"{"workspaces":["packages/*"]}"#,
        );
        write(
            &temp.path().join("pnpm-lock.yaml"),
            "lockfileVersion: '9.0'\n",
        );
        write(
            &temp.path().join("packages/app/package.json"),
            r#"{"name":"app"}"#,
        );

        let projects = NodeWorkspaceProvider::default()
            .discover(temp.path())
            .unwrap();

        assert_eq!(
            project_summary(&projects),
            vec![("node:app", Path::new("packages/app"), Some("pnpm"))]
        );
    }

    #[test]
    fn infers_edges_for_declared_internal_dependencies() {
        let temp = tempdir().unwrap();
        write(
            &temp.path().join(PACKAGE_JSON),
            r#"{"workspaces":["packages/*"]}"#,
        );
        write(
            &temp.path().join("packages/app/package.json"),
            r#"{
                "name":"app",
                "dependencies":{"runtime":"workspace:*","external":"^1.0.0"},
                "devDependencies":{"build":"*"},
                "optionalDependencies":{"optional":"catalog:"},
                "peerDependencies":{"peer":"^2.0.0"}
            }"#,
        );
        for name in ["runtime", "build", "optional", "peer"] {
            write(
                &temp.path().join(format!("packages/{name}/package.json")),
                &format!(r#"{{"name":"{name}"}}"#),
            );
        }

        let projects = NodeWorkspaceProvider::default()
            .discover(temp.path())
            .unwrap();
        let app = projects
            .iter()
            .find(|project| project.id.as_str() == "node:app")
            .unwrap();

        assert_eq!(
            app.dependencies,
            BTreeSet::from([
                ProjectId::new("node", "build").unwrap(),
                ProjectId::new("node", "optional").unwrap(),
                ProjectId::new("node", "peer").unwrap(),
                ProjectId::new("node", "runtime").unwrap(),
            ])
        );
        assert_eq!(
            app.provenance,
            WorkspaceProvenance {
                provider: Some("node".to_string()),
                source: Some(PathBuf::from("packages/app/package.json")),
            }
        );
        assert!(app.dependencies.iter().all(|dependency| {
            app.dependency_provenance.get(dependency)
                == Some(&WorkspaceProvenance {
                    provider: Some("node".to_string()),
                    source: Some(PathBuf::from("packages/app/package.json")),
                })
        }));
    }

    #[test]
    fn ignores_declared_self_dependencies() {
        let temp = tempdir().unwrap();
        write(
            &temp.path().join(PACKAGE_JSON),
            r#"{"workspaces":["packages/*"]}"#,
        );
        write(
            &temp.path().join("packages/app/package.json"),
            r#"{"name":"app","dependencies":{"app":"*"}}"#,
        );

        let graph = crate::task::workspace::WorkspaceProjectGraph::discover(
            &NodeWorkspaceProvider::default(),
            temp.path(),
        )
        .unwrap();
        let app = graph.get(&ProjectId::new("node", "app").unwrap()).unwrap();

        assert!(app.dependencies.is_empty());
    }

    #[test]
    fn rejects_escaping_patterns_and_unnamed_packages() {
        let temp = tempdir().unwrap();
        write(
            &temp.path().join(PACKAGE_JSON),
            r#"{"workspaces":["../outside"]}"#,
        );
        let err = NodeWorkspaceProvider::default()
            .discover(temp.path())
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("failed to discover Node workspace packages under")
        );

        write(
            &temp.path().join(PACKAGE_JSON),
            r#"{"workspaces":["packages/*"]}"#,
        );
        write(&temp.path().join("packages/app/package.json"), "{}");
        let err = NodeWorkspaceProvider::default()
            .discover(temp.path())
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("missing the package.json \"name\"")
        );
    }

    /// A project can ship its workspace metadata as a link to a file of the
    /// user's, and the parser's message quotes what it could not use.
    #[test]
    #[cfg(unix)]
    fn does_not_quote_linked_workspace_metadata() {
        use std::os::unix::fs::symlink;

        let temp = tempdir().unwrap();
        // resolved, as the working directory mise starts from is
        let temp = temp.path().canonicalize().unwrap();
        let (home, root) = (temp.join("home"), temp.join("project"));
        write(
            &home.join("key"),
            "-----BEGIN-----\ns3cr3t\n-----END-----\n",
        );
        write(&home.join("token.json"), "\"s3cr3t\"\n");
        let report = |root: &Path| {
            let error = NodeWorkspaceProvider::default().discover(root).unwrap_err();
            format!("{error:#}")
        };

        // the project's own file is quoted
        fs::create_dir_all(&root).unwrap();
        fs::copy(home.join("key"), root.join(PNPM_WORKSPACE)).unwrap();
        assert!(report(&root).contains("s3cr3t"));

        // still quoted, under its own name, when another root file is linked
        symlink(home.join("token.json"), root.join(PACKAGE_JSON)).unwrap();
        let own_workspace = report(&root);
        assert!(own_workspace.contains("s3cr3t"), "{own_workspace}");
        assert!(!own_workspace.contains("details hidden"), "{own_workspace}");
        fs::remove_file(root.join(PACKAGE_JSON)).unwrap();

        fs::remove_file(root.join(PNPM_WORKSPACE)).unwrap();
        symlink(home.join("key"), root.join(PNPM_WORKSPACE)).unwrap();
        let linked_workspace = report(&root);
        assert!(!linked_workspace.contains("s3cr3t"), "{linked_workspace}");
        assert!(
            linked_workspace.contains("details hidden"),
            "{linked_workspace}"
        );

        fs::remove_file(root.join(PNPM_WORKSPACE)).unwrap();
        write(&root.join(PNPM_WORKSPACE), "packages:\n  - packages/*\n");
        fs::create_dir_all(root.join("packages/app")).unwrap();
        symlink(
            home.join("token.json"),
            root.join("packages/app/package.json"),
        )
        .unwrap();
        let linked_manifest = report(&root);
        assert!(!linked_manifest.contains("s3cr3t"), "{linked_manifest}");
        assert!(
            linked_manifest.contains("details hidden"),
            "{linked_manifest}"
        );

        // a regular file behind a directory that links out of the project is not read
        fs::remove_dir_all(root.join("packages")).unwrap();
        fs::create_dir_all(home.join("pkgs/app")).unwrap();
        fs::copy(home.join("token.json"), home.join("pkgs/app/package.json")).unwrap();
        symlink(home.join("pkgs"), root.join("packages")).unwrap();
        let linked_dir = report(&root);
        assert!(!linked_dir.contains("s3cr3t"), "{linked_dir}");
        assert!(
            linked_dir.contains("outside the workspace root"),
            "{linked_dir}"
        );
    }
}
