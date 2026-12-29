use crate::args::BackendArg;
use crate::config::config_file::config_trust_root;
use crate::errors::Untrusted;
use crate::file::display_path;
use crate::ui::style;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use super::config_file;

/// Whether `err` is the untrusted-config error for a config the user has just
/// declined to trust, so the declined config is now ignored.
pub(super) fn declined_trust_prompt(path: &Path, err: &jdx_err::Report) -> bool {
    matches!(
        err.downcast_ref::<crate::errors::Error>(),
        Some(crate::errors::Error::UntrustedConfig(..))
    ) && (config_file::is_ignored(&config_trust_root(path)) || config_file::is_ignored(path))
}

pub(super) static SKIP_UNTRUSTED_CONFIGS: AtomicBool = AtomicBool::new(false);

static SKIPPED_UNTRUSTED_CONFIGS: Mutex<Vec<(PathBuf, Untrusted)>> = Mutex::new(Vec::new());

/// Makes config loading skip untrusted config files instead of failing, so the
/// remaining (e.g. global) configs still apply. Used by `hook-env`, where entering
/// a directory is not an explicit request to run its config.
pub fn skip_untrusted_configs() {
    SKIP_UNTRUSTED_CONFIGS.store(true, Ordering::Relaxed);
}

static WARN_SKIPPED_UNTRUSTED_CONFIGS: AtomicBool = AtomicBool::new(false);

/// [`skip_untrusted_configs`] for a shim under `shims.untrusted_config = "skip"`. The tool runs
/// without the file, so `warn` says so as each one is skipped, ahead of any error that follows.
pub fn skip_untrusted_configs_for_shim(warn: bool) {
    WARN_SKIPPED_UNTRUSTED_CONFIGS.store(warn, Ordering::Relaxed);
    skip_untrusted_configs();
}

/// Records `path` as skipped when [`skip_untrusted_configs`] is active, and says whether it did.
pub(crate) fn skip_untrusted_path(path: &Path) -> bool {
    skip_untrusted_path_because(path, &Untrusted::NotTrusted)
}

/// [`skip_untrusted_path`] for a file refused for `why`, which the report of skipped files
/// keeps: a link that no trust can approve needs other advice than `mise trust`.
pub(super) fn skip_untrusted_path_because(path: &Path, why: &Untrusted) -> bool {
    if !SKIP_UNTRUSTED_CONFIGS.load(Ordering::Relaxed) {
        return false;
    }
    debug!("skipping untrusted file: {}", display_path(path));
    record_skipped_untrusted(path, why);
    true
}

/// Why `err` refused a config, when it is the untrusted-config error.
pub(super) fn untrusted_reason(err: &jdx_err::Report) -> Option<&Untrusted> {
    match err.downcast_ref::<crate::errors::Error>() {
        Some(crate::errors::Error::UntrustedConfig(_, why)) => Some(why),
        _ => None,
    }
}

pub(super) fn record_skipped_untrusted(path: &Path, why: &Untrusted) {
    let mut skipped = SKIPPED_UNTRUSTED_CONFIGS.lock().unwrap();
    if skipped.iter().any(|(p, _)| p == path) {
        return;
    }
    skipped.push((path.to_path_buf(), why.clone()));
    drop(skipped);
    if WARN_SKIPPED_UNTRUSTED_CONFIGS.load(Ordering::Relaxed) {
        warn!(
            "skipping {}: it {} {}",
            style::display_path_escaped(path),
            why.problem(),
            why.remedy(path)
        );
    }
}

/// Untrusted config files skipped so far when [`skip_untrusted_configs`] is active.
pub fn skipped_untrusted_configs() -> Vec<PathBuf> {
    SKIPPED_UNTRUSTED_CONFIGS
        .lock()
        .unwrap()
        .iter()
        .map(|(path, _)| path.clone())
        .collect()
}

/// [`skipped_untrusted_configs`] with the reason each one was refused.
pub fn skipped_untrusted_configs_with_reasons() -> Vec<(PathBuf, Untrusted)> {
    SKIPPED_UNTRUSTED_CONFIGS.lock().unwrap().clone()
}

/// Adds to the tools recorded for [`is_safe_mode_project_tool`], never replaces
/// them: a later load of global config alone (such as the global runtime's) must
/// not drop the project tools of the main one.
pub(crate) fn record_safe_mode_project_tools(tools: BTreeSet<String>) {
    SAFE_MODE_PROJECT_TOOLS.lock().unwrap().extend(tools);
}

