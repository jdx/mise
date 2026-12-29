//! Raises the requirements in a uv project's `pyproject.toml` files.
//!
//! uv finds the newer releases itself, from a copy of the project in which the
//! requirements do not stop at a version. It applies the project's indexes,
//! their credentials and its release age to that as it does to the project, so
//! mise never has to ask an index for a package, or know which one has it.
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use itertools::Itertools;
use jdx_err::{Result, WrapErr, bail, err};
use regex::Regex;
use serde::Deserialize;
use toml_edit::{Array, Document, DocumentMut, InlineTable, Item, Table, TableLike, Value};

use super::clauses::{self, Clause, Target};
use super::python::{self, Requirement, normalize};
use super::{DepsCommand, ProjectLock, bump};

/// One requirement in a manifest that mise can read.
struct Found {
    path: PathBuf,
    name: String,
    clauses: Vec<Clause>,
    /// Where the manifest has all of `clauses`.
    specifier: Range<usize>,
    has_marker: bool,
}

impl Found {
    /// The release it has to take of those a resolver locked. An older one than
    /// it takes now is for an environment that it is not for.
    fn target(&self, versions: &[&str]) -> Option<Target> {
        let floor = clauses::without_ceiling(&self.clauses).into_iter();
        let floor = floor.map(|(op, version)| format!("{op}{version}"));
        python::target_from(&{ floor }.join(","), versions)
    }
}

/// The requirements of a uv project, as its manifests have them.
struct Project {
    /// Each manifest by canonical path, the project's own one first.
    texts: Vec<(PathBuf, String)>,
    found: Vec<Found>,
    /// Packages from the project, a path, a URL or Git, which no index has.
    local: BTreeSet<String>,
    /// The ones of those that the copy cannot have: the project's own, and one
    /// that its members take from different places. The copy has a stand-in for
    /// each, as the index they are not from is not to be asked for them.
    left_out: BTreeSet<String>,
    /// The ones among them that uv would take from a place that depends on what
    /// requires them, so that what they require is not known.
    unclear: BTreeSet<String>,
    /// Where `[tool.uv.sources]` takes a package from.
    sources: BTreeMap<String, Item>,
    /// Packages mise cannot raise, with why.
    skipped: BTreeMap<String, &'static str>,
}

/// What uv.lock says about itself.
#[derive(Deserialize)]
struct Lock {
    #[serde(rename = "requires-python")]
    requires_python: Option<String>,
    #[serde(default)]
    package: Vec<Locked>,
}

#[derive(Deserialize)]
struct Locked {
    name: String,
    version: Option<String>,
    #[serde(default)]
    source: BTreeMap<String, toml::Value>,
    #[serde(default)]
    metadata: Metadata,
}

/// What uv found that a package of the project requires.
#[derive(Default, Deserialize)]
#[serde(rename_all = "kebab-case", default)]
struct Metadata {
    requires_dist: Vec<Requires>,
}

#[derive(Deserialize)]
struct Requires {
    name: String,
    #[serde(default)]
    extras: Vec<String>,
    marker: Option<String>,
    specifier: Option<String>,
    url: Option<String>,
    /// Where it is, if that is not an index.
    #[serde(flatten)]
    place: BTreeMap<String, toml::Value>,
}

/// The alternatives of `marker`, each with the conditions that it consists of.
fn alternatives(marker: &str) -> Vec<Vec<&str>> {
    let marker = marker.trim();
    let choices = split_marker(marker, " or ");
    if choices.len() > 1 {
        return choices.into_iter().flat_map(alternatives).collect();
    }
    let parts = split_marker(marker, " and ");
    if parts.len() > 1 {
        let parts = parts.into_iter().map(alternatives);
        let products = parts.multi_cartesian_product();
        return products.map(|conditions| conditions.concat()).collect();
    }
    let inner = marker.strip_prefix('(');
    match inner.and_then(|inner| inner.strip_suffix(')')) {
        Some(inner) => alternatives(inner),
        None => vec![vec![marker]],
    }
}

/// The parts of `marker` between each `word` that is not in parentheses or quotes.
fn split_marker<'a>(marker: &'a str, word: &str) -> Vec<&'a str> {
    let mut parts = vec![];
    let (mut start, mut depth, mut quote) = (0, 0, None);
    for (at, c) in marker.char_indices() {
        match (quote, c) {
            (Some(open), _) if open == c => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"') => quote = Some(c),
            (None, '(') => depth += 1,
            (None, ')') => depth -= 1,
            (None, _) if depth == 0 && marker[at..].starts_with(word) => {
                parts.push(&marker[start..at]);
                start = at + word.len();
            }
            _ => {}
        }
    }
    parts.push(&marker[start..]);
    parts
}

impl Requires {
    /// Whether it is from a place that `requirement` cannot say.
    fn is_elsewhere(&self) -> bool {
        let mut kinds = ["git", "path", "directory", "editable", "virtual"].iter();
        kinds.any(|kind| self.place.contains_key(*kind))
    }

    /// How a manifest would have it, for each extra it is for, or none.
    fn requirements(&self) -> Vec<(Option<String>, String)> {
        static EXTRA: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r#"^extra (==|!=) ['"]([^'"]*)['"]$"#).unwrap());
        let mut text = self.name.clone();
        if !self.extras.is_empty() {
            text.push_str(&format!("[{}]", self.extras.join(",")));
        }
        match &self.url {
            Some(url) => text.push_str(&format!(" @ {url}")),
            None => text.push_str(self.specifier.as_deref().unwrap_or_default()),
        }
        let Some(marker) = &self.marker else {
            return vec![(None, text)];
        };
        let alternatives = alternatives(marker).into_iter().map(|conditions| {
            let mut extra = None;
            let mut others = vec![];
            for condition in conditions {
                match EXTRA.captures(condition) {
                    Some(found) if &found[1] == "==" => extra = Some(normalize(&found[2])),
                    // uv applies it with that extra, too, as the project always counts
                    // without one as well.
                    Some(_) => {}
                    None => others.push(condition),
                }
            }
            match others.is_empty() {
                true => (extra, text.clone()),
                false => (extra, format!("{text} ; {}", others.join(" and "))),
            }
        });
        alternatives.collect()
    }
}

impl Lock {
    fn parse(text: &str) -> Result<Self> {
        toml::from_str(text).wrap_err("reading uv.lock")
    }

    fn versions(&self, name: &str) -> Vec<&str> {
        let packages = self.package.iter().filter(|package| package.name == name);
        packages.filter_map(|p| p.version.as_deref()).collect()
    }

    /// What the build backend of the project in `manifest` told uv that it requires,
    /// each with the extra it is for. The manifest only says that there can be some,
    /// and to ask again would run code of the project.
    fn dynamic(&self, manifest: &dyn TableLike) -> Vec<(Option<String>, String, &Requires)> {
        let project = manifest.get("project").and_then(Item::as_table_like);
        let get = |key| project.and_then(|project| project.get(key));
        let keys = get("dynamic").and_then(Item::as_array);
        let keys = keys.into_iter().flatten().filter_map(Value::as_str);
        let keys: BTreeSet<_> = keys.collect();
        let name = get("name").and_then(Item::as_str).map(normalize);
        let mut packages = self.package.iter();
        let own = packages.find(|package| Some(&package.name) == name.as_ref() && package.is_own());
        let all = own.into_iter().flat_map(|own| &own.metadata.requires_dist);
        let all = all.flat_map(|requires| {
            let requirements = requires.requirements().into_iter();
            requirements.map(move |(extra, text)| (extra, text, requires))
        });
        all.filter(|(extra, _, _)| match extra {
            None => keys.contains("dependencies"),
            Some(_) => keys.contains("optional-dependencies"),
        })
        .collect()
    }
}

impl Locked {
    /// Whether it is a directory, as those of the project are.
    fn is_own(&self) -> bool {
        let mut own = ["editable", "virtual", "directory"].iter();
        own.any(|kind| self.source.contains_key(*kind))
    }
}

/// The packages the uv.lock in `text` holds, but for the project's own.
pub(super) fn locked_names(text: &str) -> Result<BTreeSet<String>> {
    let packages = Lock::parse(text)?.package.into_iter();
    let others = packages.filter(|package| !package.is_own());
    Ok(others.map(|package| package.name).collect())
}

