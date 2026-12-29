//! What a pom.xml says about versions, and about where packages come from.
use std::collections::{BTreeMap, BTreeSet};

use jdx_err::Result;
use roxmltree::Node;

use super::super::xml::{self, Value};
use super::repo::{Package, Repo};

/// The elements that name a package and its version.
const USES: [&str; 5] = ["parent", "dependency", "plugin", "extension", "path"];

/// Properties that say the version of the project itself.
const OWN: [&str; 3] = ["revision", "changelist", "sha1"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Kind {
    Parent,
    Package,
    /// Plugins, and what else extends Maven, have repositories of their own.
    Plugin,
}

/// A version: one as it is, or the property that has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Wanted {
    Literal(Value),
    Property(String),
}

#[derive(Debug)]
pub(super) struct Use {
    pub kind: Kind,
    pub package: Package,
    pub version: Wanted,
    /// Whether children of the file have it too.
    pub inherited: bool,
}

/// The repositories of packages, and those of plugins.
#[derive(Default, Clone)]
pub(super) struct Repositories {
    pub packages: Vec<Repo>,
    pub plugins: Vec<Repo>,
}

/// Adds the ones of `more` whose id `repos` does not have, as Maven does with
/// what a file inherits.
pub(super) fn inherit(repos: &mut Vec<Repo>, more: Vec<Repo>) {
    let known: BTreeSet<_> = repos.iter().map(|repo| repo.id.clone()).collect();
    repos.extend(more.into_iter().filter(|repo| !known.contains(&repo.id)));
}

impl Repositories {
    /// Adds what comes from further away.
    pub(super) fn inherit(&mut self, other: Self) {
        inherit(&mut self.packages, other.packages);
        inherit(&mut self.plugins, other.plugins);
    }

    /// Adds what may count as well.
    pub(super) fn extend(&mut self, other: Self) {
        self.packages.extend(other.packages);
        self.plugins.extend(other.plugins);
    }
}

pub(super) struct Parent {
    pub package: Package,
    pub version: Option<Wanted>,
    /// The version as the file has it.
    pub text: Option<String>,
    /// Where it may be in the project, relative to this file.
    pub path: Option<String>,
}

#[derive(Default)]
pub(super) struct Pom {
    pub package: Option<Package>,
    /// The version of the project, as the file has it.
    pub version: Option<String>,
    pub parent: Option<Parent>,
    /// Every place that defines each property.
    pub properties: BTreeMap<String, Vec<Value>>,
    /// The properties that a profile sets.
    pub profiled: BTreeSet<String>,
    /// The properties in versions that mise does not update: of the project itself,
    /// of a package whose name is not written out, or with more in them.
    pub parts: BTreeSet<String>,
    pub uses: Vec<Use>,
    pub repositories: Repositories,
}

fn child<'a, 'i>(node: Node<'a, 'i>, name: &str) -> Option<Node<'a, 'i>> {
    let mut children = node.children();
    children.find(|child| child.is_element() && child.tag_name().name() == name)
}

fn text<'a>(node: Node<'a, '_>, name: &str) -> Option<&'a str> {
    child(node, name)?.text().map(str::trim)
}

/// The version `value` is, or names. None for a range, a snapshot, and what
/// only Maven can work out.
pub(super) fn wanted(value: Value) -> Option<Wanted> {
    let text = value.text.as_str();
    if let Some(name) = text.strip_prefix("${").and_then(|t| t.strip_suffix('}')) {
        let plain = !name.contains(['$', '{', '}']);
        return (plain && !OWN.contains(&name)).then(|| Wanted::Property(name.to_string()));
    }
    let plain = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'+');
    let is_version = text.bytes().all(plain)
        && text.bytes().any(|b| b.is_ascii_digit())
        && !text.to_ascii_uppercase().ends_with("-SNAPSHOT");
    is_version.then_some(Wanted::Literal(value))
}

/// The names of the properties in `text`.
pub(super) fn properties_in(text: &str) -> Vec<String> {
    let names = text.split("${").skip(1);
    let names = names.filter_map(|rest| rest.split_once('}'));
    names.map(|(name, _)| name.to_string()).collect()
}

