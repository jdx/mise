//! Which backends the `enable_backends` and `disable_backends` settings allow.

use std::fmt::Debug;

use super::backend_type::BackendType;
use crate::config::Settings;
use crate::toolset::install_state;
use jdx_err::{Result, bail};

/// Why the `disable_backends` and `enable_backends` settings rule a backend out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BackendDenial {
    Disabled,
    NotEnabled,
}

/// Whether `disable_backends` or `enable_backends` rules out this backend.
pub fn is_disabled_backend_type(backend_type: &BackendType) -> bool {
    backend_type_denial(backend_type).is_some()
}

pub fn ensure_backend_enabled(backend_type: &BackendType) -> Result<()> {
    match backend_type_denial(backend_type) {
        Some(BackendDenial::Disabled) => {
            bail!("backend {backend_type} is disabled by disable_backends")
        }
        Some(BackendDenial::NotEnabled) => {
            bail!("backend {backend_type} is not listed in enable_backends")
        }
        None => Ok(()),
    }
}

/// Whether the settings allow the backend named `backend`, such as `aqua` or
/// a vfox backend plugin's name.
pub fn is_backend_name_allowed(backend: &str) -> bool {
    backend_name_denial(backend).is_none()
}

/// [`is_backend_name_allowed`] for other settings than those of this process.
pub(crate) fn is_backend_name_allowed_by(
    backend: &str,
    disabled: &[String],
    enabled: &[String],
) -> bool {
    backend_list_denial(backend, disabled, enabled).is_none()
}

fn backend_type_denial(backend_type: &BackendType) -> Option<BackendDenial> {
    backend_type.disable_key().and_then(backend_name_denial)
}

/// For an error about a registry entry none of whose backends `fulls` (such as
/// `aqua:owner/repo`) can be used: which settings ruled them out, if any did.
pub fn denied_backends_hint(fulls: &[&str]) -> Option<String> {
    let mut disabled = vec![];
    let mut not_enabled = false;
    for full in fulls {
        let name = full.split(':').next().unwrap_or(full);
        match backend_name_denial(name) {
            Some(BackendDenial::Disabled) if !disabled.contains(&name) => disabled.push(name),
            Some(BackendDenial::NotEnabled) => not_enabled = true,
            _ => {}
        }
    }
    let mut reasons = vec![];
    if not_enabled {
        let enabled = &Settings::get().enable_backends;
        reasons.push(format!(
            "enable_backends allows only {}",
            enabled.join(", ")
        ));
    }
    if !disabled.is_empty() {
        reasons.push(format!("disable_backends lists {}", disabled.join(", ")));
    }
    (!reasons.is_empty()).then(|| reasons.join("; "))
}

fn backend_name_denial(backend: &str) -> Option<BackendDenial> {
    let settings = Settings::get();
    backend_list_denial(
        backend,
        &settings.disable_backends,
        &settings.enable_backends,
    )
}

fn backend_list_denial(
    backend: &str,
    disabled: &[String],
    enabled: &[String],
) -> Option<BackendDenial> {
    // `pypi` and `pipx` name the same backend
    let is_pypi = |name: &str| matches!(name, "pypi" | "pipx");
    let listed = |list: &[String]| {
        list.iter()
            .any(|name| name == backend || (is_pypi(name) && is_pypi(backend)))
    };
    // `MISE_ENABLE_BACKENDS=` parses to one empty name, which means no allowlist
    let allowlist = enabled.iter().any(|name| !name.is_empty());
    if listed(disabled) {
        Some(BackendDenial::Disabled)
    } else if allowlist && !listed(enabled) {
        Some(BackendDenial::NotEnabled)
    } else {
        None
    }
}

/// The error for a tool `short` (such as `ubi:owner/repo[exe=rg]`) that names a
/// backend mise has removed, with the backend that replaces it.
pub fn removed_backend_error(short: &str) -> Option<String> {
    // The message repeats the identifier, so drop URL credentials from it.
    let short = install_state::state_short(short);
    let short = short.as_ref();
    let (backend, tool) = short.split_once(':')?;
    if backend != "ubi" {
        return None;
    }
    let tool = crate::args::split_bracketed_opts(tool).map_or(tool, |(name, _)| name);
    let replacement = if tool.contains("://") {
        // The http backend downloads its `url` option, not the tool name.
        format!(
            "an http: tool that sets url and a version, such as \
             \"http:<name>\" = {{ version = \"1.0.0\", url = \"{tool}\" }},"
        )
    } else {
        format!("github:{tool} (gitlab:{tool} for a GitLab project)")
    };
    Some(format!(
        "{short}: the ubi backend was removed from mise. Use {replacement} instead. \
         See https://mise.jdx.dev/dev-tools/backends/ubi.html for how ubi options map to it"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn removed_ubi_backend_names_its_replacement() {
        let msg = removed_backend_error("ubi:BurntSushi/ripgrep[exe=rg]").unwrap();
        assert!(msg.contains("Use github:BurntSushi/ripgrep ("), "{msg}");
        assert!(
            msg.contains("gitlab:BurntSushi/ripgrep for a GitLab"),
            "{msg}"
        );
        assert!(msg.contains("/dev-tools/backends/ubi.html"), "{msg}");
        let msg = removed_backend_error("ubi:https://example.com/tool.tar.gz").unwrap();
        assert!(
            msg.contains(r#"url = "https://example.com/tool.tar.gz""#),
            "{msg}"
        );
        assert!(!msg.contains("http:https:"), "{msg}");
        assert!(!msg.contains("gitlab:"), "{msg}");
        let msg = removed_backend_error("ubi:https://user:secret@example.com/tool.tar.gz").unwrap();
        assert!(!msg.contains("secret"), "{msg}");
        assert_eq!(removed_backend_error("github:BurntSushi/ripgrep"), None);
        assert_eq!(removed_backend_error("ripgrep"), None);
    }

    #[test]
    fn empty_enable_backends_allows_every_backend() {
        assert_eq!(backend_list_denial("gem", &[], &[]), None);
        assert_eq!(backend_list_denial("gem", &[], &names(&[""])), None);
    }

    #[test]
    fn enable_backends_allows_only_listed_backends() {
        let enabled = names(&["core", "aqua"]);
        assert_eq!(backend_list_denial("aqua", &[], &enabled), None);
        assert_eq!(backend_list_denial("core", &[], &enabled), None);
        assert_eq!(
            backend_list_denial("gem", &[], &enabled),
            Some(BackendDenial::NotEnabled)
        );
    }

    #[test]
    fn disable_backends_applies_on_top_of_enable_backends() {
        let enabled = names(&["core", "aqua"]);
        assert_eq!(
            backend_list_denial("aqua", &names(&["aqua"]), &enabled),
            Some(BackendDenial::Disabled)
        );
    }

    #[test]
    fn enable_backends_treats_pypi_and_pipx_as_one_backend() {
        assert_eq!(backend_list_denial("pypi", &[], &names(&["pipx"])), None);
        assert_eq!(backend_list_denial("pipx", &[], &names(&["pypi"])), None);
        assert_eq!(
            backend_list_denial("pipx", &names(&["pypi"]), &[]),
            Some(BackendDenial::Disabled)
        );
    }
}
