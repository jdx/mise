//! What a project's `*.tf` files and lock files say about versions, with where
//! they say it, so that an edit replaces those characters and no others.
use std::collections::BTreeSet;
use std::ops::Range;
use std::path::{Component, Path, PathBuf};

use hcl_edit::Span;
use hcl_edit::expr::{Expression, ObjectKey};
use hcl_edit::structure::Body;
use jdx_err::{Result, bail, err};
use semver::Version;

use super::constraint;

pub(super) const REGISTRIES: [&str; 2] = ["registry.terraform.io", "registry.opentofu.org"];

/// The text of a string, and where it is between its quotes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Literal {
    pub text: String,
    pub span: Range<usize>,
}

impl Literal {
    /// None for anything but a plain string: one with an escape or a template
    /// is not a version to edit.
    fn new(source: &str, value: &Expression) -> Option<Self> {
        let text = value.as_str()?;
        let span = value.span()?;
        let span = span.start + 1..span.end.checked_sub(1)?;
        (source.get(span.clone())? == text).then(|| Self {
            text: text.to_owned(),
            span,
        })
    }
}

/// The address of a provider or a module in a registry.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) struct Address {
    /// None for the registry the project's own tool uses.
    pub host: Option<String>,
    /// `namespace/type`, or `namespace/name/provider` for a module.
    pub path: String,
}

impl Address {
    /// `source` as an address with `parts` parts after the host, or None when
    /// it is something else, such as a directory or a Git repository.
    fn parse(source: &str, parts: usize) -> Option<Self> {
        let source = source.to_ascii_lowercase();
        let mut names: Vec<&str> = source.split('/').collect();
        let host = (names.len() == parts + 1).then(|| names.remove(0));
        let word = |name: &&str| {
            let inside = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
            !name.is_empty() && name.bytes().all(inside)
        };
        if names.len() != parts || !names.iter().all(word) {
            return None;
        }
        if let Some(host) = host {
            let inside = |b: u8| b.is_ascii_alphanumeric() || b"-.:".contains(&b);
            if !host.contains('.') || !host.bytes().all(inside) {
                return None;
            }
        }
        Some(Self {
            host: host.map(str::to_owned),
            path: names.join("/"),
        })
    }

    pub(super) fn provider(source: &str) -> Option<Self> {
        match source.split('/').count() {
            1 => Self::parse(&format!("hashicorp/{source}"), 2),
            _ => Self::parse(source, 2),
        }
        // Built into the tool, so it has no versions.
        .filter(|address| address.host.as_deref() != Some("terraform.io"))
    }

    fn module(source: &str) -> Option<Self> {
        // `//` starts a directory inside the module.
        let source = source.split_once("//").map_or(source, |(source, _)| source);
        Self::parse(source, 3)
            // Terraform reads these as Git repositories.
            .filter(|a| !matches!(a.host.as_deref(), Some("github.com" | "bitbucket.org")))
    }

    /// This address, in the registry `host` when it names none.
    pub(super) fn in_registry(&self, host: &str) -> Self {
        Self {
            host: Some(self.host.as_deref().unwrap_or(host).to_owned()),
            path: self.path.clone(),
        }
    }

    /// What `--package` and a group call it. The same package has the same
    /// name in both of the public registries.
    pub(super) fn name(&self) -> String {
        match self.host.as_deref() {
            Some(host) if !REGISTRIES.contains(&host) => format!("{host}/{}", self.path),
            _ => self.path.clone(),
        }
    }
}

/// A version constraint in a `*.tf` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Constraint {
    /// What the file calls it, which an override file goes by.
    pub name: String,
    pub address: Address,
    pub literal: Literal,
}

/// Where the module that a file calls comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Source {
    /// A directory, as the file writes it.
    Local(String),
    Registry(Address),
    Elsewhere,
}

/// A `module` block. In an override file it can leave any of this to the file
/// that it overrides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Call {
    pub name: String,
    pub source: Option<Source>,
    /// Whether it has a version, which `version` holds when it can be edited.
    pub versioned: bool,
    pub version: Option<Literal>,
}

/// What one `*.tf` file says.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Config {
    pub providers: Vec<Constraint>,
    /// The names of the providers it requires, with or without a version.
    pub requires: BTreeSet<String>,
    /// Whether it says something about a provider that `providers` lacks.
    pub partial: bool,
    pub calls: Vec<Call>,
}

