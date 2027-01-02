//! Service plugins: the service manager behind `[bootstrap.services."plugin:service"]`.
//! `mise_system::plugin_services` decides what to do; this runs the hooks.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::future::Future;
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use jdx_err::{Result, WrapErr, bail, err};
use tokio::runtime::Handle;
use vfox::{
    ServiceActionContext, ServiceReportState, ServiceStatusContext, ServiceStatusResponse, Vfox,
};

use super::bootstrap_plugin::{BootstrapPlugin, Needs};
use crate::config::Settings;
use crate::plugins::PluginType;
use crate::plugins::system_plugins;
use crate::system::plugin_services::{LoadedPlugin, ReportedState, ServicePlugin, Unavailable};

const STATUS_TIMEOUT: Duration = Duration::from_secs(30);
const ACTION_TIMEOUT: Duration = Duration::from_secs(120);
/// How long after its time limit a hook is still waited for, so that the error of a command that
/// was stopped then can arrive.
const GRACE: Duration = Duration::from_secs(2);
/// As much as the main thread has: a hook can run mise's own async code.
const STACK_SIZE: usize = 8 * 1024 * 1024;

/// A service plugin that can run on this machine.
#[derive(Debug)]
struct ServicePluginHooks {
    name: String,
    plugin: BootstrapPlugin,
    runtime: Handle,
}

pub(crate) async fn load_all(names: Vec<String>) -> Vec<LoadedPlugin> {
    let mut loaded = vec![];
    for name in names {
        loaded.push(load(name).await);
    }
    loaded
}

async fn load(name: String) -> LoadedPlugin {
    // an apply has refused already; a status or a plan shows the entry without running a hook
    if let Err(err) =
        Settings::get().ensure_experimental(mise_config::experimental::SERVICE_PLUGINS.what)
    {
        return Err(Unavailable {
            reason: format!("{err:#}"),
            other_platform: false,
        });
    }
    let plugin = BootstrapPlugin::load(&name, PluginType::Service, "service", |manifest| {
        let config = &manifest.service_manager;
        Needs {
            requires: &config.requires,
            os: config.os.as_deref(),
        }
    })
    .await
    .map_err(|err| {
        let mut reason = err.reason;
        // the entry may have meant a unit before its name meant a plugin
        if !system_plugins::resolve(&name, &mise_util::dirs::PLUGINS).exists() {
            reason.push_str("; for a service of this machine, set `scope = \"system\"`");
        }
        Unavailable {
            reason,
            other_platform: err.other_platform,
        }
    })?;
    Ok(Arc::new(ServicePluginHooks {
        name,
        plugin,
        runtime: Handle::current(),
    }))
}

impl ServicePluginHooks {
    /// Run `hook` in a thread of its own. Lua blocks the thread it runs in, so a hook that hangs
    /// outside of a command, which its time limit stops, can only be left behind.
    fn run<T, F>(
        &self,
        hook: &'static str,
        timeout: Duration,
        call: impl FnOnce(Vfox, String) -> F + Send + 'static,
    ) -> Result<T>
    where
        T: Send + 'static,
        F: Future<Output = vfox::VfoxResult<T>>,
    {
        let plugin = self.plugin.clone();
        let runtime = self.runtime.clone();
        let (done, result) = mpsc::channel();
        std::thread::Builder::new()
            .name(format!("{}:{hook}", self.name))
            .stack_size(STACK_SIZE)
            .spawn(move || {
                let mut vfox = plugin.vfox();
                vfox.cmd_time_limit = Some(timeout);
                let name = plugin.plugin.name.clone();
                let result = runtime.block_on(async {
                    tokio::time::timeout(timeout, Box::pin(call(vfox, name))).await
                });
                // nobody listens anymore once this took too long
                let _ = done.send(result);
            })
            .wrap_err("failed to start a thread for a plugin hook")?;
        let timed_out = || {
            err!(
                "{hook} of plugin {} did not finish within {timeout:?}",
                self.name
            )
        };
        match result.recv_timeout(timeout.saturating_add(GRACE)) {
            Ok(Ok(result)) => {
                result.wrap_err_with(|| format!("{hook} of plugin {} failed", self.name))
            }
            Ok(Err(_)) | Err(RecvTimeoutError::Timeout) => Err(timed_out()),
            Err(RecvTimeoutError::Disconnected) => {
                bail!("{hook} of plugin {} crashed", self.name)
            }
        }
    }

