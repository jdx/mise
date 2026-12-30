//! mise's core: config, toolsets, backends, tasks and everything else the
//! command line is built on. The `mise` binary (`src/main.rs` and `src/cli/`)
//! is the only intended consumer; this is not a stable public API.

#![allow(unknown_lints)]
#![deny(unreachable_pub)]
// rustc proves that a spawned future is `Send` by unfolding the type of every future it
// awaits, `Box::pin`ned ones included. mise's go deeper than the default limit of 128: an
// npm install takes about 190 steps, most of them inside aube and reqwest. Going past the
// limit is the lint `recursion_depth_exceeding_limit`, which is to become an error. The
// binary has its own attribute, since the limit is per crate.
#![recursion_limit = "256"]

use crate::config::SettingsExt;

#[cfg(test)]
#[macro_use]
mod test;

#[path = "../build/registry_url.rs"]
mod registry_url;

#[macro_use]
pub mod output;

#[macro_use]
pub mod hint;

#[macro_use]
pub mod timings;

pub mod otel;

#[macro_use]
pub mod cmd;
mod inline_command;

pub mod agecrypt;
pub mod aqua;
pub mod args;
pub mod audit;
pub mod backend;
pub mod build_time;
pub mod cache;
pub mod config;
pub mod daemons;
pub mod deps;
pub(crate) mod deps_graph;
pub mod direnv;
pub mod dirs;
pub mod duration;
pub mod enclave;
pub mod env;
pub mod env_diff;
pub mod errors;
pub mod exit;
#[cfg_attr(windows, path = "fake_asdf_windows.rs")]
mod fake_asdf;
pub mod file;
pub mod flake;
pub mod forgejo;
pub mod frontend;
pub mod fuzzy;
pub mod git;
pub mod github;
pub mod github_relay;
pub mod gitlab;
mod gpg;
pub mod hash;
pub mod hook_env;
pub mod hooks;
pub mod http;
pub mod install_before;
pub mod install_context;
pub mod install_layout;
pub mod install_leftovers;
pub mod install_tree;
pub mod jobs;
#[cfg(target_os = "linux")]
#[cfg_attr(not(nix_store), allow(dead_code))]
mod linux_mounts;
pub mod lock_file;
pub mod lockfile;
pub mod logger;
pub(crate) mod maplit;
pub mod migrate;
pub mod minisign;
pub mod oci;
pub mod packages;
pub mod packslip;
mod packslip_forge;
pub mod packslip_pins;
mod packslip_requirements;
mod packslip_stamps;
pub mod parallel;
pub mod path;
pub mod path_env;
pub mod platform;
pub mod plugins;
mod rand;
mod redactions;
pub mod registry;
mod remote_source;
pub(crate) mod result;
pub mod runtime_symlinks;
pub mod sandbox;
pub mod sbom;
pub mod secrets;
pub mod semver;
pub mod shell;
pub mod shims;
mod shorthands;
pub mod skills;
mod sops;
mod sysconfig;
pub mod system;
#[cfg(unix)]
pub mod system_install;
pub mod task;
pub mod tera;
#[doc(hidden)]
pub mod testing;
pub(crate) mod timeout;
pub mod tokens;
pub mod toml;
pub mod tool_catalog;
pub mod tool_completions;
pub mod tool_purgatory;
pub mod tool_stub;
pub mod tool_uninstall_hooks;
pub mod tool_update;
pub mod toolset;
pub mod ui;
pub mod upgrade_hint;
pub mod user_go;
mod uv;
pub mod version;
mod versions_host;
mod versions_index;
pub mod watch_files;
pub mod wildcard;
pub mod windows_console;
#[cfg(windows)]
pub use mise_util::windows_job;
pub mod windows_posix;

pub use crate::exit::request as request_exit;
pub use crate::result::Result;

/// Register what mise's lower crates need from mise itself (its settings loader,
/// build identity, version and config-layer lookups) before anything uses them.
/// Runs first in `main` and in the test harness constructor. The binary also
/// registers its [`frontend`] there.
pub fn register_util_hooks() {
    // First: `version::VERSION` below reads it.
    mise_util::deprecation::set_version(env!("CARGO_PKG_VERSION"));
    config::settings::register_loader();
    config::env_directive::register_hooks();
    config::config_file::register_deprecation_handler();
    system::packages_host::register();
    system::bootstrap_host::register();
    daemons::glue::register();
    config::register_reset_hook(system::files::clear_invalid_declarations);
    enclave::register();
    cache::register_base_cache_keys();
    let shell = env::MISE_SHELL.map(|s| s.to_string()).unwrap_or_default();
    mise_util::user_agent::set(
        format!("mise/{} {shell}", *version::VERSION)
            .trim()
            .to_string(),
    );
    mise_ui::set_interrupt_hook(vfox::cancel_http_requests);
    vfox::set_http_timeout(|| config::Settings::get().http_timeout());
    // Zero or less is no limit, as for the archives mise unpacks itself.
    vfox::set_extract_max_ratio(|| {
        u64::try_from(config::Settings::get().extract_max_ratio).unwrap_or(0)
    });
    mise_ui::progress_report::set_longest_plugin_name(|| {
        backend::list()
            .into_iter()
            .map(|p| p.id().len())
            .max()
            .unwrap_or_default()
    });
    mise_util::git::set_off_limits(config::avoids_network_shares, config::config_is_on_share);
    mise_util::env::set_mise_env(|| env::MISE_ENV.as_slice());
    mise_util::shells::set_implicit_inline_shell(|| {
        config::Settings::get().implicit_inline_shell()
    });
}