/// The tables and arrays of a manifest that hold requirements.
fn requirement_lists(root: &dyn TableLike) -> Vec<&Array> {
    fn table(item: Option<&Item>) -> Option<&dyn TableLike> {
        item.and_then(Item::as_table_like)
    }
    let project = table(root.get("project"));
    let uv = table(root.get("tool")).and_then(|tool| table(tool.get("uv")));
    let mut lists = vec![
        project.and_then(|project| project.get("dependencies")),
        uv.and_then(|uv| uv.get("dev-dependencies")),
    ];
    for groups in [
        project.and_then(|project| table(project.get("optional-dependencies"))),
        table(root.get("dependency-groups")),
    ] {
        let groups = groups.into_iter().flat_map(|groups| groups.iter());
        lists.extend(groups.map(|(_, list)| Some(list)));
    }
    let lists = lists.into_iter().flatten();
    lists.filter_map(Item::as_array).collect()
}

/// The arrays of a member's manifest that hold requirements, each with whether it
/// is of an extra or a group, and its name. None is for the member itself. Two can
/// have the same name, which uv takes for one list.
type Named<'a> = (Option<(&'static str, String)>, &'a Array);

fn named_lists(root: &dyn TableLike) -> Vec<Named<'_>> {
    fn table(item: Option<&Item>) -> impl Iterator<Item = (&str, &Item)> {
        let table = item.and_then(Item::as_table_like).into_iter();
        table.flat_map(|table| table.iter())
    }
    let project = root.get("project").and_then(Item::as_table_like);
    let own = project.and_then(|project| project.get("dependencies")?.as_array());
    let mut lists = vec![];
    lists.extend(own.map(|list| (None, list)));
    let extras = table(project.and_then(|project| project.get("optional-dependencies")));
    let extras = extras.map(|extra| ("extra", extra));
    let groups = table(root.get("dependency-groups")).map(|group| ("group", group));
    lists.extend(extras.chain(groups).filter_map(|(kind, (name, list))| {
        Some((Some((kind, normalize(name))), list.as_array()?))
    }));
    let dev = uv_table(root).and_then(|uv| uv.get("dev-dependencies")?.as_array());
    lists.extend(dev.map(|list| (Some(("group", "dev".to_string())), list)));
    lists
}

/// `item` as the index a source names, or None for a source that is not one.
fn is_index(item: &Item) -> bool {
    let is_index = |source: &dyn TableLike| source.contains_key("index");
    match (item.as_table_like(), item.as_array()) {
        (Some(source), _) => is_index(source),
        (_, Some(sources)) => {
            let mut sources = sources.iter().map(Value::as_inline_table);
            sources.all(|source| source.is_some_and(|source| is_index(source)))
        }
        _ => false,
    }
}

impl Project {
    fn read(lock: &ProjectLock) -> Result<Self> {
        let root = dunce::canonicalize(lock.manifest.parent().expect("absolute manifest path"))?;
        let own = root.join("pyproject.toml");
        let members = crate::task::workspace::uv::try_member_manifests(&root)?;
        let paths = std::iter::once(own.clone()).chain(members);
        let mut paths = bump::checked_manifests(&root, paths)?;
        paths.remove(&own);
        let mut project = Self {
            texts: vec![],
            found: vec![],
            local: BTreeSet::new(),
            left_out: BTreeSet::new(),
            unclear: BTreeSet::new(),
            sources: BTreeMap::new(),
            skipped: BTreeMap::new(),
        };
        for path in std::iter::once(own).chain(paths) {
            let text = std::fs::read_to_string(&path)?;
            project
                .add(&path, &text)
                .wrap_err_with(|| format!("reading {}", path.display()))?;
            project.texts.push((path, text));
        }
        // uv can lock one version for each of these, which one release cannot
        // stand for.
        let conflicts = project.conflicts()?;
        let by_name = project.found.iter().into_group_map_by(|found| &found.name);
        let several = by_name.into_iter().filter(|(_, found)| {
            found.len() > 1 && (conflicts || found.iter().any(|found| found.has_marker))
        });
        let several: Vec<_> = several.map(|(name, _)| name.clone()).collect();
        for name in several {
            let why = "it has several requirements for different environments";
            project.skipped.insert(name, why);
        }
        let Self {
            found,
            local,
            skipped,
            ..
        } = &mut project;
        found.retain(|found| !local.contains(&found.name) && !skipped.contains_key(&found.name));
        skipped.retain(|name, _| !local.contains(name));
        Ok(project)
    }

    fn add(&mut self, path: &Path, text: &str) -> Result<()> {
        let is_member = !self.texts.is_empty();
        let doc = Document::parse(text)?;
        let root = doc.as_table();
        if let Some(name) = root.get("project").and_then(|project| project.get("name")) {
            let name = name.as_str().map(normalize);
            self.left_out.extend(name.clone());
            self.local.extend(name);
        }
        let sources = uv_table(root).and_then(|uv| uv.get("sources"));
        let sources = sources.and_then(Item::as_table_like);
        for (name, source) in sources.into_iter().flat_map(|sources| sources.iter()) {
            let name = normalize(name);
            // Extras and groups that only the member has.
            let of_member = is_member && names_a_list(source);
            let is_index = is_index(source) && !of_member;
            let mut source = normal_source(source);
            absolute_source(&mut source, path.parent().expect("absolute manifest path"));
            let same = |known: &Item| is_same_source(known, &source);
            let is_same = self.sources.get(&name).is_none_or(same);
            if !is_index || !is_same {
                self.local.insert(name.clone());
            }
            if !is_same || of_member {
                self.unclear.insert(name.clone());
            }
            if !is_same || is_workspace(&source) || of_member {
                self.left_out.insert(name);
            } else {
                self.sources.insert(name, source);
            }
        }
        for list in requirement_lists(root) {
            for value in list {
                let Some(requirement) = value.as_str() else {
                    continue; // A group that includes another.
                };
                let Some(parsed) = Requirement::parse(requirement) else {
                    continue;
                };
                if parsed.is_url {
                    self.local.insert(parsed.name);
                    continue;
                }
                let clauses = parsed.clauses(requirement);
                let clauses = clauses.filter(|clauses| clauses::is_supported(clauses));
                let start = value
                    .span()
                    .and_then(|span| literal(text, span, requirement));
                let (Some(mut clauses), Some(start)) = (clauses, start) else {
                    let why = "mise cannot raise the way its requirement is written";
                    self.skipped.insert(parsed.name, why);
                    continue;
                };
                for clause in &mut clauses {
                    clause.span = clause.span.start + start..clause.span.end + start;
                }
                self.found.push(Found {
                    path: path.to_owned(),
                    name: parsed.name,
                    clauses,
                    specifier: parsed.specifier.start + start..parsed.specifier.end + start,
                    has_marker: parsed.has_marker,
                });
            }
        }
        Ok(())
    }

    /// The version of the project or member `name`, unless only its build backend
    /// knows that.
    fn version(&self, name: &str, lock: &Lock) -> Option<String> {
        let docs = self.texts.iter();
        let mut docs = docs.filter_map(|(_, text)| Document::parse(text.as_str()).ok());
        docs.find_map(|doc| {
            let project = doc.get("project")?.as_table_like()?;
            if normalize(project.get("name")?.as_str()?) != name {
                return None;
            }
            let version = project.get("version").and_then(Item::as_str);
            let locked = || {
                let mut packages = lock.package.iter();
                let package = packages.find(|package| package.name == name)?;
                package.version.as_deref()
            };
            version.or_else(locked).map(str::to_string)
        })
    }

    fn conflicts(&self) -> Result<bool> {
        let doc = Document::parse(self.texts[0].1.as_str())?;
        let conflicts = uv_table(doc.as_table()).and_then(|uv| uv.get("conflicts"));
        Ok(conflicts.is_some())
    }

