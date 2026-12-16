use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};

use eyre::{Context, Result, bail};
use glob::{MatchOptions, Pattern};
use serde::Deserialize;

use crate::config::config_file::diagnostic::hide_linked_source_below;

use super::{
    ProjectId, WorkspaceDiscoveryContext, WorkspaceProject, WorkspaceProjectGraph,
    WorkspaceProvenance, WorkspaceProvider, toml_lockfile,
};

const PYPROJECT_TOML: &str = "pyproject.toml";
const UV_LOCK: &str = "uv.lock";

/// Discovers Python projects from uv workspace and local source metadata.
#[derive(Debug, Default)]
pub struct UvWorkspaceProvider;

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct PyProject {
    project: Option<PythonProject>,
    #[serde(rename = "dependency-groups")]
    dependency_groups: BTreeMap<String, Vec<toml::Value>>,
    tool: ToolTable,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct PythonProject {
    name: String,
    dependencies: Vec<String>,
    #[serde(rename = "optional-dependencies")]
    optional_dependencies: BTreeMap<String, Vec<String>>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct ToolTable {
    uv: UvTable,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct UvTable {
    workspace: Option<UvWorkspace>,
    sources: BTreeMap<String, toml::Value>,
    #[serde(rename = "dev-dependencies")]
    dev_dependencies: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct UvWorkspace {
    members: Vec<String>,
    exclude: Vec<String>,
}

struct ProjectManifest {
    root: PathBuf,
    canonical_root: PathBuf,
    pyproject: PyProject,
    id: ProjectId,
    workspace_member: bool,
}

impl WorkspaceProvider for UvWorkspaceProvider {
    fn id(&self) -> &str {
        "uv"
    }

    fn root_manifests(&self) -> &[&str] {
        &[PYPROJECT_TOML]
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
        let root_pyproject_path = workspace_root.join(PYPROJECT_TOML);
        if !context.is_file(&root_pyproject_path) {
            return Ok(Vec::new());
        }
        let root_pyproject = read_pyproject(context, &root_pyproject_path, workspace_root)?;
        let Some(workspace) = root_pyproject.tool.uv.workspace.as_ref() else {
            return Ok(Vec::new());
        };
        let canonical_root = context.canonicalize(workspace_root).wrap_err_with(|| {
            format!(
                "failed to resolve uv workspace root {}",
                workspace_root.display()
            )
        })?;
        let excludes = compile_patterns(&workspace.exclude, "exclude")?;
        let mut workspace_roots = discover_members(
            workspace_root,
            &canonical_root,
            &workspace.members,
            &excludes,
            context,
            true,
        )?;
        if root_pyproject.project.is_some() {
            workspace_roots.insert(canonical_root.clone());
        }

        let mut known_roots = workspace_roots.clone();
        let mut queue = workspace_roots.iter().cloned().collect::<VecDeque<_>>();
        let mut manifests = BTreeMap::new();
        while let Some(project_root) = queue.pop_front() {
            if manifests.contains_key(&project_root) {
                continue;
            }
            let relative = relative_root(&canonical_root, &project_root)?;
            let pyproject_path = project_root.join(PYPROJECT_TOML);
            let pyproject = if project_root == canonical_root {
                root_pyproject.clone()
            } else {
                read_pyproject(context, &pyproject_path, &canonical_root)?
            };
            let project = pyproject.project.as_ref().ok_or_else(|| {
                eyre::eyre!("uv project at {} is missing [project]", relative.display())
            })?;
            if project.name.is_empty() {
                bail!(
                    "uv project at {} has an empty project.name",
                    relative.display()
                );
            }
            let id = ProjectId::new(self.id(), &normalize_package_name(&project.name))?;
            let workspace_member = workspace_roots.contains(&project_root);

            for dependency in dependency_names(&pyproject) {
                let Some((source, source_base)) = effective_source(
                    &pyproject,
                    &root_pyproject,
                    &dependency,
                    workspace_member,
                    &project_root,
                    &canonical_root,
                ) else {
                    continue;
                };
                for source in source_tables(source) {
                    let Some(path) = source.get("path").and_then(toml::Value::as_str) else {
                        continue;
                    };
                    let candidate = source_base.join(path);
                    if !context.is_file(&candidate.join(PYPROJECT_TOML)) {
                        continue;
                    }
                    let candidate = context.canonicalize(&candidate).wrap_err_with(|| {
                        format!(
                            "failed to resolve uv path dependency {}",
                            candidate.display()
                        )
                    })?;
                    if candidate.strip_prefix(&canonical_root).is_ok()
                        && known_roots.insert(candidate.clone())
                    {
                        queue.push_back(candidate);
                    }
                }
            }

            manifests.insert(
                project_root.clone(),
                ProjectManifest {
                    root: relative,
                    canonical_root: project_root,
                    pyproject,
                    id,
                    workspace_member,
                },
            );
        }

        let ids_by_root = manifests
            .values()
            .map(|project| (project.canonical_root.clone(), project.id.clone()))
            .collect::<BTreeMap<_, _>>();
        let workspace_ids_by_name = manifests
            .values()
            .filter(|project| project.workspace_member)
            .map(|project| {
                let name = project
                    .pyproject
                    .project
                    .as_ref()
                    .expect("validated uv project")
                    .name
                    .as_str();
                (normalize_package_name(name), project.id.clone())
            })
            .collect::<BTreeMap<_, _>>();

        manifests
            .into_values()
            .map(|project| {
                let source_path = project.root.join(PYPROJECT_TOML);
                let mut dependencies = BTreeSet::new();
                for dependency in dependency_names(&project.pyproject) {
                    let Some((source, source_base)) = effective_source(
                        &project.pyproject,
                        &root_pyproject,
                        &dependency,
                        project.workspace_member,
                        &project.canonical_root,
                        &canonical_root,
                    ) else {
                        continue;
                    };
                    for source in source_tables(source) {
                        if source.get("workspace").and_then(toml::Value::as_bool) == Some(true)
                            && let Some(id) = workspace_ids_by_name.get(&dependency)
                            && id != &project.id
                        {
                            dependencies.insert(id.clone());
                        }
                        let Some(path) = source.get("path").and_then(toml::Value::as_str) else {
                            continue;
                        };
                        let candidate = source_base.join(path);
                        if !context.is_file(&candidate.join(PYPROJECT_TOML)) {
                            continue;
                        }
                        let candidate = context.canonicalize(&candidate).wrap_err_with(|| {
                            format!(
                                "failed to resolve uv path dependency {}",
                                candidate.display()
                            )
                        })?;
                        if let Some(id) = ids_by_root.get(&candidate)
                            && id != &project.id
                        {
                            dependencies.insert(id.clone());
                        }
                    }
                }

                let provenance = WorkspaceProvenance {
                    provider: Some(self.id().to_string()),
                    source: Some(source_path.clone()),
                };
                let mut workspace_project = WorkspaceProject::new(project.id, project.root);
                workspace_project.dependency_provenance = dependencies
                    .iter()
                    .cloned()
                    .map(|dependency| (dependency, provenance.clone()))
                    .collect();
                workspace_project.dependencies = dependencies;
                workspace_project.provenance = provenance;
                workspace_project
                    .metadata
                    .insert("workspace_source".to_string(), PYPROJECT_TOML.to_string());
                Ok(workspace_project)
            })
            .collect()
    }

    fn affected_projects_for_lockfile(
        &self,
        lockfile_path: &Path,
        before: Option<&str>,
        after: Option<&str>,
        graph: &WorkspaceProjectGraph,
    ) -> Result<Option<BTreeSet<ProjectId>>> {
        if lockfile_path != Path::new(UV_LOCK) {
            return Ok(None);
        }
        toml_lockfile::affected_projects(
            self.id(),
            before,
            after,
            graph,
            toml_lockfile::parse_uv_lock,
        )
        .map(Some)
    }
}

/// A content hash of `file`, a source of a task running in `task_root`, that leaves out what
/// cannot change the task's uv environment, or `None` to hash the whole file.
///
/// It applies when the task runs inside a workspace member (the nearest `pyproject.toml` with a
/// `[project]` table above `task_root` is below the file's directory) and `file` is
///
/// - the workspace's `uv.lock`: only the member's locked dependencies count, with the packages no
///   member reaches or the root's dependency groups name (locked for the whole workspace) and
///   everything outside the package list, but not `manifest.members`;
/// - the workspace root's `pyproject.toml`: everything counts except `members` and `exclude`.
///
/// A task at the workspace root, a project the workspace's `members` and `exclude` do not
/// currently select, a project the lockfile does not list (for either file), a path that is a
/// link out of the workspace, and any file that does not parse are all hashed whole.
pub(crate) fn scoped_content_hash(task_root: &Path, file: &Path) -> Option<String> {
    // The files the operating system opens, so that a link in either path cannot make the
    // hash cover a different file than the one the task reads. A file that is itself a link
    // to somewhere else leaves the task outside its directory, which hashes the file whole.
    // `dunce` drops the `\\?\` prefix of a Windows path, which `glob` reads as a wildcard.
    let file = dunce::canonicalize(file).ok()?;
    let task_root = dunce::canonicalize(task_root).ok()?;
    let name = file.file_name()?.to_str()?;
    if name != UV_LOCK && name != PYPROJECT_TOML {
        return None;
    }
    let workspace_dir = file.parent()?;
    let (project_dir, project) = owning_project(&task_root, workspace_dir)?;
    // A project the workspace no longer lists, or one it excludes, has a different environment
    // than its entries say: hash the whole file so that change is not hidden.
    let manifest = project_dir.join(PYPROJECT_TOML);
    if !member_manifests(workspace_dir).contains(&manifest) {
        return None;
    }
    // Both files are read for what the lockfile says about the project: a project it does not
    // list may have just been added to `members`, which only a relock records.
    let lock = if name == UV_LOCK {
        file.clone()
    } else {
        workspace_dir.join(UV_LOCK)
    };
    let locked =
        toml_lockfile::parse_uv_lock(&std::fs::read_to_string(lock).ok()?)?.local_view(&project)?;
    let view = if name == UV_LOCK {
        locked
    } else {
        let contents = std::fs::read_to_string(&file).ok()?;
        let mut pyproject = toml::from_str::<toml::Table>(&contents).ok()?;
        let workspace = pyproject
            .get_mut("tool")?
            .get_mut("uv")?
            .get_mut("workspace")?
            .as_table_mut()?;
        workspace.remove("members");
        workspace.remove("exclude");
        pyproject
    };
    let mut hasher = blake3::Hasher::new();
    hasher.update(format!("mise uv {name}\0").as_bytes());
    hasher.update(toml::to_string(&view).ok()?.as_bytes());
    Some(hasher.finalize().to_hex().to_string())
}

/// The directory and normalized name of the project `task_root` is in, when its directory is
/// below `workspace_dir`.
fn owning_project(task_root: &Path, workspace_dir: &Path) -> Option<(PathBuf, String)> {
    if !task_root.starts_with(workspace_dir) {
        return None;
    }
    for dir in task_root
        .ancestors()
        .take_while(|dir| *dir != workspace_dir)
    {
        let Ok(contents) = std::fs::read_to_string(dir.join(PYPROJECT_TOML)) else {
            continue;
        };
        // A manifest that does not parse leaves the project unknown rather than
        // handing the task to the one above it.
        let pyproject = toml::from_str::<PyProject>(&contents).ok()?;
        if let Some(project) = pyproject.project {
            return (!project.name.is_empty())
                .then(|| (dir.to_path_buf(), normalize_package_name(&project.name)));
        }
    }
    None
}

/// Member `pyproject.toml` files of the uv workspace rooted at `workspace_root`.
///
/// Returns an empty list when the root has no `[tool.uv.workspace]` table or the
/// workspace metadata cannot be read.
pub fn member_manifests(workspace_root: &Path) -> Vec<PathBuf> {
    try_member_manifests(workspace_root).unwrap_or_default()
}

/// Like `member_manifests`, but surface discovery errors when the caller
/// needs the complete set of inputs to uv.lock.
pub fn try_member_manifests(workspace_root: &Path) -> Result<Vec<PathBuf>> {
    member_manifests_with_context(workspace_root, &WorkspaceDiscoveryContext::new())
}

fn member_manifests_with_context(
    workspace_root: &Path,
    context: &WorkspaceDiscoveryContext,
) -> Result<Vec<PathBuf>> {
    let root_pyproject = workspace_root.join(PYPROJECT_TOML);
    if !context.is_file(&root_pyproject) {
        return Ok(Vec::new());
    }
    let pyproject = read_pyproject(context, &root_pyproject, workspace_root)?;
    let Some(workspace) = pyproject.tool.uv.workspace.as_ref() else {
        return Ok(Vec::new());
    };
    let canonical_root = context.canonicalize(workspace_root)?;
    let excludes = compile_patterns(&workspace.exclude, "exclude")?;
    let members = discover_members(
        workspace_root,
        &canonical_root,
        &workspace.members,
        &excludes,
        context,
        false,
    )?;
    let mut manifests = Vec::new();
    for member in members {
        if member == canonical_root {
            continue;
        }
        let relative = relative_root(&canonical_root, &member)?;
        manifests.push(workspace_root.join(relative).join(PYPROJECT_TOML));
    }
    Ok(manifests)
}

/// Reads the `pyproject.toml` at `path`, found under `root`: a parse error hides the
/// file's text when `path` or a directory between `root` and it is a link.
fn read_pyproject(
    context: &WorkspaceDiscoveryContext,
    path: &Path,
    root: &Path,
) -> Result<PyProject> {
    let contents = context
        .read_to_string(path)
        .wrap_err_with(|| format!("failed to read uv project metadata {}", path.display()))?;
    toml::from_str(&contents)
        .map_err(|err| hide_linked_source_below(err, &contents, path, root))
        .wrap_err_with(|| format!("failed to parse uv project metadata {}", path.display()))
}

fn compile_patterns(patterns: &[String], kind: &str) -> Result<Vec<Pattern>> {
    patterns
        .iter()
        .map(|pattern| {
            Pattern::new(pattern)
                .wrap_err_with(|| format!("invalid uv workspace {kind} pattern {pattern:?}"))
        })
        .collect()
}

fn discover_members(
    pattern_root: &Path,
    canonical_root: &Path,
    members: &[String],
    excludes: &[Pattern],
    context: &WorkspaceDiscoveryContext,
    strict: bool,
) -> Result<BTreeSet<PathBuf>> {
    let options = match_options();
    // Avoid canonical Windows roots here because their verbatim `\\?\` prefix
    // contains a character that glob interprets as a wildcard.
    let escaped_root = Pattern::escape(&pattern_root.to_string_lossy());
    let mut roots = BTreeSet::new();
    for member in members {
        if Path::new(member).is_absolute() {
            bail!("uv workspace member pattern {member:?} must be relative");
        }
        let pattern = format!("{escaped_root}/{member}");
        for candidate in glob::glob_with(&pattern, options)
            .wrap_err_with(|| format!("invalid uv workspace member pattern {member:?}"))?
        {
            let candidate = candidate.wrap_err_with(|| {
                format!("failed to evaluate uv workspace member pattern {member:?}")
            })?;
            if !context.is_dir(&candidate) {
                continue;
            }
            let candidate = context.canonicalize(&candidate).wrap_err_with(|| {
                format!(
                    "failed to resolve uv workspace member {}",
                    candidate.display()
                )
            })?;
            let relative = relative_root(canonical_root, &candidate)?;
            if is_excluded(&relative, excludes) {
                continue;
            }
            if !context.is_file(&candidate.join(PYPROJECT_TOML)) {
                // uv skips directories without a manifest; only task discovery
                // treats them as an error.
                if !strict {
                    continue;
                }
                bail!(
                    "uv workspace member at {} is missing {PYPROJECT_TOML}",
                    relative.display()
                );
            }
            roots.insert(candidate);
        }
    }
    Ok(roots)
}

fn match_options() -> MatchOptions {
    MatchOptions {
        case_sensitive: true,
        require_literal_separator: true,
        require_literal_leading_dot: true,
    }
}

fn relative_root(workspace_root: &Path, project_root: &Path) -> Result<PathBuf> {
    let relative = project_root.strip_prefix(workspace_root).map_err(|_| {
        eyre::eyre!(
            "uv workspace member {} is outside workspace root {}",
            project_root.display(),
            workspace_root.display()
        )
    })?;
    Ok(if relative.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        relative.to_path_buf()
    })
}

fn is_excluded(relative: &Path, excludes: &[Pattern]) -> bool {
    excludes
        .iter()
        .any(|exclude| exclude.matches_path_with(relative, match_options()))
}

fn dependency_names(pyproject: &PyProject) -> BTreeSet<String> {
    let Some(project) = pyproject.project.as_ref() else {
        return BTreeSet::new();
    };
    project
        .dependencies
        .iter()
        .map(String::as_str)
        .chain(
            project
                .optional_dependencies
                .values()
                .flatten()
                .map(String::as_str),
        )
        .chain(
            pyproject
                .tool
                .uv
                .dev_dependencies
                .iter()
                .map(String::as_str),
        )
        .chain(
            pyproject
                .dependency_groups
                .values()
                .flatten()
                .filter_map(toml::Value::as_str),
        )
        .filter_map(requirement_name)
        .collect()
}

fn requirement_name(requirement: &str) -> Option<String> {
    let name = requirement
        .trim_start()
        .chars()
        .take_while(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
        })
        .collect::<String>();
    (!name.is_empty()).then(|| normalize_package_name(&name))
}

fn normalize_package_name(name: &str) -> String {
    let mut normalized = String::new();
    let mut separator = false;
    for character in name.chars() {
        if matches!(character, '-' | '_' | '.') {
            separator = true;
        } else {
            if separator && !normalized.is_empty() {
                normalized.push('-');
            }
            separator = false;
            normalized.extend(character.to_lowercase());
        }
    }
    normalized
}

fn effective_source<'a>(
    pyproject: &'a PyProject,
    root_pyproject: &'a PyProject,
    dependency: &str,
    workspace_member: bool,
    project_root: &'a Path,
    workspace_root: &'a Path,
) -> Option<(&'a toml::Value, &'a Path)> {
    if let Some(source) = find_source(&pyproject.tool.uv.sources, dependency) {
        return Some((source, project_root));
    }
    (workspace_member && project_root != workspace_root)
        .then(|| find_source(&root_pyproject.tool.uv.sources, dependency))
        .flatten()
        .map(|source| (source, workspace_root))
}

fn find_source<'a>(
    sources: &'a BTreeMap<String, toml::Value>,
    dependency: &str,
) -> Option<&'a toml::Value> {
    sources
        .iter()
        .find(|(name, _)| normalize_package_name(name) == dependency)
        .map(|(_, source)| source)
}