fn parse(text: &str) -> Result<Body> {
    // The parser counts from after a byte order mark.
    if text.starts_with('\u{feff}') {
        bail!("it starts with a byte order mark");
    }
    text.parse::<Body>()
        .map_err(|err| err!("{}", err.to_string().trim_end()))
}

fn key(key: &ObjectKey) -> Option<&str> {
    match key {
        ObjectKey::Ident(ident) => Some(ident.as_str()),
        ObjectKey::Expression(value) => value.as_str(),
    }
}

impl Config {
    pub(super) fn read(text: &str) -> Result<Self> {
        let body = parse(text)?;
        let mut config = Self::default();
        let settings = body.get_blocks("terraform");
        for block in settings.flat_map(|block| block.body.get_blocks("required_providers")) {
            for provider in block.body.attributes() {
                let name = provider.key.as_str().to_owned();
                config.requires.insert(name.clone());
                let mut source = Some(name.clone());
                // `aws = "~> 5.0"` is the older way to write it.
                let mut version = Literal::new(text, &provider.value);
                config.partial |= version.is_none() && !provider.value.is_object();
                for (attribute, value) in provider.value.as_object().into_iter().flatten() {
                    let literal = Literal::new(text, value.expr());
                    let attribute = key(attribute);
                    config.partial |=
                        literal.is_none() && matches!(attribute, Some("source" | "version"));
                    match (attribute, literal) {
                        // Not the default one when it cannot be read.
                        (Some("source"), literal) => source = literal.map(|l| l.text),
                        (Some("version"), literal) => version = literal,
                        _ => {}
                    }
                }
                let address = source.as_deref().and_then(Address::provider);
                if let (Some(address), Some(literal)) = (address, version) {
                    config.providers.push(Constraint {
                        name,
                        address,
                        literal,
                    });
                }
            }
        }
        // The oldest way to write a constraint. Which provider it is for can be
        // in another file.
        let mut blocks = body.get_blocks("provider");
        config.partial |= blocks.any(|block| block.body.get_attribute("version").is_some());
        for block in body.get_blocks("module") {
            let attribute = |name| block.body.get_attribute(name);
            let label = block.labels.first().map(|label| label.as_str());
            let source = attribute("source").map(|source| {
                let Some(Literal { text, .. }) = Literal::new(text, &source.value) else {
                    return Source::Elsewhere;
                };
                if text.starts_with("./") || text.starts_with("../") {
                    return Source::Local(text);
                }
                Address::module(&text).map_or(Source::Elsewhere, Source::Registry)
            });
            let version = attribute("version");
            config.calls.push(Call {
                name: label.unwrap_or_default().to_owned(),
                source,
                versioned: version.is_some(),
                version: version.and_then(|version| Literal::new(text, &version.value)),
            });
        }
        Ok(config)
    }
}

/// `path` below `dir`, or None where it leads out of the project.
pub(super) fn below(dir: &Path, path: &str) -> Option<PathBuf> {
    let mut dir = dir.to_owned();
    for part in Path::new(path).components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                if !dir.pop() {
                    return None;
                }
            }
            Component::Normal(name) => dir.push(name),
            _ => return None,
        }
    }
    Some(dir)
}

/// A provider in `.terraform.lock.hcl`.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Locked {
    pub address: Address,
    pub host: String,
    pub version: Version,
    version_span: Range<usize>,
    pub constraints: Option<Literal>,
    /// The attribute `constraints`, with its line when nothing else is on it.
    constraints_line: Range<usize>,
    pub hashes: Vec<String>,
    hashes_span: Option<Range<usize>>,
}

/// `span`, or the line it is on when that has nothing else, such as a comment.
fn whole_line(text: &str, span: Range<usize>) -> Range<usize> {
    let start = text[..span.start].rfind('\n').map_or(0, |at| at + 1);
    let end = text[span.end..].find('\n');
    let end = end.map_or(text.len(), |at| span.end + at + 1);
    let alone = [&text[start..span.start], &text[span.end..end]];
    match alone.iter().all(|text| text.trim().is_empty()) {
        true => start..end,
        false => span,
    }
}

