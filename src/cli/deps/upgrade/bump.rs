//! Plan edits against the original bytes. The lockfile resolver still owns
//! dependency selection, including features, peers and workspace links.
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures_util::{StreamExt, TryStreamExt, stream};
use itertools::Itertools;
use jdx_err::{Result, WrapErr, bail};
use semver::{Version, VersionReq};
use serde::Serialize;
use serde_json::value::RawValue;
use toml_edit::{Document, Item, TableLike};

use super::ProjectLock;
use super::clauses::Clause;
use super::exempt::Raised;
use crate::backend::{crates_io_versions, npm_package_versions};
use crate::task::workspace::{WorkspaceProvider, cargo::CargoWorkspaceProvider};

#[derive(Debug)]
pub(super) struct Requirement {
    pub name: String,
    pub current: String,
    /// Where the manifest has it, quotes included.
    pub span: Range<usize>,
}

fn workspace_aliases(text: &str) -> Result<BTreeMap<String, String>> {
    let doc = Document::parse(text)?;
    let mut result = BTreeMap::new();
    if let Some(deps) = doc
        .get("workspace")
        .and_then(|w| w.get("dependencies"))
        .and_then(Item::as_table_like)
    {
        for (alias, spec) in deps.iter() {
            let name = spec.get("package").and_then(Item::as_str).unwrap_or(alias);
            result.insert(alias.to_owned(), name.to_owned());
        }
    }
    Ok(result)
}

fn cargo_requirements(
    text: &str,
    workspace: &BTreeMap<String, String>,
    excluded: &mut BTreeSet<String>,
) -> Result<Vec<Requirement>> {
    let doc = Document::parse(text)?;
    let root = doc.as_table();
    let mut requirements = vec![];
    let mut aliases = BTreeMap::<String, BTreeSet<String>>::new();
    let tables = std::iter::once(root as &dyn TableLike)
        .chain(root.get("workspace").and_then(Item::as_table_like))
        .chain(
            root.get("target")
                .and_then(Item::as_table_like)
                .into_iter()
                .flat_map(|t| t.iter().filter_map(|(_, v)| v.as_table_like())),
        );
    for table in tables {
        for section in ["dependencies", "build-dependencies", "dev-dependencies"] {
            let Some(deps) = table.get(section).and_then(Item::as_table_like) else {
                continue;
            };
            for (alias, value) in deps.iter() {
                if value.get("workspace").and_then(Item::as_bool) == Some(true) {
                    if let Some(name) = workspace.get(alias) {
                        aliases
                            .entry(name.clone())
                            .or_default()
                            .insert(alias.into());
                    }
                    continue;
                }
                if ["git", "path", "registry", "registry-index"]
                    .iter()
                    .any(|key| value.get(key).is_some())
                {
                    continue;
                }
                let name = value.get("package").and_then(Item::as_str).unwrap_or(alias);
                aliases.entry(name.into()).or_default().insert(alias.into());
                let version = value.get("version").unwrap_or(value);
                if let (Some(current), Some(span)) = (version.as_str(), version.span()) {
                    requirements.push(Requirement {
                        name: name.into(),
                        current: current.into(),
                        span,
                    });
                }
            }
        }
    }
    // Cargo forbids resolving two aliases to the same package version.
    // Keep intentional parallel release lines such as tera and tera1.
    // An inherited alias also protects the requirement in the root.
    excluded.extend(
        aliases
            .into_iter()
            .filter(|(_, keys)| keys.len() > 1)
            .map(|(name, _)| name),
    );
    Ok(requirements)
}