fn source_tables(source: &toml::Value) -> Vec<&toml::Table> {
    if let Some(table) = source.as_table() {
        vec![table]
    } else {
        source
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(toml::Value::as_table)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::*;

    fn write(path: &Path, contents: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn project(path: &Path, name: &str, extra: &str) {
        write(
            &path.join(PYPROJECT_TOML),
            &format!("[project]\nname = {name:?}\nversion = \"0.1.0\"\n{extra}"),
        );
    }

    #[test]
    fn discovers_root_members_and_excludes_with_normalized_ids() {
        let temp = tempdir().unwrap();
        project(
            temp.path(),
            "Root_Project",
            "[tool.uv.workspace]\nmembers = [\"packages/*\"]\nexclude = [\"packages/skip\"]\n",
        );
        project(&temp.path().join("packages/api"), "My.API", "");
        project(&temp.path().join("packages/skip"), "skip", "");

        let projects = UvWorkspaceProvider.discover(temp.path()).unwrap();
        let summary = projects
            .iter()
            .map(|project| (project.id.as_str(), project.root.as_path()))
            .collect::<Vec<_>>();

        assert_eq!(
            summary,
            vec![
                ("uv:root-project", Path::new(".")),
                ("uv:my-api", Path::new("packages/api"))
            ]
        );
    }

    #[test]
    fn supports_non_package_workspace_roots() {
        let temp = tempdir().unwrap();
        project(
            temp.path(),
            "root",
            "[tool.uv]\npackage = false\n[tool.uv.workspace]\nmembers = []\n",
        );

        let projects = UvWorkspaceProvider.discover(temp.path()).unwrap();

        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].id.as_str(), "uv:root");
        assert_eq!(projects[0].root, Path::new("."));
    }

    #[test]
    fn supports_virtual_workspace_roots_without_a_project_table() {
        let temp = tempdir().unwrap();
        write(
            &temp.path().join(PYPROJECT_TOML),
            "[tool.uv.workspace]\nmembers = [\"packages/*\"]\n",
        );
        project(&temp.path().join("packages/api"), "api", "");

        let projects = UvWorkspaceProvider.discover(temp.path()).unwrap();

        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].id.as_str(), "uv:api");
        assert_eq!(projects[0].root, Path::new("packages/api"));
    }

    #[test]
    fn lists_member_manifests() {
        let dir = tempfile::tempdir().unwrap();
        write(
            &dir.path().join("pyproject.toml"),
            "[project]\nname = \"root\"\n[tool.uv.workspace]\nmembers = [\"packages/*\"]\nexclude = [\"packages/skip\"]\n",
        );
        project(&dir.path().join("packages/a"), "a", "");
        project(&dir.path().join("packages/skip"), "skip", "");
        // A leftover directory without a manifest doesn't hide the other members.
        std::fs::create_dir_all(dir.path().join("packages/empty")).unwrap();
        assert_eq!(
            member_manifests(dir.path()),
            vec![dir.path().join("packages/a/pyproject.toml")]
        );
        assert!(member_manifests(&dir.path().join("packages/a")).is_empty());
    }

    #[test]
    fn member_globs_ignore_regular_files() {
        let temp = tempdir().unwrap();
        project(
            temp.path(),
            "root",
            "[tool.uv.workspace]\nmembers = [\"packages/*\"]\n",
        );
        project(&temp.path().join("packages/api"), "api", "");
        write(&temp.path().join("packages/README.md"), "not a project");

        let projects = UvWorkspaceProvider.discover(temp.path()).unwrap();
        let ids = projects
            .iter()
            .map(|project| project.id.as_str())
            .collect::<Vec<_>>();

        assert_eq!(ids, vec!["uv:root", "uv:api"]);
    }

    #[test]
    fn infers_workspace_inherited_and_path_dependencies() {
        let temp = tempdir().unwrap();
        project(
            temp.path(),
            "root",
            "dependencies = [\"Shared.Lib\"]\n\
             [tool.uv.sources]\nshared-lib = { workspace = true }\ninherited = { path = \"packages/inherited\" }\n\
             [tool.uv.workspace]\nmembers = [\"packages/*\"]\nexclude = [\"packages/local\", \"packages/inherited\"]\n",
        );
        project(
            &temp.path().join("packages/app"),
            "app",
            "dependencies = [\"shared_lib[fast]>=1\", \"inherited\"]\n\
             [project.optional-dependencies]\ntest = [\"local-helper\"]\n\
             [dependency-groups]\ndev = [\"build.helper\", { include-group = \"lint\" }]\nlint = [\"lint-helper\"]\n\
             [tool.uv.sources]\nlocal-helper = { path = \"../local\" }\nlint-helper = { path = \"../lint\" }\n\
             build-helper = [{ path = \"../build\", marker = \"sys_platform == 'linux'\" }]\n",
        );
        project(&temp.path().join("packages/shared"), "shared-lib", "");
        project(&temp.path().join("packages/local"), "local-helper", "");
        project(&temp.path().join("packages/lint"), "lint-helper", "");
        project(&temp.path().join("packages/build"), "build-helper", "");
        project(&temp.path().join("packages/inherited"), "inherited", "");

        let projects = UvWorkspaceProvider.discover(temp.path()).unwrap();
        let app = projects
            .iter()
            .find(|project| project.id.as_str() == "uv:app")
            .unwrap();

        assert_eq!(
            app.dependencies,
            [
                "build-helper",
                "inherited",
                "lint-helper",
                "local-helper",
                "shared-lib"
            ]
            .into_iter()
            .map(|name| ProjectId::new("uv", name).unwrap())
            .collect()
        );
        assert_eq!(projects.len(), 7);
    }

    #[test]
    fn member_sources_override_root_sources() {
        let temp = tempdir().unwrap();
        project(
            temp.path(),
            "root",
            "[tool.uv.sources]\nhelper = { workspace = true }\n\
             [tool.uv.workspace]\nmembers = [\"packages/*\"]\n",
        );
        project(
            &temp.path().join("packages/app"),
            "app",
            "dependencies = [\"helper\"]\n\
             [tool.uv.sources]\nhelper = { index = \"private\" }\n",
        );
        project(&temp.path().join("packages/helper"), "helper", "");

        let projects = UvWorkspaceProvider.discover(temp.path()).unwrap();
        let app = projects
            .iter()
            .find(|project| project.id.as_str() == "uv:app")
            .unwrap();

        assert!(app.dependencies.is_empty());
    }

    const LOCK: &str = r#"version = 1