    /// The project's `pyproject.toml` for uv to look for releases with. The
    /// packages in `relaxed` have their requirement without a ceiling, and the
    /// others have it as it is, also those from a path, a URL or Git: what they
    /// require limits the releases that fit. The ones it cannot have are to be
    /// in `stubs`.
    fn relaxed(&self, relaxed: &BTreeSet<&str>, lock: &Lock, stubs: &Path) -> Result<String> {
        let (path, text) = &self.texts[0];
        let root = path.parent().expect("absolute manifest path");
        let doc: DocumentMut = text.parse()?;
        let own = doc.get("project").and_then(Item::as_table_like);
        let own_name = own.and_then(|own| own.get("name")).and_then(Item::as_str);
        // Another package can require this project, which limits its releases.
        let version = own_name.and_then(|own| self.version(&normalize(own), lock));
        // Only the build backend knows a dynamic one. The copy has another name
        // then, and a stand-in is there for the project.
        let copy_name = match (own_name, &version) {
            (Some(own), Some(_)) => own.to_string(),
            (Some(own), None) => format!("mise-upgrade-{}", normalize(own)),
            (None, _) => "mise-upgrade".to_string(),
        };
        let own_names = own_name.map(|own| (own, copy_name.as_str()));
        let rewrite = |list: &Array| -> Array {
            let mut rewritten = Array::new();
            for value in list {
                match value.as_str() {
                    None => rewritten.push(value.clone()),
                    Some(text) => rewritten.extend(self.relax(text, relaxed, own_names)),
                }
            }
            rewritten
        };
        let rewrite_all = |tables: Option<&Item>| -> Table {
            let tables = tables.and_then(Item::as_table_like);
            let lists = tables.into_iter().flat_map(|tables| tables.iter());
            let lists = lists.filter_map(|(name, list)| Some((name, list.as_array()?)));
            lists
                .map(|(name, list)| (name, toml_edit::value(rewrite(list))))
                .collect()
        };
        let mut project = Table::new();
        project["name"] = toml_edit::value(copy_name.as_str());
        project["version"] = toml_edit::value(version.as_deref().unwrap_or("0"));
        // The lock has the one that suits every member of a workspace.
        let requires = own.and_then(|own| own.get("requires-python"));
        let requires = requires.and_then(Item::as_str);
        if let Some(requires) = lock.requires_python.as_deref().or(requires) {
            project["requires-python"] = toml_edit::value(requires);
        }
        let dependencies = own.and_then(|own| own.get("dependencies"));
        let dependencies = dependencies.and_then(Item::as_array);
        let mut dependencies = dependencies.map(rewrite).unwrap_or_default();
        let mut extras = rewrite_all(own.and_then(|own| own.get("optional-dependencies")));
        // No edit can raise what the build backend gives, so it stays a limit.
        for (extra, list) in self.dynamic(lock, doc.as_table(), own_names)? {
            match extra {
                None => dependencies.extend(list),
                Some(extra) => extras[&extra] = toml_edit::value(Array::from_iter(list)),
            }
        }
        project["dependencies"] = toml_edit::value(dependencies);
        project["optional-dependencies"] = Item::Table(extras);

        let mut groups = rewrite_all(doc.get("dependency-groups"));
        let mut prefix = "mise-member".to_string();
        while (groups.iter()).any(|(name, _)| normalize(name).starts_with(&prefix)) {
            prefix.push_str("-of");
        }
        // The group the copy has for each list of a member.
        let mut moved = BTreeMap::new();
        let mut indexes = vec![];
        let mut group_settings = vec![];
        for (i, (path, text)) in self.texts.iter().enumerate().skip(1) {
            let member = Document::parse(text.as_str())?;
            let member = member.as_table();
            indexes.extend(source_indexes(
                member,
                path.parent().expect("absolute manifest path"),
            ));
            let name = member
                .get("project")
                .and_then(|project| project.get("name"));
            let name = name.and_then(Item::as_str).map(normalize);
            let own = name.as_deref();
            let is_other = |text: &str| {
                let requirement = Requirement::parse(text);
                own.is_none() || requirement.is_none_or(|r| Some(r.name.as_str()) != own)
            };
            let mut lists = vec![];
            for (kind, list) in named_lists(member) {
                let list = list.iter().filter_map(Value::as_str);
                // A group a member includes is a list of its own here already.
                let list = list.filter(|text| is_other(text));
                let list = list.flat_map(|text| self.relax(text, relaxed, None));
                lists.push((kind, list.collect_vec()));
            }
            for (extra, mut list) in self.dynamic(lock, member, None)? {
                list.retain(|text| is_other(text));
                lists.push((extra.map(|extra| ("extra", extra)), list));
            }
            let settings = uv_table(member).and_then(|uv| uv.get("dependency-groups"));
            let settings = settings.and_then(Item::as_table_like);
            for (name, settings) in settings.into_iter().flat_map(|all| all.iter()) {
                let group = format!("{prefix}-{i}-group-{}", normalize(name));
                group_settings.push((group, settings.clone()));
            }
            for (kind, list) in lists {
                let group = match &kind {
                    None => format!("{prefix}-{i}"),
                    Some((kind, name)) => format!("{prefix}-{i}-{kind}-{name}"),
                };
                if let Some(own) = own {
                    moved.insert((own.to_string(), kind), group.clone());
                }
                match groups.get_mut(&group).and_then(Item::as_array_mut) {
                    Some(known) => known.extend(list),
                    None => groups[&group] = toml_edit::value(Array::from_iter(list)),
                }
            }
        }

        let mut uv = match uv_table(doc.as_table()) {
            Some(own) => own.iter().map(|(k, v)| (k, v.clone())).collect(),
            None => inherited_settings(root)?,
        };
        uv.remove("managed");
        uv["package"] = toml_edit::value(false);
        // A directory above the copy cannot take it for a member then.
        let mut workspace = InlineTable::new();
        workspace.insert("members", Array::new().into());
        uv["workspace"] = toml_edit::value(workspace);
        if let Some(dev) = uv.get("dev-dependencies").and_then(Item::as_array) {
            uv["dev-dependencies"] = toml_edit::value(rewrite(dev));
        }
        let sources = self.sources.iter();
        let sources = sources.filter(|(name, _)| !self.left_out.contains(*name));
        let sources = sources.map(|(name, source)| (name.as_str(), source.clone()));
        uv["sources"] = Item::Table(sources.collect());
        let overrides = uv.get("override-dependencies").and_then(Item::as_array);
        let mut overrides = overrides.cloned().unwrap_or_default();
        let mut overridden = BTreeSet::new();
        overrides.retain(|text| {
            let requirement = text.as_str().and_then(Requirement::parse);
            let name = requirement.map(|requirement| requirement.name);
            let name = name.filter(|name| self.left_out.contains(name));
            let is_kept = name.is_none();
            overridden.extend(name);
            is_kept
        });
        let constraints = uv.get("constraint-dependencies").and_then(Item::as_array);
        let mut constraints = constraints.cloned().unwrap_or_default();
        let copy_name = normalize(&copy_name);
        for name in &self.left_out {
            if *name == copy_name {
                continue;
            }
            let stand_in = format!("{name} @ {}", stand_in(stubs, name)?);
            // An override takes the place of what others require. A constraint
            // does not, so that they still have to accept the version.
            if overridden.contains(name) || self.version(name, lock).is_none() {
                overrides.push(stand_in);
            } else {
                constraints.push(stand_in);
            }
        }
        uv["override-dependencies"] = toml_edit::value(overrides);
        uv["constraint-dependencies"] = toml_edit::value(constraints);
        if let Some(conflicts) = uv.get_mut("conflicts").and_then(Item::as_array_mut) {
            // The copy has no other package, but a group for each of its lists.
            let own_name = own_name.map(normalize);
            for item in conflicts.iter_mut().filter_map(Value::as_array_mut) {
                let items = item.iter_mut().filter_map(Value::as_inline_table_mut);
                for item in items {
                    let Some(package) = item.get("package").and_then(Value::as_str) else {
                        continue;
                    };
                    let package = normalize(package);
                    if Some(&package) == own_name.as_ref() {
                        item.remove("package");
                        continue;
                    }
                    let mut kinds = ["extra", "group"].iter();
                    let kind = kinds.find_map(|kind| {
                        let name = item.get(kind)?.as_str()?;
                        Some((*kind, normalize(name)))
                    });
                    if let Some(group) = moved.get(&(package, kind)) {
                        *item = InlineTable::from_iter([("group", group.as_str())]);
                    }
                }
            }
            // One that names a package as a whole stays without a match.
            let is_known = |set: &Value| {
                let items = set.as_array().into_iter().flatten();
                let mut items = items.filter_map(Value::as_inline_table);
                items.all(|item| !item.contains_key("package") && !item.is_empty())
            };
            conflicts.retain(is_known);
        }
        if !group_settings.is_empty() {
            let known = uv.entry("dependency-groups");
            let known = known.or_insert(Item::Table(Table::new()));
            if let Some(known) = known.as_table_like_mut() {
                for (group, settings) in group_settings {
                    known.insert(&group, settings);
                }
            }
        }
        absolute_paths(&mut uv, root);
        add_indexes(&mut uv, indexes)?;
        let mut tool = Table::new();
        tool.set_implicit(true);
        tool["uv"] = Item::Table(uv);
        let mut copy = DocumentMut::new();
        copy["project"] = Item::Table(project);
        copy["dependency-groups"] = Item::Table(groups);
        copy["tool"] = Item::Table(tool);
        Ok(copy.to_string())
    }

