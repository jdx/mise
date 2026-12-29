//! Which registry a crate comes from, and where Cargo says that registry is.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use jdx_err::{Result, bail};
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};
use url::Url;

use crate::config::Settings;
use crate::toolset::ToolVersionOptions;
use crate::{dirs, file};

pub(super) const CRATES_IO: &str = "crates-io";

/// The registry a tool names: its `registry` option, else `cargo.registry_name`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SelectedRegistry {
    pub(super) name: String,
    pub(super) from_option: bool,
}

impl SelectedRegistry {
    pub(super) fn is_crates_io(&self) -> bool {
        self.name == CRATES_IO
    }
}

pub(super) fn option_registry(opts: &ToolVersionOptions) -> Option<String> {
    opts.get_string("registry")
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
}

pub(super) fn selected(opts: &ToolVersionOptions) -> Option<SelectedRegistry> {
    match option_registry(opts) {
        Some(name) => Some(SelectedRegistry {
            name,
            from_option: true,
        }),
        None => Settings::get()
            .cargo
            .registry_name
            .clone()
            .map(|name| SelectedRegistry {
                name,
                from_option: false,
            }),
    }
}

/// The selected registry, unless it is crates.io.
pub(super) fn alternate(opts: &ToolVersionOptions) -> Option<SelectedRegistry> {
    selected(opts).filter(|registry| !registry.is_crates_io())
}

fn env_key(name: &str, suffix: &str) -> String {
    format!(
        "CARGO_REGISTRIES_{}_{suffix}",
        name.to_uppercase().replace('-', "_")
    )
}

fn env_var<'a>(env: &'a BTreeMap<String, String>, key: &str) -> Option<&'a String> {
    env.get(key).filter(|value| !value.is_empty())
}

fn cargo_home(env: &BTreeMap<String, String>, cwd: &Path) -> PathBuf {
    match env_var(env, "CARGO_HOME") {
        Some(cargo_home) => cwd.join(cargo_home),
        None => env_var(env, if cfg!(windows) { "USERPROFILE" } else { "HOME" })
            .map_or_else(|| dirs::HOME.to_path_buf(), PathBuf::from)
            .join(".cargo"),
    }
}

/// `registries.<name>.<key>` from the first of `<dir>/<stem>` and
/// `<dir>/<stem>.toml` that exists. Cargo prefers the name without extension.
fn registry_value(dir: &Path, stem: &str, name: &str, key: &str) -> Result<Option<String>> {
    let Some(path) = [dir.join(stem), dir.join(format!("{stem}.toml"))]
        .into_iter()
        .find(|path| path.is_file())
    else {
        return Ok(None);
    };
    // The parse error would quote the file, which can hold a token.
    let Ok(table) = file::read_to_string(&path)?.parse::<toml::Table>() else {
        bail!("failed to parse {}", file::display_path(&path));
    };
    Ok(table
        .get("registries")
        .and_then(|registries| registries.get(name))
        .and_then(|registry| registry.get(key))
        .and_then(|value| value.as_str())
        .map(str::to_string))
}

/// The index Cargo uses for registry `name` when it runs with `env` in `cwd`:
/// the environment, then the `.cargo` directories from `cwd` upwards, then
/// `$CARGO_HOME`. `include`d config files are not followed.
pub(super) fn index(
    name: &str,
    env: &BTreeMap<String, String>,
    cwd: &Path,
) -> Result<Option<String>> {
    if let Some(index) = env_var(env, &env_key(name, "INDEX")) {
        return Ok(Some(index.clone()));
    }
    let dirs = cwd
        .ancestors()
        .map(|dir| dir.join(".cargo"))
        .chain(std::iter::once(cargo_home(env, cwd)));
    for dir in dirs {
        if let Some(index) = registry_value(&dir, "config", name, "index")? {
            return Ok(Some(index));
        }
    }
    Ok(None)
}

/// The token Cargo's built-in `cargo:token` provider would send to `name`.
pub(super) fn token(
    name: &str,
    env: &BTreeMap<String, String>,
    cwd: &Path,
) -> Result<Option<String>> {
    if let Some(token) = env_var(env, &env_key(name, "TOKEN")) {
        return Ok(Some(token.clone()));
    }
    registry_value(&cargo_home(env, cwd), "credentials", name, "token")
}

