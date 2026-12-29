//! Version catalogs, such as gradle/libs.versions.toml.
//! <https://docs.gradle.org/current/userguide/version_catalogs.html>
use std::collections::BTreeMap;
use std::ops::Range;

use jdx_err::Result;
use toml_edit::{Document, Item, TableLike};

use super::script::{Found, Name};
use crate::cli::deps::upgrade::maven::repo::Package;

/// A version that packages of a catalog share.
pub(super) struct Shared {
    /// The name that scripts use for it, after `versions.`.
    pub accessor: String,
    pub version: String,
    pub span: Range<usize>,
}

pub(super) struct Catalog {
    pub found: Vec<Found>,
    pub versions: Vec<Shared>,
}

/// A version and where it is, when it is written out.
fn version(text: &str, item: &Item) -> Option<(String, Range<usize>)> {
    let item = match item.as_table_like() {
        // A rich version with more to it is a range, or has versions to avoid.
        Some(table) => {
            let mut entries = table.iter();
            match (entries.next(), entries.next()) {
                (Some(("strictly" | "require" | "prefer", item)), None) => item,
                _ => return None,
            }
        }
        None => item,
    };
    part(text, item, item.as_str()?)
}

/// Where `part`, the end of the string `item`, is in `text`.
fn part(text: &str, item: &Item, part: &str) -> Option<(String, Range<usize>)> {
    let span = item.span()?;
    let written = text.get(span.clone())?;
    let quotes = match written.starts_with(r#"""""#) || written.starts_with("'''") {
        true => 3,
        false => 1,
    };
    // Up to the closing quotes. Escapes would make what is there differ.
    let end = span.end.checked_sub(quotes)?;
    let start = end.checked_sub(part.len())?;
    let same = text.get(start..end) == Some(part);
    (same && super::script::is_version(part)).then(|| (part.to_string(), start..end))
}

fn string<'a>(table: &'a dyn TableLike, key: &str) -> Option<&'a str> {
    table.get(key)?.as_str()
}

fn library(item: &Item) -> Option<Name> {
    let package = match (item.as_str(), item.as_table_like()) {
        (Some(text), _) => {
            let (name, _) = text.rsplit_once(':')?;
            Package::parse(name)?
        }
        (_, Some(table)) => match string(table, "module") {
            Some(module) => Package::parse(module)?,
            None => Package::new(string(table, "group")?, string(table, "name")?)?,
        },
        _ => return None,
    };
    Some(Name::Library(package))
}

fn plugin(item: &Item) -> Option<Name> {
    let id = match (item.as_str(), item.as_table_like()) {
        (Some(text), _) => text.split_once(':')?.0,
        (_, Some(table)) => string(table, "id")?,
        _ => return None,
    };
    Name::plugin(id)
}

pub(super) fn read(text: &str) -> Result<Catalog> {
    let doc = Document::parse(text)?;
    let section = |name: &str| doc.get(name).and_then(Item::as_table_like);
    let versions: BTreeMap<&str, _> = section("versions")
        .into_iter()
        .flat_map(|versions| versions.iter())
        .filter_map(|(name, item)| Some((name, version(text, item)?)))
        .collect();
    let mut found = vec![];
    for kind in ["libraries", "plugins"] {
        for (_, item) in section(kind).into_iter().flat_map(|section| section.iter()) {
            let name = match kind {
                "plugins" => plugin(item),
                _ => library(item),
            };
            let Some(name) = name else {
                continue;
            };
            let at = match (item.as_str(), item.get("version")) {
                (Some(whole), _) => whole
                    .rsplit_once(':')
                    .and_then(|(_, version)| part(text, item, version)),
                (_, Some(own)) => match own.get("ref").and_then(Item::as_str) {
                    Some(shared) => versions.get(shared).cloned(),
                    None => version(text, own),
                },
                _ => None,
            };
            if let Some((version, span)) = at {
                found.push(Found {
                    name,
                    version,
                    span,
                });
            }
        }
    }
    let versions = versions.into_iter();
    let versions = versions.map(|(name, (version, span))| Shared {
        accessor: name.replace(['-', '_'], "."),
        version,
        span,
    });
    Ok(Catalog {
        found,
        versions: versions.collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_catalog_names_its_packages() {
        let text = r#"
[versions] # shared
kotlin = "2.0.0"
guava = { strictly = "32.0-jre" }
range = { strictly = "[1.0, 2.0[", prefer = "1.5" }
open = "1.+"

[libraries]
stdlib = { module = "org.jetbrains.kotlin:kotlin-stdlib", version.ref = "kotlin" }
guava = { group = "com.google.guava", name = "guava", version = { ref = "guava" } }
okio = "com.squareup.okio:okio:3.9.0"
okhttp = { module = "com.squareup.okhttp3:okhttp", version = "4.12.0" }
quoted = { module = "a:quoted", version = """1.0""" }
single = '''a:single:1.1'''
plain = 'a:plain:1.2'
ranged = { module = "a:ranged", version.ref = "range" }
opened = { module = "a:opened", version.ref = "open" }
managed = { module = "a:managed" }

[plugins]
kotlin = { id = "org.jetbrains.kotlin.jvm", version.ref = "kotlin" }
spotless = "com.diffplug.spotless:6.25.0"
"#;
        let found = read(text).unwrap().found.into_iter().map(|found| {
            assert_eq!(text[found.span.clone()], found.version);
            format!("{} {}", found.name, found.version)
        });
        assert_eq!(
            found.collect::<Vec<_>>(),
            [
                "org.jetbrains.kotlin:kotlin-stdlib 2.0.0",
                "com.google.guava:guava 32.0-jre",
                "com.squareup.okio:okio 3.9.0",
                "com.squareup.okhttp3:okhttp 4.12.0",
                "a:quoted 1.0",
                "a:single 1.1",
                "a:plain 1.2",
                "org.jetbrains.kotlin.jvm 2.0.0",
                "com.diffplug.spotless 6.25.0",
            ]
        );
    }
}