fn npm_requirements(text: &str) -> Result<Vec<Requirement>> {
    let doc: BTreeMap<String, &RawValue> = serde_json::from_str(text)?;
    let mut requirements = vec![];
    let mut sections: Vec<_> = [
        "dependencies",
        "devDependencies",
        "optionalDependencies",
        "resolutions",
        "overrides",
    ]
    .into_iter()
    .filter_map(|section| doc.get(section).copied())
    .collect();
    for manager in ["pnpm", "aube"] {
        if let Some(config) = doc.get(manager)
            && let Ok(options) = serde_json::from_str::<BTreeMap<String, &RawValue>>(config.get())
            && let Some(overrides) = options.get("overrides")
        {
            sections.push(*overrides);
        }
    }
    for deps in sections {
        let values: BTreeMap<String, &RawValue> = serde_json::from_str(deps.get())?;
        for (name, raw) in values {
            let Ok(current) = serde_json::from_str::<String>(raw.get()) else {
                continue;
            };
            // RawValue borrows the original JSON including its quotes.
            let start = raw.get().as_ptr() as usize - text.as_ptr() as usize;
            requirements.push(Requirement {
                name,
                current,
                span: start..start + raw.get().len(),
            });
        }
    }
    Ok(requirements)
}

fn simple_range(range: &str) -> Option<(&str, Version, usize)> {
    let numbers = range.strip_prefix(['=', '^', '~']).unwrap_or(range);
    let prefix = &range[..range.len() - numbers.len()];
    let parts = numbers.split('.').count();
    let version = match parts {
        1 => format!("{numbers}.0.0"),
        2 => format!("{numbers}.0"),
        3 => numbers.into(),
        _ => return None,
    };
    let version = Version::parse(&version).ok()?;
    (version.pre.is_empty() && version.build.is_empty()).then_some((prefix, version, parts))
}

fn bump(range: &str, target: &Version, cargo: bool) -> Option<(String, bool)> {
    let (prefix, old, parts) = simple_range(range)?;
    if target <= &old {
        return None;
    }
    let compatible = VersionReq::parse(&format!("^{old}")).ok()?.matches(target);
    let next = if cargo && prefix.is_empty() {
        if VersionReq::parse(range).ok()?.matches(target) {
            return None;
        }
        match (target.major, target.minor) {
            (0, 0) => target.to_string(),
            (0, m) => format!("0.{m}"),
            (m, _) => m.to_string(),
        }
    } else {
        let version = target
            .to_string()
            .split('.')
            .take(parts)
            .collect::<Vec<_>>()
            .join(".");
        format!("{prefix}{version}")
    };
    (next != range).then_some((next, !compatible))
}

/// The newest of `versions` that is no prerelease, for a requirement to name.
/// That leaves out build metadata, which a requirement ignores: toml's
/// `1.1.2+spec-1.1.0` is its 1.1.2.
fn newest(versions: impl Iterator<Item = String>) -> Option<Version> {
    versions
        .filter_map(|version| Version::parse(&version).ok())
        .filter(|version| version.pre.is_empty())
        .max()
        .map(|version| Version::new(version.major, version.minor, version.patch))
}

#[derive(Debug, Serialize)]
pub(super) struct Change {
    pub path: PathBuf,
    pub name: String,
    pub from: String,
    pub to: String,
    /// The path of a Go module's new major version, where it has another.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to_name: Option<String>,
    pub breaking: bool,
}

impl std::fmt::Display for Change {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}: {} {} -> {}{}",
            self.path.display(),
            self.name,
            self.from,
            self.to_name
                .as_ref()
                .map(|name| format!("{name} "))
                .unwrap_or_default(),
            self.to
        )
    }
}

#[derive(Debug, Default)]
pub(super) struct Plan {
    pub changes: Vec<Change>,
    files: BTreeMap<PathBuf, (String, String)>,
    /// What `ProjectLock::raised` is for the update.
    pub raised: Option<Arc<Raised>>,
}

fn valid_name(name: &str, cargo: bool) -> bool {
    let valid = |s: &str| {
        !s.is_empty()
            && !s.starts_with(['.', '-'])
            && s.bytes().all(|b| {
                b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-') || !cargo && b == b'.'
            })
    };
    if !cargo && let Some((scope, package)) = name.strip_prefix('@').and_then(|s| s.split_once('/'))
    {
        return valid(scope) && valid(package);
    }
    valid(name)
}

#[derive(serde::Deserialize)]
struct Member {
    name: Option<String>,
}

