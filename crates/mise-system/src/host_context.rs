//! `{{ bootstrap.host }}` in bootstrap templates: the machine a bootstrap runs on.
//!
//! `mise bootstrap remote` sends the selected inventory entry to the host as
//! JSON in [`ENV_VAR`], through the quoted `env NAME=VALUE` words of the remote
//! command, never through a shell string. The `mise bootstrap` that runs there
//! reads it back and adds the host's own hostname and login user. A local
//! bootstrap, which has no inventory entry, describes this machine instead.

use std::path::Path;
use std::sync::{LazyLock, RwLock};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::host::Config;

/// The environment variable that carries an inventory entry to its host.
pub const ENV_VAR: &str = "MISE_BOOTSTRAP_HOST";

/// What `mise bootstrap remote` sends about one inventory host.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct HostEntry {
    pub name: String,
    pub host: String,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub vars: IndexMap<String, serde_json::Value>,
}

/// `bootstrap.host` as templates see it.
#[derive(Clone, Debug, PartialEq, Serialize)]
struct TemplateHost {
    /// The inventory name, or this machine's hostname for a local bootstrap.
    name: String,
    /// The SSH host from the inventory, or this machine's hostname.
    host: String,
    /// The machine's own hostname.
    hostname: String,
    /// The inventory `user`, or the user mise runs as.
    user: String,
    /// Left out when no port is set, so templates test it with `is defined`.
    #[serde(skip_serializing_if = "Option::is_none")]
    port: Option<u16>,
    tags: Vec<String>,
    vars: IndexMap<String, serde_json::Value>,
    /// Whether `mise bootstrap remote` started this bootstrap.
    remote: bool,
}

impl TemplateHost {
    fn new(entry: Option<HostEntry>, hostname: String, user: String) -> Self {
        match entry {
            Some(entry) => Self {
                name: entry.name,
                host: entry.host,
                hostname,
                user: entry.user.unwrap_or(user),
                port: entry.port,
                tags: entry.tags,
                vars: entry.vars,
                remote: true,
            },
            None => Self {
                name: hostname.clone(),
                host: hostname.clone(),
                hostname,
                user,
                port: None,
                tags: vec![],
                vars: IndexMap::new(),
                remote: false,
            },
        }
    }
}

fn entry_from_env() -> Option<HostEntry> {
    let value = std::env::var(ENV_VAR)
        .ok()
        .filter(|value| !value.is_empty())?;
    match serde_json::from_str(&value) {
        Ok(entry) => Some(entry),
        Err(err) => {
            warn!("ignoring {ENV_VAR}, which is not a mise bootstrap host entry: {err}");
            None
        }
    }
}

static HOST: LazyLock<RwLock<TemplateHost>> = LazyLock::new(|| {
    RwLock::new(TemplateHost::new(
        entry_from_env(),
        machine_hostname(),
        current_user(),
    ))
});

#[cfg(not(windows))]
use crate::history::store::hostname as machine_hostname;

/// The name from the settings, which a new name is in before the computer restarts, so that
/// templates do not change back to the old one until then.
#[cfg(windows)]
fn machine_hostname() -> String {
    crate::windows_host::configured_hostname().unwrap_or_else(|_| crate::history::store::hostname())
}

/// Add `bootstrap.host` to a bootstrap template context.
pub(crate) fn insert(context: &mut tera::Context) {
    let host = HOST.read().unwrap_or_else(|err| err.into_inner());
    context.insert("bootstrap", &serde_json::json!({ "host": &*host }));
}

/// The context the content of a dotfile renders with, as the config at `config_path` declares it:
/// the bootstrap context, with `[env]` in `env`. An independently selected bootstrap root gets only
/// the environment mise started with: its own `[env]` is not resolved, and the one that is belongs
/// to another configuration.
pub(crate) fn dotfile_context(config: &Config, config_path: &Path) -> tera::Context {
    let mut context = config.bootstrap_tera_ctx(config_path).clone();
    if !config.is_in_selected_bootstrap_root(config_path) {
        context.insert("env", &config.env());
    }
    insert(&mut context);
    context
}

/// Whether `mise bootstrap remote` started this bootstrap, so `bootstrap.host.name` is an
/// inventory name rather than this machine's hostname.
pub(crate) fn is_remote() -> bool {
    HOST.read().unwrap_or_else(|err| err.into_inner()).remote
}