    /// What the build backend of the project in `manifest` says it requires, as the
    /// copy has it, by the extra it is for.
    fn dynamic(
        &self,
        lock: &Lock,
        manifest: &dyn TableLike,
        own: Option<(&str, &str)>,
    ) -> Result<BTreeMap<Option<String>, Vec<String>>> {
        let mut found: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for (extra, text, requires) in lock.dynamic(manifest) {
            // An index could have another package of that name.
            if requires.is_elsewhere() && !self.local.contains(&requires.name) {
                bail!(
                    "cannot look for releases: only the build backend of the project says where {} is",
                    requires.name
                );
            }
            let list = found.entry(extra).or_default();
            list.extend(self.relax(&text, &BTreeSet::new(), own));
        }
        Ok(found)
    }

    /// `text`, a requirement, as the copy has it, if it does. `own` is the name of
    /// the project, and the one that it has in the copy.
    fn relax(
        &self,
        text: &str,
        relaxed: &BTreeSet<&str>,
        own: Option<(&str, &str)>,
    ) -> Option<String> {
        let Some(requirement) = Requirement::parse(text) else {
            return Some(text.to_string());
        };
        let name = requirement.name.as_str();
        // An extra can take in another extra of the project.
        let own = own.filter(|(own, _)| normalize(own) == name);
        if own.is_none() && self.left_out.contains(name) {
            return None;
        }
        if requirement.is_url {
            // A path without a scheme would lead elsewhere from the copy.
            let root = self.texts[0].0.parent()?.to_string_lossy();
            let text = text.replace("${PROJECT_ROOT}", &root);
            let place = text.split_once('@')?.1.trim_start();
            // A drive has one letter.
            let scheme = place.split_once(':').map_or("", |(scheme, _)| scheme);
            let is_absolute = match place.strip_prefix("file:") {
                // After two slashes it is that or a host, unless it starts with a dot.
                Some(path) => path.starts_with('/') && !path.starts_with("//."),
                None => scheme.len() > 1 && !scheme.contains(['/', '\\']),
            };
            return is_absolute.then_some(text);
        }
        if let Some((_, copy_name)) = own {
            let mut text = text.trim_start().to_string();
            // It always has a release of itself that fits.
            if let Some(own) = Requirement::parse(&text).filter(|own| !own.specifier.is_empty()) {
                text.replace_range(own.specifier, ">=0");
            }
            let is_name = |c: char| c.is_ascii_alphanumeric() || "-_.".contains(c);
            let rest = text.trim_start_matches(is_name);
            return Some(format!("{copy_name}{rest}"));
        }
        if !relaxed.contains(name) {
            return Some(text.to_string());
        }
        let clauses = requirement.clauses(text)?;
        let left = clauses::without_ceiling(&clauses).into_iter();
        let left = left.map(|(op, version)| format!("{op}{version}")).join(",");
        let mut text = text.to_string();
        text.replace_range(requirement.specifier, &left);
        Some(text)
    }
}

fn uv_table(root: &dyn TableLike) -> Option<&dyn TableLike> {
    root.get("tool")?.get("uv")?.as_table_like()
}

/// `source` without the way it is laid out, to compare it and to write it.
fn normal_source(source: &Item) -> Item {
    let mut source = source.clone();
    source.make_value();
    if let Some(value) = source.as_value_mut() {
        value.decor_mut().clear();
    }
    source
}

/// Whether two sources say the same, however each is written.
fn is_same_source(a: &Item, b: &Item) -> bool {
    let parsed = |source: &Item| toml::from_str::<toml::Table>(&format!("source = {source}"));
    matches!((parsed(a), parsed(b)), (Ok(a), Ok(b)) if a == b)
}

/// Whether `source` is one or more that are only for an extra or a group.
fn names_a_list(source: &Item) -> bool {
    let of_list =
        |source: &dyn TableLike| ["extra", "group"].iter().any(|k| source.contains_key(k));
    let mut sources = source.as_array().into_iter().flatten();
    source.as_table_like().is_some_and(of_list)
        || sources.any(|source| {
            source
                .as_inline_table()
                .is_some_and(|source| of_list(source))
        })
}

/// Where a package that the copy cannot have is, for uv to find there.
fn stand_in(stubs: &Path, name: &str) -> Result<url::Url> {
    let dir = stubs.join(name);
    url::Url::from_directory_path(&dir).map_err(|()| err!("no URL for {}", dir.display()))
}

/// Whether `source` is another member of the project's workspace, whose own
/// requirements the copy has.
fn is_workspace(source: &Item) -> bool {
    let source = source.as_table_like();
    source.is_some_and(|source| source.contains_key("workspace"))
}

/// Has a `source` in a directory, which uv looks for from `dir`, be found from
/// the copy.
fn absolute_source(source: &mut Item, dir: &Path) {
    let absolute = |source: &mut InlineTable| {
        if let Some(path) = source.get_mut("path")
            && let Some(relative) = path.as_str()
        {
            let absolute = dir.join(relative);
            // Two members can lead to the same directory in different ways.
            let absolute = dunce::canonicalize(&absolute).unwrap_or(absolute);
            *path = absolute.to_string_lossy().into_owned().into();
        }
    };
    match source.as_value_mut() {
        Some(Value::InlineTable(source)) => absolute(source),
        Some(Value::Array(sources)) => {
            let sources = sources.iter_mut();
            let sources = sources.filter_map(Value::as_inline_table_mut);
            sources.for_each(absolute);
        }
        _ => {}
    }
}

/// How far into the file the text of a string starts, if it is written there as
/// it reads.
fn literal(text: &str, span: Range<usize>, value: &str) -> Option<usize> {
    let start = span.start + 1;
    (text.get(start..start + value.len()) == Some(value) && span.len() == value.len() + 2)
        .then_some(start)
}

/// The settings uv has for a project whose own `pyproject.toml` has none, from
/// the nearest directory above that does. Those that are about that project's
/// own packages are not for this one.
fn inherited_settings(root: &Path) -> Result<Table> {
    for dir in root.ancestors() {
        // It takes the place of the file below, and is copied as it is.
        if dir.join("uv.toml").is_file() {
            break;
        }
        let path = dir.join("pyproject.toml");
        if dir == root || !path.is_file() {
            continue;
        }
        let text = std::fs::read_to_string(&path)?;
        // It can have credentials, so no error shows what is in it.
        let Ok(doc) = text.parse::<DocumentMut>() else {
            bail!("failed to parse {}", path.display());
        };
        if let Some(uv) = uv_table(doc.as_table()) {
            let settings = [
                "allow-insecure-host",
                "exclude-newer",
                "exclude-newer-package",
                "extra-index-url",
                "find-links",
                "fork-strategy",
                "index",
                "index-strategy",
                "index-url",
                "keyring-provider",
                "no-binary",
                "no-binary-package",
                "no-build",
                "no-build-package",
                "no-index",
                "prerelease",
                "python-downloads",
                "python-preference",
                "resolution",
                "system-certs",
                "native-tls",
            ];
            let mut settings: Table = settings
                .iter()
                .filter_map(|key| Some((*key, uv.get(key)?.clone())))
                .collect();
            absolute_paths(&mut settings, dir);
            return Ok(settings);
        }
    }
    Ok(Table::new())
}

