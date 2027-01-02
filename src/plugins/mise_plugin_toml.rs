use std::path::Path;
use std::time::Duration;

use jdx_err::Result;
use jdx_err::WrapErr;
use jdx_err::err;
use toml_edit::{DocumentMut, Item, Value};

use crate::{file, parse_error};

#[derive(Debug, Default, Clone)]
pub(crate) struct MisePluginTomlScriptConfig {
    pub cache_key: Option<Vec<String>>,
    pub data: Option<String>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct MisePluginTomlPackageManagerConfig {
    pub requires: Vec<String>,
    pub supports_version_pins: bool,
    pub os: Option<Vec<String>>,
}

/// `[bootstrap-settings]`: the plugin applies a `[bootstrap.settings.<name>]` section.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct MisePluginTomlBootstrapSettingsConfig {
    pub requires: Vec<String>,
    pub os: Option<Vec<String>>,
}

/// `[service-manager]`: the plugin manages `[bootstrap.services."<name>:<service>"]` entries.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct MisePluginTomlServiceManagerConfig {
    pub requires: Vec<String>,
    pub os: Option<Vec<String>>,
    /// How long `ServiceStatus` may take.
    pub status_timeout: Option<Duration>,
    /// How long `ServiceStart` and `ServiceStop` may each take.
    pub action_timeout: Option<Duration>,
}

#[derive(Debug, Default, Clone)]
pub(crate) struct MisePluginToml {
    pub package_manager: MisePluginTomlPackageManagerConfig,
    pub bootstrap_settings: MisePluginTomlBootstrapSettingsConfig,
    pub service_manager: MisePluginTomlServiceManagerConfig,
    pub exec_env: MisePluginTomlScriptConfig,
    pub list_aliases: MisePluginTomlScriptConfig,
    pub list_bin_paths: MisePluginTomlScriptConfig,
    pub list_idiomatic_filenames: MisePluginTomlScriptConfig,
}

impl MisePluginToml {
    pub(crate) fn from_file(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Default::default());
        }
        trace!("parsing: {}", path.display());
        let mut rf = Self::init();
        let body = file::read_to_string(path).wrap_err("ensure file exists and can be read")?;
        rf.parse(&body)?;
        Ok(rf)
    }

    fn init() -> Self {
        Self {
            ..Default::default()
        }
    }

    fn parse(&mut self, s: &str) -> Result<()> {
        let doc: DocumentMut = s.parse().wrap_err("ensure file is valid TOML")?;
        for (k, v) in doc.iter() {
            match k {
                "exec-env" => self.exec_env = self.parse_script_config(k, v)?,
                "list-aliases" => self.list_aliases = self.parse_script_config(k, v)?,
                "list-bin-paths" => self.list_bin_paths = self.parse_script_config(k, v)?,
                "list-idiomatic-filenames" | "list-legacy-filenames" => {
                    self.list_idiomatic_filenames = self.parse_script_config(k, v)?
                }
                "package-manager" => self.package_manager = self.parse_package_manager(k, v)?,
                "bootstrap-settings" => {
                    self.bootstrap_settings = self.parse_bootstrap_settings(k, v)?
                }
                "service-manager" => self.service_manager = self.parse_service_manager(k, v)?,
                // These obsolete keys make the file invalid, so stop parsing if we see them.
                "idiomatic-filenames" | "legacy-filenames" => return Ok(()),
                _ => Err(err!("unknown key: {}", k))?,
            }
        }
        Ok(())
    }

    fn parse_package_manager(
        &mut self,
        key: &str,
        v: &Item,
    ) -> Result<MisePluginTomlPackageManagerConfig> {
        let Some(table) = v.as_table_like() else {
            parse_error!(key, v, "table");
        };
        let mut config = MisePluginTomlPackageManagerConfig::default();
        for (k, v) in table.iter() {
            let full_key = format!("{key}.{k}");
            match k {
                "requires" => config.requires = self.parse_string_array(&full_key, v)?,
                "supports_version_pins" | "supports-version-pins" => match v.as_bool() {
                    Some(value) => config.supports_version_pins = value,
                    None => parse_error!(full_key, v, "boolean"),
                },
                "os" => config.os = Some(self.parse_string_array(&full_key, v)?),
                _ => parse_error!(full_key, v, "one of: requires, supports_version_pins, os"),
            }
        }
        Ok(config)
    }

    fn parse_bootstrap_settings(
        &mut self,
        key: &str,
        v: &Item,
    ) -> Result<MisePluginTomlBootstrapSettingsConfig> {
        let Some(table) = v.as_table_like() else {
            parse_error!(key, v, "table");
        };
        let mut config = MisePluginTomlBootstrapSettingsConfig::default();
        for (k, v) in table.iter() {
            let full_key = format!("{key}.{k}");
            match k {
                "requires" => config.requires = self.parse_string_array(&full_key, v)?,
                "os" => config.os = Some(self.parse_string_array(&full_key, v)?),
                _ => parse_error!(full_key, v, "one of: requires, os"),
            }
        }
        Ok(config)
    }

    fn parse_service_manager(
        &mut self,
        key: &str,
        v: &Item,
    ) -> Result<MisePluginTomlServiceManagerConfig> {
        let Some(table) = v.as_table_like() else {
            parse_error!(key, v, "table");
        };
        let mut config = MisePluginTomlServiceManagerConfig::default();
        for (k, v) in table.iter() {
            let full_key = format!("{key}.{k}");
            match k {
                "requires" => config.requires = self.parse_string_array(&full_key, v)?,
                "os" => config.os = Some(self.parse_string_array(&full_key, v)?),
                "status_timeout" => {
                    config.status_timeout = Some(Self::parse_timeout(&full_key, v)?)
                }
                "action_timeout" => {
                    config.action_timeout = Some(Self::parse_timeout(&full_key, v)?)
                }
                _ => parse_error!(
                    full_key,
                    v,
                    "one of: requires, os, status_timeout, action_timeout"
                ),
            }
        }
        Ok(config)
    }

    fn parse_timeout(key: &str, v: &Item) -> Result<Duration> {
        const MAX: Duration = Duration::from_secs(60 * 60);
        let Some(text) = v.as_str() else {
            parse_error!(key, v, "a duration, such as \"30s\"");
        };
        match mise_util::duration::parse_duration(text) {
            Ok(timeout) if !timeout.is_zero() && timeout <= MAX => Ok(timeout),
            _ => parse_error!(key, v, "a duration up to 1h, such as \"30s\""),
        }
    }

    fn parse_script_config(&mut self, key: &str, v: &Item) -> Result<MisePluginTomlScriptConfig> {
        match v.as_table_like() {
            Some(table) => {
                let mut config = MisePluginTomlScriptConfig::default();
                for (k, v) in table.iter() {
                    let key = format!("{key}.{k}");
                    match k {
                        "cache-key" => config.cache_key = Some(self.parse_string_array(k, v)?),
                        "data" => match v.as_value() {
                            Some(v) => config.data = Some(self.parse_string(k, v)?),
                            _ => parse_error!(key, v, "string"),
                        },
                        _ => parse_error!(key, v, "one of: cache-key"),
                    }
                }
                Ok(config)
            }
            _ => parse_error!(key, v, "table"),
        }
    }

    fn parse_string_array(&mut self, k: &str, v: &Item) -> Result<Vec<String>> {
        match v.as_array() {
            Some(arr) => {
                let mut out = vec![];
                for v in arr {
                    out.push(self.parse_string(k, v)?);
                }
                Ok(out)
            }
            _ => parse_error!(k, v, "array"),
        }
    }

    fn parse_string(&mut self, k: &str, v: &Value) -> Result<String> {
        match v.as_str() {
            Some(v) => Ok(v.to_string()),
            _ => parse_error!(k, v, "string"),
        }
    }
}

