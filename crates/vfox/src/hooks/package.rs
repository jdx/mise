use mlua::{FromLua, IntoLua, Lua, Value, prelude::LuaError};

use crate::{Plugin, error::Result};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageRequest {
    pub name: String,
    pub version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageInstalledContext {
    pub packages: Vec<PackageRequest>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageActionContext {
    pub packages: Vec<PackageRequest>,
    pub dry_run: bool,
    pub update: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageUninstallContext {
    pub packages: Vec<PackageRequest>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledPackage {
    pub name: String,
    pub state: String,
    pub version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageInstalledResponse {
    pub packages: Vec<InstalledPackage>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageOutdatedContext {
    pub packages: Vec<PackageRequest>,
}

/// The version an upgrade would install, or `None` when the plugin can't tell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvailablePackage {
    pub name: String,
    pub available_version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageOutdatedResponse {
    pub packages: Vec<AvailablePackage>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PackageActionResponse;

impl Plugin {
    pub async fn package_installed(
        &self,
        ctx: PackageInstalledContext,
    ) -> Result<PackageInstalledResponse> {
        debug!("[vfox:{}] package_installed", self.name);
        self.eval_async(chunk! {
            require "hooks/package_installed"
            return PLUGIN:PackageInstalled($ctx)
        })
        .await
    }

    pub async fn package_install(
        &self,
        ctx: PackageActionContext,
    ) -> Result<PackageActionResponse> {
        debug!("[vfox:{}] package_install", self.name);
        self.eval_async(chunk! {
            require "hooks/package_install"
            return PLUGIN:PackageInstall($ctx)
        })
        .await
    }

    pub async fn package_upgrade(
        &self,
        ctx: PackageActionContext,
    ) -> Result<PackageActionResponse> {
        debug!("[vfox:{}] package_upgrade", self.name);
        self.eval_async(chunk! {
            require "hooks/package_upgrade"
            return PLUGIN:PackageUpgrade($ctx)
        })
        .await
    }

    pub async fn package_uninstall(
        &self,
        ctx: PackageUninstallContext,
    ) -> Result<PackageActionResponse> {
        debug!("[vfox:{}] package_uninstall", self.name);
        self.eval_async(chunk! {
            require "hooks/package_uninstall"
            return PLUGIN:PackageUninstall($ctx)
        })
        .await
    }

    pub async fn package_outdated(
        &self,
        ctx: PackageOutdatedContext,
    ) -> Result<PackageOutdatedResponse> {
        debug!("[vfox:{}] package_outdated", self.name);
        self.eval_async(chunk! {
            require "hooks/package_outdated"
            return PLUGIN:PackageOutdated($ctx)
        })
        .await
    }
}

fn packages_into_lua(packages: Vec<PackageRequest>, lua: &Lua) -> mlua::Result<Value> {
    let list = lua.create_table()?;
    for (index, package) in packages.into_iter().enumerate() {
        let item = lua.create_table()?;
        item.set("name", package.name)?;
        item.set("version", package.version)?;
        list.set(index + 1, item)?;
    }
    Ok(Value::Table(list))
}

impl IntoLua for PackageInstalledContext {
    fn into_lua(self, lua: &Lua) -> mlua::Result<Value> {
        let table = lua.create_table()?;
        table.set("packages", packages_into_lua(self.packages, lua)?)?;
        Ok(Value::Table(table))
    }
}

impl IntoLua for PackageActionContext {
    fn into_lua(self, lua: &Lua) -> mlua::Result<Value> {
        let table = lua.create_table()?;
        table.set("packages", packages_into_lua(self.packages, lua)?)?;
        table.set("dry_run", self.dry_run)?;
        table.set("update", self.update)?;
        Ok(Value::Table(table))
    }
}

impl IntoLua for PackageUninstallContext {
    fn into_lua(self, lua: &Lua) -> mlua::Result<Value> {
        let table = lua.create_table()?;
        table.set("packages", packages_into_lua(self.packages, lua)?)?;
        Ok(Value::Table(table))
    }
}

impl IntoLua for PackageOutdatedContext {
    fn into_lua(self, lua: &Lua) -> mlua::Result<Value> {
        let table = lua.create_table()?;
        table.set("packages", packages_into_lua(self.packages, lua)?)?;
        Ok(Value::Table(table))
    }
}

impl FromLua for PackageOutdatedResponse {
    fn from_lua(value: Value, _: &Lua) -> mlua::Result<Self> {
        let Value::Table(table) = value else {
            return Err(LuaError::FromLuaConversionError {
                from: value.type_name(),
                to: "PackageOutdatedResponse".to_string(),
                message: Some("Expected table".to_string()),
            });
        };
        let list = table.get::<mlua::Table>("packages")?;
        let entries = list.pairs::<Value, Value>().count();
        let packages = list
            .sequence_values::<mlua::Table>()
            .map(|item| {
                let item = item?;
                // Lua would turn the number 2.0 into the string "2".
                let available_version = match item.get("available_version")? {
                    Value::Nil => None,
                    Value::String(version) => Some(version.to_str()?.to_string()),
                    other => {
                        return Err(LuaError::runtime(format!(
                            "PackageOutdated must return available_version as a string, not a {}",
                            other.type_name()
                        )));
                    }
                };
                Ok(AvailablePackage {
                    name: item.get("name")?,
                    available_version,
                })
            })
            .collect::<mlua::Result<Vec<_>>>()?;
        // One entry without the list around it would otherwise pass for no answer.
        if packages.len() != entries {
            return Err(LuaError::runtime(
                "PackageOutdated must return packages as a list of tables",
            ));
        }
        Ok(Self { packages })
    }
}

impl FromLua for PackageInstalledResponse {
    fn from_lua(value: Value, _: &Lua) -> mlua::Result<Self> {
        let Value::Table(table) = value else {
            return Err(LuaError::FromLuaConversionError {
                from: value.type_name(),
                to: "PackageInstalledResponse".to_string(),
                message: Some("Expected table".to_string()),
            });
        };
        let packages = table
            .get::<mlua::Table>("packages")?
            .sequence_values::<mlua::Table>()
            .map(|item| {
                let item = item?;
                Ok(InstalledPackage {
                    name: item.get("name")?,
                    state: item.get("state")?,
                    version: item.get("version")?,
                })
            })
            .collect::<mlua::Result<Vec<_>>>()?;
        Ok(Self { packages })
    }
}

impl FromLua for PackageActionResponse {
    fn from_lua(value: Value, _: &Lua) -> mlua::Result<Self> {
        match value {
            Value::Table(_) | Value::Nil => Ok(Self),
            _ => Err(LuaError::FromLuaConversionError {
                from: value.type_name(),
                to: "PackageActionResponse".to_string(),
                message: Some("Expected table or nil".to_string()),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_context_serializes_versions_as_opaque_strings() {
        let lua = Lua::new();
        let value = PackageActionContext {
            packages: vec![PackageRequest {
                name: "extension".into(),
                version: Some("nightly-2026.07".into()),
            }],
            dry_run: true,
            update: false,
        }
        .into_lua(&lua)
        .unwrap();
        let table = value.as_table().unwrap();
        let packages = table.get::<mlua::Table>("packages").unwrap();
        let package = packages.get::<mlua::Table>(1).unwrap();
        assert_eq!(package.get::<String>("version").unwrap(), "nightly-2026.07");
        assert!(table.get::<bool>("dry_run").unwrap());
    }

    #[test]
    fn package_uninstall_context_serializes_packages_without_action_flags() {
        let lua = Lua::new();
        let value = PackageUninstallContext {
            packages: vec![PackageRequest {
                name: "extension".into(),
                version: Some("nightly-2026.07".into()),
            }],
        }
        .into_lua(&lua)
        .unwrap();
        let table = value.as_table().unwrap();
        let packages = table.get::<mlua::Table>("packages").unwrap();
        let package = packages.get::<mlua::Table>(1).unwrap();
        assert_eq!(package.get::<String>("name").unwrap(), "extension");
        assert_eq!(package.get::<String>("version").unwrap(), "nightly-2026.07");
        assert!(!table.contains_key("dry_run").unwrap());
        assert!(!table.contains_key("update").unwrap());
    }

    #[tokio::test]
    async fn package_uninstall_dispatches_to_hook() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("hooks")).unwrap();
        std::fs::write(
            tmp.path().join("metadata.lua"),
            r#"PLUGIN = {
                name = "fake",
                version = "0.1.0",
                homepage = "",
                license = "MIT",
                description = "fake",
                minRuntimeVersion = "0.3.0",
                notes = {},
                legacyFilenames = {},
            }"#,
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("hooks/package_uninstall.lua"),
            r#"function PLUGIN:PackageUninstall(ctx)
                assert(#ctx.packages == 1)
                assert(ctx.packages[1].name == "extension")
                assert(ctx.packages[1].version == "release:edge")
                assert(ctx.dry_run == nil)
                return {}
            end"#,
        )
        .unwrap();
        let plugin = Plugin::from_dir(tmp.path()).unwrap();
        plugin
            .package_uninstall(PackageUninstallContext {
                packages: vec![PackageRequest {
                    name: "extension".into(),
                    version: Some("release:edge".into()),
                }],
            })
            .await
            .unwrap();
    }

    #[test]
    fn outdated_response_keeps_versions_as_strings_and_may_leave_one_out() {
        let lua = Lua::new();
        let parse = |code: &str| {
            let value: Value = lua.load(code).eval().unwrap();
            PackageOutdatedResponse::from_lua(value, &lua)
        };
        let response = parse(
            r#"return { packages = {{ name = "diff", available_version = "release:edge" }, { name = "s3" }}}"#,
        )
        .unwrap();
        assert_eq!(
            response.packages[0].available_version.as_deref(),
            Some("release:edge")
        );
        assert_eq!(response.packages[1].available_version, None);
        assert!(parse("return {}").is_err());
        assert!(
            parse("return { packages = {} }")
                .unwrap()
                .packages
                .is_empty()
        );
        let entry = r#"return { packages = { name = "diff", available_version = "2" } }"#;
        assert!(parse(entry).is_err());
        let number = r#"return { packages = {{ name = "diff", available_version = 2.0 }} }"#;
        assert!(parse(number).is_err());
        assert!(parse("return nil").is_err());
    }

    #[test]
    fn installed_response_deserializes() {
        let lua = Lua::new();
        let value: Value = lua
            .load(r#"return { packages = {{ name = "diff", state = "installed", version = "1.3.4" }, { name = "s3", state = "missing" }}}"#)
            .eval()
            .unwrap();
        let response = PackageInstalledResponse::from_lua(value, &lua).unwrap();
        assert_eq!(response.packages[0].version.as_deref(), Some("1.3.4"));
        assert_eq!(response.packages[1].state, "missing");
    }
}
