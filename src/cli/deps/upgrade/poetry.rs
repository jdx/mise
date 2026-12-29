//! Raises the requirements in a Poetry project's `pyproject.toml`, in both the
//! ways Poetry reads them: `[project]`, as Python's own specifications have it,
//! and `[tool.poetry]`, with Poetry's own constraints.
//!
//! As for uv, Poetry finds the newer releases itself, from a copy of the project
//! in which the requirements do not stop at a version.
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use itertools::Itertools;
use jdx_err::{Result, WrapErr, bail};
use serde::Deserialize;
use toml_edit::{Array, Document, DocumentMut, Item, Table, TableLike, Value};

use super::python::{self, Manifests, Requirement, normalize};
use super::{ProjectLock, bump};

/// Where a dependency that is in no package index is.
const PLACES: [&str; 5] = ["path", "file", "directory", "git", "url"];

/// What poetry.lock says about itself.
#[derive(Deserialize)]
struct Lock {
    #[serde(default)]
    package: Vec<Locked>,
}

#[derive(Deserialize)]
struct Locked {
    name: String,
    version: String,
    source: Option<Source>,
}

#[derive(Deserialize)]
struct Source {
    #[serde(rename = "type")]
    kind: String,
}

impl Lock {
    fn parse(text: &str) -> Result<Self> {
        toml::from_str(text).wrap_err("reading poetry.lock")
    }

    fn versions(&self, name: &str) -> Vec<&str> {
        let packages = self.package.iter();
        let packages = packages.filter(|package| normalize(&package.name) == name);
        packages.map(|package| package.version.as_str()).collect()
    }
}

/// The packages the poetry.lock in `text` holds, but for those in a directory.
pub(super) fn locked_names(text: &str) -> Result<BTreeSet<String>> {
    let packages = Lock::parse(text)?.package.into_iter();
    let is_directory = |package: &Locked| {
        let source = package.source.as_ref();
        source.is_some_and(|source| source.kind == "directory")
    };
    let others = packages.filter(|package| !is_directory(package));
    Ok(others.map(|package| normalize(&package.name)).collect())
}

/// A table of `[tool.poetry]` that holds requirements.
struct Required<'a> {
    table: &'a dyn TableLike,
    /// The packages that the same group has in `[project]` or
    /// `[dependency-groups]`. With any, the table only adds to those, and Poetry
    /// does not read the other ones in it.
    names: BTreeSet<String>,
    /// It does read the others that are optional, or the ones that are not, when
    /// `[project]` has only the other kind and says that it is not complete.
    others: Option<bool>,
}

impl Required<'_> {
    fn reads(&self, name: &str, dependency: &Item) -> bool {
        let table = dependency.as_table_like();
        let optional = table.and_then(|table| table.get("optional")?.as_bool());
        self.names.is_empty()
            || self.names.contains(name)
            || self.others == Some(optional.unwrap_or_default())
    }
}

fn requirement_tables(root: &dyn TableLike) -> Vec<Required<'_>> {
    let Some(poetry) = poetry_table(root) else {
        return vec![];
    };
    let names = |lists: &[&Array]| -> BTreeSet<String> {
        let texts = lists.iter().flat_map(|list| list.iter());
        let requirements = texts.filter_map(|text| Requirement::parse(text.as_str()?));
        requirements.map(|requirement| requirement.name).collect()
    };
    let project = root.get("project").and_then(Item::as_table_like);
    let get = |key: &str| project.and_then(|project| project.get(key));
    let dynamic = get("dynamic").and_then(Item::as_array);
    let mut dynamic = dynamic.into_iter().flatten().filter_map(Value::as_str);
    let is_dynamic = dynamic.any(|key| matches!(key, "dependencies" | "optional-dependencies"));
    let lists = python::project_lists(root);
    let own = get("dependencies").and_then(Item::as_array);
    let own = own.map_or(0, Array::len);
    let optional = lists.iter().map(|list| list.len()).sum::<usize>() - own;
    let mut tables = vec![];
    if let Some(table) = poetry.get("dependencies").and_then(Item::as_table_like) {
        tables.push(Required {
            table,
            names: names(&lists),
            others: (is_dynamic && (own > 0) != (optional > 0)).then_some(own > 0),
        });
    }
    let own_groups = root.get("dependency-groups").and_then(Item::as_table_like);
    let group = |name: &str| {
        let mut groups = own_groups.into_iter().flat_map(|groups| groups.iter());
        let list = groups.find(|(group, _)| normalize(group) == normalize(name));
        let list = list.and_then(|(_, list)| list.as_array());
        names(list.as_slice())
    };
    let dev = poetry.get("dev-dependencies").map(|table| ("dev", table));
    let groups = poetry.get("group").and_then(Item::as_table_like);
    let groups = groups.into_iter().flat_map(|groups| groups.iter());
    let groups = groups.filter_map(|(name, group)| Some((name, group.get("dependencies")?)));
    for (name, table) in dev.into_iter().chain(groups) {
        if let Some(table) = table.as_table_like() {
            tables.push(Required {
                table,
                names: group(name),
                others: None,
            });
        }
    }
    tables
}

