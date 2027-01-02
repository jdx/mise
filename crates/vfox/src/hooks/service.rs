//! Hooks of a service plugin, the service manager behind `[bootstrap.services."<plugin>:<name>"]`.
//! mise compares the state the plugin reports with the declared one and calls one start or stop
//! at a time; a restart is a stop and a start.

use mlua::{FromLua, IntoLua, Lua, Value, prelude::LuaError};

use crate::{Plugin, error::Result};

/// The services mise wants the state of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceStatusContext {
    pub services: Vec<String>,
}

/// The service to start or stop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceActionContext {
    pub service: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceStatusResponse {
    pub services: Vec<ServiceReport>,
}

/// What a plugin says about one service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceReport {
    pub name: String,
    pub state: ServiceReportState,
    /// Why the state is unknown, or why the service needs a restart.
    pub reason: Option<String>,
    /// The service runs, but not as it is installed now.
    pub needs_restart: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceReportState {
    Running,
    Stopped,
    Unknown,
}

impl Plugin {
    pub async fn service_status(&self, ctx: ServiceStatusContext) -> Result<ServiceStatusResponse> {
        debug!("[vfox:{}] service_status", self.name);
        self.eval_async(chunk! {
            require "hooks/service_status"
            return PLUGIN:ServiceStatus($ctx)
        })
        .await
    }

    pub async fn service_start(&self, ctx: ServiceActionContext) -> Result<()> {
        debug!("[vfox:{}] service_start", self.name);
        self.eval_async::<Value>(chunk! {
            require "hooks/service_start"
            return PLUGIN:ServiceStart($ctx)
        })
        .await?;
        Ok(())
    }

    pub async fn service_stop(&self, ctx: ServiceActionContext) -> Result<()> {
        debug!("[vfox:{}] service_stop", self.name);
        self.eval_async::<Value>(chunk! {
            require "hooks/service_stop"
            return PLUGIN:ServiceStop($ctx)
        })
        .await?;
        Ok(())
    }
}

/// A service is a table with a `name`, so that later versions can say more about it.
fn service_table(lua: &Lua, name: String) -> mlua::Result<mlua::Table> {
    let table = lua.create_table()?;
    table.set("name", name)?;
    Ok(table)
}

impl IntoLua for ServiceStatusContext {
    fn into_lua(self, lua: &Lua) -> mlua::Result<Value> {
        let services = lua.create_table()?;
        for name in self.services {
            services.push(service_table(lua, name)?)?;
        }
        let table = lua.create_table()?;
        table.set("services", services)?;
        Ok(Value::Table(table))
    }
}

impl IntoLua for ServiceActionContext {
    fn into_lua(self, lua: &Lua) -> mlua::Result<Value> {
        let table = lua.create_table()?;
        table.set("service", service_table(lua, self.service)?)?;
        Ok(Value::Table(table))
    }
}

fn invalid(from: &Value, to: &str, message: String) -> LuaError {
    LuaError::FromLuaConversionError {
        from: from.type_name(),
        to: to.to_string(),
        message: Some(message),
    }
}

impl FromLua for ServiceStatusResponse {
    fn from_lua(value: Value, _: &Lua) -> mlua::Result<Self> {
        let services = match &value {
            Value::Table(table) => table.get::<Option<mlua::Table>>("services")?,
            _ => None,
        };
        let Some(services) = services else {
            return Err(invalid(
                &value,
                "ServiceStatusResponse",
                "Expected a table with a list of services".to_string(),
            ));
        };
        Ok(Self {
            services: services
                .sequence_values::<ServiceReport>()
                .collect::<mlua::Result<_>>()?,
        })
    }
}

