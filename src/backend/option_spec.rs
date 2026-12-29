//! The tool options each backend reads, used to report unknown options.

use std::collections::HashSet;
use std::fmt::Debug;

use super::backend_type::BackendType;
use super::s3;
use super::{aqua, cargo, github, go, http, npm, packslip, pipx, spinel, spm};
use crate::toolset::ToolVersionOptions;
use jdx_err::bail;

/// Returns backend option keys whose cached values should be replaced by current config.
///
/// Most keys affect installation/download identity, but backend-specific lists may also
/// include layout options that are stored in the install manifest and should not be
/// reused from stale cached options when config provides its own options.
pub(crate) fn install_time_option_keys_for_type(backend_type: &BackendType) -> Vec<String> {
    match backend_type {
        BackendType::Http => http::install_time_option_keys(),
        BackendType::S3 => s3::install_time_option_keys(),
        BackendType::Github => {
            let mut keys = github::install_time_option_keys();
            // Not part of the artifact's identity, but a requirement removed
            // from config must not come back from cached install options.
            keys.push("attestations_since".into());
            keys.extend(github::WORKFLOW_OPTIONS.map(String::from));
            keys
        }
        BackendType::Gitlab | BackendType::Forgejo => github::install_time_option_keys(),
        BackendType::Cargo => cargo::install_time_option_keys(),
        BackendType::Go => go::install_time_option_keys(),
        BackendType::Npm => npm::install_time_option_keys(),
        BackendType::Packslip => packslip::install_time_option_keys(),
        BackendType::Pipx => pipx::install_time_option_keys(),
        BackendType::Aqua => aqua::install_time_option_keys(),
        BackendType::Spinel => spinel::install_time_option_keys(),
        BackendType::Spm => spm::install_time_option_keys(),
        _ => vec![],
    }
}

/// Returns true if a backend option's cached value should be replaced by current config.
pub(crate) fn is_install_time_option_key_for_type(backend_type: &BackendType, key: &str) -> bool {
    if matches!(backend_type, BackendType::Aqua) {
        return aqua::is_install_time_option_key(key);
    }

    let install_time_keys = install_time_option_keys_for_type(backend_type);
    install_time_keys.iter().any(|itk| itk == key)
        || install_time_keys
            .iter()
            .any(|itk| key.starts_with("platforms.") && key.ends_with(&format!(".{itk}")))
}

/// The options a backend reads, as documented by the named `schema/mise.json` definitions
/// (`schema_matches_parser` keeps those in step with the parser). Any other option is
/// reported at install time, so only a backend whose options are a fixed set should declare
/// one. [`OptionSpec::new`] and [`OptionSpec::with_platforms`] fail the install;
/// [`OptionSpec::warn_only`] warns and installs anyway.
#[derive(Debug, Clone, Copy)]
pub struct OptionSpec {
    schema_defs: &'static [&'static str],
    /// The schema definitions for the options a platform override may carry. A backend that
    /// has none accepts anything it knows at the top level.
    platform_defs: &'static [&'static str],
    /// Whether an option the backend does not read is a warning instead of an error.
    warn_only: bool,
}

/// An option a backend does not read, as [`OptionSpec::unknown_options`] reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UnknownOption {
    /// The option as written, with `platforms.` in front when it is inside a platform override.
    pub(crate) key: String,
    /// The option the backend reads whose name is closest, if one is close.
    pub(crate) suggestion: Option<String>,
}

