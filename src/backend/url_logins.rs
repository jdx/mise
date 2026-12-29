//! Tool keys that name a URL to fetch, and the logins such a fetch can send.
//!
//! git sends the user's credential-helper and netrc logins to the host of an
//! `http(s)` remote, and mise's HTTP client sends netrc logins to the host of a
//! URL it downloads. A tool key that is such a URL lets the config holding it
//! choose where those logins go, so the config needs trust before mise fetches
//! it, and safe mode keeps project config from choosing that host.

use jdx_err::Result;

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

/// [`tool_key_login_url`] without the username and password: the form that
/// install state and lockfiles store a backend in, so a URL global config
/// writes with credentials still matches the backend saved for it, on the same
/// host and path.
pub(crate) fn tool_key_login_url_without_credentials(tool: &str) -> Option<String> {
    let mut url = url::Url::parse(&tool_key_login_url(tool)?).ok()?;
    url.set_username("").ok()?;
    url.set_password(None).ok()?;
    Some(url.to_string())
}

/// In safe mode, refuses to fetch `ba` when its key is such a URL (see
/// [`tool_key_login_url`]), unless global or system config declares the tool
/// and project config does not, as for its git and tarball fetches. Call this
/// before a lookup of a tool named on the command line, by a task, or by
/// config (`mise latest`, `mise ls-remote`); a request whose source is known is
/// checked with [`crate::toolset::ToolRequest::ensure_safe_url_tool_key`].
pub fn ensure_safe_url_tool_key(ba: &BackendArg) -> Result<()> {
    if Settings::safe_mode()
        && tool_key_login_url(&ba.full()).is_some()
        && !vouched_for_by_global_config(ba)
    {
        Settings::ensure_not_safe(&format!(
            "fetching `{}`, a tool URL that global config does not request,",
            crate::install_layout::resolver::redact_credentials(&ba.short)
        ))?;
    }
    Ok(())
}

/// In safe mode, refuses to run git for the tool `ba` against `remote` unless
/// global or system config asks for the tool and project config does not.
/// git sends the user's credential-helper and netrc logins with the request,
/// and mise cannot withhold them from git as it does from its own HTTP client.
/// The rule is the tool's, inside a tool scope or not: a scope trusts any tool
/// project config does not name, which includes one no config requests (an
/// inactive install that `mise outdated --inactive` checks, say). Like
/// [`ensure_safe_url_tool_key`], it matches the remote a URL tool key names.
pub(crate) fn ensure_safe_mode_git_remote(ba: &BackendArg, remote: &str) -> Result<()> {
    ensure_safe_mode_tool_url_fetch(ba, remote, "a git source from")
}

/// In safe mode, refuses an HTTP fetch of `url`, the URL a tool key names (an
/// `npm:` tarball, say), for the tool `ba` unless global or system config asks
/// for the tool and project config does not. A tool scope's HTTP client keeps
/// netrc logins for a trusted tool, and a scope trusts any tool project config
/// does not name, so the check cannot be left to the scope.
pub(crate) fn ensure_safe_mode_tool_url_fetch(
    ba: &BackendArg,
    url: &str,
    what: &str,
) -> Result<()> {
    if !Settings::safe_mode() || !url_takes_user_logins(url) || vouched_for_by_global_config(ba) {
        return Ok(());
    }
    let host = url::Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_string))
        .unwrap_or_default();
    Settings::ensure_not_safe(&format!(
        "fetching {what} {host}, which global config does not request,"
    ))
}

/// Whether global or system config declares `ba` and project config does not.
/// When `ba` names a URL, global config must name that same URL: the backend
/// an older install saved for a tool's name can point somewhere global config
/// no longer asks for.
fn vouched_for_by_global_config(ba: &BackendArg) -> bool {
    crate::config::is_safe_mode_global_tool(ba)
        && !crate::config::is_safe_mode_project_tool(ba)
        && global_config_names_tool_url(ba)
}

/// Whether the URL `ba`'s key names, if it names one, is one global or system
/// config asks for. A request made by global config can still resolve to a
/// backend that install state or a lockfile saved for its name.
pub(crate) fn global_config_names_tool_url(ba: &BackendArg) -> bool {
    tool_key_login_url_without_credentials(&ba.full_without_opts())
        .is_none_or(|url| crate::config::is_safe_mode_global_tool_url(&url))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_global_tool_name_vouches_only_for_the_url_global_config_declares() {
        crate::config::record_safe_mode_global_tools(std::collections::BTreeSet::from([
            "renamed-url-tool".to_string(),
        ]));
        crate::config::record_safe_mode_global_tool_urls(std::collections::BTreeSet::from([
            "https://pkg.example.test/new.tgz".to_string(),
        ]));
        let tool =
            |url: &str| BackendArg::new("renamed-url-tool".to_string(), Some(format!("npm:{url}")));
        assert!(vouched_for_by_global_config(&tool(
            "https://pkg.example.test/new.tgz"
        )));
        // Install state stores the URL without credentials; global config may
        // write it with them.
        assert!(vouched_for_by_global_config(&tool(
            "https://user:secret@pkg.example.test/new.tgz"
        )));
        // The backend an older install saved for the name.
        assert!(!vouched_for_by_global_config(&tool(
            "https://pkg.example.test/old.tgz"
        )));
    }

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