/// Has the settings in `uv` that can name a directory do so from anywhere. uv
/// reads them from `root`.
fn absolute_paths(uv: &mut Table, root: &Path) {
    let absolute = |value: &mut Value| {
        let Some(url) = value.as_str() else { return };
        let path = Path::new(url);
        if !url.contains("://") && !url.starts_with("file:") && path.is_relative() {
            *value = root.join(path).to_string_lossy().into_owned().into();
        }
    };
    for key in ["index-url", "extra-index-url", "find-links"] {
        match uv.get_mut(key).and_then(Item::as_value_mut) {
            Some(Value::Array(urls)) => urls.iter_mut().for_each(absolute),
            Some(url) => absolute(url),
            None => {}
        }
    }
    match uv.get_mut("index") {
        Some(Item::ArrayOfTables(indexes)) => {
            let indexes = indexes.iter_mut();
            let urls = indexes.filter_map(|index| index.get_mut("url")?.as_value_mut());
            urls.for_each(absolute);
        }
        Some(Item::Value(Value::Array(indexes))) => {
            let indexes = indexes.iter_mut().filter_map(Value::as_inline_table_mut);
            indexes
                .filter_map(|index| index.get_mut("url"))
                .for_each(absolute);
        }
        _ => {}
    }
}

/// The indexes that a member at `dir` defines for its own sources, which uv looks
/// for there first.
fn source_indexes(member: &dyn TableLike, dir: &Path) -> Vec<Table> {
    let uv = uv_table(member);
    let get = |key: &str| uv.and_then(|uv| uv.get(key)).cloned();
    let sources = get("sources").unwrap_or_default();
    let mut named = BTreeSet::new();
    let sources = sources.as_table_like().into_iter();
    for (_, source) in sources.flat_map(|sources| sources.iter()) {
        let mut add = |source: &dyn TableLike| {
            let index = source.get("index").and_then(Item::as_str);
            named.extend(index.map(str::to_string));
        };
        if let Some(source) = source.as_table_like() {
            add(source);
        }
        let several = source.as_array().into_iter().flatten();
        let several = several.filter_map(Value::as_inline_table);
        several.for_each(|source| add(source));
    }
    let mut own = Table::from_iter([("index", get("index").unwrap_or_default())]);
    absolute_paths(&mut own, dir);
    let own = own.remove("index").unwrap_or_default();
    let own = own.into_array_of_tables().into_iter().flatten();
    own.filter(|index| index_text(index, "name").is_some_and(|name| named.contains(name)))
        .collect()
}

fn index_text<'a>(index: &'a Table, key: &str) -> Option<&'a str> {
    index.get(key).and_then(Item::as_str)
}

/// Adds `indexes` to the settings in `uv`, for the sources that name them only.
fn add_indexes(uv: &mut Table, indexes: Vec<Table>) -> Result<()> {
    if indexes.is_empty() {
        return Ok(());
    }
    let known = uv.remove("index").unwrap_or_default();
    let mut known = known.into_array_of_tables().unwrap_or_default();
    for mut index in indexes {
        let name = index_text(&index, "name");
        let same = known.iter().find(|other| index_text(other, "name") == name);
        if let Some(same) = same {
            // The copy could look for a private package in the wrong one.
            if index_text(same, "url") != index_text(&index, "url") {
                bail!(
                    "the workspace has several indexes with the name {}, and mise cannot tell which one a package is from",
                    name.unwrap_or_default()
                );
            }
            continue;
        }
        // As the default one it would be there for every package, instead of PyPI.
        index.remove("default");
        index["explicit"] = toml_edit::value(true);
        known.push(index);
    }
    uv["index"] = Item::ArrayOfTables(known);
    Ok(())
}

impl ProjectLock {
    /// The packages a bump of a uv project could raise.
    pub(super) fn uv_requirement_names(&self) -> Result<BTreeSet<String>> {
        let found = Project::read(self)?.found.into_iter();
        Ok(found.map(|found| found.name).collect())
    }

    /// Plans raising the requirements of `selected`, or of every package.
    pub(super) async fn plan_uv(
        &self,
        selected: &[String],
        env: &BTreeMap<String, String>,
        remove: &BTreeSet<String>,
    ) -> Result<bump::Plan> {
        let project = Project::read(self)?;
        for name in selected {
            if let Some(why) = project.skipped.get(name) {
                bail!("cannot raise the requirement of {name}: {why}");
            }
            if !project.found.iter().any(|found| found.name == *name) {
                bail!("no supported requirement for {name}");
            }
        }
        if selected.is_empty() {
            for (name, why) in &project.skipped {
                info!("leaving the requirement of {name} as it is: {why}");
            }
        }
        let wanted = |found: &&Found| {
            (selected.is_empty() || selected.contains(&found.name))
                && !self.limits.excludes(&found.name)
        };
        let ceilings = project.found.iter().filter(wanted);
        let ceilings = ceilings.filter(|found| clauses::has_ceiling(&found.clauses));
        let relaxed: BTreeSet<&str> = ceilings.map(|found| found.name.as_str()).collect();
        let mut plan = bump::Plan::default();
        if relaxed.is_empty() {
            return Ok(plan);
        }
        if !project.unclear.is_empty() {
            warn!(
                "looking for releases without what {} may require: the workspace takes it from more than one place, or for one extra or group only",
                project.unclear.iter().join(" and ")
            );
        }
        let text = std::fs::read_to_string(&self.lockfile)?;
        let before = Lock::parse(&text)?;
        let resolved = self
            .resolve_uv(&project, &relaxed, &text, &before, env, remove)
            .await?;
        let after = Lock::parse(&resolved)?;
        let root = project.texts[0].0.parent().expect("absolute manifest path");
        for (path, text) in &project.texts {
            let mut edits = vec![];
            for found in project.found.iter().filter(|found| found.path == *path) {
                let specifier = &text[found.specifier.clone()];
                if !relaxed.contains(found.name.as_str()) {
                    continue;
                }
                let Some(target) = &found.target(&after.versions(&found.name)) else {
                    continue;
                };
                if python::accepts(specifier, target) {
                    continue;
                }
                let mut raised = clauses::raise(&found.clauses, target)
                    .map(|versions| found.clauses.iter().zip(versions).collect_vec())
                    .unwrap_or_default();
                raised.retain(|(clause, version)| clause.version != *version);
                let to = bump::edited(text, &found.specifier, &raised);
                if !python::accepts(&to, target) {
                    info!(
                        "leaving {} {specifier} as it is: mise cannot raise it to {}",
                        found.name, target.text
                    );
                    continue;
                }
                let locked = found.target(&before.versions(&found.name));
                plan.changes.push(bump::Change {
                    path: path.strip_prefix(root)?.into(),
                    name: found.name.clone(),
                    from: specifier.to_string(),
                    to,
                    to_name: None,
                    breaking: locked.is_none_or(|old| clauses::is_breaking(&old.text, target)),
                });
                edits.extend(raised.into_iter().map(|(c, v)| (c.span.clone(), v)));
            }
            plan.edit(path, text, edits);
        }
        if !plan.changes.is_empty() {
            // The project itself can have another version in the copy.
            let limits = self.limits.ignoring(&project.left_out);
            limits.check(&self.lockfile, &text, &resolved)?;
            plan.raised = self.raised(&plan, &text, &resolved)?;
        }
        Ok(plan)
    }