impl Locked {
    pub(super) fn read_all(text: &str) -> Result<Vec<Self>> {
        let body = parse(text)?;
        let blocks = body.get_blocks("provider");
        blocks
            .map(|block| {
                let label = block.labels.first().map(|label| label.as_str());
                let label = label.unwrap_or_default();
                let read = || {
                    let address = Address::provider(label)?;
                    let host = address.host.clone()?;
                    let string = |name| {
                        let attribute = block.body.get_attribute(name)?;
                        Literal::new(text, &attribute.value)
                    };
                    let version = string("version")?;
                    let constraints = string("constraints").filter(|c| !c.text.trim().is_empty());
                    let line = constraints.as_ref().map_or(0..0, |constraints| {
                        let attribute = block.body.get_attribute("constraints");
                        let key = attribute.and_then(|attribute| attribute.key.span());
                        let start = key.map_or(constraints.span.start, |key| key.start);
                        // After the closing quote.
                        whole_line(text, start..constraints.span.end + 1)
                    });
                    let hashes = block.body.get_attribute("hashes");
                    let list = match hashes {
                        Some(hashes) => {
                            let values = hashes.value.as_array()?.iter();
                            let values = values.map(|hash| hash.as_str().map(str::to_owned));
                            values.collect::<Option<Vec<_>>>()?
                        }
                        None => vec![],
                    };
                    Some(Self {
                        address,
                        host,
                        version: constraint::version(&version.text)?.0,
                        version_span: version.span,
                        constraints,
                        constraints_line: line,
                        hashes: list,
                        hashes_span: hashes.and_then(|hashes| hashes.value.span()),
                    })
                };
                read().ok_or_else(|| err!("cannot read its entry for {label:?}"))
            })
            .collect()
    }

    /// The edit that gives it `constraints`, when it has others.
    pub(super) fn constrain(&self, constraints: String) -> Option<(Range<usize>, String)> {
        let old = self.constraints.as_ref()?;
        (old.text != constraints).then(|| match constraints.is_empty() {
            // Terraform leaves it out when there are none.
            true => (self.constraints_line.clone(), constraints),
            false => (old.span.clone(), constraints),
        })
    }

    /// The edits that give it `version`, `constraints` and `hashes`.
    pub(super) fn edits(
        &self,
        version: &Version,
        constraints: Option<String>,
        hashes: &[String],
    ) -> Vec<(Range<usize>, String)> {
        let mut edits = vec![(self.version_span.clone(), version.to_string())];
        edits.extend(constraints.and_then(|new| self.constrain(new)));
        if let Some(span) = &self.hashes_span {
            let lines = hashes.iter().map(|hash| format!("    \"{hash}\",\n"));
            edits.push((span.clone(), format!("[\n{}  ]", lines.collect::<String>())));
        }
        edits
    }
}

