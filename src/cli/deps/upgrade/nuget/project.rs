//! Where a .NET repository names the versions of its packages: MSBuild files,
//! global.json and the manifest of its tools. MSBuild is not run, so a version
//! that takes more than one property to work out is not read.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use itertools::Itertools;
use jdx_err::{Result, WrapErr};
use roxmltree::Node;
use serde_json::value::RawValue;

use super::super::ci::included;
use super::super::pins::{self, Pin};
use super::super::xml::{self, Value};
use super::config;
use super::version::Version;

const PROJECTS: [&str; 3] = ["csproj", "fsproj", "vbproj"];
/// The files that projects import.
const SHARED: [&str; 3] = ["props", "targets", "proj"];

/// The items that name a package.
const ITEMS: [&str; 4] = [
    "PackageReference",
    "PackageVersion",
    "GlobalPackageReference",
    "PackageDownload",
];

/// What moves where packages come from, besides nuget.config.
const SOURCES: [&str; 3] = [
    "RestoreSources",
    "RestoreAdditionalProjectSources",
    "RestoreConfigFile",
];

/// The files MSBuild imports by itself, into the projects below them.
pub(super) const IMPORTED: [&str; 3] = [
    "Directory.Build.props",
    "Directory.Build.targets",
    "Directory.Packages.props",
];

/// The version of what the project itself publishes.
const OWN: [&str; 6] = [
    "version",
    "versionprefix",
    "packageversion",
    "assemblyversion",
    "fileversion",
    "informationalversion",
];

pub(super) struct Project {
    pub files: BTreeMap<PathBuf, String>,
    pub pins: Vec<Pin>,
    /// The directories with projects.
    dirs: BTreeSet<PathBuf>,
    /// The directories with projects that use each package, by lowercase id.
    used: BTreeMap<String, BTreeSet<PathBuf>>,
    /// The packages, by lowercase id, that are SDKs: a lock file does not have
    /// them, and they can add packages to it.
    pub sdks: BTreeSet<String>,
    /// The files that say where packages come from in a way mise cannot follow.
    pub sources: Vec<PathBuf>,
    /// The files that put a lock file where mise does not look for one.
    pub far_locks: Vec<PathBuf>,
    /// The lock files that are links, or that Git ignores.
    pub hidden_locks: Vec<PathBuf>,
    /// The files that MSBuild imports and the search for files leaves out.
    pub ignored: Vec<PathBuf>,
    pub locks: Vec<PathBuf>,
    /// Every project file, also those that are not UTF-8.
    pub projects: Vec<PathBuf>,
    /// The excluded ones with a lock file somewhere else.
    excluded_far: Vec<PathBuf>,
    /// The excluded ones that set where packages come from.
    pub excluded_sources: Vec<PathBuf>,
}

fn has_extension(path: &Path, extensions: &[&str]) -> bool {
    let extension = path.extension().and_then(|extension| extension.to_str());
    extension.is_some_and(|e| extensions.iter().any(|known| known.eq_ignore_ascii_case(e)))
}

pub(super) fn is_project(path: &Path) -> bool {
    has_extension(path, &PROJECTS)
}

pub(super) fn is_lock(path: &Path) -> bool {
    let name = path.file_name().and_then(|name| name.to_str());
    name.is_some_and(|name| {
        let name = name.to_ascii_lowercase();
        name.starts_with("packages.") && name.ends_with("lock.json")
    })
}

/// Whether `value`, of NuGetLockFilePath in the file at `path`, is a lock file next
/// to the project with a name NuGet itself would give it.
fn is_near_lock(value: &str, path: &Path) -> bool {
    let here = "$(MSBuildProjectDirectory)";
    let value = value.trim();
    let name = match value.get(..here.len()) {
        Some(start) if start.eq_ignore_ascii_case(here) => {
            let rest = &value[here.len()..];
            // The property does not end in one.
            if !rest.starts_with(['/', '\\']) {
                return false;
            }
            rest.trim_start_matches(['/', '\\'])
        }
        _ => value,
    };
    let named = |project: &str| name.eq_ignore_ascii_case(&format!("packages.{project}.lock.json"));
    name.eq_ignore_ascii_case("packages.lock.json")
        || named("$(MSBuildProjectName)")
        || is_project(path) && named(&stem(path))
}

/// The name of a project in that of its lock file.
fn stem(path: &Path) -> String {
    let stem = path.file_stem().and_then(|stem| stem.to_str());
    stem.unwrap_or_default().replace(' ', "_")
}

fn parent(path: &Path) -> &Path {
    path.parent().unwrap_or(Path::new(""))
}

/// Whether what the shared file at `path` says can count in the file `user`.
/// `dirs` are the ones with projects.
fn reaches(path: &Path, user: &Path, dirs: &BTreeSet<PathBuf>) -> bool {
    if is_project(path) {
        return false;
    }
    let dir = parent(path);
    let name = path.file_name().and_then(|name| name.to_str());
    let is_imported =
        name.is_some_and(|name| IMPORTED.iter().any(|n| n.eq_ignore_ascii_case(name)));
    // Any project can import another one, or one with no project below it.
    path.is_absolute()
        || !is_imported
        || user.starts_with(dir)
        || !dirs.iter().any(|known| known.starts_with(dir))
}

/// A version in an item: one as it is, or the property that has it.
enum Wanted {
    Literal(Value),
    Property(String),
}