/// The repositories that `node`, a project or a profile, adds. `expanded` writes
/// out the properties in an address.
pub(super) fn repositories(node: Node, expanded: &dyn Fn(&str) -> String) -> Repositories {
    let read = |list: &'static str, name: &'static str| {
        let entries = xml::children(node, list).flat_map(|list| xml::children(list, name));
        let repos = entries.filter_map(|repo| {
            // One for snapshots alone has no releases.
            let releases = child(repo, "releases").and_then(|node| text(node, "enabled"));
            let off = releases == Some("false");
            let written = |name: &str| child(repo, name).map(xml::inner);
            let url = written("url").or(off.then(String::new))?;
            let id = written("id").unwrap_or_default();
            let mut repo = Repo::new(id.trim(), &expanded(url.trim()));
            repo.off = off;
            Some(repo)
        });
        repos.collect()
    };
    Repositories {
        packages: read("repositories", "repository"),
        plugins: read("pluginRepositories", "pluginRepository"),
    }
}

impl Parent {
    /// Whether the version is that of `pom`, as far as that can be told: another
    /// one comes from a repository.
    pub(super) fn is_at(&self, pom: &Pom) -> bool {
        let plain = |text: &&String| !text.contains(['$', '[', '(', ',']);
        let versions = self.text.as_ref().filter(plain);
        let versions = versions.zip(pom.version.as_ref().filter(plain));
        versions.is_none_or(|(a, b)| a == b)
    }
}