/// The local packages that Poetry reads for the `pyproject.toml` in `text`, as
/// its tables have their paths.
pub(super) fn local_paths(text: &str) -> Result<Vec<String>> {
    let doc = Document::parse(text)?;
    let mut paths = vec![];
    for required in requirement_tables(doc.as_table()) {
        for (name, dependency) in required.table.iter() {
            if !required.reads(&normalize(name), dependency) {
                continue;
            }
            let mut dependency = dependency.clone();
            dependency.make_value();
            let entries = match dependency.as_value() {
                Some(Value::Array(entries)) => entries.iter().collect(),
                Some(entry) => vec![entry],
                None => vec![],
            };
            for entry in entries.into_iter().filter_map(Value::as_inline_table) {
                let places = ["path", "file", "directory"].into_iter();
                let places = places.filter_map(|key| entry.get(key)?.as_str());
                paths.extend(places.map(str::to_string));
            }
        }
    }
    Ok(paths)
}

fn poetry_table(root: &dyn TableLike) -> Option<&dyn TableLike> {
    root.get("tool")?.get("poetry")?.as_table_like()
}

fn read(lock: &ProjectLock) -> Result<Manifests> {
    let root = dunce::canonicalize(lock.manifest.parent().expect("absolute manifest path"))?;
    let path = root.join("pyproject.toml");
    bump::checked_manifests(&root, [path.clone()])?;
    let text = std::fs::read_to_string(&path)?;
    let mut manifests = Manifests::default();
    add(&mut manifests, &path, &text).wrap_err_with(|| format!("reading {}", path.display()))?;
    manifests.texts.push((path, text));
    manifests.settle(false);
    Ok(manifests)
}

fn add(manifests: &mut Manifests, path: &Path, text: &str) -> Result<()> {
    let doc = Document::parse(text)?;
    let root = doc.as_table();
    for list in python::requirement_lists(root) {
        manifests.add_list(path, text, list);
    }
    let tables = requirement_tables(root);
    let dependencies = tables.iter().flat_map(|required| {
        let dependencies = required.table.iter();
        dependencies
            .map(|(name, dependency)| (normalize(name), dependency))
            .filter(|(name, dependency)| required.reads(name, dependency))
    });
    for (name, dependency) in dependencies {
        // The versions of Python itself.
        if name == "python" {
            continue;
        }
        if dependency.is_array() || dependency.is_array_of_tables() {
            manifests.skipped.insert(name, python::SEVERAL);
            continue;
        }
        let table = dependency.as_table_like();
        if table.is_some_and(|table| PLACES.iter().any(|place| table.contains_key(place))) {
            manifests.local.insert(name);
            continue;
        }
        let version = table.map_or(Some(dependency), |table| table.get("version"));
        // One without a version adds something to a requirement in `[project]`.
        let Some(version) = version.and_then(Item::as_value) else {
            continue;
        };
        let has_marker = table.is_some_and(|table| {
            let mut keys = ["markers", "python", "platform"].iter();
            keys.any(|key| table.contains_key(key))
        });
        manifests.add_version(path, text, name, version, has_marker);
    }
    Ok(())
}