impl Wanted {
    fn read(value: Value) -> Option<Self> {
        let Value { text, span } = value;
        if let Some(name) = text.strip_prefix("$(").and_then(|t| t.strip_suffix(')')) {
            let plain = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.');
            let name = name.to_ascii_lowercase();
            return (name.bytes().all(plain) && !OWN.contains(&name.as_str()))
                .then_some(Self::Property(name));
        }
        // [1.2.3] is that version alone, as opposed to that or a newer one.
        let exact = text.strip_prefix('[').and_then(|t| t.strip_suffix(']'));
        let start = span.start + usize::from(exact.is_some());
        let version = exact.unwrap_or(&text);
        Version::parse(version)?;
        Some(Self::Literal(Value {
            span: start..start + version.len(),
            text: version.to_string(),
        }))
    }
}

/// What one MSBuild file says.
#[derive(Default)]
struct Read {
    /// Packages, with their version when the item has it.
    items: Vec<(String, Option<Wanted>)>,
    properties: Vec<(String, Value)>,
    sdks: Vec<String>,
    /// The properties that are a part of a version.
    parts: BTreeSet<String>,
    own_sources: bool,
    far_lock: bool,
}

/// The names of the properties in `text`.
fn properties_in(text: &str) -> Vec<String> {
    let names = text.split("$(").skip(1);
    let names = names.filter_map(|rest| rest.split_once(')'));
    names.map(|(name, _)| name.to_ascii_lowercase()).collect()
}

fn attribute<'a, 'i>(node: Node<'a, 'i>, name: &str) -> Option<roxmltree::Attribute<'a, 'i>> {
    let mut attributes = node.attributes();
    attributes.find(|attribute| attribute.name().eq_ignore_ascii_case(name))
}

/// The value of a piece of metadata, which can be an attribute or an element.
fn metadata(text: &str, node: Node, name: &str) -> Option<Value> {
    let mut children = node
        .children()
        .filter(|child| child.is_element() && child.tag_name().name().eq_ignore_ascii_case(name));
    // Which of several counts is for MSBuild to say.
    match (attribute(node, name), children.next(), children.next()) {
        (Some(found), None, _) => xml::attribute(text, found),
        (None, Some(child), None) => xml::text(text, child),
        _ => None,
    }
}

/// The properties in every metadata `name` of `node`, however it is written.
fn counted(node: Node, name: &str) -> Vec<String> {
    let children = node.children().filter(Node::is_element);
    let children = children.filter(|child| child.tag_name().name().eq_ignore_ascii_case(name));
    let own = attribute(node, name).map(|found| found.value().to_string());
    let texts = own.into_iter().chain(children.map(xml::inner));
    texts.flat_map(|text| properties_in(&text)).collect()
}

/// Reads `text`, of the file at `path`.
fn read(text: &str, path: &Path) -> Result<Read> {
    let mut read = Read::default();
    let doc = xml::parse(text)?;
    for node in doc.descendants().filter(Node::is_element) {
        let name = node.tag_name().name();
        let in_group = |group: &str| {
            let parent = node.parent().filter(Node::is_element);
            parent.is_some_and(|parent| parent.tag_name().name() == group)
        };
        // MSBuild ignores case in the names of items and properties alone.
        if ITEMS.iter().any(|item| item.eq_ignore_ascii_case(name)) && !in_group("PropertyGroup") {
            let ids = attribute(node, "Include").or_else(|| attribute(node, "Update"));
            let Some(ids) = ids else {
                // In an ItemDefinitionGroup, it is for every package without its own.
                for metadata_name in ["Version", "VersionOverride"] {
                    read.parts.extend(counted(node, metadata_name));
                }
                continue;
            };
            let ids = ids.value().split(';').map(str::trim);
            let ids = ids.filter(|id| !id.is_empty());
            // The names that come from a property, item or wildcard are not known.
            let (unknown, ids): (Vec<_>, Vec<_>) =
                ids.partition(|id| id.contains(['$', '@', '%', '*', '(']));
            for metadata_name in ["Version", "VersionOverride"] {
                let value = metadata(text, node, metadata_name).and_then(Wanted::read);
                if value.is_none() || !unknown.is_empty() {
                    read.parts.extend(counted(node, metadata_name));
                }
            }
            for id in ids {
                let mut any = false;
                for metadata_name in ["Version", "VersionOverride"] {
                    let Some(value) = metadata(text, node, metadata_name) else {
                        continue;
                    };
                    // It is not to change for one that is not known.
                    if let Some(version) = Wanted::read(value).filter(|_| unknown.is_empty()) {
                        any = true;
                        read.items.push((id.to_string(), Some(version)));
                    }
                }
                if !any {
                    read.items.push((id.to_string(), None));
                }
            }
        } else if in_group("PropertyGroup") {
            read.own_sources |= SOURCES.iter().any(|own| own.eq_ignore_ascii_case(name));
            // One that is not literal still counts, as another definition.
            let value = xml::text(text, node).unwrap_or_else(|| {
                read.parts.extend(properties_in(&xml::inner(node)));
                Value {
                    text: String::new(),
                    span: node.range(),
                }
            });
            // A package is not to change those.
            if OWN.iter().any(|own| own.eq_ignore_ascii_case(name)) {
                read.parts.insert(name.to_ascii_lowercase());
            }
            read.far_lock |=
                name.eq_ignore_ascii_case("NuGetLockFilePath") && !is_near_lock(&value.text, path);
            read.properties.push((name.to_ascii_lowercase(), value));
        } else if name == "Sdk" || name == "Import" {
            let id = attribute(node, if name == "Sdk" { "Name" } else { "Sdk" });
            let version = metadata(text, node, "Version").and_then(Wanted::read);
            if let (Some(id), Some(version)) = (id, version) {
                read.sdks.push(id.value().to_string());
                read.items.push((id.value().to_string(), Some(version)));
            } else {
                read.parts.extend(counted(node, "Version"));
            }
        }
        if name == "Project"
            && let Some(sdks) = attribute(node, "Sdk").and_then(|sdks| xml::attribute(text, sdks))
        {
            let mut start = sdks.span.start;
            for sdk in sdks.text.split(';') {
                if let Some((id, version)) = sdk.split_once('/') {
                    let at = start + id.len() + 1;
                    let wanted = Wanted::read(Value {
                        text: version.to_string(),
                        span: at..at + version.len(),
                    });
                    if let Some(version) = wanted {
                        read.sdks.push(id.trim().to_string());
                        read.items.push((id.trim().to_string(), Some(version)));
                    } else {
                        read.parts.extend(properties_in(version));
                    }
                }
                start += sdk.len() + 1;
            }
        }
    }
    Ok(read)
}