    /// The lock uv makes of a copy of `project` where the packages in `relaxed`
    /// have no ceiling.
    async fn resolve_uv(
        &self,
        project: &Project,
        relaxed: &BTreeSet<&str>,
        lockfile: &str,
        lock: &Lock,
        env: &BTreeMap<String, String>,
        remove: &BTreeSet<String>,
    ) -> Result<String> {
        let root = project.texts[0].0.parent().expect("absolute manifest path");
        // The manifest can have the credentials of an index.
        let temp = super::private_tempdir()?;
        let dir = dunce::canonicalize(temp.path())?;
        let stubs = dir.join("stand-ins");
        for name in &project.left_out {
            let version = project.version(name, lock);
            write_stand_in(&stubs, name, version.as_deref().unwrap_or("0"))?;
        }
        let copy = project.relaxed(relaxed, lock, &stubs)?;
        std::fs::write(dir.join("pyproject.toml"), copy)?;
        // The versions uv keeps for the packages that are not to move.
        std::fs::write(dir.join("uv.lock"), lockfile)?;
        for name in [".python-version", ".python-versions"] {
            if root.join(name).is_file() {
                std::fs::copy(root.join(name), dir.join(name))?;
            }
        }
        if let Some(settings) = settings_file(root) {
            let text = std::fs::read_to_string(&settings)?;
            let Ok(mut doc) = text.parse::<DocumentMut>() else {
                bail!("failed to parse {}", settings.display());
            };
            let from = settings.parent().expect("a file in a directory");
            absolute_paths(doc.as_table_mut(), from);
            std::fs::write(dir.join("uv.toml"), doc.to_string())?;
        }
        let mut cmd = self.command.clone();
        // It still runs in the project, so that a path in the environment leads
        // where it does for the project.
        cmd.env
            .insert("UV_PROJECT".into(), dir.to_string_lossy().into_owned());
        cmd.args.truncate(1);
        let upgrades = relaxed.iter();
        cmd.args
            .extend(upgrades.map(|name| format!("--upgrade-package={name}")));
        self.configure_age(&mut cmd);
        debug!(
            "looking for newer releases of {}",
            relaxed.iter().join(", ")
        );
        let execute = |cmd: &DepsCommand| -> Result<()> {
            let args = cmd.args.iter().map(String::as_str).collect_vec();
            let output = super::probe(cmd, env, remove, root, &args)?;
            if !output.status.success() {
                bail!(
                    "uv could not resolve newer releases of {}: {}",
                    relaxed.iter().join(", "),
                    String::from_utf8_lossy(&output.stderr).trim()
                );
            }
            Ok(())
        };
        let copy = ProjectLock {
            manifest: dir.join("pyproject.toml"),
            lockfile: dir.join("uv.lock"),
            // The project itself can have another version in the copy.
            limits: self.limits.ignoring(&project.left_out).into(),
            ..self.clone()
        };
        let Err(err) = copy.update_uv(&cmd, &execute).await else {
            return Ok(std::fs::read_to_string(&copy.lockfile)?);
        };
        if self.limits.is_empty() {
            return Err(err);
        }
        // What breaks a limit here does not matter when it raises no requirement, and
        // `plan_uv` checks that. A fix is no reason to break one.
        debug!("looking again without the limits: {err:#}");
        let copy = ProjectLock {
            limits: Default::default(),
            fixes: Default::default(),
            ..copy
        };
        std::fs::write(&copy.lockfile, lockfile)?;
        copy.update_uv(&cmd, &execute).await?;
        Ok(std::fs::read_to_string(&copy.lockfile)?)
    }
}

/// The `uv.toml` that uv reads for the project at `root`, if one takes the place
/// of a `pyproject.toml`.
fn settings_file(root: &Path) -> Option<PathBuf> {
    for dir in root.ancestors() {
        let settings = dir.join("uv.toml");
        if settings.is_file() {
            return Some(settings);
        }
        let text = std::fs::read_to_string(dir.join("pyproject.toml")).unwrap_or_default();
        let doc = Document::parse(text);
        if doc.is_ok_and(|doc| uv_table(doc.as_table()).is_some()) {
            return None;
        }
    }
    None
}

