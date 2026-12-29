use crate::file;
use crate::toolset::ToolVersionOptions;
use jdx_err::Result;
use serde::Deserialize;
use serde::de::value::MapAccessDeserializer;
use serde::de::{Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use std::path::Path;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PackageJsonData {
    dev_engines: Option<DevEngines>,
    package_manager: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DevEngines {
    #[serde(default, deserialize_with = "deserialize_one_or_first")]
    runtime: Option<DevEngine>,
    #[serde(default, deserialize_with = "deserialize_one_or_first")]
    package_manager: Option<DevEngine>,
}

#[derive(Debug, Clone, Deserialize)]
struct DevEngine {
    name: Option<String>,
    version: Option<String>,
}

/// Whether two texts of a package.json declare `tool_name` alike, whatever else they say. Not if
/// they don't: the registry can read other tools from it in its own way.
pub(crate) fn same_request(a: &str, b: &str, tool_name: &str) -> bool {
    let request = |text| PackageJsonData::parse_text(text).ok()?.request(tool_name);
    request(a).is_some_and(|a| request(b) == Some(a))
}

pub fn is_package_json(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|file_name| file_name == "package.json")
}

/// Deserialize a field that may be a single object or an array (take the first element).
/// The npm devEngines spec allows both forms.
///
/// Written by hand rather than with `#[serde(untagged)]`, which buffers the whole value before
/// trying its variants: package.json is read without trust, and a large array cost many times the
/// file's size in memory only to have its first element taken. This reads the one object that is
/// used and skips the rest without storing it.
fn deserialize_one_or_first<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<DevEngine>, D::Error>
where
    D: Deserializer<'de>,
{
    struct OneOrFirst;

    impl<'de> Visitor<'de> for OneOrFirst {
        type Value = Option<DevEngine>;

        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("an object, an array of objects or null")
        }

        fn visit_unit<E>(self) -> std::result::Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_none<E>(self) -> std::result::Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_map<A: MapAccess<'de>>(
            self,
            map: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            DevEngine::deserialize(MapAccessDeserializer::new(map)).map(Some)
        }

        fn visit_seq<A: SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let first = seq.next_element()?;
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            Ok(first)
        }
    }

    deserializer.deserialize_any(OneOrFirst)
}

impl PackageJsonData {
    fn parse(path: &Path) -> Result<Self> {
        Self::parse_text(&file::read_config_to_string(path)?)
    }

    fn parse_text(contents: &str) -> Result<Self> {
        // serde_json rejects a leading byte-order mark outright, which would fail the whole file
        // rather than just the version it declares.
        Ok(serde_json::from_str(file::strip_utf8_bom(contents))?)
    }

    /// Extract a runtime version for the given tool name.
    fn runtime_version(&self, tool_name: &str) -> Option<String> {
        self.dev_engines
            .as_ref()
            .and_then(|de| de.runtime.as_ref())
            .filter(|r| r.name.as_deref() == Some(tool_name))
            .and_then(|r| r.version.as_deref())
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    }

    /// Extract a package manager version and the checksum declared for it.
    /// Checks devEngines.packageManager first, then falls back to the packageManager field.
    /// The checksum may come from either declaration as long as it names the selected version,
    /// so a `packageManager` checksum is not dropped when `devEngines` repeats the version
    /// without one. A checksum for a different version never applies.
    fn package_manager_spec(&self, tool_name: &str) -> Option<(String, Option<String>)> {
        let (version, checksum) = self
            .dev_engine_package_manager_spec(tool_name)
            .or_else(|| self.top_level_package_manager_spec(tool_name))?;
        let checksum =
            checksum.or_else(|| self.package_manager_checksum_for_version(tool_name, &version));
        Some((version, checksum))
    }

    fn dev_engine_package_manager_spec(&self, tool_name: &str) -> Option<(String, Option<String>)> {
        self.dev_engines
            .as_ref()
            .and_then(|de| de.package_manager.as_ref())
            .filter(|pm| pm.name.as_deref() == Some(tool_name))
            .and_then(|pm| pm.version.as_deref())
            .filter(|v| !v.is_empty())
            .and_then(parse_package_manager_version)
    }

