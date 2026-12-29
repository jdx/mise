//! The version of Gradle that a project's wrapper runs.
use std::ops::Range;
use std::sync::LazyLock;

use jdx_err::{Result, WrapErr, ensure};
use regex::Regex;
use serde::Deserialize;
use tokio::sync::OnceCell;

use super::super::pins::Release;
use super::script::{self, Variable};
use crate::http::HTTP;

const SERVICES: &str = "https://services.gradle.org";

pub(super) struct Wrapper {
    pub version: String,
    pub span: Range<usize>,
    /// Whether it is the distribution with the sources: `bin` or `all`.
    kind: String,
    checksum: Option<Variable>,
}

/// Reads a gradle-wrapper.properties. None for one with a Gradle from elsewhere.
pub(super) fn read(source: &str) -> Option<Wrapper> {
    static URL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^https\\?://(?:services|downloads)\.gradle\.org/distributions/gradle-([0-9][0-9a-zA-Z.-]*)-(bin|all)\.zip$").unwrap()
    });
    // A line that goes on in the next one can hide a name or part of a value.
    let is_comment = |line: &str| line.trim_start().starts_with(['#', '!']);
    if source
        .lines()
        .any(|line| line.ends_with('\\') && !is_comment(line))
    {
        return None;
    }
    let properties = script::raw_properties(source);
    // A name can be written with escapes, and then be any of these.
    if properties
        .iter()
        .any(|property| property.name.contains('\\'))
    {
        return None;
    }
    // The last one counts.
    let named = |name: &str| properties.iter().rfind(|property| property.name == name);
    let url = named("distributionUrl")?;
    let caps = URL.captures(&url.value)?;
    let version = caps.get(1)?;
    let start = url.span.start + version.start();
    Some(Wrapper {
        version: version.as_str().to_string(),
        span: start..start + version.len(),
        kind: caps[2].to_string(),
        checksum: named("distributionSha256Sum").cloned(),
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Listed {
    version: String,
    build_time: String,
    #[serde(default)]
    snapshot: bool,
    #[serde(default)]
    nightly: bool,
    #[serde(default)]
    broken: bool,
}

/// The versions there are of Gradle.
pub(super) async fn releases() -> Result<Vec<Release>> {
    static KNOWN: OnceCell<Vec<Release>> = OnceCell::const_new();
    let ask = || async {
        let listed: Vec<Listed> = HTTP
            .json(format!("{SERVICES}/versions/all"))
            .await
            .wrap_err("asking for the versions of Gradle")?;
        let released = listed.into_iter().map(|listed| Release {
            // 20240923212839+0000
            published: jiff::fmt::strtime::parse("%Y%m%d%H%M%S%z", &listed.build_time)
                .and_then(|time| time.to_timestamp())
                .ok(),
            withdrawn: listed.broken || listed.snapshot || listed.nightly,
            page: Some(format!(
                "https://docs.gradle.org/{}/release-notes.html",
                listed.version
            )),
            version: listed.version,
        });
        jdx_err::Ok(released.collect())
    };
    Ok(KNOWN.get_or_try_init(ask).await?.clone())
}

impl Wrapper {
    /// `text`, which has `version` already, with the checksum that goes with it.
    pub(super) async fn with_checksum(&self, text: String, version: &str) -> Result<String> {
        let Some(old) = &self.checksum else {
            return Ok(text);
        };
        let kind = &self.kind;
        let url = format!("{SERVICES}/distributions/gradle-{version}-{kind}.zip.sha256");
        let sum = HTTP.get_text(&url).await;
        let sum = sum.wrap_err_with(|| format!("asking for the checksum of Gradle {version}"))?;
        let sum = sum.trim();
        ensure!(
            sum.len() == 64 && sum.bytes().all(|b| b.is_ascii_hexdigit()),
            "{url} is not a checksum"
        );
        let mut properties = script::raw_properties(&text).into_iter();
        let new = properties.rfind(|property| property.name == old.name);
        let mut text = text;
        if let Some(new) = new {
            text.replace_range(new.span, sum);
        }
        Ok(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wrapper_names_its_gradle() {
        let source = "distributionBase=GRADLE_USER_HOME\ndistributionSha256Sum=abc\ndistributionUrl=https\\://services.gradle.org/distributions/gradle-8.10.2-all.zip\n";
        let wrapper = read(source).unwrap();
        assert_eq!(&source[wrapper.span.clone()], "8.10.2");
        assert_eq!(wrapper.kind, "all");
        assert_eq!(wrapper.checksum.unwrap().value, "abc");
        let twice = format!("{source}{}", source.replace("8.10.2", "8.9"));
        let wrapper = read(&twice).unwrap();
        assert_eq!(wrapper.version, "8.9");
        assert!(wrapper.span.start > source.len());
        let spaced = source.replace("Sum=", "Sum \t").replace("Url=", "Url : ");
        let wrapper = read(&spaced).unwrap();
        assert_eq!(&spaced[wrapper.span.clone()], "8.10.2");
        assert_eq!(wrapper.checksum.unwrap().value, "abc");
        assert!(read(&source.replace("Sha256Sum", "Sha256Su\\u006d")).is_none());
        assert!(read(&source.replace("Sha256Sum", "Sha256Su\\\nm")).is_none());
        assert!(read(&source.replace("=abc", "=ab\\\r\n  c")).is_none());
        assert!(read(&format!("# a \\\n{source}")).is_some());
        let other = source.replace("services.gradle.org", "corp.example");
        assert!(read(&other).is_none());
        let nightly = source.replace("distributions/", "distributions-snapshots/");
        assert!(read(&nightly).is_none());
    }
}