/// The place of the string `raw` in `text`, which it borrows from, without its
/// quotes.
fn string(text: &str, raw: &RawValue) -> Option<Value> {
    let inner = raw.get().strip_prefix('"')?.strip_suffix('"')?;
    let start = raw.get().as_ptr() as usize - text.as_ptr() as usize + 1;
    (!inner.contains('\\')).then(|| Value {
        text: inner.to_string(),
        span: start..start + inner.len(),
    })
}

type Reader = fn(&str) -> Result<Vec<(String, Value)>>;
type Object<'a> = BTreeMap<String, &'a RawValue>;

/// The object in `text`, which can start with a byte order mark.
fn object(text: &str) -> Result<Object<'_>> {
    Ok(serde_json::from_str(text.trim_start_matches('\u{feff}'))?)
}

/// The packages of `msbuild-sdks` in a global.json.
fn sdks(text: &str) -> Result<Vec<(String, Value)>> {
    let doc = object(text)?;
    let Some(sdks) = doc.get("msbuild-sdks") else {
        return Ok(vec![]);
    };
    let sdks: Object = serde_json::from_str(sdks.get())?;
    let sdks = sdks.into_iter();
    Ok(sdks
        .filter_map(|(id, raw)| Some((id, string(text, raw)?)))
        .collect())
}

/// The packages in a dotnet-tools.json.
fn tools(text: &str) -> Result<Vec<(String, Value)>> {
    let doc = object(text)?;
    let Some(tools) = doc.get("tools") else {
        return Ok(vec![]);
    };
    let mut found = vec![];
    for (id, tool) in serde_json::from_str::<Object>(tools.get())? {
        let tool: Object = serde_json::from_str(tool.get())?;
        if let Some(version) = tool.get("version").and_then(|raw| string(text, raw)) {
            found.push((id, version));
        }
    }
    Ok(found)
}