    fn top_level_package_manager_spec(&self, tool_name: &str) -> Option<(String, Option<String>)> {
        let pm_field = self.package_manager.as_deref()?;
        let (name, rest) = pm_field.split_once('@')?;
        if name != tool_name {
            return None;
        }
        parse_package_manager_version(rest)
    }

    fn package_manager_checksum_for_version(
        &self,
        tool_name: &str,
        version: &str,
    ) -> Option<String> {
        [
            self.dev_engine_package_manager_spec(tool_name),
            self.top_level_package_manager_spec(tool_name),
        ]
        .into_iter()
        .flatten()
        .find_map(|(candidate, checksum)| (candidate == version).then_some(checksum).flatten())
    }

    /// The version declared for a tool and the checksum that goes with it.
    fn request(&self, tool_name: &str) -> Option<(String, Option<String>)> {
        match tool_name {
            "node" | "deno" => self
                .runtime_version(tool_name)
                .map(|version| (version, None)),
            "bun" => self
                .runtime_version(tool_name)
                .map(|version| {
                    let checksum = self.package_manager_checksum_for_version(tool_name, &version);
                    (version, checksum)
                })
                .or_else(|| self.package_manager_spec(tool_name)),
            "npm" | "yarn" | "pnpm" => self.package_manager_spec(tool_name),
            _ => None,
        }
    }

    #[cfg(test)]
    fn package_manager_version(&self, tool_name: &str) -> Option<String> {
        self.package_manager_spec(tool_name)
            .map(|(version, _)| version)
    }
}

fn parse_package_manager_version(raw: &str) -> Option<(String, Option<String>)> {
    let (version, checksum) = match raw.split_once('+') {
        // A declaration whose suffix is not a checksum is ignored as a whole:
        // dropping only the suffix would install the version unverified.
        Some((version, suffix)) => (version, Some(checksum_from_suffix(suffix)?)),
        None => (raw, None),
    };
    let version = version.trim();
    if version.is_empty() {
        return None;
    }
    Some((version.to_string(), checksum))
}

/// Converts Corepack's `<algorithm>.<hex digest>` to `<algorithm>:<hex digest>`.
///
/// package.json is read without trust and the result becomes a tool option,
/// which `mise use` can write into a mise.toml, so nothing but a checksum may
/// pass. The algorithms are the ones Corepack writes.
fn checksum_from_suffix(suffix: &str) -> Option<String> {
    const ALGORITHMS: &[&str] = &["sha1", "sha224", "sha256", "sha384", "sha512"];
    let (algorithm, digest) = suffix.split_once('.')?;
    let valid = ALGORITHMS.contains(&algorithm)
        && !digest.is_empty()
        && digest.bytes().all(|b| b.is_ascii_hexdigit());
    valid.then(|| format!("{algorithm}:{digest}"))
}

/// Why mise cannot read version declarations from this `package.json`, if it cannot.
///
/// Reading a version out of it quietly yields nothing when the file is malformed, since the file
/// belongs to npm and most of them declare nothing for mise. `mise doctor` reports it instead.
pub fn problem(path: &Path) -> Option<String> {
    // Reading a link to a file of another name is refused when versions are read, and the parse
    // error can quote the file's content, so a diagnostic must not read it either.
    if super::super::diagnostic::links_to_another_name(path) {
        return None;
    }
    PackageJsonData::parse(path)
        .err()
        .map(|err| format!("{err:#}"))
}

pub(crate) fn parse_with_options(
    path: &Path,
    tool_name: &str,
) -> Result<Vec<(String, Option<ToolVersionOptions>)>> {
    let pkg = PackageJsonData::parse(path)?;
    let (version, checksum) = pkg.request(tool_name).unwrap_or_default();
    if version.is_empty() {
        return Ok(vec![]);
    }

    let options = checksum.map(|checksum| {
        let mut options = ToolVersionOptions::default();
        options.opts.insert(
            "package_manager_checksum".to_string(),
            toml::Value::String(checksum),
        );
        options
    });
    Ok(vec![(version, options)])
}