/// The machine's hostname as templates see it: `bootstrap.host.hostname`.
pub(crate) fn hostname() -> String {
    HOST.read()
        .unwrap_or_else(|err| err.into_inner())
        .hostname
        .clone()
}

/// Templates rendered after `[bootstrap.settings.host]` renames the machine see the new name.
pub(crate) fn hostname_changed(hostname: &str) {
    let mut host = HOST.write().unwrap_or_else(|err| err.into_inner());
    host.hostname = hostname.to_string();
    if !host.remote {
        host.name = hostname.to_string();
        host.host = hostname.to_string();
    }
}

/// Runs `f` with templates seeing `hostname`, as they will once `[bootstrap.settings.host]` has
/// renamed the machine, then puts the running name back. Checks that run before the rename use
/// it to render the templates the run renders after it.
pub fn with_hostname<T>(hostname: &str, f: impl FnOnce() -> T) -> T {
    let saved = HOST.read().unwrap_or_else(|err| err.into_inner()).clone();
    hostname_changed(hostname);
    let out = f();
    *HOST.write().unwrap_or_else(|err| err.into_inner()) = saved;
    out
}

fn current_user() -> String {
    #[cfg(unix)]
    if let Ok(Some(user)) = nix::unistd::User::from_uid(nix::unistd::getuid()) {
        return user.name;
    }
    ["USER", "USERNAME"]
        .into_iter()
        .find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry() -> HostEntry {
        HostEntry {
            name: "mini-1".into(),
            host: "mini-1.lan".into(),
            user: Some("admin".into()),
            port: Some(2222),
            tags: vec!["ci".into()],
            vars: IndexMap::from([("runners".into(), serde_json::json!(2))]),
        }
    }

    #[test]
    fn an_entry_round_trips_through_the_env_value() {
        let json = serde_json::to_string(&entry()).unwrap();
        assert_eq!(serde_json::from_str::<HostEntry>(&json).unwrap(), entry());
    }

    #[test]
    fn a_remote_host_keeps_the_inventory_values() {
        let host = TemplateHost::new(Some(entry()), "mini-1.local".into(), "jdx".into());
        assert_eq!(host.name, "mini-1");
        assert_eq!(host.host, "mini-1.lan");
        assert_eq!(host.hostname, "mini-1.local");
        assert_eq!(host.user, "admin");
        assert_eq!(host.vars["runners"], 2);
        assert!(host.remote);
    }

    #[test]
    fn a_remote_host_without_a_user_reports_the_login_user() {
        let entry = HostEntry {
            user: None,
            ..entry()
        };
        let host = TemplateHost::new(Some(entry), "mini-1.local".into(), "jdx".into());
        assert_eq!(host.user, "jdx");
    }

    #[test]
    fn a_local_bootstrap_describes_this_machine() {
        let host = TemplateHost::new(None, "laptop".into(), "jdx".into());
        assert_eq!(host.name, "laptop");
        assert_eq!(host.host, "laptop");
        assert_eq!(host.user, "jdx");
        assert!(host.vars.is_empty());
        assert!(!host.remote);
    }

    #[test]
    fn templates_read_the_host() {
        let mut context = tera::Context::new();
        context.insert(
            "bootstrap",
            &serde_json::json!({
                "host": TemplateHost::new(Some(entry()), "mini-1.local".into(), "jdx".into())
            }),
        );
        let mut tera = mise_util::tera::get_tera_v2(None);
        let rendered = mise_util::tera::render_str_v2(
            &mut tera,
            "AllowUsers {{ bootstrap.host.user }} {{ bootstrap.host.vars.runners }}",
            &context,
        )
        .unwrap();
        assert_eq!(rendered, "AllowUsers admin 2");
    }

    #[test]
    fn templates_can_test_for_values_a_local_bootstrap_lacks() {
        let mut context = tera::Context::new();
        context.insert(
            "bootstrap",
            &serde_json::json!({
                "host": TemplateHost::new(None, "laptop".into(), "jdx".into())
            }),
        );
        let mut tera = mise_util::tera::get_tera_v2(None);
        let rendered = mise_util::tera::render_str_v2(
            &mut tera,
            "{% if bootstrap.host.port is defined %}port{% endif %}\
             {% if bootstrap.host.vars.x is defined %}x{% endif %}\
             {{ bootstrap.host.vars.y | default(value=\"none\") }}",
            &context,
        )
        .unwrap();
        assert_eq!(rendered, "none");
    }
}
