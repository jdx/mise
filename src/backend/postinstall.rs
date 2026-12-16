//! State shared by the `postinstall` hooks of tool installs.

use std::path::Path;
use std::sync::{
    Arc, LazyLock,
    atomic::{AtomicU64, Ordering},
};
use tokio::sync::Mutex as TokioMutex;

use crate::config::Config;
use crate::env;
use crate::toolset::{ToolVersion, install_state};
use eyre::Result;
use indexmap::IndexMap;

/// Whether this mise was started by a postinstall hook, which is told the
/// installation it belongs to. Read once: mise sets the variable on the hook's
/// process, never on its own, and the installed check asks several times per
/// tool.
pub(super) static IN_POSTINSTALL_HOOK: LazyLock<bool> =
    LazyLock::new(|| std::env::var_os("MISE_TOOL_INSTALL_PATH").is_some());

/// A postinstall hook may invoke mise for the exact installation it is
/// finishing. That process is entitled to use the path supplied by its parent,
/// even though the generic incomplete marker remains in place until the hook
/// succeeds. Other processes never receive this environment, so they keep
/// treating the install as incomplete. The hook's token must also still be the
/// current one: a process the hook left running inherits the environment, but
/// once that hook ends (or another install retries the version), the half-done
/// version is not its to use.
pub(crate) fn is_active_postinstall_install(tv: &ToolVersion, install_path: &Path) -> bool {
    std::env::var_os("MISE_TOOL_INSTALL_PATH")
        .as_deref()
        .is_some_and(|path| Path::new(path) == install_path)
        && std::env::var("MISE_TOOL_NAME").ok().as_deref() == Some(tv.ba().short.as_str())
        && std::env::var(env::MISE_TOOL_VERSION_ENV_VAR)
            .ok()
            .as_deref()
            == Some(tv.version.as_str())
        && std::env::var(POSTINSTALL_TOKEN_ENV).is_ok_and(|token| {
            install_state::PostinstallToken::matches(tv.ba(), &tv.state_key(), &token)
        })
}

/// The token a tool-level postinstall hook receives; see
/// [`install_state::PostinstallToken`].
pub(super) const POSTINSTALL_TOKEN_ENV: &str = "MISE_TOOL_INSTALL_TOKEN";

/// The config `[env]` a tool's `postinstall` hook runs with.
///
/// A hook has to see an env input that a hook before it changed, which rules out
/// the process-wide memo behind [`Config::env`]. Resolving unconditionally for
/// every hook goes too far the other way: it re-runs each executable directive —
/// an `_.source` script, an `exec()` value — once per hook, and with parallel
/// installs runs them against each other at the same time.
///
/// So one resolution is shared by every hook that starts without a hook having
/// completed in between, and two never resolve at once. A completed hook is the
/// only thing during an install that can change an env input, so this is as few
/// resolutions as freshness allows.
struct SharedHookEnv {
    /// What [`POSTINSTALL_ENV_GENERATION`] read when this was resolved. A hook
    /// completing since then makes it stale.
    generation: u64,
    env: IndexMap<String, String>,
}

static POSTINSTALL_ENV: LazyLock<TokioMutex<Option<SharedHookEnv>>> =
    LazyLock::new(Default::default);
static POSTINSTALL_ENV_GENERATION: AtomicU64 = AtomicU64::new(0);

pub(super) async fn postinstall_config_env(
    config: &Arc<Config>,
) -> Result<IndexMap<String, String>> {
    let mut shared = POSTINSTALL_ENV.lock().await;
    let generation = POSTINSTALL_ENV_GENERATION.load(Ordering::SeqCst);
    if let Some(shared) = shared.as_ref()
        && shared.generation == generation
    {
        return Ok(shared.env.clone());
    }
    let env = config.env_uncached().await?;
    *shared = Some(SharedHookEnv {
        generation,
        env: env.clone(),
    });
    Ok(env)
}

/// Drop the shared resolution. Called after every hook, which may have changed a
/// file or command output an `[env]` value reads, and on [`reset`], where the
/// config it was resolved from is gone.
pub(super) fn invalidate_postinstall_env() {
    POSTINSTALL_ENV_GENERATION.fetch_add(1, Ordering::SeqCst);
}
