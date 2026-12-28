//! Where a .NET repository names the versions of its packages: MSBuild files,
//! global.json and the manifest of its tools. MSBuild is not run, so a version
//! that takes more than one property to work out is not read.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use eyre::{Result, WrapErr};
use itertools::Itertools;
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

/// The version of what the project itself publishes.
const OWN: [&str; 3] = ["version", "versionprefix", "packageversion"];

pub(super) struct Project {
    pub files: BTreeMap<PathBuf, String>,
    pub pins: Vec<Pin>,
    /// The directories with projects that use each package, by lowercase id.
    used: BTreeMap<String, BTreeSet<PathBuf>>,
    /// The files that say where packages come from in a way mise cannot follow.
    pub sources: Vec<PathBuf>,
    pub locks: Vec<PathBuf>,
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
    name.is_some_and(|name| name.starts_with("packages.") && name.ends_with("lock.json"))
}

fn parent(path: &Path) -> &Path {
    path.parent().unwrap_or(Path::new(""))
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
    own_sources: bool,
}

fn attribute<'a, 'i>(node: Node<'a, 'i>, name: &str) -> Option<roxmltree::Attribute<'a, 'i>> {
    let mut attributes = node.attributes();
    attributes.find(|attribute| attribute.name().eq_ignore_ascii_case(name))
}

/// The value of a piece of metadata, which can be an attribute or an element.
fn metadata(text: &str, node: Node, name: &str) -> Option<Value> {
    if let Some(found) = attribute(node, name) {
        return xml::attribute(text, found);
    }
    let mut children = node.children().filter(Node::is_element);
    let child = children.find(|child| child.tag_name().name().eq_ignore_ascii_case(name))?;
    xml::text(text, child)
}

