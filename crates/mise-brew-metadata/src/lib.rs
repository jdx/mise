//! Homebrew formula and cask metadata parsing and tap URL parsing.

pub mod cask;

use std::collections::HashMap;

use eyre::{Result, eyre};
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
pub struct Formula {
    pub name: String,
    #[serde(default)]
    pub tap: Option<String>,
    #[serde(default)]
    pub aliases: Vec<String>,
    /// names this formula had before a rename
    #[serde(default)]
    pub oldnames: Vec<String>,
    pub versions: Versions,
    #[serde(default)]
    pub revision: u32,
    #[serde(default)]
    pub keg_only: bool,
    #[serde(default)]
    pub keg_only_reason: Option<KegOnlyReason>,
    /// runtime dependencies (formula names)
    #[serde(default)]
    pub dependencies: Vec<String>,
    /// build-time-only dependencies — needed for source builds, not pours
    #[serde(default)]
    pub build_dependencies: Vec<String>,
    /// dependencies provided by macOS but required as formulae on Linux
    #[serde(default)]
    pub uses_from_macos: Vec<UsesFromMacos>,
    #[serde(default)]
    pub bottle: HashMap<String, BottleSpec>,
    /// per-bottle-tag overrides (e.g. different dependencies on some platforms)
    #[serde(default)]
    pub variations: HashMap<String, Variation>,
    /// source download specs keyed by spec name ("stable")
    #[serde(default)]
    pub urls: HashMap<String, SourceUrl>,
    /// formula .rb location in homebrew/core (e.g. "Formula/h/hello.rb")
    #[serde(default)]
    pub ruby_source_path: Option<String>,
    #[serde(default)]
    pub ruby_source_checksum: Option<RubySourceChecksum>,
    /// homebrew/core commit this API snapshot was generated from
    #[serde(default)]
    pub tap_git_head: Option<String>,
    /// declarative post-install actions from the Homebrew API, kept raw
    /// because the step vocabulary is large and grows with brew
    #[serde(default)]
    pub post_install_steps: Vec<serde_json::Value>,
    /// set when mise extracted this metadata from a tap's formula source
    /// rather than reading published Homebrew API JSON; such metadata has no
    /// per-tag `variations`
    #[serde(default)]
    pub from_tap_source: bool,
    /// custom `Requirement` classes a tap formula names in `depends_on` that
    /// mise cannot evaluate, so it does not enforce them
    #[serde(default)]
    pub unsupported_requirements: Vec<String>,
    /// setup notes brew prints after installing, with `$HOMEBREW_PREFIX`-style
    /// placeholders
    #[serde(default)]
    pub caveats: Option<String>,
    /// build options the formula declares, as published API JSON writes them
    /// (`{"option": "--with-foo"}`) or as names from mise's tap evaluator
    #[serde(default)]
    pub options: Vec<serde_json::Value>,
    /// the options `[bootstrap.packages]` asks for, without the leading `--`;
    /// sorted, and empty for a formula built with its defaults
    #[serde(skip)]
    pub selected_options: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SourceUrl {
    pub url: String,
    /// sha256 of the source archive; absent for VCS sources
    #[serde(default)]
    pub checksum: Option<String>,
    /// non-default download strategy (":git", ":svn", ...) — unsupported
    #[serde(default)]
    pub using: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RubySourceChecksum {
    #[serde(default)]
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Versions {
    pub stable: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct BottleSpec {
    #[serde(default)]
    pub files: HashMap<String, BottleFile>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct BottleFile {
    /// ":any", ":any_skip_relocation", or a pinned cellar path
    pub cellar: String,
    pub url: String,
    pub sha256: String,
    /// A tap's own download strategy class, which mise cannot run; the
    /// bottle is fetched as a GitHub release asset instead
    #[serde(default)]
    pub using: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Variation {
    #[serde(default)]
    pub dependencies: Option<Vec<String>>,
    #[serde(default)]
    pub build_dependencies: Option<Vec<String>>,
    #[serde(default)]
    pub uses_from_macos: Option<Vec<UsesFromMacos>>,
    /// `Some(None)` is an explicit `null`: this tag has no caveats
    #[serde(default, deserialize_with = "deserialize_present")]
    pub caveats: Option<Option<String>>,
}

/// Tell a key that is present, even as `null`, from one that is absent.
fn deserialize_present<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::deserialize(deserializer).map(Some)
}

/// Homebrew serializes untyped dependencies as names and typed ones as
/// name-to-tag maps (e.g. {"bison": "build"}).
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum UsesFromMacos {
    Name(String),
    Tagged(HashMap<String, UsesFromMacosTags>),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum UsesFromMacosTags {
    One(String),
    Many(Vec<String>),
}

impl UsesFromMacosTags {
    /// Whether the dependency has a given Homebrew dependency tag.
    fn contains(&self, tag: &str) -> bool {
        match self {
            Self::One(value) => value == tag,
            Self::Many(values) => values.iter().any(|value| value == tag),
        }
    }
}

impl UsesFromMacos {
    /// Required runtime dependency name, excluding build, test, and optional tags.
    pub fn runtime_name(&self) -> Option<&String> {
        match self {
            Self::Name(name) => Some(name),
            Self::Tagged(deps) => deps.iter().find_map(|(name, tags)| {
                (!tags.contains("build") && !tags.contains("test") && !tags.contains("optional"))
                    .then_some(name)
            }),
        }
    }

    /// Required build dependency name, excluding optional dependencies.
    pub fn build_name(&self) -> Option<&String> {
        match self {
            Self::Name(_) => None,
            Self::Tagged(deps) => deps.iter().find_map(|(name, tags)| {
                (tags.contains("build") && !tags.contains("optional")).then_some(name)
            }),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct KegOnlyReason {
    /// ":provided_by_macos", another reason symbol, or free text
    #[serde(default)]
    pub reason: String,
}

impl Formula {
    /// Names of the declared build options, without the leading `--`.
    pub fn declared_options(&self) -> impl Iterator<Item = &str> {
        self.options
            .iter()
            .filter_map(|o| o.as_str().or_else(|| o.get("option")?.as_str()))
            .map(|o| o.trim_start_matches('-'))
    }

    /// Build with `options`, refusing any the formula does not declare.
    pub fn select_options(&mut self, options: &[String]) -> Result<()> {
        let mut options = options.to_vec();
        options.sort();
        options.dedup();
        if let Some(unknown) = options
            .iter()
            .find(|o| !self.declared_options().any(|d| d == o.as_str()))
        {
            let declared = self.declared_options().collect::<Vec<_>>();
            let declared = if declared.is_empty() {
                "it declares none".to_string()
            } else {
                format!("it declares: {}", declared.join(", "))
            };
            return Err(eyre!(
                "{}: formula has no option {unknown:?}; {declared}",
                self.name
            ));
        }
        self.selected_options = options;
        Ok(())
    }

    /// every name that refers to this formula: canonical, aliases, old names
    pub fn names(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.name.as_str())
            .chain(self.aliases.iter().map(String::as_str))
            .chain(self.oldnames.iter().map(String::as_str))
    }

    /// keg directory name: version plus brew's bottle revision suffix
    pub fn pkg_version(&self) -> Result<String> {
        let stable = self
            .versions
            .stable
            .as_ref()
            .ok_or_else(|| eyre!("formula {} has no stable version", self.name))?;
        Ok(if self.revision > 0 {
            format!("{stable}_{}", self.revision)
        } else {
            stable.clone()
        })
    }

    /// Mirrors brew's KegOnlyReason#applicable?: keg-only reasons tied to
    /// macOS (:provided_by_macos, :shadowed_by_macos) do not apply on other
    /// OSes, where brew links these formulae normally.
    pub fn keg_only_for_target(&self) -> bool {
        if !self.keg_only {
            return false;
        }
        if cfg!(target_os = "macos") {
            return true;
        }
        !matches!(
            self.keg_only_reason.as_ref().map(|r| r.reason.as_str()),
            Some(":provided_by_macos") | Some(":shadowed_by_macos")
        )
    }

    /// runtime dependencies for the given bottle tag, applying `variations`
    pub fn dependencies_for(&self, tag: &str) -> &[String] {
        if let Some(v) = self.variations.get(tag)
            && let Some(deps) = &v.dependencies
        {
            return deps;
        }
        &self.dependencies
    }

    /// macOS-provided dependencies for the given bottle tag, applying `variations`
    pub fn uses_from_macos_for(&self, tag: &str) -> &[UsesFromMacos] {
        if let Some(v) = self.variations.get(tag)
            && let Some(deps) = &v.uses_from_macos
        {
            return deps;
        }
        &self.uses_from_macos
    }

    /// build-time dependencies for the given bottle tag, applying `variations`
    pub fn build_dependencies_for(&self, tag: &str) -> &[String] {
        if let Some(v) = self.variations.get(tag)
            && let Some(deps) = &v.build_dependencies
        {
            return deps;
        }
        &self.build_dependencies
    }

    /// caveats for the given bottle tag, applying `variations`; with no tag the
    /// top level applies
    pub fn caveats_for(&self, tag: Option<&str>) -> Option<&str> {
        match tag
            .and_then(|tag| self.variations.get(tag))
            .and_then(|v| v.caveats.as_ref())
        {
            Some(caveats) => caveats.as_deref(),
            None => self.caveats.as_deref(),
        }
    }

    pub fn bottle_files(&self) -> Option<&HashMap<String, BottleFile>> {
        self.bottle.get("stable").map(|b| &b.files)
    }

    /// the stable source archive spec, when present
    pub fn stable_url(&self) -> Option<&SourceUrl> {
        self.urls.get("stable")
    }
}

pub fn tap_name(name: &str) -> Option<String> {
    let (owner, tap, _) = split_tap_name(name)?;
    if owner == "homebrew" && tap == "core" {
        None
    } else {
        Some(format!("{owner}/{tap}"))
    }
}

pub fn tap_name_from_url(url: &str) -> Option<String> {
    let url = url.trim_end_matches('/').trim_end_matches(".git");
    let rest = url.strip_prefix("https://github.com/")?;
    let mut parts = rest.split('/');
    let owner = parts.next()?;
    let repo = parts.next()?;
    if parts.next().is_some() || owner.is_empty() || repo.is_empty() {
        return None;
    }
    Some(format!(
        "{owner}/{}",
        repo.strip_prefix("homebrew-").unwrap_or(repo)
    ))
}

pub fn split_tap(name: &str) -> Option<(&str, &str)> {
    let mut parts = name.split('/');
    let owner = parts.next()?;
    let tap = parts.next()?;
    if parts.next().is_some() || owner.is_empty() || tap.is_empty() {
        None
    } else {
        Some((owner, tap))
    }
}

pub fn split_tap_name(name: &str) -> Option<(&str, &str, &str)> {
    let mut parts = name.split('/');
    let owner = parts.next()?;
    let tap = parts.next()?;
    let formula = parts.next()?;
    if parts.next().is_some() || owner.is_empty() || tap.is_empty() || formula.is_empty() {
        None
    } else {
        Some((owner, tap, formula))
    }
}

pub fn tap_formula_api_url(
    owner: &str,
    tap: &str,
    formula: &str,
    tap_url: Option<&str>,
) -> Option<String> {
    let repo = tap_raw_base(owner, tap, tap_url)?;
    Some(format!("{repo}/api/formula/{formula}.json"))
}

pub fn tap_raw_base(owner: &str, tap: &str, tap_url: Option<&str>) -> Option<String> {
    match tap_url {
        Some(url) => github_raw_base(url),
        None => Some(format!(
            "https://raw.githubusercontent.com/{owner}/homebrew-{tap}/HEAD"
        )),
    }
}

pub fn github_raw_base(url: &str) -> Option<String> {
    let url = url.trim_end_matches('/').trim_end_matches(".git");
    let rest = url.strip_prefix("https://github.com/")?;
    let mut parts = rest.split('/');
    let owner = parts.next()?;
    let repo = parts.next()?;
    if parts.next().is_some() || owner.is_empty() || repo.is_empty() {
        None
    } else {
        Some(format!(
            "https://raw.githubusercontent.com/{owner}/{repo}/HEAD"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_options_takes_only_declared_options() {
        let mut formula: Formula = serde_json::from_value(serde_json::json!({
            "name": "widget",
            "versions": {"stable": "1.0"},
            // published API JSON, and mise's tap evaluator
            "options": [{"option": "--with-extras", "description": ""}, "without-docs"],
        }))
        .unwrap();
        let options = ["without-docs", "with-extras", "with-extras"].map(String::from);
        formula.select_options(&options).unwrap();
        assert_eq!(formula.selected_options, ["with-extras", "without-docs"]);

        let err = formula
            .select_options(&["with-nothing".to_string()])
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "widget: formula has no option \"with-nothing\"; it declares: with-extras, without-docs"
        );
    }

    fn keg_only_formula(reason: Option<&str>) -> Formula {
        let mut json = serde_json::json!({
            "name": "zip",
            "versions": {"stable": "3.0"},
            "keg_only": true,
        });
        if let Some(reason) = reason {
            json["keg_only_reason"] = serde_json::json!({"reason": reason});
        }
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn macos_keg_only_reasons_only_apply_on_macos() {
        for reason in [":provided_by_macos", ":shadowed_by_macos"] {
            let formula = keg_only_formula(Some(reason));
            assert_eq!(formula.keg_only_for_target(), cfg!(target_os = "macos"));
        }
    }

    #[test]
    fn other_keg_only_reasons_apply_everywhere() {
        assert!(keg_only_formula(Some(":versioned_formula")).keg_only_for_target());
        assert!(keg_only_formula(Some("free-text reason")).keg_only_for_target());
        assert!(keg_only_formula(None).keg_only_for_target());
    }

    #[test]
    fn caveats_follow_variations() {
        let formula: Formula = serde_json::from_value(serde_json::json!({
            "name": "example",
            "versions": {"stable": "1.0"},
            "caveats": "default",
            "variations": {
                "sonoma": {"caveats": "older"},
                "x86_64_linux": {"caveats": null},
                "arm64_linux": {"dependencies": []}
            }
        }))
        .unwrap();
        assert_eq!(formula.caveats_for(None), Some("default"));
        assert_eq!(formula.caveats_for(Some("sonoma")), Some("older"));
        assert_eq!(formula.caveats_for(Some("x86_64_linux")), None);
        assert_eq!(formula.caveats_for(Some("arm64_linux")), Some("default"));
        assert_eq!(formula.caveats_for(Some("arm64_tahoe")), Some("default"));
    }

    #[test]
    fn uses_from_macos_variations_preserve_tags() {
        let formula: Formula = serde_json::from_value(serde_json::json!({
            "name": "freetype",
            "versions": {"stable": "1.0"},
            "uses_from_macos": [
                "bzip2",
                {"bison": "build"},
                {"sqlite": "test"},
                {"llvm": ["build", "test"]},
                {"unneeded": "optional"},
                {"suggested": "recommended"},
                {"disabled-build": ["build", "optional"]}
            ],
            "variations": {
                "arm64_linux": {"uses_from_macos": ["zlib"]},
                "x86_64_linux": {"dependencies": ["libpng"]}
            }
        }))
        .unwrap();

        let deps = formula.uses_from_macos_for("x86_64_linux");
        assert_eq!(deps[0].runtime_name().map(String::as_str), Some("bzip2"));
        assert_eq!(deps[1].build_name().map(String::as_str), Some("bison"));
        assert!(deps[1].runtime_name().is_none());
        assert!(deps[2].runtime_name().is_none());
        assert!(deps[2].build_name().is_none());
        assert_eq!(deps[3].build_name().map(String::as_str), Some("llvm"));
        assert!(deps[4].runtime_name().is_none());
        assert!(deps[4].build_name().is_none());
        assert_eq!(
            deps[5].runtime_name().map(String::as_str),
            Some("suggested")
        );
        assert!(deps[6].build_name().is_none());
        assert_eq!(
            formula.uses_from_macos_for("arm64_linux")[0]
                .runtime_name()
                .map(String::as_str),
            Some("zlib")
        );
    }

    #[test]
    fn formula_names_include_aliases_and_old_names() {
        let formula: Formula = serde_json::from_value(serde_json::json!({
            "name": "gitea-runner",
            "aliases": ["runner"],
            "oldnames": ["act_runner"],
            "versions": {"stable": "1.0"},
        }))
        .unwrap();
        assert_eq!(
            formula.names().collect::<Vec<_>>(),
            ["gitea-runner", "runner", "act_runner"]
        );
    }

    #[test]
    fn github_tap_urls_allow_trailing_slashes() {
        let url = "https://github.com/acme/homebrew-tools.git/";
        assert_eq!(tap_name_from_url(url).as_deref(), Some("acme/tools"));
        assert_eq!(
            github_raw_base(url).as_deref(),
            Some("https://raw.githubusercontent.com/acme/homebrew-tools/HEAD")
        );
    }

    #[test]
    fn reads_unsupported_requirements_from_tap_metadata() {
        let formula: Formula = serde_json::from_value(serde_json::json!({
            "name": "splash",
            "versions": {"stable": "1"},
            "unsupported_requirements": ["SplashMacOSRequirement"],
        }))
        .unwrap();
        assert_eq!(formula.unsupported_requirements, ["SplashMacOSRequirement"]);
    }
}