// A member with its own lockfile edits only its own manifest. Its
// siblings are still local dependencies, including bare semver links.
fn npm_registry_root<'a>(root: &'a Path, excluded: &mut BTreeSet<String>) -> Result<&'a Path> {
    let Some(workspace) = root
        .ancestors()
        .find(|dir| aube::embed::is_workspace_project_root(dir))
    else {
        return Ok(root);
    };
    if workspace == root {
        return Ok(root);
    }
    let mut dirs = super::aube_members(workspace)?;
    if !dirs.contains(&root.canonicalize()?) {
        return Ok(root);
    }
    if workspace.join("package.json").exists() {
        dirs.push(workspace.to_owned());
    }
    for dir in dirs {
        let path = dir.join("package.json");
        if !path.symlink_metadata()?.is_file()
            || !dunce::canonicalize(&path)?.starts_with(workspace)
        {
            bail!(
                "refusing to read linked or external manifest {}",
                path.display()
            );
        }
        let member: Member = serde_json::from_slice(&std::fs::read(path)?)?;
        excluded.extend(member.name);
    }
    Ok(workspace)
}

// Workspace providers can return the root as "." or use a Windows
// verbatim path. Validate each file before collecting canonical edit paths.
pub(super) fn checked_manifests(
    root: &Path,
    paths: impl IntoIterator<Item = PathBuf>,
) -> Result<BTreeSet<PathBuf>> {
    let mut manifests = BTreeSet::new();
    for path in paths {
        if !path.symlink_metadata()?.is_file() {
            bail!("refusing to bump linked manifest {}", path.display());
        }
        let canonical = dunce::canonicalize(&path)?;
        if !canonical.starts_with(root) {
            bail!("refusing to bump external manifest {}", path.display());
        }
        manifests.insert(canonical);
    }
    Ok(manifests)
}

fn bump_manifests(root: &Path, cargo: bool) -> Result<BTreeSet<PathBuf>> {
    let mut paths = vec![];
    if cargo {
        paths.push(root.join("Cargo.toml"));
        for project in CargoWorkspaceProvider.discover(root)? {
            paths.push(root.join(project.root).join("Cargo.toml"));
        }
    } else {
        paths.push(root.join("package.json"));
        if aube::embed::is_workspace_project_root(root) {
            let members = super::aube_members(root)?.into_iter();
            paths.extend(members.map(|dir| dir.join("package.json")));
        }
    }
    checked_manifests(root, paths)
}

/// The requirements a bump could raise, read from the manifests without
/// looking anything up.
pub(super) struct Requirements {
    /// Each manifest's path, text and requirements.
    pub inputs: Vec<(PathBuf, String, Vec<Requirement>)>,
    names: BTreeSet<String>,
    root: PathBuf,
    pub registry_root: PathBuf,
}

impl ProjectLock {
    /// The packages a bump could raise, as `requirements` reads them.
    pub(super) fn requirement_names(&self) -> Result<BTreeSet<String>> {
        match self.provider {
            "uv" => return self.uv_requirement_names(),
            "poetry" => return self.poetry_requirement_names(),
            "bundler" => return self.gem_requirement_names(),
            _ => {}
        }
        Ok(self.requirements_matching(&[], true)?.names)
    }

    /// Every package the manifests require from a registry, whatever its
    /// range: the ones a lockfile refresh can move.
    pub(in crate::cli) fn dependency_names(&self) -> Result<BTreeSet<String>> {
        Ok(self.dependencies()?.names)
    }

    /// What the manifests require from a registry, whatever its range.
    pub(super) fn dependencies(&self) -> Result<Requirements> {
        self.requirements_matching(&[], false)
    }

    fn requirements(&self, selected: &[String]) -> Result<Requirements> {
        self.requirements_matching(selected, true)
    }