impl Project {
    pub(super) fn read(root: &Path, exclude: &[PathBuf]) -> Result<Self> {
        let mut project = Self {
            files: BTreeMap::new(),
            pins: vec![],
            dirs: BTreeSet::new(),
            used: BTreeMap::new(),
            sdks: BTreeSet::new(),
            sources: vec![],
            far_locks: vec![],
            hidden_locks: vec![],
            ignored: vec![],
            locks: vec![],
            projects: vec![],
            excluded_far: vec![],
            excluded_sources: vec![],
        };
        // The spelling of an id that comes first is the one for all of them.
        let mut ids: BTreeMap<String, String> = BTreeMap::new();
        let mut id = |name: String| {
            let known = ids.entry(name.to_ascii_lowercase());
            known.or_insert(name).clone()
        };
        let mut pins = vec![];
        let pin = |path: &Path, value: Value, package: String| Pin {
            path: path.to_owned(),
            span: value.span,
            version: value.text,
            packages: [package].into(),
        };
        let mut properties: BTreeMap<String, Vec<(PathBuf, Value)>> = BTreeMap::new();
        let mut wanted: Vec<(PathBuf, String, String)> = vec![];
        // The properties that count in a way mise cannot follow, by user.
        let mut loose: Vec<(PathBuf, String)> = vec![];
        let mut dirs = BTreeSet::new();
        let mut uses: Vec<(PathBuf, String)> = vec![];
        let excluded = |path: &Path| {
            exclude
                .iter()
                .any(|p| path.starts_with(p.strip_prefix(".").unwrap_or(p)))
        };
        let paths = included(root, &[])?;
        for path in paths.iter().cloned() {
            let name = path.file_name().and_then(|name| name.to_str());
            let name = name.unwrap_or_default().to_ascii_lowercase();
            let json = match name.as_str() {
                "global.json" => Some(sdks as Reader),
                "dotnet-tools.json" => Some(tools as Reader),
                _ => None,
            };
            let name_is_global = name == "global.json";
            if is_lock(&path) {
                project.locks.push(path.clone());
            }
            if json.is_none() && !is_project(&path) && !has_extension(&path, &SHARED) {
                continue;
            }
            let (text, is_editable) = match std::fs::read(root.join(&path)) {
                Ok(bytes) => xml::decoded(bytes),
                Err(err) => {
                    warn_once!("not updating {}: {err}", path.display());
                    continue;
                }
            };
            // What it says still counts for the other files.
            if !is_editable {
                warn_once!("not updating {}: it is not UTF-8", path.display());
            }
            if let Some(json) = json {
                // One with comments is JSON to .NET alone.
                match json(&text) {
                    Ok(found) => {
                        for (name, value) in found {
                            if Version::parse(&value.text).is_some() {
                                let name = id(name);
                                if name_is_global {
                                    project.sdks.insert(name.to_ascii_lowercase());
                                }
                                uses.push((path.clone(), name.clone()));
                                pins.push(pin(&path, value, name));
                            }
                        }
                    }
                    Err(err) => warn_once!("not updating {}: {err}", path.display()),
                }
                if is_editable {
                    project.files.insert(path, text);
                }
                continue;
            }
            let read = match read(&text, &path) {
                Ok(read) => read,
                Err(err) => {
                    warn_once!("not updating {}: {err}", path.display());
                    continue;
                }
            };
            if is_project(&path) {
                dirs.insert(parent(&path).to_owned());
                project.projects.push(path.clone());
            }
            // What an excluded project does with its own packages is up to it.
            if !(is_project(&path) && excluded(&path)) {
                if read.own_sources {
                    project.sources.push(path.clone());
                }
                if read.far_lock {
                    project.far_locks.push(path.clone());
                }
            } else {
                if read.far_lock {
                    project.excluded_far.push(path.clone());
                }
                if read.own_sources {
                    project.excluded_sources.push(path.clone());
                }
            }
            for (name, value) in read.properties {
                let known = properties.entry(name).or_default();
                known.push((path.clone(), value));
            }
            let sdks = read.sdks.iter().map(|name| name.to_ascii_lowercase());
            project.sdks.extend(sdks);
            loose.extend(read.parts.into_iter().map(|name| (path.clone(), name)));
            for (name, version) in read.items {
                let name = id(name);
                uses.push((path.clone(), name.clone()));
                match version {
                    Some(Wanted::Literal(value)) => pins.push(pin(&path, value, name)),
                    Some(Wanted::Property(property)) => {
                        wanted.push((path.clone(), property, name));
                    }
                    None => {}
                }
            }
            if is_editable {
                project.files.insert(path, text);
            }
        }
        // MSBuild looks for these above the project too, and reads them when Git
        // ignores them. mise edits no version there.
        let mut imports = vec![];
        for name in IMPORTED {
            let mut above = root.ancestors().skip(1).map(|dir| dir.join(name));
            imports.extend(above.find(|path| path.is_file()));
            let near = dirs.iter().flat_map(|dir| dir.ancestors());
            let near: BTreeSet<_> = near.map(|dir| dir.join(name)).collect();
            // Some file systems find it in any case.
            let is_same = |a: &Path, b: &Path| a.as_os_str().eq_ignore_ascii_case(b.as_os_str());
            let seen = |path: &PathBuf| paths.iter().any(|known| is_same(known, path));
            let missed = |path: &PathBuf| !seen(path) && root.join(path).is_file();
            project.ignored.extend(near.into_iter().filter(missed));
        }
        for path in imports.iter().chain(&project.ignored) {
            let (text, _) = xml::decoded(std::fs::read(root.join(path))?);
            let read = read(&text, path);
            let read = read.wrap_err_with(|| format!("reading {}", path.display()))?;
            for (name, value) in read.properties {
                let known = properties.entry(name).or_default();
                known.push((path.clone(), value));
            }
            let items = read.items.into_iter();
            let used = items.filter_map(|(_, version)| match version {
                Some(Wanted::Property(name)) => Some(name),
                _ => None,
            });
            let used = used.chain(read.parts);
            loose.extend(used.map(|name| (path.clone(), name)));
            if read.far_lock {
                project.far_locks.push(path.clone());
            }
            if read.own_sources {
                project.sources.push(path.clone());
            }
        }
        // What a project defines is for itself alone. A shared file can be for
        // projects that define another value.
        let defined = |user: &Path, property: &str| {
            let defined = properties.get(property).into_iter().flatten();
            let defined = defined.filter(|(path, _)| {
                !is_project(user) || path == user || reaches(path, user, &dirs)
            });
            defined.collect_vec()
        };
        let mut found = vec![];
        for (user, property, name) in wanted {
            // Which of several counts is for MSBuild to say.
            if let [(path, value)] = defined(&user, &property).as_slice()
                && (*path == user || reaches(path, &user, &dirs))
                && let Some(Wanted::Literal(version)) = Wanted::read(value.clone())
            {
                let spot = (path.clone(), value.span.start);
                found.push((spot, pin(path, version, name)));
            } else {
                loose.push((user, property));
            }
        }
        let spots = |user: &Path, property: &str| {
            let defined = defined(user, property).into_iter();
            let spots = defined.map(|(path, value)| {
                let spot = (path.clone(), value.span.start);
                (spot, properties_in(&value.text))
            });
            spots.collect_vec()
        };
        let stay = pins::behind(loose, &spots);
        let found = found.into_iter().filter(|(spot, _)| !stay.contains(spot));
        pins.extend(found.map(|(_, pin)| pin));
        for (path, name) in uses {
            let used = project.used.entry(name.to_ascii_lowercase()).or_default();
            if !has_extension(&path, &SHARED) || dirs.is_empty() {
                used.insert(parent(&path).to_owned());
                // Every project below a global.json can use its SDKs.
                let is_global = path.file_name();
                if is_global.is_some_and(|name| name.eq_ignore_ascii_case("global.json")) {
                    let below = dirs.iter().filter(|dir| dir.starts_with(parent(&path)));
                    used.extend(below.cloned());
                }
                continue;
            }
            let reached = dirs
                .iter()
                .filter(|dir| reaches(&path, &dir.join("_"), &dirs));
            used.extend(reached.cloned());
        }
        // The search for files leaves out links and what Git ignores.
        for dir in dirs.iter().filter(|dir| !excluded(dir)) {
            for entry in std::fs::read_dir(root.join(dir))? {
                let entry = entry?;
                let path = dir.join(entry.file_name());
                if is_lock(&path) && !project.locks.contains(&path) && !excluded(&path) {
                    project.hidden_locks.push(path);
                }
            }
        }
        pins.retain(|pin| !excluded(&pin.path) && project.files.contains_key(&pin.path));
        project.pins = pins::merged(pins);
        project.dirs = dirs;
        Ok(project)
    }

