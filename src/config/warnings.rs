use crate::file::display_path;
use crate::{dirs, env, file, version};
use indexmap::IndexSet;
use itertools::Itertools;
use std::path::PathBuf;

use super::discovery::{
    all_dirs, conf_d_file_environment, config_glob, config_path_is_ignored, glob, is_conf_d_file,
    is_conf_d_folder_file,
};
use super::filenames::env_config_patterns;
use super::global_config::conf_d_environment_files;
use super::{Config, config_file};

/// Whether to emit the phase-2 auto_env rollout warning. Pure for unit testing.
/// Warns only when the user hasn't decided (setting unset), auto envs aren't
/// already active, and the mise version is in the warning window that precedes
/// the 2027.6.0 default flip.
fn should_warn_auto_env(
    version: &versions::Versioning,
    setting: Option<bool>,
    auto_envs_active: bool,
) -> bool {
    setting.is_none()
        && !auto_envs_active
        && *version >= versions::Versioning::new("2026.12.0").unwrap()
        && !env::auto_env_default_for_version(version)
}

/// Whether this process is `mise hook-env`, which runs before every prompt.
/// Matches the subcommand anywhere before `--` rather than guessing its positional
/// slot (flags with separate values like `--cd /path` would shift it); callers use
/// this to skip advisory warnings, so erring toward skipping is the safe direction.
fn running_hook_env() -> bool {
    env::ARGS
        .read()
        .unwrap()
        .iter()
        .skip(1)
        .take_while(|a| *a != "--")
        .any(|a| a == "hook-env")
}

/// `~/.tool-versions`, which `MISE_USE_TOML=0` adds to the global config files.
pub(super) fn home_tool_versions_path() -> PathBuf {
    dirs::HOME.join(env::MISE_DEFAULT_TOOL_VERSIONS_FILENAME.as_str())
}

/// Whether `MISE_USE_TOML=0` put `~/.tool-versions` among the global config files.
/// `MISE_GLOBAL_CONFIG_FILE` names the only global config, so the variable does
/// nothing to the global files when that is set.
pub(super) fn use_toml_adds_home_tool_versions() -> bool {
    !*env::MISE_USE_TOML && env::MISE_GLOBAL_CONFIG_FILE.is_none()
}

/// Deprecation warning for `MISE_USE_TOML=0`. Call it only where the variable
/// changed what mise did, so that setting it without effect stays quiet. Shims and
/// `hook-env` never print it: they run on every command and every prompt.
pub fn warn_use_toml_disabled() {
    if *env::IS_RUNNING_AS_SHIM || running_hook_env() {
        return;
    }
    deprecated_at!(
        "2026.11.0",
        "2027.11.0",
        "env.MISE_USE_TOML",
        "MISE_USE_TOML=0 is deprecated. mise still reads .tool-versions files. To write one, use `mise use --path .tool-versions`; to keep ~/.tool-versions as the global config, set MISE_GLOBAL_CONFIG_FILE=~/.tool-versions."
    );
}

/// Warns when `MISE_USE_TOML=0` made `~/.tool-versions` a global config file,
/// which applies it outside the home directory and ranks it above the global
/// config directory. Only a file mise loaded counts: `--no-config` and an ignored
/// path leave the variable without effect.
pub(super) fn warn_if_use_toml_loads_home_tool_versions(config: &Config) {
    if !use_toml_adds_home_tool_versions() {
        return;
    }
    // Discovery from the working directory can list the file under another
    // spelling of the home directory, such as the target of a symlinked $HOME.
    let home = home_tool_versions_path();
    let target = file::desymlink_path_cached(&home);
    if config
        .config_files
        .keys()
        .any(|path| *path == home || file::desymlink_path_cached(path) == target)
    {
        warn_use_toml_disabled();
    }
}