impl OptionSpec {
    pub const fn new(schema_defs: &'static [&'static str]) -> Self {
        Self {
            schema_defs,
            platform_defs: &[],
            warn_only: false,
        }
    }

    pub const fn with_platforms(
        schema_defs: &'static [&'static str],
        platform_defs: &'static [&'static str],
    ) -> Self {
        Self {
            schema_defs,
            platform_defs,
            warn_only: false,
        }
    }

    /// For a backend that installed with unread options before it declared its options: an
    /// option it does not read is a warning, so configs that carried one keep installing.
    pub const fn warn_only(schema_defs: &'static [&'static str]) -> Self {
        Self {
            schema_defs,
            platform_defs: &[],
            warn_only: true,
        }
    }

    fn platform_schema_keys(def: &str) -> HashSet<String> {
        crate::config::schema::SCHEMA["$defs"][def]["additionalProperties"]["properties"]
            .as_object()
            .map(|props| props.keys().cloned().collect())
            .unwrap_or_default()
    }

    fn schema_keys(def: &str) -> HashSet<String> {
        crate::config::schema::SCHEMA["$defs"][def]["properties"]
            .as_object()
            .map(|props| props.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// The options every tool may carry, whatever its backend.
    fn shared_keys() -> HashSet<String> {
        Self::schema_keys("tool_options")
            .into_iter()
            .chain(
                crate::toolset::EPHEMERAL_OPT_KEYS
                    .iter()
                    .chain(&["lazy", "lazy_bins", "os", "depends", "install_env"])
                    .map(|k| k.to_string()),
            )
            .collect()
    }

    fn known_keys(&self, backend_type: &BackendType) -> HashSet<String> {
        self.schema_defs
            .iter()
            .flat_map(|def| Self::schema_keys(def))
            .chain(Self::shared_keys())
            .chain(install_time_option_keys_for_type(backend_type))
            .collect()
    }

    fn is_known(known: &HashSet<String>, key: &str) -> bool {
        known.contains(key) || Self::is_flat_platform(known, key)
    }

    /// The flat per-platform form of an option the backend reads in a platform override:
    /// `platform_<os>_<arch>_<key>`.
    fn is_flat_platform(platform_known: &HashSet<String>, key: &str) -> bool {
        key.strip_prefix("platforms_")
            .or_else(|| key.strip_prefix("platform_"))
            .is_some_and(|rest| {
                platform_known.iter().any(|k| {
                    rest.strip_suffix(k.as_str())
                        .and_then(|p| p.strip_suffix('_'))
                        .is_some_and(|platform| platform.contains(['_', '-']))
                })
            })
    }

    /// The suggestion for a mistyped flat per-platform option: the platform is kept and only
    /// the option after it is compared, so `platform_linux_x64_ur` suggests
    /// `platform_linux_x64_url`. An option name may itself contain `_`, so every split after a
    /// platform is tried, the longest option name first.
    fn flat_platform_suggestion(
        key: &str,
        nearest: impl Fn(&str) -> Option<String>,
    ) -> Option<String> {
        let rest = key
            .strip_prefix("platforms_")
            .or_else(|| key.strip_prefix("platform_"))?;
        let prefix = &key[..key.len() - rest.len()];
        rest.match_indices('_').find_map(|(at, _)| {
            let (platform, name) = (&rest[..at], &rest[at + 1..]);
            if !platform.contains(['_', '-']) {
                return None;
            }
            nearest(name).map(|option| format!("{prefix}{platform}_{option}"))
        })
    }

    /// The options a platform override may carry. A backend that declares no platform options
    /// reads none from a platform override, so only the options every tool shares are accepted
    /// there.
    fn platform_known_keys(&self) -> HashSet<String> {
        if self.platform_defs.is_empty() {
            Self::shared_keys()
        } else {
            self.platform_defs
                .iter()
                .flat_map(|def| Self::platform_schema_keys(def))
                .collect()
        }
    }

    /// Returns the options that are not known, including those inside `platforms`.
    pub(crate) fn unknown_keys(
        &self,
        backend_type: &BackendType,
        opts: &ToolVersionOptions,
    ) -> Vec<String> {
        let known = self.known_keys(backend_type);
        let platform_known = self.platform_known_keys();
        let mut unknown = vec![];
        for (key, value) in &opts.opts {
            if key == "platforms" || key == "platform" {
                for platform in value.as_table().into_iter().flat_map(|t| t.values()) {
                    for inner in platform.as_table().into_iter().flat_map(|t| t.keys()) {
                        if !Self::is_known(&platform_known, inner) {
                            unknown.push(format!("{key}.{inner}"));
                        }
                    }
                }
            } else if !known.contains(key) && !Self::is_flat_platform(&platform_known, key) {
                unknown.push(key.clone());
            }
        }
        unknown.sort();
        unknown.dedup();
        unknown
    }

    /// The unknown options, other than the `allowed` keys, such as the ones a tool stub file
    /// adds to a tool's options. Each comes with the closest option the backend reads where it
    /// was written: at the top level, or inside a platform override.
    pub(crate) fn unknown_options(
        &self,
        backend_type: &BackendType,
        opts: &ToolVersionOptions,
        allowed: &[&str],
    ) -> Vec<UnknownOption> {
        // Sorted, so that of two options equally close the same one is always suggested.
        let sorted = |keys: HashSet<String>| -> Vec<String> {
            let mut keys: Vec<String> = keys.into_iter().collect();
            keys.sort();
            keys
        };
        let known = sorted(self.known_keys(backend_type));
        let platform_known = sorted(self.platform_known_keys());
        self.unknown_keys(backend_type, opts)
            .into_iter()
            .filter_map(|key| {
                let name = key.rsplit('.').next().unwrap_or(&key);
                if allowed.contains(&name) {
                    return None;
                }
                let nearest = |name: &str, candidates: &[String]| {
                    crate::fuzzy::nearest(name, candidates.iter().map(String::as_str))
                        .map(str::to_string)
                };
                let suggestion = if key.starts_with("platforms.") || key.starts_with("platform.") {
                    nearest(name, &platform_known)
                } else {
                    Self::flat_platform_suggestion(&key, |name| nearest(name, &platform_known))
                        .or_else(|| nearest(name, &known))
                };
                Some(UnknownOption { key, suggestion })
            })
            .collect()
    }

    /// What to tell the user about an option `tool` carries that its backend does not read.
    fn unknown_option_message(
        &self,
        tool: &str,
        backend_type: &BackendType,
        unknown: &UnknownOption,
    ) -> String {
        let UnknownOption { key, suggestion } = unknown;
        let problem = format!("{tool}: option `{key}` is not used by the {backend_type} backend");
        if self.warn_only {
            let hint = suggestion
                .as_ref()
                .map(|s| format!(" (did you mean `{s}`?)"))
                .unwrap_or_default();
            format!("{problem}, so it has no effect{hint}")
        } else {
            let hint = match suggestion {
                Some(s) => format!("Did you mean `{s}`?"),
                None => "Remove it, or check the spelling against the backend's documented options"
                    .to_string(),
            };
            format!("{problem}\nhint: {hint}")
        }
    }

    /// Reports the unknown options, other than the `allowed` keys: fails on the first one, or
    /// for a [`warn_only`](Self::warn_only) spec warns about each, once per process.
    pub(crate) fn check(
        &self,
        tool: &str,
        backend_type: &BackendType,
        opts: &ToolVersionOptions,
        allowed: &[&str],
    ) -> jdx_err::Result<()> {
        for unknown in self.unknown_options(backend_type, opts, allowed) {
            let message = self.unknown_option_message(tool, backend_type, &unknown);
            if !self.warn_only {
                bail!(message);
            }
            warn_once!("{message}");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts(toml: &str) -> ToolVersionOptions {
        crate::toolset::parse_tool_options(toml)
    }

    #[test]
    fn reports_options_the_backend_does_not_read() {
        let spec = OptionSpec::new(&["tool_cargo_options"]);
        let o = opts("bin=x,asset_pattern=y,rename_exe=z");
        assert_eq!(
            spec.unknown_keys(&BackendType::Cargo, &o),
            vec!["asset_pattern"]
        );
    }

    #[test]
    fn reports_unknown_options_inside_platforms() {
        let spec = OptionSpec::with_platforms(&["tool_cargo_options"], &["tool_cargo_platforms"]);
        let mut o = ToolVersionOptions::default();
        let platform: toml::Table =
            toml::from_str("[linux-x64]\nasset_pattern = \"x\"\nbin = \"y\"").unwrap();
        o.opts
            .insert("platforms".into(), toml::Value::Table(platform));
        assert_eq!(
            spec.unknown_keys(&BackendType::Cargo, &o),
            vec!["platforms.asset_pattern"]
        );
    }

    #[test]
    fn accepts_shared_and_flat_platform_options() {
        let spec = OptionSpec::with_platforms(&["tool_http_options"], &["tool_http_platforms"]);
        let o = opts(
            "postinstall=x,minimum_release_age=7d,install_before=1d,version_order=semver,prerelease=true,platform_linux_x64_url=u,platforms_macos_arm64_checksum=c",
        );
        assert_eq!(
            spec.unknown_keys(&BackendType::Http, &o),
            Vec::<String>::new()
        );
        assert_eq!(
            spec.unknown_keys(&BackendType::Http, &opts("platform_linux_x64_nonsense=u")),
            vec!["platform_linux_x64_nonsense"]
        );
        // A platform with no arch is not a spelling the install path reads.
        assert_eq!(
            spec.unknown_keys(&BackendType::Http, &opts("platform_linux_url=u")),
            vec!["platform_linux_url"]
        );
    }

    #[test]
    fn platform_overrides_are_checked_against_the_platform_options() {
        let spec = OptionSpec::with_platforms(&["tool_cargo_options"], &["tool_cargo_platforms"]);
        // `features` is a cargo option, but cargo reads it only at the top level.
        let mut o = opts("platform_linux_x64_features=x,platform_linux_x64_bin=b");
        let platform: toml::Table =
            toml::from_str("[linux-x64]\nfeatures = \"x\"\nbin = \"y\"").unwrap();
        o.opts
            .insert("platforms".into(), toml::Value::Table(platform));
        assert_eq!(
            spec.unknown_keys(&BackendType::Cargo, &o),
            vec!["platform_linux_x64_features", "platforms.features"]
        );
    }

    #[test]
    fn platform_overrides_accept_the_shared_skills_option() {
        for (spec, backend) in [
            (
                OptionSpec::with_platforms(&["tool_http_options"], &["tool_http_platforms"]),
                BackendType::Http,
            ),
            (
                OptionSpec::with_platforms(&["tool_s3_options"], &["tool_s3_platforms"]),
                BackendType::S3,
            ),
            (
                OptionSpec::with_platforms(&["tool_cargo_options"], &["tool_cargo_platforms"]),
                BackendType::Cargo,
            ),
        ] {
            let mut o = opts("platform_linux_x64_skills=false");
            let platform: toml::Table =
                toml::from_str("[linux-x64]\nskills = false\nnonsense = 1").unwrap();
            o.opts
                .insert("platforms".into(), toml::Value::Table(platform));
            assert_eq!(
                spec.unknown_keys(&backend, &o),
                vec!["platforms.nonsense"],
                "{backend:?}"
            );
        }
    }

    #[test]
    fn http_platform_overrides_accept_headers() {
        let spec = OptionSpec::with_platforms(&["tool_http_options"], &["tool_http_platforms"]);
        let o = opts("platform_linux_x64_headers=x,platform_linux_x64_headers_forward=y");
        assert_eq!(
            spec.unknown_keys(&BackendType::Http, &o),
            Vec::<String>::new()
        );
    }

    #[test]
    fn backends_without_platform_options_reject_them_in_overrides() {
        let spec = OptionSpec::new(&["tool_cargo_options"]);
        let mut o = ToolVersionOptions::default();
        let platform: toml::Table =
            toml::from_str("[linux-x64]\nbin = \"y\"\npostinstall = \"z\"").unwrap();
        o.opts
            .insert("platforms".into(), toml::Value::Table(platform));
        assert_eq!(
            spec.unknown_keys(&BackendType::Cargo, &o),
            vec!["platforms.bin"]
        );
    }

    #[test]
    fn stub_keys_are_allowed_inside_platform_overrides_too() {
        let spec = OptionSpec::new(&["tool_cargo_options"]);
        let mut o = ToolVersionOptions::default();
        let platform: toml::Table = toml::from_str("[linux-x64]\nbin = \"y\"").unwrap();
        o.opts
            .insert("platforms".into(), toml::Value::Table(platform));
        assert!(
            spec.check("cargo:x", &BackendType::Cargo, &o, &["bin"])
                .is_ok()
        );
    }

    #[test]
    fn check_fails_on_an_unknown_option() {
        let o = opts("nonsense=1");
        let err = OptionSpec::new(&["tool_cargo_options"])
            .check("cargo:x", &BackendType::Cargo, &o, &[])
            .unwrap_err();
        assert!(err.to_string().contains("option `nonsense` is not used"));
    }

    #[test]
    fn the_error_names_the_closest_option() {
        let spec = OptionSpec::with_platforms(&["tool_forge_options"], &["tool_forge_platforms"]);
        let err = spec
            .check(
                "github:cli/cli",
                &BackendType::Github,
                &opts("asset_patern=x"),
                &[],
            )
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "github:cli/cli: option `asset_patern` is not used by the github backend\n\
            hint: Did you mean `asset_pattern`?"
        );
        // Nothing is close to this one, so the hint stays general.
        let err = spec
            .check(
                "github:cli/cli",
                &BackendType::Github,
                &opts("nonsense=x"),
                &[],
            )
            .unwrap_err();
        assert!(err.to_string().ends_with(
            "hint: Remove it, or check the spelling against the backend's documented options"
        ));
    }

    #[test]
    fn a_flat_platform_option_is_suggested_with_its_platform() {
        let spec = OptionSpec::with_platforms(&["tool_cargo_options"], &["tool_cargo_platforms"]);
        let mut o = ToolVersionOptions::default();
        for key in [
            "platform_linux_x64_bn",
            "platforms_macos-arm64_bn",
            // cargo reads `features` only at the top level, so there is nothing to suggest.
            "platform_linux_x64_feature",
        ] {
            o.opts.insert(key.into(), toml::Value::String("x".into()));
        }
        assert_eq!(
            spec.unknown_options(&BackendType::Cargo, &o, &[]),
            vec![
                UnknownOption {
                    key: "platform_linux_x64_bn".into(),
                    suggestion: Some("platform_linux_x64_bin".into()),
                },
                UnknownOption {
                    key: "platform_linux_x64_feature".into(),
                    suggestion: None,
                },
                UnknownOption {
                    key: "platforms_macos-arm64_bn".into(),
                    suggestion: Some("platforms_macos-arm64_bin".into()),
                },
            ]
        );
    }

    #[test]
    fn a_platform_option_is_suggested_from_the_platform_options() {
        let spec = OptionSpec::with_platforms(&["tool_cargo_options"], &["tool_cargo_platforms"]);
        let mut o = ToolVersionOptions::default();
        // `features` is one edit from `feature`, but cargo reads it only at the top level.
        let platform: toml::Table =
            toml::from_str("[linux-x64]\nfeature = \"x\"\nbn = \"y\"").unwrap();
        o.opts
            .insert("platforms".into(), toml::Value::Table(platform));
        assert_eq!(
            spec.unknown_options(&BackendType::Cargo, &o, &[]),
            vec![
                UnknownOption {
                    key: "platforms.bn".into(),
                    suggestion: Some("bin".into()),
                },
                UnknownOption {
                    key: "platforms.feature".into(),
                    suggestion: None,
                },
            ]
        );
    }

    #[test]
    fn a_warn_only_spec_warns_once_and_does_not_fail() {
        let spec = OptionSpec::warn_only(&["tool_core_python_options"]);
        let o = opts("virtualenv=.venv,patch_sysconfg=false,postinstal=x,warn_only_test_opt=1");
        // The tool name is unique to this test: the captured warnings are shared.
        let tool = "python-warn-only-spec-test";
        for _ in 0..2 {
            spec.check(tool, &BackendType::Core, &o, &[]).unwrap();
        }
        let warnings: Vec<String> = crate::output::tests::STDERR
            .lock()
            .unwrap()
            .iter()
            .filter(|line| line.contains(tool))
            .map(|line| console::strip_ansi_codes(line).to_string())
            .collect();
        assert_eq!(
            warnings,
            vec![
                "mise python-warn-only-spec-test: option `patch_sysconfg` is not used by the core backend, so it has no effect (did you mean `patch_sysconfig`?)",
                "mise python-warn-only-spec-test: option `postinstal` is not used by the core backend, so it has no effect (did you mean `postinstall`?)",
                "mise python-warn-only-spec-test: option `warn_only_test_opt` is not used by the core backend, so it has no effect",
            ]
        );
    }

    #[test]
    fn a_warn_only_spec_allows_stub_keys() {
        let spec = OptionSpec::warn_only(&[]);
        assert_eq!(
            spec.unknown_options(&BackendType::Core, &opts("bin=node,nonsense=1"), &["bin"]),
            vec![UnknownOption {
                key: "nonsense".into(),
                suggestion: None,
            }]
        );
    }

    #[test]
    fn every_core_tool_option_in_the_schema_is_accepted() {
        let core_defs: [&'static [&'static str]; 4] = [
            &["tool_core_python_options"],
            &["tool_core_java_options"],
            &["tool_core_rust_options"],
            &["tool_core_dotnet_options"],
        ];
        for defs in core_defs {
            let documented = OptionSpec::schema_keys(defs[0]);
            assert!(!documented.is_empty(), "{defs:?}: no schema options");
            let mut o = ToolVersionOptions::default();
            for key in documented {
                o.opts.insert(key, toml::Value::Boolean(true));
            }
            assert_eq!(
                OptionSpec::warn_only(defs).unknown_keys(&BackendType::Core, &o),
                Vec::<String>::new(),
                "{defs:?}"
            );
        }
    }

    #[test]
    fn every_schema_documented_option_is_accepted() {
        for (backend_type, defs) in [
            (BackendType::Cargo, &["tool_cargo_options"][..]),
            (BackendType::Conda, &["tool_conda_options"]),
            (BackendType::Gem, &["tool_gem_options"]),
            (
                BackendType::Github,
                &["tool_github_options", "tool_forge_options"],
            ),
            (
                BackendType::Gitlab,
                &["tool_gitlab_options", "tool_forge_options"],
            ),
            (
                BackendType::Forgejo,
                &["tool_forgejo_options", "tool_forge_options"],
            ),
            (BackendType::Go, &["tool_go_options"]),
            (BackendType::Http, &["tool_http_options"]),
            (BackendType::Nix, &["tool_nix_options"]),
            (BackendType::Npm, &["tool_npm_options"]),
            (BackendType::Packslip, &["tool_packslip_options"]),
            (BackendType::Pipx, &["tool_pypi_options"]),
            (BackendType::S3, &["tool_s3_options"]),
            (BackendType::Spinel, &["tool_spinel_options"]),
            (BackendType::Spm, &["tool_spm_options"]),
        ] {
            let documented: Vec<String> = defs
                .iter()
                .flat_map(|d| OptionSpec::schema_keys(d))
                .collect();
            assert!(
                !documented.is_empty(),
                "{backend_type:?}: no schema options"
            );
            let mut o = ToolVersionOptions::default();
            for key in documented {
                o.opts.insert(key, toml::Value::Boolean(true));
            }
            assert_eq!(
                OptionSpec::new(defs).unknown_keys(&backend_type, &o),
                Vec::<String>::new(),
                "{backend_type:?}"
            );
        }
    }
}