/// The base URL of a sparse index, or `None` for a git index.
pub(super) fn sparse_url(index: &str) -> Result<Option<Url>> {
    let Some(url) = index.strip_prefix("sparse+") else {
        return Ok(None);
    };
    // Parse errors and the checks below must not repeat the URL, which may
    // carry a credential.
    let Ok(mut url) = Url::parse(url) else {
        bail!("invalid sparse registry index URL");
    };
    if !matches!(url.scheme(), "http" | "https") {
        bail!("a sparse registry index must be an http or https URL");
    }
    if !url.username().is_empty() || url.password().is_some() {
        bail!("a registry index URL must not contain credentials: use a Cargo token");
    }
    if !url.path().ends_with('/') {
        let path = format!("{}/", url.path());
        url.set_path(&path);
    }
    Ok(Some(url))
}

/// The `Authorization` header for a registry that refused an anonymous request,
/// or `None` when there is no token mise can read.
pub(super) fn auth_headers(
    name: &str,
    url: &Url,
    env: &BTreeMap<String, String>,
    cwd: &Path,
) -> Result<Option<HeaderMap>> {
    let Some(token) = token(name, env, cwd)? else {
        return Ok(None);
    };
    let loopback = match url.host() {
        Some(url::Host::Domain(host)) => host == "localhost",
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    if url.scheme() != "https" && !loopback {
        bail!("refusing to send the token for cargo registry {name} over plain http");
    }
    let Ok(mut value) = HeaderValue::from_str(&token) else {
        bail!("the token for cargo registry {name} is not a valid HTTP header value");
    };
    value.set_sensitive(true);
    Ok(Some(HeaderMap::from_iter([(AUTHORIZATION, value)])))
}

pub(super) fn missing_token_message(name: &str) -> String {
    format!(
        "cargo registry {name} requires authentication: set {} or add a token with `cargo login --registry {name}`",
        env_key(name, "TOKEN")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn index_follows_cargo_precedence() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("cargo-home");
        let cwd = root.path().join("a/b");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(root.path().join("a/.cargo")).unwrap();
        let mut vars = env(&[("CARGO_HOME", home.to_str().unwrap())]);
        let config = |url: &str| format!("[registries.my-reg]\nindex = \"{url}\"\n");

        assert_eq!(index("my-reg", &vars, &cwd).unwrap(), None);
        fs::write(home.join("config.toml"), config("sparse+https://home/")).unwrap();
        assert_eq!(
            index("my-reg", &vars, &cwd).unwrap().as_deref(),
            Some("sparse+https://home/")
        );
        fs::write(root.path().join("a/.cargo/config.toml"), config("near")).unwrap();
        assert_eq!(
            index("my-reg", &vars, &cwd).unwrap().as_deref(),
            Some("near")
        );
        vars.insert("CARGO_REGISTRIES_MY_REG_INDEX".into(), "from-env".into());
        assert_eq!(
            index("my-reg", &vars, &cwd).unwrap().as_deref(),
            Some("from-env")
        );
    }

    #[test]
    fn token_comes_from_env_or_credentials() {
        let root = tempfile::tempdir().unwrap();
        let mut vars = env(&[("CARGO_HOME", root.path().to_str().unwrap())]);
        let url = Url::parse("https://registry.example.test/").unwrap();

        assert!(
            auth_headers("corp", &url, &vars, root.path())
                .unwrap()
                .is_none()
        );
        fs::write(
            root.path().join("credentials.toml"),
            "[registries.corp]\ntoken = \"from-file\"\n",
        )
        .unwrap();
        let headers = auth_headers("corp", &url, &vars, root.path())
            .unwrap()
            .unwrap();
        assert_eq!(headers[AUTHORIZATION].as_bytes(), b"from-file");
        vars.insert("CARGO_REGISTRIES_CORP_TOKEN".into(), "from-env".into());
        let headers = auth_headers("corp", &url, &vars, root.path())
            .unwrap()
            .unwrap();
        assert_eq!(headers[AUTHORIZATION].as_bytes(), b"from-env");

        let plain = Url::parse("http://registry.example.test/").unwrap();
        assert!(auth_headers("corp", &plain, &vars, root.path()).is_err());
    }

    #[test]
    fn sparse_url_accepts_only_sparse_indexes() {
        assert_eq!(sparse_url("https://example.test/index.git").unwrap(), None);
        assert_eq!(
            sparse_url("sparse+https://example.test/api/index")
                .unwrap()
                .unwrap()
                .as_str(),
            "https://example.test/api/index/"
        );
        let error = sparse_url("sparse+https://user:secret@example.test/").unwrap_err();
        assert!(!error.to_string().contains("secret"));
    }
}
