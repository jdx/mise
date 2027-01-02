use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

// The doc comments on these types are their descriptions in schema/mise.json, which editors show
// to users. Notes for Rust readers go in plain comments.

// A `[bootstrap.packages]` value. The string form remains the concise default; the table form
// adds platform selection without changing package keys.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(untagged)]
#[schemars(transform = crate::schema::one_of)]
pub enum PackageTomlConfig {
    /// version pin in the manager's native format, or "latest"
    Version(String),
    // Boxed: the options table is much larger than a bare version string.
    Options(Box<PackageOptionsTomlConfig>),
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(extend("dependentRequired" = {"url": ["sha256"]}))]
#[schemars(extend("dependentSchemas" = {"cask": {
    "properties": {"version": {"const": "latest"}},
    "not": {"anyOf": [{"required": ["url"]}, {"required": ["sha256"]}, {"required": ["artifact"]}]}
}}))]
pub struct PackageOptionsTomlConfig {
    /// leave this entry out, even if a lower config declares it: mise does nothing to what it names
    #[serde(default)]
    pub skip: bool,
    /// version pin in the manager's native format, or "latest"
    #[serde(default = "latest_package_version")]
    pub version: String,
    /// operating system or OS/architecture selectors
    #[serde(default, deserialize_with = "deserialize_package_os")]
    #[schemars(schema_with = "package_os")]
    pub os: Vec<String>,
    /// mise environments in which this package is enabled
    #[serde(default, deserialize_with = "deserialize_package_env")]
    #[schemars(schema_with = "package_env")]
    pub env: Vec<String>,
    /// adopt an existing identical app artifact instead of replacing it (brew-cask and macos-app)
    #[serde(default)]
    pub adopt: Option<bool>,
    /// brew-cask only: application directory for this cask and its cask dependencies; takes precedence over MISE_BREW_CASK_OPT_APPDIR
    #[serde(default)]
    #[schemars(length(min = 1))]
    pub appdir: Option<String>,
    /// HTTPS URL for a dnf RPM or download URL for a macos-app archive (macos-app replaces {{version}} with the declared version)
    #[serde(default)]
    #[schemars(length(min = 1), regex(pattern = r".*\S.*"))]
    pub url: Option<String>,
    /// dnf and macos-app: expected sha256 of the download as 64 hex characters; required with url. Homebrew's no_check sentinel is not accepted
    #[serde(default)]
    #[schemars(regex(pattern = r"^[0-9a-fA-F]{64}$"))]
    pub sha256: Option<String>,
    /// macos-app only: app bundle to install from the archive, e.g. Nuvio.app; required with url
    #[serde(default)]
    #[schemars(length(min = 1), regex(pattern = r".*\S.*"))]
    pub artifact: Option<String>,
    /// macos-app only: official Homebrew cask whose current version, download, checksum and app to install, e.g. figma; the cask must install only app bundles. Cannot be combined with url, sha256, artifact, or a version pin
    #[serde(default)]
    #[schemars(length(min = 1), regex(pattern = r"^[a-z0-9_+@-][a-z0-9._+@-]*$"))]
    pub cask: Option<String>,
    /// snap only: channel to install from and track, e.g. latest/stable or 22/edge
    #[serde(default)]
    #[schemars(regex(
        pattern = r"^[A-Za-z0-9._][A-Za-z0-9._-]*(/[A-Za-z0-9._][A-Za-z0-9._-]*){0,2}$"
    ))]
    pub channel: Option<String>,
    /// snap only: install with classic confinement
    #[serde(default)]
    pub classic: Option<bool>,
    /// winget only: install for the current user or for the whole machine; a package installed only in the other scope counts as missing
    #[serde(default)]
    #[schemars(extend("enum" = ["user", "machine"]))]
    pub scope: Option<String>,
    /// winget only: which of the package's installers to use, when it has several types
    #[serde(default)]
    #[schemars(extend("enum" = ["appx", "burn", "exe", "font", "inno", "msi", "msix", "msstore", "nullsoft", "portable", "wix", "zip"]))]
    pub installer_type: Option<String>,
    /// winget only: arguments passed to the installer instead of the ones winget would pass, including those that make it silent
    #[serde(default, rename = "override")]
    #[schemars(length(min = 1), regex(pattern = r".*\S.*"))]
    pub override_args: Option<String>,
    /// brew only: formula build options, as `brew install --with-*` takes them without the leading dashes, e.g. ["with-custom-kernel"]; an entry with options is built from source
    #[serde(default, deserialize_with = "deserialize_formula_options")]
    #[schemars(inner(regex(pattern = r"^[^-\s]\S*$")))]
    pub options: Vec<String>,
    /// desired package state; apt, macports, pacman, scoop, snap, windows-capability, zypper, and dnf layering packages with rpm-ostree support absent
    #[serde(default)]
    pub state: PackageDesiredStateTomlConfig,
    /// package names per manager for a key without a manager prefix, e.g. { apt = "libssl-dev", dnf = "openssl-devel" }; a manager not listed uses the key as the name
    #[serde(default)]
    #[schemars(length(min = 1))]
    pub names: BTreeMap<String, String>,
}

fn package_os(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({
        "oneOf": [
            {"$ref": "#/$defs/os_filter_item"},
            {"type": "array", "items": {"$ref": "#/$defs/os_filter_item"}, "minItems": 1}
        ]
    })
}