/// Records, in safe mode, a tool requested somewhere [`load_aliases`] does not
/// look: a monorepo subproject's config, a tracked config or a task's `tools`.
/// `project` is false for global and system config. A project's request can
/// carry options of its own for a tool that global config declares too, so the
/// project's record wins in [`is_safe_mode_project_tool`].
pub(crate) fn record_safe_mode_tool(ba: &BackendArg, project: bool) {
    let names = BTreeSet::from([ba.short.clone(), ba.full_without_opts()]);
    if project {
        record_safe_mode_project_tools(names);
        return;
    }
    // As for what `load_aliases` records, global config vouches for the URL
    // the key names, not for one an older install saved for the name.
    record_safe_mode_global_tool_urls(
        crate::backend::url_logins::tool_key_login_url_without_credentials(&ba.full_without_opts())
            .into_iter()
            .collect(),
    );
    record_safe_mode_global_tools(names);
}

/// Adds to the tools recorded for [`is_safe_mode_global_tool`], as
/// [`record_safe_mode_project_tools`] does for project tools.
pub(crate) fn record_safe_mode_global_tools(tools: BTreeSet<String>) {
    SAFE_MODE_GLOBAL_TOOLS.lock().unwrap().extend(tools);
}

/// The tools that project config declares or aliases, recorded in safe mode by
/// [`load_aliases`] and [`record_safe_mode_tool`]; see
/// [`is_safe_mode_project_tool`].
static SAFE_MODE_PROJECT_TOOLS: std::sync::Mutex<BTreeSet<String>> =
    std::sync::Mutex::new(BTreeSet::new());

/// Whether, in safe mode, project config requests `ba`: declares or aliases it, or
/// requests it in a monorepo subproject, a tracked config, a task's `tools` or a tool
/// stub outside global config, whose options safe mode keeps as inert as a project's.
/// So does a project that declares the backend a global `[tool_alias]` resolves `ba`
/// to, whether or not that alias carries options: the project's entry supplies
/// options to the alias either way. Safe mode refuses to run what such a tool's
/// options would run. A tool named only on the command line or by
/// `MISE_<TOOL>_VERSION` is the user's own request, and so is not one; for
/// credentials, see [`safe_mode_withholds_credentials`].
pub(crate) fn is_safe_mode_project_tool(ba: &BackendArg) -> bool {
    safe_mode_tools_name(&SAFE_MODE_PROJECT_TOOLS, ba)
}

/// Whether, in safe mode, `ba` gets none of the user's credentials (netrc logins,
/// forge tokens, `env` in its templates) for the hosts its options name. Only a tool
/// that global or system config declares or aliases, and no project requests, keeps
/// them: every other tool's options may come from config nobody reviewed, including
/// one that nothing recorded yet.
pub(crate) fn safe_mode_withholds_credentials(ba: &BackendArg) -> bool {
    is_safe_mode_project_tool(ba) || !is_safe_mode_global_tool(ba)
}

fn safe_mode_tools_name(tools: &std::sync::Mutex<BTreeSet<String>>, ba: &BackendArg) -> bool {
    let tools = tools.lock().unwrap();
    tools.contains(&ba.short) || tools.contains(&ba.full_without_opts())
}

/// Records that `ba`, a tool that the current project aliases, takes the options of another
/// project's entry; see [`takes_other_project_options`].
pub fn record_other_project_options(ba: &BackendArg) {
    OTHER_PROJECT_OPTIONS
        .lock()
        .unwrap()
        .extend([ba.short.clone(), ba.full_without_opts()]);
}

static OTHER_PROJECT_OPTIONS: std::sync::Mutex<BTreeSet<String>> =
    std::sync::Mutex::new(BTreeSet::new());

/// Whether another project's entry supplies options to `ba` on top of an alias that only the
/// current project has, as with `mise use --path`. The credentials of that alias are not for
/// the URLs of the other project.
pub(crate) fn takes_other_project_options(ba: &BackendArg) -> bool {
    // every tool's options are resolved through here, and hardly any command records one
    !OTHER_PROJECT_OPTIONS.lock().unwrap().is_empty()
        && safe_mode_tools_name(&OTHER_PROJECT_OPTIONS, ba)
}