fn read(text: &str) -> Result<Read> {
    let mut read = Read::default();
    let doc = xml::parse(text)?;
    for node in doc.descendants().filter(Node::is_element) {
        let name = node.tag_name().name();
        let in_group = |group: &str| {
            let parent = node.parent().filter(Node::is_element);
            parent.is_some_and(|parent| parent.tag_name().name() == group)
        };
        if ITEMS.contains(&name) {
            let ids = attribute(node, "Include").or_else(|| attribute(node, "Update"));
            let Some(ids) = ids else { continue };
            let ids = ids.value().split(';').map(str::trim);
            // Not names that come from a property, item or wildcard.
            let ids = ids.filter(|id| !id.is_empty() && !id.contains(['$', '@', '%', '*', '(']));
            for id in ids {
                let mut any = false;
                for metadata_name in ["Version", "VersionOverride"] {
                    let version = metadata(text, node, metadata_name).and_then(Wanted::read);
                    if let Some(version) = version {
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
            let value = xml::text(text, node).unwrap_or(Value {
                text: String::new(),
                span: node.range(),
            });
            read.properties.push((name.to_ascii_lowercase(), value));
        } else if name == "Sdk" || name == "Import" {
            let id = attribute(node, if name == "Sdk" { "Name" } else { "Sdk" });
            let version = metadata(text, node, "Version").and_then(Wanted::read);
            if let (Some(id), Some(version)) = (id, version) {
                read.items.push((id.value().to_string(), Some(version)));
            }
        }
        if name == "Project"
            && let Some(sdks) = attribute(node, "Sdk").and_then(|sdks| xml::attribute(text, sdks))
        {
            let mut start = sdks.span.start;
            for sdk in sdks.text.split(';') {
                if let Some((id, version)) = sdk.split_once('/') {
                    let at = start + id.len() + 1;
                    let version = Wanted::read(Value {
                        text: version.to_string(),
                        span: at..at + version.len(),
                    });
                    if let Some(version) = version {
                        read.items.push((id.trim().to_string(), Some(version)));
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

/// The packages of `msbuild-sdks` in a global.json.
fn sdks(text: &str) -> Result<Vec<(String, Value)>> {
    let doc: Object = serde_json::from_str(text)?;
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
    let doc: Object = serde_json::from_str(text)?;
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
            used: BTreeMap::new(),
            sources: vec![],
            locks: vec![],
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
        let mut wanted: Vec<(String, String)> = vec![];
        let mut dirs = BTreeSet::new();
        let mut uses: Vec<(PathBuf, String)> = vec![];
        for path in included(root, &[])? {
            let name = path.file_name().and_then(|name| name.to_str());
            let name = name.unwrap_or_default().to_ascii_lowercase();
            let json = match name.as_str() {
                "global.json" => Some(sdks as Reader),
                "dotnet-tools.json" => Some(tools as Reader),
                _ => None,
            };
            if is_lock(&path) {
                project.locks.push(path.clone());
            }
            if json.is_none() && !is_project(&path) && !has_extension(&path, &SHARED) {
                continue;
            }
            let text = match std::fs::read_to_string(root.join(&path)) {
                Ok(text) => text,
                Err(err) => {
                    warn_once!("not updating {}: {err}", path.display());
                    continue;
                }
            };
            if let Some(json) = json {
                // One with comments is JSON to .NET alone.
                match json(&text) {
                    Ok(found) => {
                        for (name, value) in found {
                            if Version::parse(&value.text).is_some() {
                                let name = id(name);
                                uses.push((path.clone(), name.clone()));
                                pins.push(pin(&path, value, name));
                            }
                        }
                    }
                    Err(err) => warn_once!("not updating {}: {err}", path.display()),
                }
                project.files.insert(path, text);
                continue;
            }
            let read = match read(&text) {
                Ok(read) => read,
                Err(err) => {
                    warn_once!("not updating {}: {err}", path.display());
                    continue;
                }
            };
            if is_project(&path) {
                dirs.insert(parent(&path).to_owned());
            }
            if read.own_sources {
                project.sources.push(path.clone());
            }
            for (name, value) in read.properties {
                let known = properties.entry(name).or_default();
                known.push((path.clone(), value));
            }
            for (name, version) in read.items {
                let name = id(name);
                uses.push((path.clone(), name.clone()));
                match version {
                    Some(Wanted::Literal(value)) => pins.push(pin(&path, value, name)),
                    Some(Wanted::Property(property)) => wanted.push((property, name)),
                    None => {}
                }
            }
            project.files.insert(path, text);
        }
        for (property, name) in wanted {
            // Which of several counts is for MSBuild to say.
            if let Some([(path, value)]) = properties.get(&property).map(Vec::as_slice)
                && let Some(Wanted::Literal(value)) = Wanted::read(value.clone())
            {
                pins.push(pin(path, value, name));
            }
        }
        // What a shared file has is for the projects below it.
        for (path, name) in uses {
            let used = project.used.entry(name.to_ascii_lowercase()).or_default();
            used.insert(parent(&path).to_owned());
            if has_extension(&path, &SHARED) {
                let dir = parent(&path);
                used.extend(dirs.iter().filter(|p| p.starts_with(dir)).cloned());
            }
        }
        let excluded = |path: &Path| {
            exclude
                .iter()
                .any(|p| path.starts_with(p.strip_prefix(".").unwrap_or(p)))
        };
        pins.retain(|pin| !excluded(&pin.path));
        project.pins = pins::merged(pins);
        Ok(project)
    }

    pub(super) fn names(&self) -> BTreeSet<String> {
        self.pins.iter().map(|pin| pin.name().to_string()).collect()
    }

    /// The directories whose sources `package` comes from.
    pub(super) fn dirs(&self, package: &str) -> BTreeSet<PathBuf> {
        let used = self.used.get(&package.to_ascii_lowercase());
        used.cloned().unwrap_or_default()
    }

    /// The projects that the lock file at `path` is for.
    pub(super) fn locked_by(&self, path: &Path) -> Vec<&Path> {
        let files = self.files.keys().map(PathBuf::as_path);
        let here = files.filter(|file| is_project(file) && parent(file) == parent(path));
        let name = path.file_name().and_then(|name| name.to_str());
        // Projects that share a directory have one each, with their name.
        let own = name.and_then(|name| {
            let name = name.strip_prefix("packages.")?.strip_suffix(".lock.json")?;
            Some(name.to_ascii_lowercase())
        });
        here.filter(|file| {
            let stem = file.file_stem().and_then(|stem| stem.to_str());
            let stem = stem.unwrap_or_default();
            own.as_ref()
                .is_none_or(|own| stem.replace(' ', "_").eq_ignore_ascii_case(own))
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
    <PackageReference Include="B"><Version> 2.0 </Version></PackageReference>
    <PackageReference Update="C" version='[3.0.0]' />
    <PackageReference Include="D" VersionOverride="4.0.0-rc.1" />
    <PackageReference Include="E;F" Version="5.0.0" />
    <PackageReference Include="Range" Version="[1.0,2.0)" />
    <PackageReference Include="Floating" Version="1.*" />
    <PackageReference Include="Central" />
    <PackageReference Include="$(Name)" Version="1.0.0" />
    <!-- <PackageReference Include="Old" Version="1.0.0" /> -->
  </ItemGroup>
</Project>"#;
        assert_eq!(
            found(&[("a.csproj", text)]),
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
    fn a_property_is_followed_when_there_is_one_of_it() {
        let props = "<Project><PropertyGroup><Shared>1.0.0</Shared><Twice>1.0.0</Twice><Version>1.0.0</Version></PropertyGroup></Project>";
        let packages = r#"<Project><PropertyGroup><Twice>2.0.0</Twice></PropertyGroup><ItemGroup>
            <PackageVersion Include="A" Version="$(Shared)" />
            <PackageVersion Include="B" Version="$(shared)" />
            <PackageVersion Include="C" Version="$(Twice)" />
            <PackageVersion Include="D" Version="$(Version)" />
            <PackageVersion Include="E" Version="$(Shared)-rc" />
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
        assert_eq!(dirs, ["src", "src/app"].map(PathBuf::from).into());
    }

    #[test]
    fn a_lock_is_for_the_project_next_to_it() {
        let empty = "<Project />";
        let project = project(&[
            ("a/a.csproj", empty),
            ("a/packages.lock.json", "{}"),
            ("b/x.csproj", empty),
            ("b/y.csproj", empty),
            ("b/packages.y.lock.json", "{}"),
        ]);
        let locked = |path: &str| project.locked_by(Path::new(path));
        assert_eq!(project.locks.len(), 2);
        assert_eq!(locked("a/packages.lock.json"), [Path::new("a/a.csproj")]);
        assert_eq!(locked("b/packages.y.lock.json"), [Path::new("b/y.csproj")]);
    }
}