    fn action_timeout(&self) -> Duration {
        let config = &self.plugin.manifest.service_manager;
        config.action_timeout.unwrap_or(ACTION_TIMEOUT)
    }
}

impl ServicePlugin for ServicePluginHooks {
    fn status(&self, services: &[String]) -> Result<HashMap<String, ReportedState>> {
        let config = &self.plugin.manifest.service_manager;
        let ctx = ServiceStatusContext {
            services: services.to_vec(),
        };
        let response = self.run(
            "ServiceStatus",
            config.status_timeout.unwrap_or(STATUS_TIMEOUT),
            |vfox, name| async move { vfox.service_status(&name, ctx).await },
        )?;
        Ok(reported(response))
    }

    fn start(&self, service: &str) -> Result<()> {
        let ctx = ServiceActionContext {
            service: service.to_string(),
        };
        self.run(
            "ServiceStart",
            self.action_timeout(),
            |vfox, name| async move { vfox.service_start(&name, ctx).await },
        )
    }

    fn stop(&self, service: &str) -> Result<()> {
        let ctx = ServiceActionContext {
            service: service.to_string(),
        };
        self.run(
            "ServiceStop",
            self.action_timeout(),
            |vfox, name| async move { vfox.service_stop(&name, ctx).await },
        )
    }
}

fn reported(response: ServiceStatusResponse) -> HashMap<String, ReportedState> {
    let mut states = HashMap::new();
    for report in response.services {
        // it is shown in a table and in one-line messages
        let reason = report
            .reason
            .map(|reason| {
                let words = reason.split(|c: char| c.is_whitespace() || c.is_control());
                let words = words.filter(|word| !word.is_empty()).collect::<Vec<_>>();
                words.join(" ")
            })
            .filter(|reason| !reason.is_empty());
        let state = match report.state {
            ServiceReportState::Running if report.needs_restart => {
                ReportedState::NeedsRestart(reason)
            }
            ServiceReportState::Running => ReportedState::Running,
            ServiceReportState::Stopped => ReportedState::Stopped,
            ServiceReportState::Unknown => ReportedState::Unknown(
                reason.unwrap_or_else(|| "the plugin cannot tell".to_string()),
            ),
        };
        match states.entry(report.name) {
            Entry::Vacant(entry) => {
                entry.insert(state);
            }
            Entry::Occupied(mut entry) if *entry.get() != state => {
                entry.insert(ReportedState::Unknown(
                    "the plugin reported two different states".to_string(),
                ));
            }
            Entry::Occupied(_) => {}
        }
    }
    states
}

#[cfg(test)]
mod tests {
    use super::*;
    use vfox::ServiceReport;

    #[test]
    fn reports_become_states() {
        let report = |name: &str, state, reason: Option<&str>, needs_restart| ServiceReport {
            name: name.to_string(),
            state,
            reason: reason.map(str::to_string),
            needs_restart,
        };
        use ServiceReportState::*;
        let states = reported(ServiceStatusResponse {
            services: vec![
                report("a", Running, None, false),
                report("b", Running, Some("v2\n is \u{1b}installed"), true),
                report("c", Stopped, None, false),
                report("d", Unknown, None, false),
                report("twice", Running, None, false),
                report("twice", Stopped, None, false),
            ],
        });
        assert_eq!(states["a"], ReportedState::Running);
        assert_eq!(
            states["b"],
            ReportedState::NeedsRestart(Some("v2 is installed".into()))
        );
        assert_eq!(states["c"], ReportedState::Stopped);
        for name in ["d", "twice"] {
            assert!(matches!(states[name], ReportedState::Unknown(_)), "{name}");
        }
    }
}