fn package_env(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({
        "oneOf": [
            {"type": "string", "minLength": 1, "pattern": "\\S"},
            {
                "type": "array",
                "items": {"type": "string", "minLength": 1, "pattern": "\\S"},
                "minItems": 1
            }
        ]
    })
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum PackageDesiredStateTomlConfig {
    #[default]
    Present,
    Absent,
}

impl PackageTomlConfig {
    pub fn is_skip(&self) -> bool {
        matches!(self, Self::Options(options) if options.skip)
    }

    /// Whether the entry says anything about how to install the package, beyond
    /// where it applies and what it is named.
    pub fn declares_options(&self) -> bool {
        match self {
            Self::Version(_) => true,
            Self::Options(options) => {
                options.version != latest_package_version()
                    || options.adopt.is_some()
                    || options.appdir.is_some()
                    || options.cask.is_some()
                    || options.channel.is_some()
                    || options.classic.is_some()
                    || options.scope.is_some()
                    || options.installer_type.is_some()
                    || options.override_args.is_some()
                    || !options.options.is_empty()
                    || self.has_app_download_fields()
            }
        }
    }

    pub fn version(&self) -> &str {
        match self {
            Self::Version(version) => version,
            Self::Options(options) => &options.version,
        }
    }

    pub fn adopt(&self) -> Option<bool> {
        match self {
            Self::Options(options) => options.adopt,
            Self::Version(_) => None,
        }
    }

    pub fn appdir(&self) -> Option<&str> {
        match self {
            Self::Options(options) => options.appdir.as_deref(),
            Self::Version(_) => None,
        }
    }

    /// The formula build options this entry declares.
    pub fn formula_options(&self) -> &[String] {
        match self {
            Self::Options(options) => &options.options,
            Self::Version(_) => &[],
        }
    }

    /// The package name for `manager` on an entry without a manager prefix, if the entry
    /// overrides it.
    pub fn name_for(&self, manager: &str) -> Option<&str> {
        match self {
            Self::Options(options) => options.names.get(manager).map(String::as_str),
            Self::Version(_) => None,
        }
    }

    /// The inline app declaration on this entry, if it carries one.
    ///
    /// `url` is what marks an entry as inline-declared; the other fields are
    /// validated against it by `AppSpec::parse`.
    pub fn app_fields(&self) -> Option<(&str, Option<&str>, Option<&str>, &str)> {
        match self {
            Self::Options(options) => options
                .url
                .as_deref()
                .map(str::trim)
                .filter(|url| !url.is_empty())
                .map(|url| {
                    (
                        url,
                        options.sha256.as_deref(),
                        options.artifact.as_deref(),
                        options.version.as_str(),
                    )
                }),
            Self::Version(_) => None,
        }
    }

    /// The `cask` a `macos-app` entry reads its download from, with the
    /// entry's version, which `validate_app_cask` requires to be "latest".
    pub fn app_cask(&self) -> Option<(&str, &str)> {
        match self {
            Self::Options(options) => options
                .cask
                .as_deref()
                .map(|cask| (cask, options.version.as_str())),
            Self::Version(_) => None,
        }
    }

    /// Whether any of the inline download fields is set, including a `sha256`
    /// or `artifact` without the `url` that [`Self::app_fields`] keys on.
    pub fn has_app_download_fields(&self) -> bool {
        match self {
            Self::Options(options) => {
                options.url.is_some() || options.sha256.is_some() || options.artifact.is_some()
            }
            Self::Version(_) => false,
        }
    }

    /// Whether this package is enabled by at least one active mise environment.
    pub fn is_env_supported(&self, environments: &[String]) -> bool {
        let Self::Options(options) = self else {
            return true;
        };
        options.env.is_empty() || options.env.iter().any(|entry| environments.contains(entry))
    }
}

fn latest_package_version() -> String {
    "latest".to_string()
}

pub fn deserialize_package_os<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(String),
        Many(Vec<String>),
    }

    let values = match OneOrMany::deserialize(deserializer)? {
        OneOrMany::One(value) => vec![value],
        OneOrMany::Many(values) => values,
    };
    if values.is_empty() || values.iter().any(|value| value.is_empty()) {
        return Err(serde::de::Error::custom(
            "os must contain at least one non-empty selector",
        ));
    }
    Ok(values)
}

/// Deserialize formula option names, written without the leading `--`.
fn deserialize_formula_options<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let values = Vec::<String>::deserialize(deserializer)?;
    if let Some(value) = values
        .iter()
        .find(|v| v.is_empty() || v.starts_with('-') || v.chars().any(char::is_whitespace))
    {
        return Err(serde::de::Error::custom(format!(
            "invalid formula option {value:?}: write the option's name without the leading dashes, e.g. \"with-foo\""
        )));
    }
    Ok(values)
}

/// Deserialize one or more non-blank mise environment selectors.
fn deserialize_package_env<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(String),
        Many(Vec<String>),
    }

    let values = match OneOrMany::deserialize(deserializer)? {
        OneOrMany::One(value) => vec![value],
        OneOrMany::Many(values) => values,
    };
    if values.is_empty() || values.iter().any(|value| value.trim().is_empty()) {
        return Err(serde::de::Error::custom(
            "package env must contain at least one non-empty selector",
        ));
    }
    Ok(values)
}