/// The project's `pyproject.toml` for Poetry to look for releases with, where
/// the packages in `relaxed` have their requirement without a ceiling.
fn relaxed(manifests: &Manifests, relaxed: &BTreeSet<&str>) -> Result<String> {
    let (path, text) = &manifests.texts[0];
    let root = path.parent().expect("absolute manifest path");
    let found = manifests.found.iter();
    let found = found.filter(|found| relaxed.contains(found.name.as_str()));
    let mut text = text.clone();
    for found in found.sorted_by_key(|found| std::cmp::Reverse(found.specifier.start)) {
        let mut any = found.without_ceiling();
        if any.is_empty() {
            // Poetry does not read `django ()`, which others do.
            any = ">=0".into();
        }
        text.replace_range(found.specifier.clone(), &any);
    }
    let mut doc: DocumentMut = text.parse()?;
    // Poetry reads the file with the license, which the copy does not have.
    if let Some(project) = doc.get_mut("project").and_then(Item::as_table_like_mut) {
        project.remove("license");
    }
    let tool = doc.entry("tool").or_insert(Item::Table(Table::new()));
    let Some(tool) = tool.as_table_like_mut() else {
        bail!("tool is not a table");
    };
    let poetry = tool.entry("poetry").or_insert(Item::Table(Table::new()));
    let Some(poetry) = poetry.as_table_like_mut() else {
        bail!("tool.poetry is not a table");
    };
    // The copy has none of the project's code.
    poetry.insert("package-mode", toml_edit::value(false));
    for key in ["dependencies", "dev-dependencies"] {
        absolute_paths(poetry.get_mut(key), root);
    }
    let groups = poetry.get_mut("group").and_then(Item::as_table_like_mut);
    for (_, group) in groups.into_iter().flat_map(|groups| groups.iter_mut()) {
        absolute_paths(group.get_mut("dependencies"), root);
    }
    Ok(doc.to_string())
}

/// Has the dependencies in a directory of the project be found from the copy.
fn absolute_paths(dependencies: Option<&mut Item>, root: &Path) {
    let absolute = |table: &mut dyn TableLike| {
        for key in ["path", "file", "directory"] {
            if let Some(path) = table.get_mut(key)
                && let Some(relative) = path.as_str()
            {
                *path = toml_edit::value(root.join(relative).to_string_lossy().into_owned());
            }
        }
    };
    let dependencies = dependencies.and_then(Item::as_table_like_mut);
    let dependencies = dependencies.into_iter().flat_map(|table| table.iter_mut());
    for (_, dependency) in dependencies {
        if let Some(several) = dependency.as_array_mut() {
            let tables = several.iter_mut().filter_map(Value::as_inline_table_mut);
            tables.for_each(|table| absolute(table));
        } else if let Some(several) = dependency.as_array_of_tables_mut() {
            several.iter_mut().for_each(|table| absolute(table));
        } else if let Some(table) = dependency.as_table_like_mut() {
            absolute(table);
        }
    }
}

impl ProjectLock {
    /// The packages a bump of a Poetry project could raise.
    pub(super) fn poetry_requirement_names(&self) -> Result<BTreeSet<String>> {
        Ok(read(self)?.names())
    }

    /// Plans raising the requirements of `selected`, or of every package.
    pub(super) fn plan_poetry(
        &self,
        selected: &[String],
        env: &BTreeMap<String, String>,
        remove: &BTreeSet<String>,
    ) -> Result<bump::Plan> {
        let manifests = read(self)?;
        let ceilings = manifests.with_ceiling(selected, &self.limits)?;
        let ceilings = python::without_other_locks(self, &manifests, ceilings);
        if ceilings.is_empty() {
            return Ok(bump::Plan::default());
        }
        let lockfile = std::fs::read_to_string(&self.lockfile)?;
        let before = Lock::parse(&lockfile)?;
        let resolved = self.resolve_poetry(&manifests, &ceilings, &lockfile, env, remove)?;
        let after = Lock::parse(&resolved)?;
        let plan = manifests.raise(
            manifests.root(),
            &ceilings,
            |name| before.versions(name),
            |name| after.versions(name),
        )?;
        if !plan.changes.is_empty() {
            self.limits.check(&self.lockfile, &lockfile, &resolved)?;
        }
        Ok(plan)
    }

