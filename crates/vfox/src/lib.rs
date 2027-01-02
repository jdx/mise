#![deny(unreachable_pub)]

#[cfg(test)]
#[macro_use]
extern crate insta;
#[macro_use]
extern crate log;
#[macro_use]
extern crate mlua;

pub use error::Result as VfoxResult;
pub use error::VfoxError;
pub use hook_dependencies::{HookDependencies, HookDependencyRecorder};
pub use hooks::backend_list_versions::{BackendListVersionsResponse, BackendVersion};
pub use hooks::backend_tools::BackendTool;
pub use hooks::bootstrap_settings::{
    SettingChange, SettingsReadContext, SettingsReadResponse, SettingsWriteContext,
    SettingsWriteResponse,
};
pub use hooks::mise_install_satisfied::MiseInstallSatisfiedResult;
pub use hooks::package::{
    AvailablePackage, PackageActionContext, PackageActionResponse, PackageInstalledContext,
    PackageInstalledResponse, PackageOutdatedContext, PackageOutdatedResponse, PackageRequest,
    PackageUninstallContext,
};
pub use hooks::pre_install::VerifiedAttestation;
pub use hooks::service::{
    ServiceActionContext, ServiceReport, ServiceReportState, ServiceStatusContext,
    ServiceStatusResponse,
};
pub use metadata::{Metadata, SystemDependency};
pub use plugin::Plugin;
pub use vfox::BootstrapTool;
pub use vfox::GithubTokenResolver;
pub use vfox::InstallResult;
pub use vfox::LockedUrl;
pub use vfox::TerminalLock;
pub use vfox::Vfox;

pub use extract::set_extract_max_ratio;
pub use http::{cancel_http_requests, set_http_timeout};

mod config;
mod context;
pub mod embedded_plugins;
mod error;
mod extract;
mod hook_dependencies;
mod hooks;
mod http;
mod lua_mod;
mod metadata;
mod plugin;
mod registry;
mod runtime;
mod sdk_info;
mod unzip;
mod vfox;