#[cfg(test)]
mod tests {
    use indoc::formatdoc;
    use insta::assert_debug_snapshot;

    use crate::dirs;

    use super::*;

    #[test]
    fn test_fixture() {
        let cf = MisePluginToml::from_file(&dirs::HOME.join("fixtures/mise.plugin.toml")).unwrap();

        assert_debug_snapshot!(cf.exec_env);
        assert_eq!(
            cf.list_idiomatic_filenames.data.as_deref(),
            Some("test-idiomatic-filenames")
        );
        assert_eq!(
            cf.package_manager,
            MisePluginTomlPackageManagerConfig {
                requires: vec!["helm".into(), "kubectl".into()],
                supports_version_pins: true,
                os: Some(vec!["macos".into(), "linux".into()]),
            }
        );
    }

    #[test]
    fn test_exec_env() {
        let cf = parse(&formatdoc! {r#"
        [list-aliases]
        data = "test-aliases"
        [list-idiomatic-filenames]
        data = "test-idiomatic-filenames"
        [exec-env]
        cache-key = ["foo", "bar"]
        [list-bin-paths]
        cache-key = ["foo"]
        "#});

        assert_debug_snapshot!(cf.exec_env, @r#"
        MisePluginTomlScriptConfig {
            cache_key: Some(
                [
                    "foo",
                    "bar",
                ],
            ),
            data: None,
        }
        "#);
    }

    #[test]
    fn test_package_manager() {
        let cf = parse(
            r#"
            [package-manager]
            requires = ["helm", "kubectl"]
            supports_version_pins = true
            os = ["macos", "linux"]
            "#,
        );
        assert_eq!(
            cf.package_manager,
            MisePluginTomlPackageManagerConfig {
                requires: vec!["helm".into(), "kubectl".into()],
                supports_version_pins: true,
                os: Some(vec!["macos".into(), "linux".into()]),
            }
        );
    }

    #[test]
    fn test_service_manager() {
        let cf = parse(
            r#"
            [service-manager]
            requires = ["curl"]
            os = ["linux"]
            status_timeout = "10s"
            action_timeout = "5m"
            "#,
        );
        assert_eq!(
            cf.service_manager,
            MisePluginTomlServiceManagerConfig {
                requires: vec!["curl".into()],
                os: Some(vec!["linux".into()]),
                status_timeout: Some(Duration::from_secs(10)),
                action_timeout: Some(Duration::from_secs(300)),
            }
        );
        for bad in [
            "status_timeout = \"0s\"",
            "status_timeout = \"2h\"",
            "action_timeout = 5",
            "action_timeout = \"soon\"",
            "timeout = \"5s\"",
        ] {
            let text = format!("[service-manager]\n{bad}");
            assert!(MisePluginToml::init().parse(&text).is_err(), "{bad}");
        }
    }

    fn parse(s: &str) -> MisePluginToml {
        let mut cf = MisePluginToml::init();
        cf.parse(s).unwrap();
        cf
    }
}