    /// The lock Poetry makes of a copy of the project where the packages in
    /// `ceilings` have no ceiling.
    fn resolve_poetry(
        &self,
        manifests: &Manifests,
        ceilings: &BTreeSet<&str>,
        lockfile: &str,
        env: &BTreeMap<String, String>,
        remove: &BTreeSet<String>,
    ) -> Result<String> {
        let root = manifests.root();
        // The manifest can have the credentials of an index.
        let temp = super::private_tempdir()?;
        let dir = dunce::canonicalize(temp.path())?;
        std::fs::write(dir.join("pyproject.toml"), relaxed(manifests, ceilings)?)?;
        // The versions Poetry keeps for the packages that are not to move.
        std::fs::write(dir.join("poetry.lock"), lockfile)?;
        // The project's own settings.
        if root.join("poetry.toml").is_file() {
            std::fs::copy(root.join("poetry.toml"), dir.join("poetry.toml"))?;
        }
        let mut cmd = self.command.clone();
        // Poetry makes a virtualenv for a project it has not seen before.
        let environments = dir.join("virtualenvs").to_string_lossy().into_owned();
        cmd.env
            .insert("POETRY_VIRTUALENVS_PATH".into(), environments);
        cmd.env
            .insert("POETRY_VIRTUALENVS_IN_PROJECT".into(), "false".into());
        // It still runs in the project, so that a path in the environment leads
        // where it does for the project.
        cmd.args = vec![format!("--project={}", dir.display())];
        cmd.args.extend(["update".into(), "--lock".into()]);
        cmd.args
            .extend(ceilings.iter().map(|name| name.to_string()));
        self.configure_age(&mut cmd);
        let names = ceilings.iter().join(", ");
        debug!("looking for newer releases of {names}");
        let args = cmd.args.iter().map(String::as_str).collect_vec();
        let output = super::probe(&cmd, env, remove, root, &args)?;
        if !output.status.success() {
            // Poetry says some of what went wrong on either.
            let said = [&output.stdout, &output.stderr].map(|out| String::from_utf8_lossy(out));
            bail!(
                "poetry could not resolve newer releases of {names}: {}",
                said.iter().map(|out| out.trim()).join("\n").trim()
            );
        }
        Ok(std::fs::read_to_string(dir.join("poetry.lock"))?)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn root() -> PathBuf {
        // A drive makes it absolute on Windows.
        PathBuf::from(if cfg!(windows) {
            r"C:\project"
        } else {
            "/project"
        })
    }

    fn manifests(text: &str) -> Manifests {
        let mut manifests = Manifests::default();
        let path = &root().join("pyproject.toml");
        add(&mut manifests, path, text).unwrap();
        manifests.texts.push((path.into(), text.into()));
        manifests.settle(false);
        manifests
    }

    const PROJECT: &str = r#"
[project]
name = "demo"
dynamic = ["dependencies"]

[project.optional-dependencies]
web = [
    "httpx (>=0.27,<0.28)", # both ends
    "rich~=13.0",
]

[tool.poetry.dependencies]
python = "^3.10"
Django = "^4.2" # the site
celery = { version = "~5.3", extras = ["redis"] }
attrs = "22.*"
click = ">=8.0"
typing-extensions = "*"
local = { path = "../local" }
fork = { git = "https://example.com/fork.git" }
rich = { source = "private" }
either = "^1.0 || ^2.0"
numpy = [
    { version = "^1.0", python = "<3.12" },
    { version = "^2.0", python = ">=3.12" },
]

[tool.poetry.group.test.dependencies]
pytest = "==7.4.0"
"#;

    #[test]
    fn both_ways_to_require_a_package_are_read() {
        let manifests = manifests(PROJECT);
        let names = "attrs celery click django httpx pytest rich typing-extensions";
        assert_eq!(manifests.names().iter().join(" "), names);
        assert_eq!(manifests.skipped.keys().join(" "), "either numpy");
        assert_eq!(manifests.local.iter().join(" "), "fork local");
    }

    #[test]
    fn a_table_that_only_adds_to_a_list_requires_nothing_itself() {
        let text = r#"
[project]
dependencies = ["httpx>=0.27", "rich"]
[dependency-groups]
dev = ["pytest"]
docs = [{ include-group = "dev" }]
[tool.poetry.dependencies]
rich = "^13.0"
unread = "^1.0"
extra = { version = "^1.0", optional = true }
[tool.poetry.group.dev.dependencies]
pytest = { version = "^7.0", source = "corp" }
ignored = "^1.0"
[tool.poetry.group.docs.dependencies]
mkdocs = "^1.0"
"#;
        let names = manifests(text).names();
        assert_eq!(names.iter().join(" "), "httpx mkdocs pytest rich");
        let text = text.replace("[project]", "[project]\ndynamic = ['dependencies']");
        let names = manifests(&text).names();
        assert_eq!(names.iter().join(" "), "extra httpx mkdocs pytest rich");
    }

    #[test]
    fn requirements_are_raised_where_they_are() {
        let manifests = manifests(PROJECT);
        let ceilings = manifests.with_ceiling(&[], &Default::default()).unwrap();
        assert_eq!(
            ceilings.iter().join(" "),
            "attrs celery django httpx pytest rich"
        );
        let target = |name: &str| {
            vec![match name {
                "django" => "6.1.4",
                "celery" => "5.6.2",
                "attrs" => "25.3.0",
                "httpx" => "0.28.1",
                "pytest" => "8.4.1",
                // Within what it allows.
                "rich" => "13.9.4",
                _ => return vec![],
            }]
        };
        let plan = manifests
            .raise(manifests.root(), &ceilings, |_| vec![], target)
            .unwrap();
        let changes = plan.changes.iter();
        let changes =
            changes.map(|change| format!("{} {} {}", change.name, change.from, change.to));
        assert_eq!(
            changes.sorted().join("\n"),
            "attrs 22.* 25.*\n\
             celery ~5.3 ~5.6\n\
             django ^4.2 ^6.1\n\
             httpx >=0.27,<0.28 >=0.28,<0.29\n\
             pytest ==7.4.0 ==8.4.1"
        );
    }

    #[test]
    fn a_requirement_takes_the_releases_for_every_python() {
        let locked = ["2.0.2", "2.2.6", "2.6.0"];
        for (from, to) in [
            ("<2.1", "<2.7"),
            ("<=2.0.2", "<=2.6.0"),
            ("!=2.1,<2.1", "!=2.1,<2.7"),
            ("<2", "<3"),
            // The oldest is not for these when they take the newest.
            (">=1.26,<2", ">=2.0,<3"),
            (">=1.26,<2.1", ""),
            ("~=2.0.1", ""),
            ("<2.7", ""),
        ] {
            let manifests = manifests(&format!(
                "[project]\nname = 'app'\ndependencies = ['numpy {from}']\n"
            ));
            let ceilings = manifests.with_ceiling(&[], &Default::default()).unwrap();
            let plan = manifests.raise(
                manifests.root(),
                &ceilings,
                |_| vec!["2.0.1", "2.2.0"],
                |_| locked.into(),
            );
            let changes = plan.unwrap().changes;
            let changes = changes
                .iter()
                .map(|change| (change.to.as_str(), change.breaking));
            let expected = (!to.is_empty()).then_some((to, false));
            assert_eq!(
                changes.collect_vec(),
                expected.into_iter().collect_vec(),
                "{from}"
            );
        }
    }

    #[test]
    fn several_locked_releases_can_be_a_breaking_update() {
        let is_breaking = |from: &str, old: &[&'static str], new: &[&'static str]| {
            let manifests = manifests(&format!(
                "[project]\nname = 'app'\ndependencies = ['demo {from}']\n"
            ));
            let names = ["demo"].into();
            let plan =
                manifests.raise(manifests.root(), &names, |_| old.to_vec(), |_| new.to_vec());
            plan.unwrap().changes[0].breaking
        };
        assert!(!is_breaking("<2", &["2.0", "2.5"], &["2.0", "2.6"]));
        // One went from 1.x to 2.x, next to one that was there already.
        assert!(is_breaking("<2", &["1.9", "2.5"], &["2.0", "2.6"]));
        assert!(is_breaking("<2", &["1.9"], &["1.9", "2.6"]));
        assert!(!is_breaking("<2", &["1.9", "2.5"], &["1.9", "2.6"]));
        assert!(!is_breaking("<2", &["1.9rc1", "2.5"], &["1.9", "2.6"]));
        assert!(is_breaking("<2", &[], &["2.6"]));
        assert!(!is_breaking("<2", &["2.5+cu124"], &["2.6+cu126"]));
        assert!(!is_breaking("<1!2", &["1!2.0"], &["1!2.1"]));
        assert!(is_breaking("<2", &["2.0"], &["1!2.1"]));
        // 1.9 is for a Python version that this requirement is not for.
        let floor = ">=2.0,<2.6";
        assert!(!is_breaking(floor, &["1.9", "2.5"], &["1.9", "2.6"]));
    }

    #[test]
    fn the_requirements_of_one_package_move_together() {
        let changes = |other: &str| {
            let manifests = manifests(&format!(
                "[project]\nname = 'app'\ndependencies = ['numpy <2.1']\n\
                 [project.optional-dependencies]\nmath = ['numpy {other}']\n"
            ));
            let new = vec!["2.0.2", "2.6.0"];
            let plan = manifests.raise(
                manifests.root(),
                &["numpy"].into(),
                |_| vec!["2.0.1"],
                |_| new.clone(),
            );
            let changes = plan.unwrap().changes.into_iter();
            changes.map(|change| change.to).join(" ")
        };
        assert_eq!(changes("<=2.0.2"), "<2.7 <=2.6.0");
        assert_eq!(changes(">=1.26"), "<2.7");
        // This one cannot take 2.6.0, so the lockfile could not have it.
        assert_eq!(changes(">=1.26,<2.1"), "");
    }

    #[test]
    fn a_copy_leads_to_the_project() {
        let manifests = manifests(PROJECT);
        let copy = relaxed(&manifests, &["attrs", "django", "httpx"].into()).unwrap();
        let copy: toml::Table = copy.parse().unwrap();
        let poetry = &copy["tool"]["poetry"];
        assert_eq!(poetry["package-mode"].as_bool(), Some(false));
        let dependencies = &poetry["dependencies"];
        assert_eq!(dependencies["Django"].as_str(), Some(">=4.2"));
        assert_eq!(dependencies["attrs"].as_str(), Some(">=22"));
        assert_eq!(dependencies["celery"]["version"].as_str(), Some("~5.3"));
        let local = root().join("../local");
        assert_eq!(dependencies["local"]["path"].as_str(), local.to_str());
        let own = copy["project"]["optional-dependencies"]["web"][0].as_str();
        assert_eq!(own, Some("httpx (>=0.27)"));

        let only_ceiling = PROJECT.replace("httpx (>=0.27,<0.28)", "httpx (<0.28)");
        assert_ne!(only_ceiling, PROJECT);
        let copy = relaxed(&self::manifests(&only_ceiling), &["httpx"].into()).unwrap();
        assert!(copy.contains("httpx (>=0)"));
    }

    #[test]
    fn a_lock_names_its_packages() {
        let lock = r#"
[[package]]
name = "Django"
version = "4.2.1"

[[package]]
name = "local"
version = "0.1.0"

[package.source]
type = "directory"
url = "../local"
"#;
        assert_eq!(locked_names(lock).unwrap().iter().join(" "), "django");
        let lock = Lock::parse(lock).unwrap();
        assert_eq!(lock.versions("django"), ["4.2.1"]);
        assert!(lock.versions("flask").is_empty());
    }
}