    /// The requirements in the manifests; with `bumpable`, only those whose
    /// range a bump knows how to raise.
    fn requirements_matching(&self, selected: &[String], bumpable: bool) -> Result<Requirements> {
        let cargo = self.provider == "cargo";
        let mut inputs = vec![];
        let mut names = BTreeSet::new();
        let mut excluded = BTreeSet::new();
        let project = dunce::canonicalize(self.manifest.parent().unwrap())?;
        let root = project.as_path();
        let manifests = bump_manifests(root, cargo)?;
        let (workspace, registry_root) = if cargo {
            (
                workspace_aliases(&std::fs::read_to_string(root.join("Cargo.toml"))?)?,
                root,
            )
        } else {
            (BTreeMap::new(), npm_registry_root(root, &mut excluded)?)
        };
        let registry_root = registry_root.to_owned();
        for path in manifests {
            let text = std::fs::read_to_string(&path)?;
            let mut deps = if cargo {
                // Parallel release lines such as tera and tera1 stay out of a
                // bump, but a lockfile refresh can still move them.
                let mut parallel = BTreeSet::new();
                let deps = cargo_requirements(&text, &workspace, &mut parallel)?;
                if bumpable {
                    excluded.extend(parallel);
                }
                deps
            } else {
                excluded.extend(serde_json::from_str::<Member>(&text)?.name);
                npm_requirements(&text)?
            };
            deps.retain(|dep| {
                valid_name(&dep.name, cargo)
                    && (!bumpable || simple_range(&dep.current).is_some())
                    && (selected.is_empty() || selected.contains(&dep.name))
            });
            names.extend(deps.iter().map(|d| d.name.clone()));
            inputs.push((path, text, deps));
        }
        // Collect all exclusions before sending any name to a registry.
        names.retain(|name| !excluded.contains(name));
        for (_, _, deps) in &mut inputs {
            deps.retain(|dep| names.contains(&dep.name));
        }
        for name in selected {
            if !names.contains(name) {
                bail!("no supported requirement for {name}")
            }
        }
        Ok(Requirements {
            inputs,
            names,
            root: project,
            registry_root,
        })
    }

    /// The releases of `name` old enough to take.
    pub(super) async fn eligible_versions(
        &self,
        name: &str,
        env: &BTreeMap<String, String>,
        removed: &BTreeSet<String>,
        registry_root: &Path,
    ) -> Result<Vec<String>> {
        let versions = if self.provider == "cargo" {
            crates_io_versions(name).await
        } else {
            npm_package_versions(env, removed, registry_root, name).await
        }
        .wrap_err_with(|| format!("looking up {name}"))?;
        Ok(versions
            .into_iter()
            .filter(|v| {
                self.cutoff.is_none_or(|cutoff| {
                    cutoff >= jiff::Timestamp::now()
                        || self.age_exclude.contains(name)
                        || self.is_fix(name, &v.version)
                        || v.created_at
                            .as_ref()
                            .and_then(|d| d.parse::<jiff::Timestamp>().ok())
                            .is_some_and(|d| d <= cutoff)
                })
            })
            .map(|v| v.version)
            .collect())
    }