pub(crate) fn parse(path: &Path, tool_name: &str) -> Result<Vec<String>> {
    Ok(parse_with_options(path, tool_name)?
        .into_iter()
        .map(|(version, _)| version)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn problem_reports_malformed_files_only() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("package.json");
        fs::write(&path, r#"{"devEngines": {"runtime": {"name": "node"},}}"#).unwrap();
        assert!(problem(&path).is_some());
        fs::write(&path, r#"{"devEngines": {"runtime": "node"}}"#).unwrap();
        assert!(problem(&path).is_some());
        fs::write(&path, r#"{"name": "x"}"#).unwrap();
        assert!(problem(&path).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn problem_ignores_a_link_to_a_file_of_another_name() {
        let dir = tempdir().unwrap();
        let secret = dir.path().join("secret.txt");
        fs::write(&secret, r#""hunter2""#).unwrap();
        let path = dir.path().join("package.json");
        std::os::unix::fs::symlink(&secret, &path).unwrap();
        assert_eq!(problem(&path), None);
    }

    #[test]
    fn test_parse_package_json() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("package.json");
        fs::write(
            &path,
            r#"{
                "devEngines": {
                    "packageManager": {
                        "name": "yarn",
                        "version": "1.22.19"
                    },
                    "runtime": {
                        "name": "node",
                        "version": "20.0.0"
                    }
                }
            }"#,
        )
        .unwrap();

        assert_eq!(parse(&path, "yarn").unwrap(), vec!["1.22.19".to_string()]);
        assert_eq!(parse(&path, "node").unwrap(), vec!["20.0.0".to_string()]);
    }

    #[test]
    fn test_parse_package_json_with_byte_order_mark() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("package.json");
        // serde_json rejects the mark, which used to fail the file rather than the field.
        fs::write(&path, "\u{feff}{\"packageManager\": \"pnpm@9.0.0\"}").unwrap();

        assert_eq!(parse(&path, "pnpm").unwrap(), vec!["9.0.0".to_string()]);
    }

    #[test]
    fn test_bun_logic() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("package.json");
        fs::write(
            &path,
            r#"{
                "packageManager": "bun@1.0.0"
            }"#,
        )
        .unwrap();

        assert_eq!(parse(&path, "bun").unwrap(), vec!["1.0.0".to_string()]);
        assert_eq!(parse(&path, "node").unwrap(), Vec::<String>::new());
    }

    #[test]
    fn test_package_manager_checksum_becomes_install_option() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("package.json");
        fs::write(&path, r#"{"packageManager":"pnpm@9.1.0+sha224.abcdef"}"#).unwrap();

        let parsed = parse_with_options(&path, "pnpm").unwrap();
        assert_eq!(parsed[0].0, "9.1.0");
        assert_eq!(
            parsed[0]
                .1
                .as_ref()
                .and_then(|options| options.opts.get("package_manager_checksum"))
                .and_then(toml::Value::as_str),
            Some("sha224:abcdef")
        );
    }

    #[test]
    fn test_dev_engines_package_manager_checksum_becomes_install_option() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("package.json");
        fs::write(
            &path,
            r#"{
                "devEngines": {
                    "packageManager": {
                        "name": "yarn",
                        "version": "4.1.0+sha512.abcdef"
                    }
                }
            }"#,
        )
        .unwrap();

        let parsed = parse_with_options(&path, "yarn").unwrap();
        assert_eq!(parsed[0].0, "4.1.0");
        assert_eq!(
            parsed[0]
                .1
                .as_ref()
                .and_then(|options| options.opts.get("package_manager_checksum"))
                .and_then(toml::Value::as_str),
            Some("sha512:abcdef")
        );
    }

    #[test]
    fn test_package_manager_checksum_uses_selected_declaration() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("package.json");
        fs::write(
            &path,
            r#"{
                "devEngines": {
                    "packageManager": {
                        "name": "pnpm",
                        "version": "10.0.0"
                    }
                },
                "packageManager": "pnpm@9.0.0+sha224.fedcba"
            }"#,
        )
        .unwrap();

        let parsed = parse_with_options(&path, "pnpm").unwrap();
        assert_eq!(parsed, vec![("10.0.0".to_string(), None)]);
    }

    #[test]
    fn test_dev_engines_version_uses_matching_package_manager_checksum() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("package.json");
        fs::write(
            &path,
            r#"{
                "devEngines": {
                    "packageManager": { "name": "npm", "version": "11.0.0" }
                },
                "packageManager": "npm@11.0.0+sha512.abcdef"
            }"#,
        )
        .unwrap();

        let parsed = parse_with_options(&path, "npm").unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].0, "11.0.0");
        assert_eq!(
            parsed[0]
                .1
                .as_ref()
                .and_then(|options| options.opts.get("package_manager_checksum"))
                .and_then(|value| value.as_str()),
            Some("sha512:abcdef")
        );
    }

    /// package.json is read without trust, and `mise use` can write the
    /// checksum into a mise.toml whose option values are templates.
    #[test]
    fn test_package_manager_suffix_must_be_a_checksum() {
        for suffix in [
            "sha512.{{ exec(command='id') }}",
            "{{ exec(command='id') }}.abcdef",
            "sha512.abcdef{% raw %}",
            "sha512.abcdef\n",
            "sha512.nothex",
            "sha999.abcdef",
            "SHA512.abcdef",
            "md5.abcdef",
            "sha512.",
            ".abcdef",
            "sha512",
            "",
        ] {
            let raw = format!("9.1.0+{suffix}");
            assert_eq!(parse_package_manager_version(&raw), None, "{raw}");
        }

        let dir = tempdir().unwrap();
        let path = dir.path().join("package.json");
        fs::write(
            &path,
            r#"{"packageManager":"pnpm@9.1.0+sha512.{{ exec(command='id') }}"}"#,
        )
        .unwrap();
        assert!(parse_with_options(&path, "pnpm").unwrap().is_empty());
    }

    #[test]
    fn test_bun_runtime_uses_matching_package_manager_checksum() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("package.json");
        fs::write(
            &path,
            r#"{
                "devEngines": {
                    "runtime": {
                        "name": "bun",
                        "version": "1.3.14"
                    }
                },
                "packageManager": "bun@1.3.14+sha224.abcdef"
            }"#,
        )
        .unwrap();

        let parsed = parse_with_options(&path, "bun").unwrap();
        assert_eq!(parsed[0].0, "1.3.14");
        assert_eq!(
            parsed[0]
                .1
                .as_ref()
                .and_then(|options| options.opts.get("package_manager_checksum"))
                .and_then(toml::Value::as_str),
            Some("sha224:abcdef")
        );
    }

    #[test]
    fn test_bun_runtime_ignores_different_package_manager_checksum() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("package.json");
        fs::write(
            &path,
            r#"{
                "devEngines": {
                    "runtime": {
                        "name": "bun",
                        "version": "1.3.14"
                    }
                },
                "packageManager": "bun@1.3.13+sha224.fedcba"
            }"#,
        )
        .unwrap();

        assert_eq!(
            parse_with_options(&path, "bun").unwrap(),
            vec![("1.3.14".to_string(), None)]
        );
    }

    #[test]
    fn test_bun_runtime_uses_unshadowed_matching_checksum() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("package.json");
        fs::write(
            &path,
            r#"{
                "devEngines": {
                    "runtime": {
                        "name": "bun",
                        "version": "1.3.14"
                    },
                    "packageManager": {
                        "name": "bun",
                        "version": "1.3.13+sha224.fedcba"
                    }
                },
                "packageManager": "bun@1.3.14+sha224.abcdef"
            }"#,
        )
        .unwrap();

        let parsed = parse_with_options(&path, "bun").unwrap();
        assert_eq!(parsed[0].0, "1.3.14");
        assert_eq!(
            parsed[0]
                .1
                .as_ref()
                .and_then(|options| options.opts.get("package_manager_checksum"))
                .and_then(toml::Value::as_str),
            Some("sha224:abcdef")
        );
    }

    #[test]
    fn test_runtime_version() {
        let pkg: PackageJsonData = serde_json::from_str(
            r#"{
                "devEngines": {
                    "runtime": {
                        "name": "node",
                        "version": ">=20.0.0"
                    }
                }
            }"#,
        )
        .unwrap();
        assert_eq!(pkg.runtime_version("node"), Some(">=20.0.0".to_string()));
        assert_eq!(pkg.runtime_version("bun"), None);
    }

    #[test]
    fn test_runtime_version_lower_bound_range() {
        let pkg: PackageJsonData = serde_json::from_str(
            r#"{
                "devEngines": {
                    "runtime": {
                        "name": "node",
                        "version": ">=25.6.1"
                    }
                }
            }"#,
        )
        .unwrap();
        assert_eq!(pkg.runtime_version("node"), Some(">=25.6.1".to_string()));
    }

    #[test]
    fn test_runtime_version_compound_range() {
        let pkg: PackageJsonData = serde_json::from_str(
            r#"{
                "devEngines": {
                    "runtime": {
                        "name": "node",
                        "version": ">=20 <21 || >=22"
                    }
                }
            }"#,
        )
        .unwrap();
        assert_eq!(
            pkg.runtime_version("node"),
            Some(">=20 <21 || >=22".to_string())
        );
    }

    #[test]
    fn test_runtime_version_bun() {
        let pkg: PackageJsonData = serde_json::from_str(
            r#"{
                "devEngines": {
                    "runtime": {
                        "name": "bun",
                        "version": "^1.0.0"
                    }
                }
            }"#,
        )
        .unwrap();
        assert_eq!(pkg.runtime_version("bun"), Some("^1.0.0".to_string()));
        assert_eq!(pkg.runtime_version("node"), None);
    }

    #[test]
    fn test_runtime_version_array_form() {
        let pkg: PackageJsonData = serde_json::from_str(
            r#"{
                "devEngines": {
                    "runtime": [
                        { "name": "node", "version": ">=22.0.0" },
                        { "name": "bun", "version": ">=1.0.0" }
                    ]
                }
            }"#,
        )
        .unwrap();
        assert_eq!(pkg.runtime_version("node"), Some(">=22.0.0".to_string()));
    }

    #[test]
    fn test_package_manager_version_array_form() {
        let pkg: PackageJsonData = serde_json::from_str(
            r#"{
                "devEngines": {
                    "packageManager": [
                        { "name": "pnpm", "version": "9.1.0", "onFail": "warn" },
                        { "name": "yarn", "version": "4.1.0" }
                    ]
                }
            }"#,
        )
        .unwrap();
        assert_eq!(
            pkg.package_manager_version("pnpm"),
            Some("9.1.0".to_string())
        );
        assert_eq!(pkg.package_manager_version("yarn"), None);
    }

    #[test]
    fn test_dev_engines_null_and_empty_array() {
        let pkg: PackageJsonData = serde_json::from_str(
            r#"{
                "devEngines": {
                    "runtime": null,
                    "packageManager": []
                }
            }"#,
        )
        .unwrap();
        assert_eq!(pkg.runtime_version("node"), None);
        assert_eq!(pkg.package_manager_version("pnpm"), None);
    }

    #[test]
    fn test_dev_engines_rejects_other_types() {
        for runtime in [r#""node""#, "20", "true", r#"["node"]"#, "[[[0]]]"] {
            let json = format!(r#"{{"devEngines": {{"runtime": {runtime}}}}}"#);
            assert!(
                serde_json::from_str::<PackageJsonData>(&json).is_err(),
                "{json}"
            );
        }
    }

    /// package.json is read without trust. Only the first element is used, so the rest must not be
    /// held in memory: an untagged enum buffered the whole array, at many times its size in the
    /// file.
    #[test]
    fn test_dev_engines_array_reads_only_first_element() {
        let pkg: PackageJsonData = serde_json::from_str(
            r#"{
                "devEngines": {
                    "runtime": [
                        { "name": "node", "version": ">=22.0.0" },
                        [[[0]]],
                        "bun",
                        null
                    ]
                }
            }"#,
        )
        .unwrap();
        assert_eq!(pkg.runtime_version("node"), Some(">=22.0.0".to_string()));
    }

    #[test]
    fn test_runtime_version_missing_name() {
        let pkg: PackageJsonData = serde_json::from_str(
            r#"{
                "devEngines": {
                    "runtime": {
                        "version": ">=20.0.0"
                    }
                }
            }"#,
        )
        .unwrap();
        assert_eq!(pkg.runtime_version("node"), None);
    }

    #[test]
    fn test_package_manager_version_dev_engines() {
        let pkg: PackageJsonData = serde_json::from_str(
            r#"{
                "devEngines": {
                    "packageManager": {
                        "name": "pnpm",
                        "version": ">=9.0.0"
                    }
                }
            }"#,
        )
        .unwrap();
        assert_eq!(
            pkg.package_manager_version("pnpm"),
            Some(">=9.0.0".to_string())
        );
        assert_eq!(pkg.package_manager_version("yarn"), None);
    }

    #[test]
    fn test_package_manager_version_dev_engines_lower_bound_range() {
        let pkg: PackageJsonData = serde_json::from_str(
            r#"{
                "devEngines": {
                    "packageManager": {
                        "name": "yarn",
                        "version": ">=4.12.0"
                    }
                }
            }"#,
        )
        .unwrap();
        assert_eq!(
            pkg.package_manager_version("yarn"),
            Some(">=4.12.0".to_string())
        );
    }

    #[test]
    fn test_package_manager_version_field() {
        let pkg: PackageJsonData = serde_json::from_str(
            r#"{
                "packageManager": "pnpm@9.1.0+sha256.abcdef"
            }"#,
        )
        .unwrap();
        assert_eq!(
            pkg.package_manager_version("pnpm"),
            Some("9.1.0".to_string())
        );
        assert_eq!(pkg.package_manager_version("yarn"), None);
    }

    #[test]
    fn test_package_manager_version_no_hash() {
        let pkg: PackageJsonData = serde_json::from_str(
            r#"{
                "packageManager": "yarn@4.1.0"
            }"#,
        )
        .unwrap();
        assert_eq!(
            pkg.package_manager_version("yarn"),
            Some("4.1.0".to_string())
        );
    }

    #[test]
    fn test_dev_engines_overrides_package_manager_field() {
        let pkg: PackageJsonData = serde_json::from_str(
            r#"{
                "devEngines": {
                    "packageManager": {
                        "name": "pnpm",
                        "version": "^10.0.0"
                    }
                },
                "packageManager": "pnpm@9.1.0"
            }"#,
        )
        .unwrap();
        assert_eq!(
            pkg.package_manager_version("pnpm"),
            Some("^10.0.0".to_string())
        );
    }

    #[test]
    fn test_missing_fields() {
        let pkg: PackageJsonData = serde_json::from_str(r#"{}"#).unwrap();
        assert_eq!(pkg.runtime_version("node"), None);
        assert_eq!(pkg.package_manager_version("pnpm"), None);
    }

    #[test]
    fn test_empty_dev_engines() {
        let pkg: PackageJsonData = serde_json::from_str(
            r#"{
                "devEngines": {}
            }"#,
        )
        .unwrap();
        assert_eq!(pkg.runtime_version("node"), None);
        assert_eq!(pkg.package_manager_version("pnpm"), None);
    }

    #[test]
    fn test_bun_as_package_manager() {
        let pkg: PackageJsonData = serde_json::from_str(
            r#"{
                "packageManager": "bun@1.2.0"
            }"#,
        )
        .unwrap();
        assert_eq!(pkg.runtime_version("bun"), None);
        assert_eq!(
            pkg.package_manager_version("bun"),
            Some("1.2.0".to_string())
        );
    }

    #[test]
    fn test_deno_dev_engines() {
        let pkg: PackageJsonData = serde_json::from_str(
            r#"{
                "devEngines": {
                    "runtime": {
                        "name": "deno",
                        "version": "1.40.0"
                    }
                }
            }"#,
        )
        .unwrap();
        assert_eq!(pkg.runtime_version("deno"), Some("1.40.0".to_string()));
    }

    #[test]
    fn test_engines_field_ignored() {
        let pkg: PackageJsonData = serde_json::from_str(
            r#"{
                "engines": {
                    "node": ">=18.0.0",
                    "pnpm": "9.0.0"
                }
            }"#,
        )
        .unwrap();
        // Should ignore engines field
        assert_eq!(pkg.runtime_version("node"), None);
        assert_eq!(pkg.package_manager_version("pnpm"), None);
    }

    #[test]
    fn test_engines_field_does_not_interfere() {
        let pkg: PackageJsonData = serde_json::from_str(
            r#"{
                "devEngines": {
                    "runtime": {
                        "name": "node",
                        "version": "20.0.0"
                    }
                },
                "engines": {
                    "node": "18.0.0"
                }
            }"#,
        )
        .unwrap();
        // Should ignore engines and pick devEngines
        assert_eq!(pkg.runtime_version("node"), Some("20.0.0".to_string()));
    }
}