    pub(super) fn names(&self) -> BTreeSet<String> {
        pins::names(&self.pins)
    }

    /// The directories whose sources `package` comes from.
    pub(super) fn dirs(&self, package: &str) -> BTreeSet<PathBuf> {
        let used = self.used.get(&package.to_ascii_lowercase());
        used.cloned().unwrap_or_default()
    }

    /// An excluded project that takes one of `packages` from the file at `edited`,
    /// with a lock file that mise does not see.
    pub(super) fn unseen(&self, edited: &Path, packages: &BTreeSet<String>) -> Option<&Path> {
        let mut far = self.excluded_far.iter().map(PathBuf::as_path);
        far.find(|path| {
            // An SDK counts for every project below the file that names it.
            let uses = |package: &String| {
                self.dirs(package).contains(parent(path))
                    || self.sdks.contains(&package.to_ascii_lowercase())
                        && self.touches(edited, path)
            };
            reaches(edited, path, &self.dirs) && packages.iter().any(uses)
        })
    }

    /// Whether an edit of `edited` can change what the project next to `path` has.
    pub(super) fn touches(&self, edited: &Path, path: &Path) -> bool {
        match has_extension(edited, &SHARED) {
            true => reaches(edited, path, &self.dirs),
            false => path.starts_with(parent(edited)),
        }
    }

    /// The projects that the lock file at `path` is for.
    pub(super) fn locked_by(&self, path: &Path) -> Vec<&Path> {
        let files = self.projects.iter().map(PathBuf::as_path);
        let here = files.filter(|file| parent(file) == parent(path));
        let name = path.file_name().and_then(|name| name.to_str());
        // Projects that share a directory have one each, with their name.
        let own = name.and_then(|name| {
            let name = name.to_ascii_lowercase();
            let name = name.strip_prefix("packages.")?.strip_suffix(".lock.json")?;
            Some(name.to_string())
        });
        here.filter(|file| {
            let is_it = |own: &String| stem(file).eq_ignore_ascii_case(own);
            own.as_ref().is_none_or(is_it)
        })
        .collect_vec()
    }
}