impl Pom {
    /// `dir` is where the file is, for the addresses of repositories next to it.
    /// Reads `source`, of a file in `dir`. The properties in `given` have those values,
    /// whatever a file says.
    pub(super) fn parse(source: &str, dir: &str, given: &BTreeMap<String, String>) -> Result<Self> {
        let doc = xml::parse(source)?;
        let root = doc.root_element();
        let mut pom = Self::default();
        // Not only of the project: a dependency can be of its group.
        let own_group = text(root, "groupId")
            .or_else(|| text(child(root, "parent")?, "groupId"))
            .unwrap_or_default()
            .to_string();
        let package = |node: Node, group: Option<&str>| {
            let group = text(node, "groupId").or(group)?;
            let group = match group {
                "${project.groupId}" | "${pom.groupId}" | "${groupId}" => &own_group,
                group => group,
            };
            Package::new(group, text(node, "artifactId")?)
        };
        pom.package = package(root, Some(&own_group));
        let version = text(root, "version").or_else(|| text(child(root, "parent")?, "version"));
        pom.version = version.map(str::to_string);
        let version = child(root, "version").map(xml::inner).unwrap_or_default();
        pom.parts.extend(properties_in(&version));
        if let Some(node) = child(root, "parent") {
            let path = child(node, "relativePath").map(|path| path.text().unwrap_or_default());
            let path = path.unwrap_or("../pom.xml").trim();
            pom.parent = package(node, None).map(|package| Parent {
                package,
                version: child(node, "version")
                    .and_then(|version| wanted(xml::text(source, version)?)),
                text: text(node, "version").map(str::to_string),
                path: (!path.is_empty()).then(|| path.to_string()),
            });
        }
        let here = ["project.basedir", "basedir"];
        // With every value a profile can give them.
        let mut addresses: BTreeMap<String, BTreeSet<String>> = here
            .map(|name| (name.to_string(), [dir.to_string()].into()))
            .into();
        for node in doc.descendants().filter(Node::is_element) {
            let name = node.tag_name().name();
            if name == "properties" {
                let owner = node.parent().map(|parent| parent.tag_name().name());
                if !matches!(owner, Some("project" | "profile")) {
                    continue;
                }
                for property in node.children().filter(Node::is_element) {
                    let name = property.tag_name().name().to_string();
                    let values = addresses.entry(name.clone()).or_default();
                    values.insert(xml::inner(property).trim().to_string());
                    // One that is not literal is still another definition.
                    let value = xml::text(source, property).unwrap_or_else(|| {
                        pom.parts.extend(properties_in(&xml::inner(property)));
                        Value {
                            text: String::new(),
                            span: property.range(),
                        }
                    });
                    if owner == Some("profile") {
                        pom.profiled.insert(name.clone());
                    }
                    pom.properties.entry(name).or_default().push(value);
                }
            }
            if !USES.contains(&name) && !name.ends_with("ProcessorPath") {
                continue;
            }
            // The settings of a plugin can have elements with these names. Only
            // the ones for annotation processors are for packages.
            let mut above = node.ancestors().skip(1).map(|node| node.tag_name().name());
            let is_path = !matches!(name, "parent" | "dependency" | "plugin" | "extension");
            if is_path != above.clone().any(|name| name == "configuration")
                || is_path && !above.any(|name| name == "annotationProcessorPaths")
                || name == "parent" && node.parent() != Some(root)
            {
                continue;
            }
            // The other packages of a plugin come from where it does.
            let in_plugin = node
                .ancestors()
                .skip(1)
                .any(|node| matches!(node.tag_name().name(), "plugin" | "extensions"));
            let kind = match name {
                "parent" => Kind::Parent,
                "plugin" | "extension" => Kind::Plugin,
                "dependency" if in_plugin => Kind::Plugin,
                _ => Kind::Package,
            };
            if text(node, "scope") == Some("system") {
                continue;
            }
            // Not a package: what Eclipse is to do with the plugins of the project.
            if text(node, "groupId") == Some("org.eclipse.m2e") && name == "plugin" {
                continue;
            }
            let group = (name == "plugin").then_some("org.apache.maven.plugins");
            // These make another package of it.
            for part in ["groupId", "artifactId", "classifier", "type"] {
                let text = child(node, part).map(xml::inner).unwrap_or_default();
                pom.parts.extend(properties_in(&text));
            }
            let version = child(node, "version");
            let names = version.map(|version| properties_in(&xml::inner(version)));
            let version = version.and_then(|version| xml::text(source, version));
            match (package(node, group), version.and_then(wanted)) {
                (Some(package), Some(version)) => pom.uses.push(Use {
                    kind,
                    package,
                    version,
                    inherited: name != "parent" && text(node, "inherited") != Some("false"),
                }),
                _ => pom.parts.extend(names.into_iter().flatten()),
            }
        }
        for (name, value) in given {
            addresses.insert(name.clone(), [value.clone()].into());
        }
        // Another address can have other versions.
        let lists = ["repositories", "pluginRepositories"];
        let lists = root
            .descendants()
            .filter(|node| lists.contains(&node.tag_name().name()));
        let urls = lists.flat_map(|list| list.descendants());
        for url in urls.filter(|node| node.tag_name().name() == "url") {
            pom.parts.extend(properties_in(&xml::inner(url)));
        }
        // An edit of those would change nothing.
        pom.parts.extend(given.keys().cloned());
        let expanded = |url: &str| {
            let mut url = url.to_string();
            // One with several is left as it is, which is no address.
            for (name, values) in &addresses {
                if let (Some(value), 1) = (values.first(), values.len()) {
                    url = url.replace(&format!("${{{name}}}"), value);
                }
            }
            url
        };
        pom.repositories = repositories(root, &expanded);
        let profiles = xml::children(root, "profiles");
        for profile in profiles.flat_map(|node| xml::children(node, "profile")) {
            // Which profiles a build has is not known here, and one that is
            // missing could give away the name of a private package.
            pom.repositories.extend(repositories(profile, &expanded));
        }
        Ok(pom)
    }
}

#[cfg(test)]
mod tests {
    use super::super::repo::Place;
    use super::*;