impl FromLua for ServiceReport {
    fn from_lua(value: Value, _: &Lua) -> mlua::Result<Self> {
        let Value::Table(table) = &value else {
            return Err(invalid(
                &value,
                "ServiceReport",
                "Expected table".to_string(),
            ));
        };
        let name: String = table.get("name")?;
        let state = match table.get::<Option<String>>("state")?.as_deref() {
            Some("running") => ServiceReportState::Running,
            Some("stopped") => ServiceReportState::Stopped,
            Some("unknown") => ServiceReportState::Unknown,
            other => {
                return Err(invalid(
                    &value,
                    "ServiceReport",
                    format!(
                        "state of service '{name}' is {}; expected \"running\", \"stopped\" or \
                         \"unknown\"",
                        other.map_or("missing".to_string(), |state| format!("{state:?}"))
                    ),
                ));
            }
        };
        // Not Lua's truthiness: `needs_restart = "false"` must not restart anything.
        let needs_restart = match table.get::<Value>("needs_restart")? {
            Value::Nil => false,
            Value::Boolean(needs_restart) => needs_restart,
            other => {
                return Err(invalid(
                    &other,
                    "boolean",
                    format!("needs_restart of service '{name}' must be true or false"),
                ));
            }
        };
        Ok(Self {
            state,
            reason: table.get("reason")?,
            needs_restart,
            name,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plugin(status: &str, start: &str, stop: &str) -> (tempfile::TempDir, Plugin) {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("hooks")).unwrap();
        std::fs::write(
            tmp.path().join("metadata.lua"),
            r#"PLUGIN = { name = "fake", version = "0.1.0" }"#,
        )
        .unwrap();
        for (hook, body) in [("status", status), ("start", start), ("stop", stop)] {
            let file = tmp.path().join(format!("hooks/service_{hook}.lua"));
            std::fs::write(file, body).unwrap();
        }
        let plugin = Plugin::from_dir(tmp.path()).unwrap();
        (tmp, plugin)
    }

    async fn status(body: &str) -> Result<ServiceStatusResponse> {
        let hook = format!("function PLUGIN:ServiceStatus(ctx) {body} end");
        let (_tmp, plugin) = plugin(&hook, "", "");
        plugin
            .service_status(ServiceStatusContext {
                services: vec!["web".into(), "db".into()],
            })
            .await
    }

    #[tokio::test]
    async fn status_reports_each_service() {
        let response = status(
            r#"assert(#ctx.services == 2)
            return { services = {
                { name = ctx.services[1].name, state = "running", needs_restart = true, reason = "old" },
                { name = ctx.services[2].name, state = "unknown", reason = "off" },
            } }"#,
        )
        .await
        .unwrap();
        assert_eq!(
            response.services,
            [
                ServiceReport {
                    name: "web".into(),
                    state: ServiceReportState::Running,
                    reason: Some("old".into()),
                    needs_restart: true,
                },
                ServiceReport {
                    name: "db".into(),
                    state: ServiceReportState::Unknown,
                    reason: Some("off".into()),
                    needs_restart: false,
                },
            ]
        );
    }

    #[tokio::test]
    async fn status_refuses_what_it_cannot_read() {
        for (body, expected) in [
            ("return nil", "list of services"),
            ("return {}", "list of services"),
            (
                r#"return { services = { { name = "web" } } }"#,
                "state of service 'web' is missing",
            ),
            (
                r#"return { services = { { name = "web", state = "dead" } } }"#,
                "state of service 'web' is \"dead\"",
            ),
            (
                r#"return { services = { { name = "web", state = "running", needs_restart = "no" } } }"#,
                "needs_restart of service 'web' must be true or false",
            ),
        ] {
            let err = status(body).await.unwrap_err().to_string();
            assert!(err.contains(expected), "{body}: {err}");
        }
    }

    #[tokio::test]
    async fn start_and_stop_get_one_service() {
        let (_tmp, plugin) = plugin(
            "",
            r#"function PLUGIN:ServiceStart(ctx) assert(ctx.service.name == "web") end"#,
            r#"function PLUGIN:ServiceStop(ctx) error("cannot stop " .. ctx.service.name, 0) end"#,
        );
        let ctx = ServiceActionContext {
            service: "web".into(),
        };
        plugin.service_start(ctx.clone()).await.unwrap();
        let err = plugin.service_stop(ctx).await.unwrap_err().to_string();
        assert!(err.contains("cannot stop web"), "{err}");
    }
}