/// Phase-2 rollout warning for auto_env: starting with 2026.12.0, tell users about
/// platform-specific config files (e.g. mise.windows.toml) that mise will begin
/// loading automatically when auto_env defaults to true in 2027.6.0.
pub(super) fn warn_if_auto_env_files_exist() {
    // dead code once the default flips on: the files load, so there is nothing to warn about
    debug_assert!(
        !env::auto_env_default_for_version(&version::V),
        "auto_env is now default-on; remove warn_if_auto_env_files_exist() and should_warn_auto_env()"
    );
    if !should_warn_auto_env(
        &version::V,
        env::auto_env_setting(),
        !env::AUTO_ENV_NAMES.is_empty(),
    ) || *env::IS_RUNNING_AS_SHIM
    {
        return;
    }
    // Skip hook-env to keep the every-prompt path free of extra filesystem checks.
    if running_hook_env() {
        return;
    }
    let found = detect_auto_env_candidate_files();
    if !found.is_empty() {
        warn_once!(
            "Found platform-specific config file(s) that mise will load automatically starting in 2027.6.0: {}. \
            Set MISE_AUTO_ENV=true (or `auto_env = true` in .miserc.toml) to enable this now, \
            or `auto_env = false` to keep the current behavior and silence this warning. \
            See https://mise.jdx.dev/configuration/environments.html#platform-environments",
            found.iter().map(display_path).join(", ")
        );
    }
}

/// Config files that exist on disk and would be loaded if auto_env were enabled,
/// but are not loaded today because their platform env is not in MISE_ENV.
fn detect_auto_env_candidate_files() -> Vec<PathBuf> {
    let candidate_envs = env::platform_env_names()
        .into_iter()
        .filter(|name| !env::MISE_ENV.contains(name))
        .collect_vec();
    // IndexSet: the all_dirs() walk and the global/system dir checks can find the
    // same file (e.g. ~/.config/mise/config.{env}.toml when cwd is under $HOME)
    let mut found = IndexSet::new();
    for dir in all_dirs().unwrap_or_default() {
        if config_file::is_ignored_via_setting(&dir) {
            continue;
        }
        for env_name in &candidate_envs {
            let patterns = [false, true]
                .into_iter()
                .flat_map(|local| env_config_patterns(env_name, local));
            for pattern in patterns {
                found.extend(
                    // config_glob applies loading's exclusions, such as hidden
                    // conf.d fragments and folders
                    config_glob(&dir, &pattern).into_iter().filter(|path| {
                        !is_conf_d_file(path)
                            || conf_d_file_environment(path)
                                .is_some_and(|(environment, _)| environment == env_name)
                    }),
                );
            }
        }
    }
    for dir in [*dirs::CONFIG, *dirs::SYSTEM_CONFIG] {
        for env_name in &candidate_envs {
            if env::global_env_conf_d() {
                found.extend(conf_d_environment_files(dir, env_name, false));
                found.extend(conf_d_environment_files(dir, env_name, true));
            }
            for local in ["", ".local"] {
                found.extend(
                    glob(
                        dir,
                        &format!(
                            "conf.d/*/mise.{}{local}.toml",
                            glob::Pattern::escape(env_name)
                        ),
                    )
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|p| is_conf_d_folder_file(p)),
                );
            }
            for filename in [
                format!("config.{env_name}.toml"),
                format!("mise.{env_name}.toml"),
                format!("config.{env_name}.local.toml"),
                format!("mise.{env_name}.local.toml"),
            ] {
                let p = dir.join(filename);
                if p.is_file() {
                    found.insert(p);
                }
            }
        }
    }
    // apply the same filters as load_config_paths so we don't warn about files
    // that wouldn't be loaded even with auto_env enabled
    found
        .into_iter()
        .filter(|p| !config_path_is_ignored(p, false))
        .collect()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn test_should_warn_auto_env() {
        let v = |s: &str| versions::Versioning::new(s).unwrap();
        // before the warning window: never warn
        assert!(!should_warn_auto_env(&v("2026.6.2"), None, false));
        // inside the warning window: warn only when the user hasn't decided
        assert!(should_warn_auto_env(&v("2026.12.0"), None, false));
        assert!(should_warn_auto_env(&v("2027.5.9"), None, false));
        assert!(!should_warn_auto_env(&v("2026.12.0"), Some(false), false));
        assert!(!should_warn_auto_env(&v("2026.12.0"), Some(true), true));
        // auto envs already active (e.g. opted in): nothing to warn about
        assert!(!should_warn_auto_env(&v("2026.12.0"), None, true));
        // default flipped on: warning is obsolete
        assert!(!should_warn_auto_env(&v("2027.6.0"), None, true));
        assert!(!should_warn_auto_env(&v("2027.6.0"), Some(false), false));
    }
}
