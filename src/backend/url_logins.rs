//! Tool keys that name a URL to fetch, and the logins such a fetch can send.
//!
//! git sends the user's credential-helper and netrc logins to the host of an
//! `http(s)` remote, and mise's HTTP client sends netrc logins to the host of a
//! URL it downloads. A tool key that is such a URL lets the config holding it
//! choose where those logins go, so the config needs trust before mise fetches
//! it, and safe mode keeps project config from choosing that host.

use eyre::Result;

use crate::args::BackendArg;
use crate::config::{Settings, SettingsExt};

/// Hosts whose logins only ever reach the forge itself; a config naming a
/// repository there chooses the repository, not who receives the login.
const PUBLIC_FORGE_HOSTS: [&str; 3] = ["github.com", "gitlab.com", "bitbucket.org"];

/// Whether fetching `url` can send the user's logins to a host that `url`
/// chooses: an `http` or `https` URL of a host other than a public forge.
pub(crate) fn url_takes_user_logins(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && url
                .host_str()
                .is_some_and(|host| !PUBLIC_FORGE_HOSTS.contains(&host))
    })
}

/// The URL a tool key names when fetching it can send the user's logins to a
/// host the key chooses: an `npm:` tarball, or an `npm:` or `pipx:` git source,
/// served over `http(s)` by a host other than github.com, gitlab.com or
/// bitbucket.org.
pub fn tool_key_login_url(tool: &str) -> Option<String> {
    let tool = tool.trim();
    let url = if let Some(name) = tool.strip_prefix("npm:") {
        super::npm::fetched_url(name)?
    } else {
        let name = tool
            .strip_prefix("pipx:")
            .or_else(|| tool.strip_prefix("pypi:"))?;
        super::pipx::fetched_url(name)?
    };
    url_takes_user_logins(&url).then_some(url)
}

/// In safe mode, refuses to fetch `ba` when its key is such a URL (see
/// [`tool_key_login_url`]). Call this before any lookup of a tool that no
/// request from global config vouches for: one named on the command line, by a
/// task, or by project config. A request from global config is checked with
/// [`crate::toolset::ToolRequest::ensure_safe_url_tool_key`] instead.
pub fn ensure_safe_url_tool_key(ba: &BackendArg) -> Result<()> {
    if Settings::safe_mode() && tool_key_login_url(&ba.full()).is_some() {
        Settings::ensure_not_safe(&format!(
            "fetching `{}`, a tool URL that global config does not request,",
            crate::install_layout::resolver::redact_credentials(&ba.short)
        ))?;
    }
    Ok(())
}

/// In safe mode, refuses to run git for the tool `ba` against `remote` unless
/// global or system config asked for it. git sends the user's credential-helper and netrc logins with the
/// request, and mise cannot withhold them from git as it does from its own HTTP
/// client. The rule is per tool, as [`crate::toolset::with_safe_mode_tool_scope`]
/// applies it: work outside that scope (`mise outdated`, say) is judged by `ba`,
/// so a tool global config declares may fetch from a host project config also
/// names, while one no config declares (an inactive install) or one project
/// config declares may not.
pub(crate) fn ensure_safe_mode_git_remote(ba: &BackendArg, remote: &str) -> Result<()> {
    if !Settings::safe_mode() || !url_takes_user_logins(remote) {
        return Ok(());
    }
    let Ok(url) = url::Url::parse(remote) else {
        return Ok(());
    };
    let denied = match mise_util::untrusted_hosts::current_tool_scope() {
        Some(_) => mise_util::untrusted_hosts::netrc_denied(&url),
        None => !vouched_for_by_global_config(ba),
    };
    if denied {
        Settings::ensure_not_safe(&format!(
            "fetching a git source from {}, which global config does not request,",
            url.host_str().unwrap_or_default()
        ))?;
    }
    Ok(())
}

/// In safe mode, refuses an HTTP fetch of `url` for the tool `ba` outside a
/// tool scope unless global or system config asked for the tool. Inside a
/// scope, mise's HTTP client withholds netrc logins from the hosts project
/// config names; outside one (`mise outdated --inactive`, say) it cannot tell
/// them apart, so a tool no global config declares must not fetch a URL that
/// takes the user's logins.
pub(crate) fn ensure_safe_mode_unscoped_fetch(ba: &BackendArg, url: &str) -> Result<()> {
    if !Settings::safe_mode()
        || mise_util::untrusted_hosts::current_tool_scope().is_some()
        || !url_takes_user_logins(url)
        || vouched_for_by_global_config(ba)
    {
        return Ok(());
    }
    let host = url::Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_string))
        .unwrap_or_default();
    Settings::ensure_not_safe(&format!(
        "fetching {host}, which global config does not request,"
    ))
}

/// Whether global or system config declares `ba` and project config does not.
fn vouched_for_by_global_config(ba: &BackendArg) -> bool {
    crate::config::is_safe_mode_global_tool(ba) && !crate::config::is_safe_mode_project_tool(ba)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_tool_keys_off_public_forges_name_a_login_url() {
        for (tool, url) in [
            (
                "npm:git+https://git.example.test/o/r.git",
                "https://git.example.test/o/r.git",
            ),
            (
                "npm:git+https://git.example.test/o/r.git#v1",
                "https://git.example.test/o/r.git",
            ),
            (
                "npm:https://pkg.example.test/tool.tgz",
                "https://pkg.example.test/tool.tgz",
            ),
            (
                "pipx:git+https://git.example.test/o/r.git",
                "https://git.example.test/o/r.git",
            ),
            (
                "pypi:git+https://git.example.test/o/r#subdirectory=cli",
                "https://git.example.test/o/r",
            ),
        ] {
            assert_eq!(tool_key_login_url(tool).as_deref(), Some(url), "{tool}");
        }
        for tool in [
            "npm:prettier",
            "npm:@biomejs/biome",
            "npm:github:o/r",
            "npm:git+https://github.com/o/r.git",
            "npm:git+ssh://git@git.example.test/o/r.git",
            "npm:https://github.com/o/r/archive/v1.tar.gz",
            "pipx:black",
            "pipx:psf/black",
            "pipx:git+https://github.com/psf/black.git",
            "pipx:git+file:///tmp/project",
            "node",
        ] {
            assert_eq!(tool_key_login_url(tool), None, "{tool}");
        }
    }
}