/// Writes a project called `name` that requires nothing to a directory in `stubs`.
/// The name is from a manifest, and one such as `/etc` would lead elsewhere.
fn write_stand_in(stubs: &Path, name: &str, version: &str) -> Result<()> {
    let is_plain = |c: char| c.is_ascii_alphanumeric() || c == '-';
    if name.is_empty() || !name.chars().all(is_plain) {
        bail!("{name:?} is not the name of a Python package");
    }
    let dir = stubs.join(name);
    crate::file::create_dir_all(&dir)?;
    let mut project = Table::new();
    project["name"] = toml_edit::value(name);
    project["version"] = toml_edit::value(version);
    let mut manifest = DocumentMut::new();
    manifest["project"] = Item::Table(project);
    std::fs::write(dir.join("pyproject.toml"), manifest.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(dir: &Path, manifest: &str) -> ProjectLock {
        std::fs::write(dir.join("pyproject.toml"), manifest).unwrap();
        std::fs::write(dir.join("uv.lock"), "version = 1\n").unwrap();
        ProjectLock {
            provider: "uv",
            manifest: dir.join("pyproject.toml"),
            lockfile: dir.join("uv.lock"),
            age_exclude: BTreeSet::new(),
            fixes: Default::default(),
            limits: Default::default(),
            selected: vec![],
            within_major: false,
            majors: None,
            raised: None,
            cutoff: None,
            command: crate::deps::DepsCommand {
                inline: false,
                program: "uv".into(),
                args: vec!["lock".into(), "--upgrade".into()],
                env: Default::default(),
                cwd: None,
                description: String::new(),
            },
            security: None,
        }
    }

    fn relaxed_copy(project: &Project, relaxed: &BTreeSet<&str>, lock: &Lock) -> String {
        let stubs = std::env::temp_dir();
        project.relaxed(relaxed, lock, &stubs).unwrap()
    }

    const MANIFEST: &str = r#"
[build-system]
requires = ["hatchling<2"]

[project]
name = "Demo"
dynamic = ["version"]
dependencies = [
  "Django[argon2]>=4.2,<5",  # keep
  'packaging==23.0',
  "internal==1.0",
  "sibling>=1",
  "direct @ https://example.com/direct.whl",
  "numpy<2 ; python_version < '3.12'",
  "numpy>=2 ; python_version >= '3.12'",
  "odd===1",
]
[project.optional-dependencies]
all = ["demo[extra]"]
extra = ["torch==2.4.*"]

[dependency-groups]
dev = [{ include-group = "test" }, "ruff"]
test = ["pytest~=7.0"]

[tool.uv]
index-url = "simple"
[[tool.uv.index]]
name = "corp"
url = "https://corp.example.com/simple"
explicit = true
[tool.uv.sources]
internal = { index = "corp" }
sibling = { path = "../sibling" }
"#;

    #[test]
    fn a_stand_in_stays_in_its_directory() {
        let dir = tempfile::tempdir().unwrap();
        let stubs = dir.path().join("stubs");
        let outside = dir.path().join("outside");
        for name in [outside.to_str().unwrap(), "a/b", "a\\b", "c:", "a\"b", ""] {
            assert!(write_stand_in(&stubs, name, "0").is_err(), "{name}");
        }
        assert!(!outside.exists() && !stubs.exists());
        write_stand_in(&stubs, "my-app2", "1.2").unwrap();
        assert!(stubs.join("my-app2/pyproject.toml").is_file());
    }

    #[test]
    fn reads_what_an_index_has() {
        let dir = tempfile::tempdir().unwrap();
        let project = Project::read(&project(dir.path(), MANIFEST)).unwrap();
        let text = &project.texts[0].1;
        let found = project.found.iter();
        let found = found.map(|f| (f.name.as_str(), &text[f.specifier.clone()]));
        assert_eq!(
            found.collect_vec(),
            [
                ("django", ">=4.2,<5"),
                ("packaging", "==23.0"),
                ("internal", "==1.0"),
                ("torch", "==2.4.*"),
                ("ruff", ""),
                ("pytest", "~=7.0"),
            ]
        );
        let skipped = project.skipped.keys().map(String::as_str);
        assert_eq!(skipped.collect_vec(), ["numpy", "odd"]);
        let local = project.local.iter().map(String::as_str);
        assert_eq!(local.collect_vec(), ["demo", "direct", "sibling"]);
    }

    #[test]
    fn what_a_build_backend_requires_limits_the_copy() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        let manifest = "[project]\nname = 'My_App'\ndynamic = ['dependencies', 'optional-dependencies']\n[dependency-groups]\ndev = ['django==4.2']\n";
        let copy = |manifest: &str, requires: &str| {
            let project = Project::read(&project(&root, manifest)).unwrap();
            let lock = format!(
                "[[package]]\nname = 'my-app'\nsource = {{ editable = '.' }}\n[package.metadata]\nrequires-dist = [{requires}]"
            );
            let lock = Lock::parse(&lock).unwrap();
            let copy = project.relaxed(&["django"].into(), &lock, &std::env::temp_dir());
            copy.map(|copy| copy.parse::<toml::Table>().unwrap())
        };
        let list = |table: &toml::Table, key: &str| {
            let list = table["project"].get(key).cloned();
            list.map(|list| list.to_string()).unwrap_or_default()
        };
        let requires = r#"
            { name = "django", extras = ["argon2"], specifier = "<6" },
            { name = "six", marker = "python_full_version < '3.12'", specifier = ">=1" },
            { name = "direct", url = "https://example.com/direct.whl" },
            { name = "attrs", marker = "python_full_version < '3.12' and extra == 'Old_One'", specifier = "<25" },
            { name = "idna", marker = "extra == 'Old_One'", specifier = "<3" },
        "#;
        let all = copy(manifest, requires).unwrap();
        assert_eq!(
            all["project"]["dependencies"],
            toml::Value::from(vec![
                "django[argon2]<6",
                "six>=1 ; python_full_version < '3.12'",
                "direct @ https://example.com/direct.whl",
            ])
        );
        assert_eq!(
            all["project"]["optional-dependencies"]["old-one"],
            toml::Value::from(vec!["attrs<25 ; python_full_version < '3.12'", "idna<3"])
        );
        assert!(
            all["dependency-groups"]["dev"]
                .to_string()
                .contains(">=4.2")
        );
        // As uv writes the markers of one for several extras.
        let several = r#"
            { name = "attrs", marker = "extra != 'a'" },
            { name = "idna", marker = "extra == 'a' or extra == 'b'", specifier = "<4" },
            { name = "six", marker = "(python_full_version < '3.13' and sys_platform == 'linux') or (sys_platform == 'linux' and extra == 'a')" },
            { name = "toml", marker = "platform_version == ' or ' or (sys_platform != 'win32' and extra == 'b')" },
            { name = "tomli", marker = "python_full_version < '3.13' and (sys_platform == 'linux' or sys_platform == 'win32') or (sys_platform == 'linux' or sys_platform == 'win32') and extra == 'a'" },
        "#;
        let several = copy(manifest, several).unwrap();
        let project_table = &several["project"];
        assert_eq!(
            project_table["dependencies"],
            toml::Value::from(vec![
                "attrs",
                "six ; python_full_version < '3.13' and sys_platform == 'linux'",
                "toml ; platform_version == ' or '",
                "tomli ; python_full_version < '3.13' and sys_platform == 'linux'",
                "tomli ; python_full_version < '3.13' and sys_platform == 'win32'",
            ])
        );
        let extras = &project_table["optional-dependencies"];
        assert_eq!(
            extras["a"],
            toml::Value::from(vec![
                "idna<4",
                "six ; sys_platform == 'linux'",
                "tomli ; sys_platform == 'linux'",
                "tomli ; sys_platform == 'win32'",
            ])
        );
        assert_eq!(
            extras["b"],
            toml::Value::from(vec!["idna<4", "toml ; sys_platform != 'win32'"])
        );
        // The project always has a release of itself that fits.
        let own = "[project]\nname = 'My_App'\nversion = '1.2'\n[project.optional-dependencies]\nall = [\"my-app[one]==1.2 ; python_version > '3'\", 'My.App[one]']\none = ['django<5']\n";
        assert_eq!(
            copy(own, "").unwrap()["project"]["optional-dependencies"]["all"],
            toml::Value::from(vec!["My_App[one]>=0 ; python_version > '3'", "My_App[one]"])
        );
        // What another package requires of it is a limit.
        assert_eq!(
            copy(own, "").unwrap()["project"]["version"].as_str(),
            Some("1.2")
        );
        let dynamic = copy(&own.replace("version = '1.2'", "dynamic = ['version']"), "").unwrap();
        assert_eq!(
            dynamic["project"]["name"].as_str(),
            Some("mise-upgrade-my-app")
        );
        assert_eq!(
            dynamic["project"]["optional-dependencies"]["all"],
            toml::Value::from(vec![
                "mise-upgrade-my-app[one]>=0 ; python_version > '3'",
                "mise-upgrade-my-app[one]"
            ])
        );
        let stand_ins = &dynamic["tool"]["uv"]["override-dependencies"];
        assert!(stand_ins[0].as_str().unwrap().starts_with("my-app @ "));
        // The manifest has what is not dynamic.
        let own = manifest.replace("'dependencies', ", "");
        assert_eq!(list(&copy(&own, requires).unwrap(), "dependencies"), "[]");
        let git = "{ name = 'tool', git = 'https://example.com/tool' }";
        assert!(copy(manifest, git).is_err());
        let named =
            format!("{manifest}[tool.uv.sources]\ntool = {{ git = 'https://example.com/tool' }}\n");
        assert_eq!(
            list(&copy(&named, git).unwrap(), "dependencies"),
            r#"["tool"]"#
        );
    }

    #[test]
    fn the_copy_leads_to_the_same_packages() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        let project = Project::read(&project(&root, MANIFEST)).unwrap();
        let relaxed = ["django", "torch", "pytest"].into();
        let lock = "requires-python = '>=3.11'\n[[package]]\nname = 'demo'\nversion = '1.2'\n";
        let lock = Lock::parse(lock).unwrap();
        let copy: toml::Table = relaxed_copy(&project, &relaxed, &lock).parse().unwrap();
        let strings = |value: &toml::Value| {
            let list = value.as_array().unwrap().iter();
            list.map(|v| v.as_str().unwrap_or("(group)").to_string())
                .collect_vec()
        };
        let own = &copy["project"];
        assert_eq!(own["requires-python"].as_str(), Some(">=3.11"));
        assert_eq!(own["version"].as_str(), Some("1.2"));
        assert_eq!(
            strings(&own["dependencies"]),
            [
                "Django[argon2]>=4.2",
                "packaging==23.0",
                "internal==1.0",
                "sibling>=1",
                "direct @ https://example.com/direct.whl",
                "numpy<2 ; python_version < '3.12'",
                "numpy>=2 ; python_version >= '3.12'",
                "odd===1",
            ]
        );
        let extras = &own["optional-dependencies"];
        assert_eq!(strings(&extras["all"]), ["Demo[extra]"]);
        assert_eq!(strings(&extras["extra"]), ["torch>=2.4"]);
        let groups = &copy["dependency-groups"];
        assert_eq!(strings(&groups["dev"]), ["(group)", "ruff"]);
        assert_eq!(strings(&groups["test"]), ["pytest>=7.0"]);
        let uv = &copy["tool"]["uv"];
        assert_eq!(
            uv["index-url"].as_str(),
            Some(&*root.join("simple").to_string_lossy())
        );
        assert_eq!(uv["index"][0]["name"].as_str(), Some("corp"));
        let sources = uv["sources"].as_table().unwrap();
        assert_eq!(sources.keys().collect_vec(), ["internal", "sibling"]);
        assert_eq!(
            sources["sibling"]["path"].as_str(),
            Some(&*root.join("../sibling").to_string_lossy())
        );
        assert!(!copy.contains_key("build-system"));
    }

    #[test]
    fn extras_of_a_member_can_still_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let member = dir.path().join("api");
        std::fs::create_dir_all(&member).unwrap();
        let text = "[project]\nname = 'Api'\n[project.optional-dependencies]\n\
             cpu = ['torch==2.4']\ngpu = ['torch==2.5']\nall = ['api[cpu]', 'rich']\n\
             [dependency-groups]\ndev = ['ruff']\n[tool.uv]\ndev-dependencies = ['mypy']\n";
        std::fs::write(member.join("pyproject.toml"), text).unwrap();
        let manifest = "[project]\nname = 'demo'\n[project.optional-dependencies]\nx = []\n\
             [tool.uv]\nconflicts = [[{ package = 'api', extra = 'cpu' }, { package = 'api', extra = 'gpu' }], \
             [{ package = 'demo', extra = 'x' }, { package = 'api', extra = 'all' }], \
             [{ package = 'gone' }, { extra = 'x' }]]\n\
             [tool.uv.workspace]\nmembers = ['api']\n";
        let project = Project::read(&project(dir.path(), manifest)).unwrap();
        let copy = relaxed_copy(&project, &BTreeSet::new(), &Lock::parse("").unwrap());
        let copy: toml::Table = copy.parse().unwrap();
        let groups = copy["dependency-groups"].as_table().unwrap();
        assert_eq!(
            groups["mise-member-1-extra-all"].as_array().unwrap(),
            &vec!["rich".into()]
        );
        assert_eq!(
            groups["mise-member-1-group-dev"].as_array().unwrap(),
            &vec!["ruff".into(), "mypy".into()]
        );
        let expected: toml::Table = "conflicts = [\n\
             [{ group = 'mise-member-1-extra-cpu' }, { group = 'mise-member-1-extra-gpu' }],\n\
             [{ extra = 'x' }, { group = 'mise-member-1-extra-all' }]]"
            .parse()
            .unwrap();
        assert_eq!(copy["tool"]["uv"]["conflicts"], expected["conflicts"]);
    }

    #[test]
    fn an_index_that_only_a_member_defines_is_in_the_copy() {
        let dir = tempfile::tempdir().unwrap();
        let member = dir.path().join("api");
        std::fs::create_dir_all(&member).unwrap();
        let write = |indexes: &str| {
            let text = format!(
                "[project]\nname = 'api'\ndependencies = ['internal<2']\n\
                 [tool.uv.sources]\ninternal = {{ index = 'corp' }}\n{indexes}"
            );
            std::fs::write(member.join("pyproject.toml"), text).unwrap();
        };
        let copy = |index: &str| {
            let manifest = format!(
                "[project]\nname = 'demo'\n[tool.uv]\nindex = [{index}]\n\
                 [tool.uv.workspace]\nmembers = ['api']\n"
            );
            let project = Project::read(&project(dir.path(), &manifest)).unwrap();
            let lock = Lock::parse("version = 1\n").unwrap();
            let copy = project.relaxed(&BTreeSet::new(), &lock, &std::env::temp_dir())?;
            let copy: toml::Table = copy.parse().unwrap();
            Ok::<_, jdx_err::Report>(copy["tool"]["uv"]["index"].as_array().unwrap().clone())
        };
        let own = "{ name = 'main', url = 'https://main.example/simple' }";
        for written in [
            "[[tool.uv.index]]\nname = 'corp'\nurl = 'https://corp.example/simple'\n\
             [[tool.uv.index]]\nname = 'unused'\nurl = 'https://unused.example/simple'\n",
            "[tool.uv]\nindex = [{ name = 'corp', url = 'https://corp.example/simple', default = true }]\n",
        ] {
            write(written);
            let indexes = copy(own).unwrap();
            let names = indexes.iter().map(|index| index["name"].as_str().unwrap());
            assert_eq!(names.collect::<Vec<_>>(), ["main", "corp"], "{written}");
            assert_eq!(indexes[1]["explicit"].as_bool(), Some(true));
            assert!(indexes[1].get("default").is_none(), "{written}");
            assert!(indexes[0].get("explicit").is_none());
        }
        let same = "{ name = 'corp', url = 'https://corp.example/simple' }";
        assert_eq!(copy(same).unwrap().len(), 1);
        let other = "{ name = 'corp', url = 'https://other.example/simple' }";
        assert!(copy(other).is_err());
    }

    #[test]
    fn sources_are_compared_by_what_they_say() {
        let dir = tempfile::tempdir().unwrap();
        for (member, unclear) in [
            ("{ editable = true, path='../lib' }", false),
            ("{ path = '../lib' }", true),
            ("{ path = '../lib', editable = true, extra = 'x' }", true),
        ] {
            for name in ["api", "lib"] {
                std::fs::create_dir_all(dir.path().join(name)).unwrap();
            }
            let text = format!("[project]\nname = 'api'\n[tool.uv.sources]\nlib = {member}\n");
            std::fs::write(dir.path().join("api/pyproject.toml"), text).unwrap();
            let manifest = "[project]\nname = 'demo'\ndependencies = ['lib', 'django<5']\n\
                 [tool.uv.sources]\nlib = { path = 'lib', editable = true }\n\
                 [tool.uv.workspace]\nmembers = ['api']\n";
            let project = Project::read(&project(dir.path(), manifest)).unwrap();
            assert_eq!(project.unclear.contains("lib"), unclear, "{member}");
            assert!(project.sources.contains_key("lib"), "{member}");
        }
    }

    #[test]
    fn a_reference_to_a_place_stays_if_it_leads_there_from_anywhere() {
        let dir = tempfile::tempdir().unwrap();
        let project = Project::read(&project(dir.path(), "[project]\nname = 'demo'\n")).unwrap();
        for (reference, stays) in [
            ("lib @ file:/src/lib", true),
            ("lib @ file://localhost/src/lib", true),
            ("lib @ file://server/share/lib", true),
            ("lib @ file:../lib", false),
            ("lib @ file://./lib", false),
            ("lib[x] @ file:///src/lib ; python_version > '3'", true),
            ("lib @ git+ssh://git@example.com/lib", true),
            ("lib @ ../lib", false),
            ("lib @ C:\\lib", false),
        ] {
            let copied = project.relax(reference, &BTreeSet::new(), None);
            assert_eq!(copied.as_deref(), stays.then_some(reference));
        }
    }

    #[test]
    fn a_requirement_never_goes_back() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = "[project]\nname = 'demo'\n\
             dependencies = [\"django>=5,<6 ; python_version >= '3.12'\"]\n";
        let project = Project::read(&project(dir.path(), manifest)).unwrap();
        let target = |versions: &[&str]| project.found[0].target(versions);
        // Another package has the older one for an older Python.
        assert_eq!(target(&["4.2.9", "6.1"]), Target::new("6.1"));
        assert_eq!(target(&["5.2", "6.1"]), Target::new("5.2"));
        assert_eq!(target(&["4.2.9"]), None);
    }

    #[test]
    fn the_members_of_a_workspace_are_read_together() {
        let dir = tempfile::tempdir().unwrap();
        let member = dir.path().join("packages/api");
        std::fs::create_dir_all(&member).unwrap();
        let api = "[project]\nname = 'api'\nversion = '1.5'\ndependencies = ['httpx~=0.27', 'demo']\n\
             [dependency-groups]\nDev = ['ruff']\n\
             [tool.uv.dependency-groups]\nDev = { requires-python = '>=3.13' }\n\
             [tool.uv.sources]\ndemo = { workspace = true }\n";
        // It is the same project, whatever asks for it.
        let of_group = api.replace("workspace = true", "workspace = true, group = 'dev'");
        std::fs::write(member.join("pyproject.toml"), of_group).unwrap();
        let manifest = "[project]\nname = 'demo'\nversion = '1'\ndependencies = ['httpx<1', 'api']\n\
             [dependency-groups]\nmise-member-1 = ['rich']\n\
             [tool.uv]\noverride-dependencies = ['api>=1', 'idna<4']\n\
             [tool.uv.workspace]\nmembers = ['packages/*']\n";
        let lock = Lock::parse("").unwrap();
        // One that the project does not override has to suit the others.
        let plain = manifest.replace("'api>=1', ", "");
        let plain = Project::read(&project(dir.path(), &plain)).unwrap();
        let plain = relaxed_copy(&plain, &["httpx"].into(), &lock);
        let plain: toml::Table = plain.parse().unwrap();
        assert_eq!(plain["project"]["name"].as_str(), Some("demo"));
        assert_eq!(plain["project"]["version"].as_str(), Some("1"));
        let constraints = plain["tool"]["uv"]["constraint-dependencies"].as_array();
        let stub = stand_in(&std::env::temp_dir(), "api").unwrap();
        assert_eq!(
            constraints.unwrap().as_slice(),
            [format!("api @ {stub}").into()]
        );
        std::fs::write(member.join("pyproject.toml"), api).unwrap();
        let project = Project::read(&project(dir.path(), manifest)).unwrap();
        assert_eq!(project.found.len(), 4);
        let copy = relaxed_copy(&project, &["httpx"].into(), &lock);
        let copy: toml::Table = copy.parse().unwrap();
        let own = copy["project"]["dependencies"].as_array().unwrap();
        assert_eq!(own.as_slice(), ["httpx".into()]);
        let groups = &copy["dependency-groups"];
        assert_eq!(
            groups["mise-member-1"].as_array().unwrap().as_slice(),
            ["rich".into()]
        );
        // A group of the member keeps its versions of Python.
        assert_eq!(
            copy["tool"]["uv"]["dependency-groups"]["mise-member-of-1-group-dev"]["requires-python"]
                .as_str(),
            Some(">=3.13")
        );
        assert!(groups.get("mise-member-of-1-group-dev").is_some());
        // No index is asked for the member, whatever requires it.
        let overrides = copy["tool"]["uv"]["override-dependencies"].as_array();
        assert_eq!(
            overrides.unwrap().as_slice(),
            ["idna<4".into(), format!("api @ {stub}").into()]
        );
        assert!(project.unclear.is_empty());
        let member = &groups["mise-member-of-1"];
        assert_eq!(
            member.as_array().unwrap().as_slice(),
            ["httpx>=0.27".into()]
        );
    }

    #[test]
    fn the_project_is_not_one_of_its_locked_packages() {
        let names = locked_names(
            "[[package]]\nname = 'demo'\nversion = '1'\nsource = { virtual = '.' }\n\
             [[package]]\nname = 'django'\nversion = '4.2'\nsource = { registry = 'https://pypi.org/simple' }\n",
        );
        assert_eq!(names.unwrap(), ["django".to_string()].into());
    }
}