requires-python = ">=3.12"

[manifest]
members = ["a", "b"]

[[package]]
name = "a"
version = "0.1.0"
source = { editable = "a" }
dependencies = [{ name = "requests" }]

[[package]]
name = "b"
version = "0.1.0"
source = { editable = "b" }
dependencies = [{ name = "six" }]

[[package]]
name = "requests"
version = "2.32.0"
source = { registry = "https://pypi.org/simple" }

[[package]]
name = "six"
version = "1.16.0"
source = { registry = "https://pypi.org/simple" }
"#;

    fn workspace(root: &Path, lock: &str, members: &str) {
        write(
            &root.join(PYPROJECT_TOML),
            &format!("[tool.uv.workspace]\nmembers = {members}\n\n[tool.uv.sources]\nx = 1\n"),
        );
        project(&root.join("a"), "a", "");
        project(&root.join("b"), "B", "");
        write(&root.join(UV_LOCK), lock);
    }

    #[test]
    fn scoped_lock_hash_follows_the_members_dependencies() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        workspace(root, LOCK, "[\"a\", \"b\"]");
        let (a, b) = (root.join("a"), root.join("b"));
        let hash = |task: &Path| scoped_content_hash(task, &root.join(UV_LOCK));
        let (a_before, b_before) = (hash(&a).unwrap(), hash(&b).unwrap());
        assert_ne!(a_before, b_before);

        // a package only b reaches
        write(&root.join(UV_LOCK), &LOCK.replace("1.16.0", "1.17.0"));
        assert_eq!(hash(&a).unwrap(), a_before);
        assert_ne!(hash(&b).unwrap(), b_before);

        // a package a reaches
        write(&root.join(UV_LOCK), &LOCK.replace("2.32.0", "2.33.0"));
        assert_ne!(hash(&a).unwrap(), a_before);
        assert_eq!(hash(&b).unwrap(), b_before);

        // a new member
        write(
            &root.join(UV_LOCK),
            &format!(
                "{}\n[[package]]\nname = \"c\"\nversion = \"0.1.0\"\nsource = {{ editable = \"c\" }}\n",
                LOCK.replace("[\"a\", \"b\"]", "[\"a\", \"b\", \"c\"]")
            ),
        );
        assert_eq!(hash(&a).unwrap(), a_before);
        assert_eq!(hash(&b).unwrap(), b_before);

        // anything outside the package list
        write(&root.join(UV_LOCK), &LOCK.replace(">=3.12", ">=3.13"));
        assert_ne!(hash(&a).unwrap(), a_before);
        assert_ne!(hash(&b).unwrap(), b_before);
    }

    #[test]
    fn scoped_lock_hash_covers_packages_only_the_workspace_locks() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        // A root without [project] locks its dependency groups for every member.
        let lock = format!(
            "{LOCK}\n[[package]]\nname = \"pytest\"\nversion = \"8.0.0\"\nsource = {{ registry = \"https://pypi.org/simple\" }}\ndependencies = [{{ name = \"six\" }}]\n"
        );
        workspace(root, &lock, "[\"a\", \"b\"]");
        let hash = || scoped_content_hash(&root.join("a"), &root.join(UV_LOCK)).unwrap();
        let before = hash();
        write(&root.join(UV_LOCK), &lock.replace("8.0.0", "8.1.0"));
        assert_ne!(hash(), before);
    }

    #[test]
    fn scoped_lock_hash_covers_root_group_packages_a_member_also_requires() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        let lock = LOCK.replace(
            "members = [\"a\", \"b\"]\n",
            "members = [\"a\", \"b\"]\n\n[manifest.dependency-groups]\ndev = [{ name = \"six\" }]\n",
        );
        workspace(root, &lock, "[\"a\", \"b\"]");
        // b requires six too, so a member reaches it, but a's environment holds it as well
        let hash = || scoped_content_hash(&root.join("a"), &root.join(UV_LOCK)).unwrap();
        let before = hash();
        write(&root.join(UV_LOCK), &lock.replace("1.16.0", "1.17.0"));
        assert_ne!(hash(), before);
    }

    #[test]
    fn scoped_lock_hash_falls_back_to_the_whole_file() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        workspace(root, LOCK, "[\"a\", \"b\"]");
        let lock = root.join(UV_LOCK);
        // the workspace root, not a member
        assert_eq!(scoped_content_hash(root, &lock), None);
        // a directory outside the workspace
        assert_eq!(scoped_content_hash(&root.join("elsewhere"), &lock), None);
        // a project the lockfile does not list
        project(&root.join("d"), "d", "");
        assert_eq!(scoped_content_hash(&root.join("d"), &lock), None);
        // a lockfile that is a link to another workspace's
        #[cfg(unix)]
        {
            let other = tempdir().unwrap();
            write(&other.path().join(UV_LOCK), LOCK);
            let link = root.join("link");
            std::os::unix::fs::symlink(other.path(), &link).unwrap();
            assert_eq!(
                scoped_content_hash(&root.join("a"), &link.join(UV_LOCK)),
                None
            );
        }
        // a lockfile that does not parse
        write(&lock, "not = [valid");
        assert_eq!(scoped_content_hash(&root.join("a"), &lock), None);
        // some other file
        assert_eq!(
            scoped_content_hash(&root.join("a"), &root.join("a").join(PYPROJECT_TOML)),
            None
        );
    }

    #[test]
    fn scoped_manifest_hash_ignores_the_member_list() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        workspace(root, LOCK, "[\"a\", \"b\"]");
        let manifest = root.join(PYPROJECT_TOML);
        let hash = || scoped_content_hash(&root.join("a"), &manifest).unwrap();
        let before = hash();

        write(
            &manifest,
            "[tool.uv.workspace]\nmembers = [\"a\", \"b\", \"c\"]\nexclude = [\"d\"]\n\n[tool.uv.sources]\nx = 1\n",
        );
        assert_eq!(hash(), before);

        write(
            &manifest,
            "[tool.uv.workspace]\nmembers = [\"a\", \"b\"]\n\n[tool.uv.sources]\nx = 2\n",
        );
        assert_ne!(hash(), before);

        // a task whose own project leaves the workspace
        write(
            &manifest,
            "[tool.uv.workspace]\nmembers = [\"b\"]\n\n[tool.uv.sources]\nx = 1\n",
        );
        assert_eq!(scoped_content_hash(&root.join("a"), &manifest), None);
        write(
            &manifest,
            "[tool.uv.workspace]\nmembers = [\"a\", \"b\"]\nexclude = [\"a\"]\n",
        );
        assert_eq!(scoped_content_hash(&root.join("a"), &manifest), None);

        // a member the lockfile does not list yet
        project(&root.join("d"), "d", "");
        write(
            &manifest,
            "[tool.uv.workspace]\nmembers = [\"a\", \"b\", \"d\"]\n",
        );
        assert_eq!(scoped_content_hash(&root.join("d"), &manifest), None);

        // a manifest of a project that is not a workspace root
        assert_eq!(
            scoped_content_hash(&root.join("a"), &root.join("b").join(PYPROJECT_TOML)),
            None
        );
    }

    #[test]
    fn ignores_projects_without_a_uv_workspace() {
        let temp = tempdir().unwrap();
        project(temp.path(), "standalone", "");

        assert!(
            UvWorkspaceProvider
                .discover(temp.path())
                .unwrap()
                .is_empty()
        );
    }

    /// A project can ship the manifest as a link to a file of the user's, and
    /// a TOML error quotes the failing line.
    #[test]
    #[cfg(unix)]
    fn does_not_quote_a_linked_manifest() {
        let temp = tempdir().unwrap();
        // resolved, as the working directory mise starts from is
        let temp = temp.path().canonicalize().unwrap();
        let (home, root) = (temp.join("home"), temp.join("project"));
        write(&home.join("netrc"), "password s3cr3t\n");
        let report = |root: &Path| {
            let error = UvWorkspaceProvider.discover(root).unwrap_err();
            format!("{error:#}")
        };

        // the project's own file is quoted
        write(&root.join(PYPROJECT_TOML), "password s3cr3t\n");
        assert!(report(&root).contains("s3cr3t"));

        fs::remove_file(root.join(PYPROJECT_TOML)).unwrap();
        std::os::unix::fs::symlink(home.join("netrc"), root.join(PYPROJECT_TOML)).unwrap();
        let linked = report(&root);
        assert!(!linked.contains("s3cr3t"), "{linked}");
        assert!(linked.contains("line 1, column 10: "), "{linked}");
    }
}