    pub(super) async fn plan(
        &self,
        selected: &[String],
        env: &BTreeMap<String, String>,
        removed: &BTreeSet<String>,
    ) -> Result<Plan> {
        match self.provider {
            "uv" => return self.plan_uv(selected, env, removed).await,
            "poetry" => return self.plan_poetry(selected, env, removed),
            "bundler" => return self.plan_gems(selected, env, removed).await,
            _ => {}
        }
        let cargo = self.provider == "cargo";
        let Requirements {
            inputs,
            mut names,
            root,
            registry_root,
        } = self.requirements(selected)?;
        names.retain(|name| !self.limits.excludes(name));
        let (root, registry_root) = (root.as_path(), registry_root.as_path());
        let eligible: BTreeMap<_, _> = stream::iter(names)
            .map(|name| async move {
                let eligible = self
                    .eligible_versions(&name, env, removed, registry_root)
                    .await?
                    .into_iter()
                    .filter(|version| self.limits.allows(&name, version))
                    .collect_vec();
                Ok::<_, jdx_err::Report>((name, eligible))
            })
            .buffer_unordered(8)
            .try_collect()
            .await?;
        let mut plan = Plan::default();
        for (path, text, mut deps) in inputs {
            let mut result = text.clone();
            deps.sort_by_key(|dep| std::cmp::Reverse(dep.span.start));
            for dep in deps {
                let versions = eligible.get(&dep.name).into_iter().flatten();
                let versions =
                    versions.filter(|version| self.may_bump_to(&dep.name, &dep.current, version));
                if let Some(target) = newest(versions.cloned())
                    && let Some((to, breaking)) = bump(&dep.current, &target, cargo)
                {
                    let quote = &text[dep.span.start..dep.span.start + 1];
                    result.replace_range(dep.span, &format!("{quote}{to}{quote}"));
                    plan.changes.push(Change {
                        path: path.strip_prefix(root)?.into(),
                        name: dep.name,
                        from: dep.current,
                        to,
                        to_name: None,
                        breaking,
                    });
                }
            }
            if result != text {
                plan.files.insert(path, (text, result));
            }
        }
        Ok(plan)
    }
}

fn check_unchanged(path: &Path, expected: &str) -> Result<()> {
    // One that is gone has changed too.
    if !path.symlink_metadata().is_ok_and(|m| m.is_file())
        || dunce::canonicalize(path)? != path
        || std::fs::read_to_string(path)? != expected
    {
        bail!("{} changed while upgrading dependencies", path.display())
    }
    Ok(())
}

/// Refuses when one of the symlinks `links` no longer leads to its target.
pub(super) fn check_links(links: &BTreeMap<PathBuf, PathBuf>) -> Result<()> {
    for (path, target) in links {
        if dunce::canonicalize(path).ok().as_ref() != Some(target) {
            bail!("{} changed while upgrading dependencies", path.display())
        }
    }
    Ok(())
}

#[derive(Default)]
struct Edits<'a>(Vec<(&'a Path, &'a str, &'a str)>);

impl<'a> Edits<'a> {
    fn apply(files: &'a BTreeMap<PathBuf, (String, String)>) -> Result<Self> {
        // Even untouched inputs can invalidate the resolver's output.
        // Preflight the entire snapshot before writing the first file.
        for (path, (old, _)) in files {
            check_unchanged(path, old)?;
        }
        let mut edited = Self::default();
        for (path, (old, new)) in files {
            if old != new {
                check_unchanged(path, old)?;
                // A failed directory sync can report an error after the rename.
                edited.0.push((path, old, new));
                crate::file::write_atomic(path, new)?;
            }
        }
        Ok(edited)
    }

    fn commit(mut self) {
        self.0.clear();
    }
}

pub(super) fn commit(files: &BTreeMap<PathBuf, (String, String)>) -> Result<()> {
    Edits::apply(files)?.commit();
    Ok(())
}

/// Runs `f` while `files` read as they do after their edits, and puts them
/// back.
pub(super) fn with_edits(
    files: &BTreeMap<PathBuf, (String, String)>,
    f: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let edited = Edits::apply(files)?;
    let result = f();
    drop(edited);
    result?;
    for (path, (old, _)) in files {
        check_unchanged(path, old)?;
    }
    Ok(())
}

impl Drop for Edits<'_> {
    fn drop(&mut self) {
        for (path, old, new) in self.0.drain(..).rev() {
            if let Err(err) =
                check_unchanged(path, new).and_then(|()| crate::file::write_atomic(path, old))
            {
                warn!("failed to restore {}: {err:#}", path.display());
            }
        }
    }
}

/// The part of `text` at `range`, with the versions of some clauses in it
/// replaced.
pub(super) fn edited(text: &str, range: &Range<usize>, raised: &[(&Clause, String)]) -> String {
    let mut part = text[range.clone()].to_string();
    for (clause, version) in raised.iter().rev() {
        let span = clause.span.start - range.start..clause.span.end - range.start;
        part.replace_range(span, version);
    }
    part
}