    const POM: &str = r#"<project xmlns="http://maven.apache.org/POM/4.0.0">
  <parent><groupId>com.acme</groupId><artifactId>parent</artifactId><version>1.0</version></parent>
  <artifactId>app</artifactId>
  <properties><log.version>2.0</log.version><host>corp.example</host></properties>
  <repositories>
    <repository><id>corp</id><url>https://${host}/m2</url></repository>
    <repository><id>snap</id><url>https://snap.example</url><releases><enabled>false</enabled></releases></repository>
  </repositories>
  <dependencyManagement><dependencies>
    <dependency><groupId>org.bom</groupId><artifactId>bom</artifactId><version>3.0</version><type>pom</type><scope>import</scope></dependency>
  </dependencies></dependencyManagement>
  <dependencies>
    <dependency><groupId>org.log</groupId><artifactId>log</artifactId><version>${log.version}</version></dependency>
    <dependency><groupId>${project.groupId}</groupId><artifactId>lib</artifactId><version>${project.version}</version></dependency>
    <dependency><groupId>a</groupId><artifactId>managed</artifactId></dependency>
    <dependency><groupId>a</groupId><artifactId>range</artifactId><version>[1.0,2.0)</version></dependency>
    <dependency><groupId>a</groupId><artifactId>snapshot</artifactId><version>1.0-SNAPSHOT</version></dependency>
    <dependency><groupId>a</groupId><artifactId>system</artifactId><version>1.0</version><scope>system</scope></dependency>
    <dependency><groupId>a</groupId><artifactId>newest</artifactId><version>LATEST</version></dependency>
  </dependencies>
  <build><plugins>
    <plugin><artifactId>maven-compiler-plugin</artifactId><version>3.11.0</version>
      <configuration>
        <annotationProcessorPaths><path><groupId>p</groupId><artifactId>processor</artifactId><version>1.1</version></path></annotationProcessorPaths>
        <dependency><groupId>x</groupId><artifactId>x</artifactId><version>1.0</version></dependency>
      </configuration>
      <dependencies><dependency><groupId>d</groupId><artifactId>d</artifactId><version>1.2</version></dependency></dependencies>
    </plugin>
  </plugins></build>
</project>"#;

    #[test]
    fn a_pom_names_its_packages() {
        let pom = Pom::parse(POM, "/srv", &BTreeMap::new()).unwrap();
        assert_eq!(pom.package.unwrap().to_string(), "com.acme:app");
        let uses = pom.uses.iter().map(|used| {
            let version = match &used.version {
                Wanted::Literal(value) => {
                    assert_eq!(POM[value.span.clone()], value.text);
                    value.text.clone()
                }
                Wanted::Property(name) => format!("${name}"),
            };
            (used.kind, format!("{} {version}", used.package))
        });
        let expected = [
            (Kind::Parent, "com.acme:parent 1.0"),
            (Kind::Package, "org.bom:bom 3.0"),
            (Kind::Package, "org.log:log $log.version"),
            (Kind::Package, "com.acme:lib $project.version"),
            (
                Kind::Plugin,
                "org.apache.maven.plugins:maven-compiler-plugin 3.11.0",
            ),
            (Kind::Package, "p:processor 1.1"),
            (Kind::Plugin, "d:d 1.2"),
        ];
        let expected = expected.map(|(kind, text)| (kind, text.to_string()));
        assert_eq!(uses.collect::<Vec<_>>(), expected);
        let repos = pom.repositories.packages;
        let on: Vec<_> = repos.iter().filter(|repo| !repo.off).collect();
        assert_eq!((repos.len(), on.len()), (2, 1));
        assert!(*on[0] == Repo::new("corp", "https://corp.example/m2"));
    }

    #[test]
    fn an_address_that_depends_on_a_profile_is_not_known() {
        let place = |profile: &str| {
            let text = format!(
                "<project><properties><host>corp.example</host></properties>
                <repositories><repository><id>corp</id><url>https://${{host}}/m2</url></repository></repositories>
                <profiles><profile><properties><host>{profile}</host></properties></profile></profiles></project>"
            );
            let mut repos = Pom::parse(&text, "", &BTreeMap::new())
                .unwrap()
                .repositories
                .packages;
            repos.remove(0).place
        };
        assert!(matches!(place("corp.example"), Place::Remote(_)));
        assert!(matches!(place("repo1.maven.org"), Place::Unknown(_)));
    }
}