/// The settings of every directory `package` is used in, when they agree on
/// where it comes from.
pub(super) fn settings(
    root: &Path,
    dirs: &BTreeSet<PathBuf>,
    package: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<config::Settings>> {
    let mut known: Option<config::Settings> = None;
    for dir in dirs {
        let settings = config::read(&root.join(dir), env)
            .wrap_err_with(|| format!("reading the NuGet sources of {package}"))?;
        match &known {
            Some(known) if known.sources_for(package) != settings.sources_for(package) => {
                return Ok(None);
            }
            Some(_) => {}
            None => known = Some(settings),
        }
    }
    Ok(known)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(files: &[(&str, &str)]) -> Project {
        let dir = tempfile::tempdir().unwrap();
        for (path, text) in files {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        Project::read(dir.path(), &[]).unwrap()
    }

    fn found(files: &[(&str, &str)]) -> Vec<(String, String)> {
        let project = project(files);
        let at = |pin: &Pin| project.files[&pin.path][pin.span.clone()].to_string();
        let pins = project.pins.iter();
        pins.map(|pin| (pin.packages.iter().join(" "), at(pin)))
            .collect()
    }

    fn pairs(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        let pairs = pairs.iter();
        pairs.map(|(a, b)| (a.to_string(), b.to_string())).collect()
    }

    #[test]
    fn versions_are_read_from_items() {
        let text = r#"<Project Sdk="Microsoft.NET.Sdk;MSTest.Sdk/3.6.0">
  <Sdk Name="Cake.Sdk" Version="5.0.0" />
  <ItemGroup>
    <PackageReference Include="A" Version="1.0.0" />
    <PackageReference Include="B"><Version>\r\n 2.0\r\n</Version></PackageReference>
    <PackageReference Update="C" version='[3.0.0]' />
    <PackageReference Include="D" VersionOverride="4.0.0-rc.1" />
    <PackageReference Include="E;F" Version="5.0.0" />
    <PackageReference Include="Range" Version="[1.0,2.0)" />
    <PackageReference Include="Floating" Version="1.*" />
    <PackageReference Include="Central" />
    <PackageReference Include="$(Name)" Version="1.0.0" />
    <!-- <PackageReference Include="Old" Version="1.0.0" /> -->
  </ItemGroup>
</Project>"#
            .replace("\\r\\n", "\r\n");
        assert_eq!(
            found(&[("a.csproj", &text)]),
            pairs(&[
                ("MSTest.Sdk", "3.6.0"),
                ("Cake.Sdk", "5.0.0"),
                ("A", "1.0.0"),
                ("B", "2.0"),
                ("C", "3.0.0"),
                ("D", "4.0.0-rc.1"),
                ("E F", "5.0.0"),
            ])
        );
    }

    #[test]
    fn the_version_of_the_package_itself_stays() {
        let text = |own: &str| {
            format!(
                "<Project><PropertyGroup><V>1.0.0</V>{own}</PropertyGroup><ItemGroup><PackageReference Include=\"A\" Version=\"$(V)\" /></ItemGroup></Project>"
            )
        };
        let versions = |own: &str| project(&[("a.csproj", &text(own))]).pins.len();
        assert_eq!(versions(""), 1);
        assert_eq!(versions("<PackageVersion>$(V)</PackageVersion>"), 0);
        assert_eq!(versions("<Version>$(V)</Version>"), 0);
    }

    #[test]
    fn a_property_is_followed_when_there_is_one_of_it() {
        let props = "<Project><PropertyGroup><Shared>1.0.0</Shared><Twice>1.0.0</Twice><Part>1.0.0</Part><Version>1.0.0</Version></PropertyGroup></Project>";
        let packages = r#"<Project><PropertyGroup><Twice>2.0.0</Twice></PropertyGroup><ItemGroup>
            <PackageVersion Include="A" Version="$(Shared)" />
            <PackageVersion Include="B" Version="$(shared)" />
            <PackageVersion Include="C" Version="$(Twice)" />
            <PackageVersion Include="D" Version="$(Version)" />
            <PackageVersion Include="E" Version="$(Part)" />
            <PackageVersion Include="F" Version="$(part)-rc" />
        </ItemGroup></Project>"#;
        let files = [
            ("Directory.Build.props", props),
            ("Directory.Packages.props", packages),
        ];
        assert_eq!(found(&files), pairs(&[("A B", "1.0.0")]));
    }

    #[test]
    fn json_files_name_sdks_and_tools() {
        let global = r#"{"sdk": {"version": "9.0.100"}, "msbuild-sdks": {"A.Sdk": "1.0.0"}}"#;
        let tools = r#"{"version": 1, "tools": {"dotnet-ef": {"version": "8.0.0", "commands": ["dotnet-ef"]}}}"#;
        let files = [
            (".config/dotnet-tools.json", tools),
            ("global.json", global),
        ];
        assert_eq!(
            found(&files),
            pairs(&[("dotnet-ef", "8.0.0"), ("A.Sdk", "1.0.0")])
        );
        assert!(found(&[("global.json", "{} // comment")]).is_empty());
    }

    #[test]
    fn a_shared_version_belongs_to_the_projects_below_it() {
        let item = r#"<Project><ItemGroup><PackageReference Include="A" Version="1.0.0" /></ItemGroup></Project>"#;
        let empty = "<Project />";
        let project = project(&[
            ("src/Directory.Build.props", item),
            ("src/app/app.csproj", empty),
            ("other/other.csproj", empty),
        ]);
        let dirs = project.dirs("a");
        assert_eq!(dirs, ["src/app"].map(PathBuf::from).into());
    }

    #[test]
    fn a_shared_file_with_no_project_below_it_can_belong_to_any() {
        let item = r#"<Project><ItemGroup><PackageVersion Include="A" Version="1.0.0" /></ItemGroup></Project>"#;
        let files = [("build/a.props", item), ("src/a.csproj", "<Project />")];
        assert_eq!(project(&files).dirs("a"), [PathBuf::from("src")].into());
        assert_eq!(
            project(&files[..1]).dirs("a"),
            [PathBuf::from("build")].into()
        );
    }

    #[test]
    fn a_property_of_another_project_does_not_count() {
        let define = |version: &str| format!("<PropertyGroup><V>{version}</V></PropertyGroup>");
        let item = r#"<ItemGroup><PackageReference Include="A" Version="$(V)" /></ItemGroup>"#;
        let file = |text: &str| format!("<Project>{text}</Project>");
        let (user, other) = (file(item), file(&define("1.0.0")));
        assert!(found(&[("a/a.csproj", &user), ("b/b.csproj", &other)]).is_empty());
        let near = "a/Directory.Build.props";
        let far = "b/Directory.Build.props";
        let files = [("a/a.csproj", user.as_str()), ("b/b.csproj", "<Project />")];
        let with = |more: &[(&str, &str)]| found(&[files.as_slice(), more].concat());
        assert_eq!(with(&[(near, &other)]), pairs(&[("A", "1.0.0")]));
        assert!(with(&[(far, &other)]).is_empty());
        // Any project can import one with a name of its own.
        assert_eq!(with(&[("b/v.props", &other)]), pairs(&[("A", "1.0.0")]));
        let both = file(&(define("1.0.0") + item));
        assert_eq!(
            found(&[("a.csproj", &both), ("b.csproj", &other)]),
            pairs(&[("A", "1.0.0")])
        );
    }

    #[test]
    fn an_excluded_project_keeps_its_sources_to_itself() {
        let dir = tempfile::tempdir().unwrap();
        let text =
            "<Project><PropertyGroup><RestoreSources>x</RestoreSources></PropertyGroup></Project>";
        std::fs::create_dir(dir.path().join("old")).unwrap();
        std::fs::write(dir.path().join("old/old.csproj"), text).unwrap();
        let sources = |exclude: &[PathBuf]| Project::read(dir.path(), exclude).unwrap().sources;
        assert_eq!(sources(&[]).len(), 1);
        assert!(sources(&["old".into()]).is_empty());
        // What is above the project counts for it.
        std::fs::write(dir.path().join(IMPORTED[0]), text).unwrap();
        let below = Project::read(&dir.path().join("old"), &["old.csproj".into()]).unwrap();
        assert_eq!(below.sources, [dir.path().join(IMPORTED[0])]);
    }

    #[test]
    fn a_lock_file_can_have_a_place_of_its_own() {
        for (value, near) in [
            ("packages.lock.json", true),
            ("packages.$(MSBuildProjectName).lock.json", true),
            (r"$(MSBuildProjectDirectory)\packages.lock.json", true),
            ("$(msbuildprojectdirectory)/packages.a.lock.json", true),
            ("$(MSBuildProjectDirectory)packages.lock.json", false),
            ("packages.b.lock.json", false),
            ("deps.json", false),
            ("locks/packages.lock.json", false),
            ("$(LockFile)", false),
        ] {
            let text = format!(
                "<Project><PropertyGroup><NuGetLockFilePath>{value}</NuGetLockFilePath></PropertyGroup></Project>"
            );
            let found = read(&text, Path::new("a.csproj")).unwrap().far_lock;
            assert_eq!(found, !near, "{value}");
        }
    }

    #[test]
    fn a_shared_version_can_be_in_a_lock_file_mise_does_not_see() {
        let dir = tempfile::tempdir().unwrap();
        let write = |path: &str, text: &str| {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, format!("<Project>{text}</Project>")).unwrap();
        };
        let version = |id: &str| format!(r#"<PackageVersion Include="{id}" Version="1.0.0" />"#);
        write(
            "Directory.Packages.props",
            &format!("<ItemGroup>{}{}</ItemGroup>", version("A"), version("B")),
        );
        write(
            "old/old.csproj",
            r#"<PropertyGroup><NuGetLockFilePath>deps.json</NuGetLockFilePath></PropertyGroup><ItemGroup><PackageReference Include="A" /></ItemGroup>"#,
        );
        write(
            "new/new.csproj",
            r#"<ItemGroup><PackageReference Include="B" /></ItemGroup>"#,
        );
        let project = Project::read(dir.path(), &["old".into()]).unwrap();
        assert!(project.far_locks.is_empty());
        let unseen = |id: &str| {
            let shared = Path::new("Directory.Packages.props");
            project.unseen(shared, &[id.to_string()].into())
        };
        assert_eq!(unseen("A"), Some(Path::new("old/old.csproj")));
        assert_eq!(unseen("C"), None);
    }

    #[test]
    fn a_property_that_a_file_above_uses_stays() {
        let dir = tempfile::tempdir().unwrap();
        let with = |version: &str| {
            let above = format!(
                r#"<Project><ItemGroup><PackageReference Include="A" Version="{version}" /></ItemGroup></Project>"#
            );
            std::fs::write(dir.path().join("Directory.Build.targets"), above).unwrap();
            let root = dir.path().join("app");
            std::fs::create_dir_all(&root).unwrap();
            let text = r#"<Project><PropertyGroup><V>1.0.0</V></PropertyGroup><ItemGroup><PackageReference Include="B" Version="$(V)" /></ItemGroup></Project>"#;
            std::fs::write(root.join("app.csproj"), text).unwrap();
            Project::read(&root, &[]).unwrap().pins.len()
        };
        assert_eq!(with("2.0.0"), 1);
        assert_eq!(with("$(V)"), 0);
    }

    #[test]
    fn a_property_counts_for_what_can_see_it() {
        let project_with = |v: &str, items: &str| {
            format!(
                "<Project><PropertyGroup>{v}</PropertyGroup><ItemGroup>{items}</ItemGroup></Project>"
            )
        };
        let item = |id: &str, version: &str| {
            format!(r#"<PackageReference Include="{id}" Version="{version}" />"#)
        };
        let v = "<V>1.0.0</V>";
        let a = project_with(v, &item("A", "$(V)"));
        // Another project has a property of that name for itself.
        let b = project_with(v, &item("B", "$(V)-rc"));
        assert_eq!(
            found(&[("a/a.csproj", &a), ("b/b.csproj", &b)]),
            [("A".to_string(), "1.0.0".to_string())]
        );
        // One can lead to another.
        let both = item("A", "$(V)") + &item("B", "$(W)");
        let c = project_with(&format!("{v}<W>$(X)</W><X>$(V)-rc</X>"), &both);
        assert_eq!(found(&[("c.csproj", &c)]), []);
        let c = project_with(&format!("{v}<W>2.0.0</W><X>$(V)-rc</X>"), &both);
        assert_eq!(found(&[("c.csproj", &c)]).len(), 2);
        // They count for a package that is not known, for one that mise cannot
        // edit, and for the project itself.
        let more = [
            item("$(Other)", "$(V)"),
            r#"<PackageReference Include="B"><Version>$(V)<!-- x --></Version></PackageReference>"#
                .to_string(),
            r#"<PackageReference Include="B"><Version>1.0</Version><Version>$(V)</Version></PackageReference>"#
                .to_string(),
        ];
        let sdk = format!(
            r#"<Project Sdk="A.Sdk/$(V)-rc"><PropertyGroup>{v}</PropertyGroup><ItemGroup>{}</ItemGroup></Project>"#,
            item("A", "$(V)")
        );
        assert_eq!(found(&[("c.csproj", &sdk)]), []);
        let c = project_with("", &item("A;$(Other)", "1.0.0"));
        assert_eq!(found(&[("c.csproj", &c)]), []);
        let json = "\u{feff}{\"msbuild-sdks\": {\"A.Sdk\": \"1.0.0\"}}";
        let read = sdks(json).unwrap();
        assert_eq!(&json[read[0].1.span.clone()], "1.0.0");
        for more in more {
            let c = project_with(v, &(item("A", "$(V)") + &more));
            assert_eq!(found(&[("c.csproj", &c)]), [], "{more}");
        }
        let c = project_with(&format!("{v}<Version>$(V)</Version>"), &item("A", "$(V)"));
        assert_eq!(found(&[("c.csproj", &c)]), []);
    }

    #[test]
    fn an_sdk_counts_for_every_project_below() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src/app")).unwrap();
        let json = r#"{"msbuild-sdks": {"Corp.Sdk": "1.0.0"}}"#;
        std::fs::write(dir.path().join("global.json"), json).unwrap();
        std::fs::write(dir.path().join("src/app/a.csproj"), "<Project />").unwrap();
        let project = Project::read(dir.path(), &[]).unwrap();
        let used = &project.used["corp.sdk"];
        assert!(used.contains(Path::new("")) && used.contains(Path::new("src/app")));
    }

    #[cfg(unix)]
    #[test]
    fn a_lock_file_that_the_search_leaves_out_is_found() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.csproj"), "<Project />").unwrap();
        std::os::unix::fs::symlink("x", dir.path().join("packages.lock.json")).unwrap();
        let links = |exclude: &[PathBuf]| Project::read(dir.path(), exclude).unwrap().hidden_locks;
        assert_eq!(links(&[]), [PathBuf::from("packages.lock.json")]);
        assert!(links(&["packages.lock.json".into()]).is_empty());
        std::fs::remove_file(dir.path().join("packages.lock.json")).unwrap();
        std::fs::write(dir.path().join("packages.lock.json"), "{}").unwrap();
        assert!(links(&[]).is_empty());
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        std::fs::write(dir.path().join(".gitignore"), "*.lock.json").unwrap();
        assert_eq!(links(&[]), [PathBuf::from("packages.lock.json")]);
        // So are the settings that MSBuild reads.
        std::fs::write(dir.path().join(".gitignore"), "*.props").unwrap();
        let path = dir.path().join(IMPORTED[0]);
        let text =
            "<Project><PropertyGroup><RestoreSources>x</RestoreSources></PropertyGroup></Project>";
        std::fs::write(path, text).unwrap();
        let sources = Project::read(dir.path(), &[]).unwrap().sources;
        assert_eq!(sources, [PathBuf::from(IMPORTED[0])]);
        // One that Git has and nobody can read is only a warning.
        std::fs::remove_file(dir.path().join(".gitignore")).unwrap();
        std::fs::write(dir.path().join(IMPORTED[0]), "<Project>").unwrap();
        assert!(Project::read(dir.path(), &[]).unwrap().ignored.is_empty());
    }

    #[test]
    fn a_property_that_is_a_default_stays() {
        let project = |default: &str| {
            format!(
                "<Project><PropertyGroup><V>1.0.0</V></PropertyGroup>
<ItemDefinitionGroup><PackageReference>{default}</PackageReference></ItemDefinitionGroup>
<ItemGroup><PackageReference Include='A' Version='$(V)' /><PackageReference Include='B' /></ItemGroup></Project>"
            )
        };
        assert_eq!(found(&[("a.csproj", &project(""))]).len(), 1);
        let default = project("<Version>$(V)</Version>");
        assert!(found(&[("a.csproj", &default)]).is_empty());
    }

    #[test]
    fn a_file_that_is_not_utf8_counts_and_stays() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, text: &str, wide: bool| {
            let units = text.encode_utf16().flat_map(u16::to_le_bytes);
            let bytes = match wide {
                true => [0xff, 0xfe].into_iter().chain(units).collect(),
                false => text.as_bytes().to_vec(),
            };
            std::fs::write(dir.path().join(name), bytes).unwrap();
        };
        let own = |text: &str| {
            format!(
                "<Project><PropertyGroup>{text}</PropertyGroup><ItemGroup><PackageReference Include='B' Version='1.0.0' /></ItemGroup></Project>"
            )
        };
        let item = "<Project><PropertyGroup><V>1.0.0</V></PropertyGroup><ItemGroup><packagereference Include='A' Version='$(V)' /></ItemGroup></Project>";
        write("a.csproj", item, false);
        write(
            "b.props",
            &own("<V>2.0.0</V><RestoreSources>x</RestoreSources>"),
            true,
        );
        let read = Project::read(dir.path(), &[]).unwrap();
        assert!(read.pins.is_empty());
        assert_eq!(read.sources, [PathBuf::from("b.props")]);
        write("b.props", &own(""), true);
        let read = Project::read(dir.path(), &[]).unwrap();
        assert_eq!(read.names(), ["A".to_string()].into());
    }

    #[test]
    fn a_lock_is_for_the_project_next_to_it() {
        let empty = "<Project />";
        let project = project(&[
            ("a/a.csproj", empty),
            ("a/packages.lock.json", "{}"),
            ("b/x.csproj", empty),
            ("b/y.csproj", empty),
            ("b/Packages.y.lock.json", "{}"),
        ]);
        let locked = |path: &str| project.locked_by(Path::new(path));
        assert_eq!(project.locks.len(), 2);
        assert_eq!(locked("a/packages.lock.json"), [Path::new("a/a.csproj")]);
        assert_eq!(locked("b/Packages.y.lock.json"), [Path::new("b/y.csproj")]);
    }
}