/// `text` with each of `edits`, which do not overlap, made.
pub(super) fn apply(text: &str, mut edits: Vec<(Range<usize>, String)>) -> String {
    edits.sort_by_key(|(span, _)| std::cmp::Reverse(span.start));
    let mut text = text.to_owned();
    for (span, new) in edits {
        text.replace_range(span, &new);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAIN: &str = r#"# versions
terraform {
  required_version = ">= 1.8.0"

  backend "azurerm" {
    key = "production.tfstate"
  }

  required_providers {
    azurerm = { # keep
      source  = "hashicorp/AzureRM"
      version = "~> 5.0" # and this
    }
    aws    = ">= 4.0"
    docker = { source = "kreuzwerker/docker" }
    odd    = { "source" = "example.com/team/odd", "version" = "1.0.0" }
    core   = { source = "terraform.io/builtin/terraform", version = "1.0.0" }
  }
}

module "vpc" {
  source  = "terraform-aws-modules/vpc/aws//modules/endpoints"
  version = "~> 5.0"
}
module "local" { source = "./modules/x" }
module "git" {
  source = "git::https://example.com/vpc.git?ref=v1.2.0"
}
module "unpinned" { source = "terraform-aws-modules/s3-bucket/aws" }

resource "null_resource" "a" {
  triggers = { version = "1.0.0" }
  script   = <<-EOT
    version = "1.0.0" ${var.x}
  EOT
}
"#;

    #[test]
    fn reads_the_versions_a_file_asks_for() {
        let config = Config::read(MAIN).unwrap();
        let read = |address: &Address, version: &Literal| {
            format!("{} {}", address.name(), &MAIN[version.span.clone()])
        };
        let providers = config.providers.iter();
        assert_eq!(
            Vec::from_iter(providers.map(|c| read(&c.address, &c.literal))),
            [
                "hashicorp/azurerm ~> 5.0",
                "hashicorp/aws >= 4.0",
                "example.com/team/odd 1.0.0"
            ]
        );
        let modules = config.calls.iter().filter_map(|call| match &call.source {
            Some(Source::Registry(address)) => Some(read(address, call.version.as_ref()?)),
            _ => None,
        });
        assert_eq!(
            Vec::from_iter(modules),
            ["terraform-aws-modules/vpc/aws ~> 5.0"]
        );
        let local = config.calls.iter().filter_map(|call| match &call.source {
            Some(Source::Local(dir)) => Some(format!("{} {dir}", call.name)),
            _ => None,
        });
        assert_eq!(Vec::from_iter(local), ["local ./modules/x"]);
        assert_eq!(config.calls.len(), 4);
        assert!(config.requires.contains("docker"));
        let edits = vec![(config.providers[0].literal.span.clone(), "~> 6.1".into())];
        let edited = apply(MAIN, edits);
        assert_eq!(edited, MAIN.replace("\"~> 5.0\" # and", "\"~> 6.1\" # and"));
        assert!(Config::read("terraform {").is_err());
    }

    #[test]
    fn a_module_is_only_followed_inside_the_project() {
        assert_eq!(below(Path::new("a/b"), "../c"), Some("a/c".into()));
        assert_eq!(below(Path::new(""), "./c/"), Some("c".into()));
        assert_eq!(below(Path::new("a"), "../../c"), None);
    }

    #[test]
    fn edits_a_lock_file_as_terraform_writes_it() {
        let lock = r#"# This file is maintained automatically by "terraform init".

provider "registry.terraform.io/coder/coder" {
  version     = "2.11.0"
  constraints = "~> 2.0, >= 2.5.0"
  hashes = [
    "h1:old=",
    "zh:old",
  ]
}

provider "registry.terraform.io/coder/envbuilder" {
  version = "1.0.0"
}
"#;
        let locked = Locked::read_all(lock).unwrap();
        assert_eq!(locked[0].address.name(), "coder/coder");
        assert_eq!(locked[0].host, "registry.terraform.io");
        assert_eq!(locked[0].hashes, ["h1:old=", "zh:old"]);
        let hashes = ["h1:new=".to_owned(), "zh:new".into(), "zh:newer".into()];
        let mut edits = locked[0].edits(&Version::new(3, 0, 0), Some("~> 3.0".into()), &hashes);
        edits.extend(locked[1].edits(&Version::new(1, 1, 0), None, &[]));
        let expected = lock
            .replace("2.11.0", "3.0.0")
            .replace("~> 2.0, >= 2.5.0", "~> 3.0")
            .replace("h1:old=", "h1:new=")
            .replace("    \"zh:old\",\n", "    \"zh:new\",\n    \"zh:newer\",\n")
            .replace("\"1.0.0\"", "\"1.1.0\"");
        assert_eq!(apply(lock, edits), expected);
        // Without constraints there is no line for them.
        let edits = locked[0].edits(
            &Version::new(2, 11, 0),
            Some(String::new()),
            &locked[0].hashes,
        );
        let expected = lock.replace("  constraints = \"~> 2.0, >= 2.5.0\"\n", "");
        assert_eq!(apply(lock, edits), expected);
        // A comment stays whole.
        let commented = lock.replace(">= 2.5.0\"", ">= 2.5.0\" /* one\n  two */");
        let locked = Locked::read_all(&commented).unwrap();
        let edits = locked[0].edits(
            &Version::new(2, 11, 0),
            Some(String::new()),
            &locked[0].hashes,
        );
        let edited = apply(&commented, edits);
        assert!(edited.contains("\n   /* one\n  two */\n"), "{edited}");
        assert_eq!(Locked::read_all(&edited).unwrap()[0].constraints, None);
        let empty = lock.replace("~> 2.0, >= 2.5.0", "");
        assert_eq!(Locked::read_all(&empty).unwrap()[0].constraints, None);
        assert!(Locked::read_all("provider \"x/y\" {\n version = \"1.0.0\"\n}\n").is_err());
    }
}