/// The tools that global or system config declares or maps to a backend,
/// recorded in safe mode by [`load_aliases`] and [`record_safe_mode_tool`]; see
/// [`is_safe_mode_global_tool`] and [`safe_mode_withholds_credentials`].
static SAFE_MODE_GLOBAL_TOOLS: std::sync::Mutex<BTreeSet<String>> =
    std::sync::Mutex::new(BTreeSet::new());

/// Whether, in safe mode, global or system config declares or aliases `ba`.
/// Work that runs outside a tool's request (`mise outdated --inactive`, say)
/// has only this to tell an operator's tool from one nobody asked for.
pub(crate) fn is_safe_mode_global_tool(ba: &BackendArg) -> bool {
    safe_mode_tools_name(&SAFE_MODE_GLOBAL_TOOLS, ba)
}

/// The URLs that tool keys and backend aliases of global or system config
/// fetch, recorded in safe mode by [`load_aliases`].
static SAFE_MODE_GLOBAL_TOOL_URLS: std::sync::Mutex<BTreeSet<String>> =
    std::sync::Mutex::new(BTreeSet::new());

/// Adds to the URLs recorded for [`is_safe_mode_global_tool_url`].
pub(crate) fn record_safe_mode_global_tool_urls(urls: BTreeSet<String>) {
    SAFE_MODE_GLOBAL_TOOL_URLS.lock().unwrap().extend(urls);
}

/// Whether, in safe mode, a tool key or backend alias of global or system
/// config fetches `url`.
pub(crate) fn is_safe_mode_global_tool_url(url: &str) -> bool {
    SAFE_MODE_GLOBAL_TOOL_URLS.lock().unwrap().contains(url)
}

#[cfg(test)]
mod safe_mode_project_tools_tests {
    use super::*;
    use crate::config::global_config_path;
    use crate::toolset::ToolSource;
    use std::sync::Arc;

    #[test]
    fn a_global_only_load_keeps_the_project_tools() {
        record_safe_mode_project_tools(BTreeSet::from(["http:project-only-tool".to_string()]));
        record_safe_mode_project_tools(BTreeSet::new());
        assert!(is_safe_mode_project_tool(&BackendArg::from(
            "http:project-only-tool"
        )));
    }

    #[test]
    fn only_a_tool_of_global_config_alone_is_not_a_project_tool() {
        record_safe_mode_tool(&BackendArg::from("http:global-only-tool"), false);
        record_safe_mode_tool(&BackendArg::from("http:redeclared-tool"), false);
        // as a monorepo subproject or a task does, which `load_aliases` never sees
        record_safe_mode_tool(&BackendArg::from("http:redeclared-tool"), true);
        assert!(!is_safe_mode_project_tool(&BackendArg::from(
            "http:global-only-tool"
        )));
        assert!(!safe_mode_withholds_credentials(&BackendArg::from(
            "http:global-only-tool"
        )));
        assert!(is_safe_mode_project_tool(&BackendArg::from(
            "http:redeclared-tool"
        )));
        assert!(safe_mode_withholds_credentials(&BackendArg::from(
            "http:redeclared-tool"
        )));
        // Nothing recorded it, so nothing says it is the operator's, but no project
        // asked for it either: one named on the command line is the user's request.
        let unrecorded = BackendArg::from("http:unrecorded-tool");
        assert!(!is_safe_mode_project_tool(&unrecorded));
        assert!(safe_mode_withholds_credentials(&unrecorded));
    }

    #[test]
    fn only_a_tool_global_config_declares_is_a_global_tool() {
        record_safe_mode_global_tools(BTreeSet::from(["http:global-declared-tool".to_string()]));
        assert!(is_safe_mode_global_tool(&BackendArg::from(
            "http:global-declared-tool"
        )));
        assert!(!is_safe_mode_global_tool(&BackendArg::from(
            "http:inactive-undeclared-tool"
        )));
    }

    #[test]
    fn a_global_request_for_a_project_tool_is_not_a_global_config_tool() {
        record_safe_mode_project_tools(BTreeSet::from(
            ["http:project-and-global-tool".to_string()],
        ));
        let request = |tool: &str| {
            crate::toolset::ToolRequest::new(
                Arc::new(BackendArg::from(tool)),
                "1.0.0",
                ToolSource::MiseToml(global_config_path()),
            )
            .unwrap()
        };
        assert!(!request("http:project-and-global-tool").is_global_config_tool());
        assert!(request("http:global-only-tool").is_global_config_tool());
    }
}