impl Plan {
    /// Makes `edits` to the manifest at `path`, whose contents are `text`.
    pub(super) fn edit(&mut self, path: &Path, text: &str, mut edits: Vec<(Range<usize>, String)>) {
        edits.sort_by_key(|(span, _)| std::cmp::Reverse(span.start));
        let mut result = text.to_string();
        for (span, replacement) in edits {
            result.replace_range(span, &replacement);
        }
        if result != text {
            self.files.insert(path.into(), (text.into(), result));
        }
    }

    /// The manifests the plan rewrites, as (before, after) by absolute path.
    pub(super) fn files(&self) -> &BTreeMap<PathBuf, (String, String)> {
        &self.files
    }

    /// The same, for a plan that edits files by itself.
    pub(super) fn into_files(self) -> BTreeMap<PathBuf, (String, String)> {
        self.files
    }

    pub(super) fn planned_changes(&self) -> Vec<super::PlannedChange> {
        self.changes
            .iter()
            .map(|change| super::PlannedChange {
                path: change.path.clone(),
                name: change.name.clone(),
                from: change.from.clone(),
                to: change.to.clone(),
                shown: None,
                release: None,
                planner: None,
            })
            .collect()
    }

    /// Writes the new requirements and refreshes the lockfile to match.
    /// Returns the Cargo.lock a release age check verified.
    pub(super) async fn apply(
        &self,
        lock: &ProjectLock,
        pr: Option<(&Path, &BTreeSet<PathBuf>)>,
    ) -> Result<Option<(PathBuf, String)>> {
        lock.check_files()?;
        // Bundler's lockfile is written last, and only over the one it read. uv and
        // Poetry write theirs only when they are done.
        let isolated =
            lock.verifies_cargo() || matches!(lock.provider, "bundler" | "uv" | "poetry");
        let original = if isolated {
            None
        } else {
            Some(std::fs::read(&lock.lockfile)?)
        };
        let edited = Edits::apply(&self.files)?;
        let lock = &ProjectLock {
            raised: self.raised.clone(),
            ..lock.clone()
        };
        let result = super::run_updates(std::slice::from_ref(lock), &[], pr).await;
        let verified = match result {
            Ok(verified) => verified,
            Err(err) => {
                if let Some(original) = original {
                    if let Ok(meta) = lock.lockfile.symlink_metadata()
                        && !meta.is_file()
                    {
                        bail!("refusing to restore over {}", lock.lockfile.display());
                    }
                    if std::fs::read(&lock.lockfile).ok().as_ref() != Some(&original) {
                        crate::file::write_atomic(&lock.lockfile, original)?;
                    }
                }
                return Err(err);
            }
        };
        edited.commit();
        Ok(verified)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    #[test]
    fn a_symlink_has_to_lead_where_it_did() -> Result<()> {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir()?;
        let root = dunce::canonicalize(dir.path())?;
        let [link, one, two] = ["link", "one", "two"].map(|name| root.join(name));
        std::fs::write(&one, "")?;
        std::fs::write(&two, "")?;
        symlink(&one, &link)?;
        let links = BTreeMap::from([(link.clone(), one)]);
        check_links(&links)?;
        std::fs::remove_file(&link)?;
        assert!(check_links(&links).is_err());
        symlink(&two, &link)?;
        assert!(check_links(&links).is_err());
        Ok(())
    }

    #[test]
    fn workspace_edit_paths_are_canonical_and_unique() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = dunce::canonicalize(temp.path())?;
        let member = root.join("member");
        std::fs::create_dir(&member)?;
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname='root'\n[workspace]\nmembers=['member']",
        )?;
        std::fs::write(member.join("Cargo.toml"), "[package]\nname='member'")?;
        std::fs::write(
            root.join("package.json"),
            r#"{"name":"root","workspaces":["member"]}"#,
        )?;
        std::fs::write(
            member.join("package.json"),
            r#"{"name":"member","version":"1.0.0"}"#,
        )?;
        std::fs::write(
            root.join(".npmrc"),
            "registry=https://registry.example.test/",
        )?;
        let mut excluded = BTreeSet::new();
        assert_eq!(npm_registry_root(&member, &mut excluded)?, root);
        assert!(excluded.contains("root"));
        for (cargo, manifest) in [(true, "Cargo.toml"), (false, "package.json")] {
            let paths = bump_manifests(&root, cargo)?;
            assert_eq!(
                paths,
                BTreeSet::from([root.join(manifest), member.join(manifest)])
            );
            for path in paths {
                assert!(path.strip_prefix(&root).is_ok());
                assert_eq!(path.as_os_str(), dunce::canonicalize(&path)?.as_os_str());
            }
        }
        Ok(())
    }

    #[test]
    fn requirements_keep_their_shape() {
        let v = Version::new(2, 3, 4);
        assert_eq!(bump("2", &v, true), None);
        assert_eq!(bump("1.2", &v, true), Some(("2".into(), true)));
        assert_eq!(bump("~2.1.0", &v, false), Some(("~2.3.4".into(), false)));
        assert_eq!(bump("1", &v, false), Some(("2".into(), true)));
        assert_eq!(bump("workspace:*", &v, false), None);
        assert_eq!(bump(">=1, <2", &v, true), None);
        assert_eq!(
            bump("0.1", &Version::new(0, 2, 4), true),
            Some(("0.2".into(), true))
        );
    }
    #[test]
    fn releases_with_build_metadata_count() {
        let newest = |versions: &[&str]| newest(versions.iter().map(|v| v.to_string()));
        let toml = newest(&["0.8.23", "0.9.12+spec-1.1.0", "1.1.2+spec-1.1.0"]).unwrap();
        assert_eq!(bump("0.8", &toml, true).unwrap(), ("1".to_string(), true));
        assert_eq!(bump("^0.8.2", &toml, true).unwrap().0, "^1.1.2");
        assert_eq!(bump("1", &toml, true), None);
        assert_eq!(newest(&["1.0.0", "2.0.0-rc.1+build"]).unwrap().major, 1);
    }

    #[test]
    fn preserves_parallel_cargo_release_lines() {
        let text = "[dependencies]\ntera='2'\ntera1={package='tera', version='1'}";
        let mut excluded = BTreeSet::new();
        cargo_requirements(text, &BTreeMap::new(), &mut excluded).unwrap();
        assert!(excluded.contains("tera"));

        let workspace = workspace_aliases(
            "[workspace.dependencies]\ncurrent = { package = 'tera', version = '2' }",
        )
        .unwrap();
        let member = "[dependencies]\ncurrent.workspace=true\ntera1={package='tera', version='1'}";
        excluded.clear();
        cargo_requirements(member, &workspace, &mut excluded).unwrap();
        assert!(excluded.contains("tera"));
    }

    #[test]
    fn nested_overrides_keep_their_original_spans() {
        let text = r#"{"pnpm":{"overrides":{"a":"^1","b":{"other":"2"}}},"aube":{"overrides":{"c":"~3"}}}"#;
        let deps = npm_requirements(text).unwrap();
        assert_eq!(deps.len(), 2);
        assert_eq!(&text[deps[0].span.clone()], r#""^1""#);
        assert_eq!(&text[deps[1].span.clone()], r#""~3""#);
    }

    #[test]
    fn selects_only_registry_dependencies() {
        let text = "[workspace.dependencies]\na={package='real', version='1'}\nb={path='b',version='2'}\n[target.'cfg(unix)'.build-dependencies]\nc='3'";
        let deps = cargo_requirements(text, &BTreeMap::new(), &mut BTreeSet::new()).unwrap();
        assert_eq!(deps.len(), 2);
        assert_eq!(deps[0].name, "real");
        assert_eq!(&text[deps[0].span.clone()], "'1'");
        let text = r#"{"version":"1","devDependencies":{"@org/pkg":"^1.0.0"}}"#;
        let deps = npm_requirements(text).unwrap();
        assert_eq!(&text[deps[0].span.clone()], r#""^1.0.0""#);
    }
}
