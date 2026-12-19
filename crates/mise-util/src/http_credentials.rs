//! Credentials for specific hosts from the `http.credentials` setting.
//!
//! The setting names a host and how to get its secret: a command mise runs, or
//! `git credential fill`, so a mirror that wants a login on every read can use
//! a token that lives in the OS keychain or a helper and never in a file. The
//! lookup is by the host a request goes to, after URL replacements, and the
//! secret goes to that host and no other.

use crate::http::netrc_authorization;
use crate::tokens;
use indexmap::IndexMap;
use mise_settings::{HttpCredential, HttpCredentialScheme, Settings};
use reqwest::header::HeaderValue;
use url::Url;

/// What a `http.credentials` entry resolved to, before it is a header.
enum Secret {
    Bearer(String),
    Basic { login: String, password: String },
}

/// The `Authorization` header `http.credentials` configures for `url`, if it
/// has an entry for the URL's host and the entry yields a secret.
pub(crate) fn authorization(url: &Url) -> Option<HeaderValue> {
    authorization_matching(url, false)
}

/// [`authorization`] for an entry that names the URL's port (`host:port`), and
/// not one for the bare host. A rewrite to another port of the same host reaches
/// another server, so only what the operator wrote for that port is sent there.
pub(crate) fn port_authorization(url: &Url) -> Option<HeaderValue> {
    authorization_matching(url, true)
}

fn authorization_matching(url: &Url, exact_port: bool) -> Option<HeaderValue> {
    // A login written into the URL is the credential for this request; it
    // stays, as it does for netrc.
    if url.password().is_some() {
        return None;
    }
    let (key, secret) = secret(url, exact_port)?;
    match secret {
        // A bearer token is no one's login, so a URL that names a user is asking for that
        // user's Basic login, which a bearer entry cannot supply.
        Secret::Bearer(_) if !url.username().is_empty() => None,
        Secret::Bearer(token) => bearer(&key, &token),
        Secret::Basic { login, password } => netrc_authorization(url, &login, &password),
    }
}

/// The HTTP Basic login `http.credentials` configures for `url`, for a tool
/// that sends the request itself, such as uv given a package index. It is
/// `None` where [`authorization`] would send nothing: no entry, a bearer
/// credential (a child tool cannot be told to send one), a password already in the
/// URL, a login for another user than the one the URL names, or a host whose
/// credentials a project's config must not reach (safe mode, like a netrc login).
pub fn basic_login(url: &Url) -> Option<(String, String)> {
    if url.password().is_some() {
        return None;
    }
    if crate::untrusted_hosts::netrc_denied(url) {
        return None;
    }
    match secret(url, false)? {
        // A URL that names a user takes the entry only for that user, as for a request of
        // mise's own; the password completes the login the URL started.
        (_, Secret::Basic { login, password })
            if url.username().is_empty()
                || urlencoding::decode(url.username()).ok().as_deref() == Some(login.as_str()) =>
        {
            Some((login, password))
        }
        (_, Secret::Basic { .. }) => None,
        (key, Secret::Bearer(_)) => {
            debug!(
                "http.credentials for {key} is a bearer credential, which a child tool cannot be given; use scheme = \"basic\""
            );
            None
        }
    }
}

fn secret(url: &Url, exact_port: bool) -> Option<(String, Secret)> {
    let host = url.host_str()?;
    let settings = Settings::get();
    let credentials = settings.http.credentials.as_ref()?;
    let (key, credential) = find_entry(credentials, host, url.port_or_known_default(), exact_port)?;
    let secret = resolve(key, credential, host, url)?;
    Some((key.to_string(), secret))
}

/// The entry for `host`. A `host:port` key for the request's port comes first,
/// so one port of a host can have its own credential, then the bare host
/// (unless `exact_port`).
fn find_entry<'a>(
    credentials: &'a IndexMap<String, HttpCredential>,
    host: &str,
    port: Option<u16>,
    exact_port: bool,
) -> Option<(&'a str, &'a HttpCredential)> {
    let by_name = |name: &str| {
        credentials
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(key, credential)| (key.as_str(), credential))
    };
    let by_port = port.and_then(|port| by_name(&format!("{host}:{port}")));
    if exact_port {
        by_port
    } else {
        by_port.or_else(|| by_name(host))
    }
}

fn resolve(key: &str, credential: &HttpCredential, host: &str, url: &Url) -> Option<Secret> {
    if credential.command.is_none() && !credential.git_credentials {
        warn_once!(
            "http.credentials for {key} sets neither `command` nor `git_credentials`, so mise sends it no credential"
        );
        return None;
    }
    // `key` stands in for the host: it is what the user wrote, and what the
    // command and its cache are keyed by, so a `host:port` entry with its own
    // command does not share a result with the bare host's.
    if let Some(command) = &credential.command
        && let Some(output) = tokens::get_credential_command_token("http", command, key)
    {
        return from_command(key, credential, output);
    }
    if credential.git_credentials
        && let Some(git) =
            tokens::get_git_credential("http", host, Some(url), url_username(url).as_deref())
    {
        return match credential.scheme.unwrap_or(HttpCredentialScheme::Basic) {
            HttpCredentialScheme::Bearer => Some(Secret::Bearer(git.password)),
            HttpCredentialScheme::Basic => match git.username {
                Some(login) => Some(Secret::Basic {
                    login,
                    password: git.password,
                }),
                None => {
                    debug!("git credential fill for {key} returned no user name for HTTP Basic");
                    None
                }
            },
        };
    }
    None
}

/// The user name a URL names (`https://bob@host/`), decoded, which Git is asked for.
fn url_username(url: &Url) -> Option<String> {
    if url.username().is_empty() {
        return None;
    }
    urlencoding::decode(url.username())
        .ok()
        .map(|name| name.into_owned())
}

fn from_command(key: &str, credential: &HttpCredential, output: String) -> Option<Secret> {
    match credential.scheme.unwrap_or(HttpCredentialScheme::Bearer) {
        HttpCredentialScheme::Bearer => Some(Secret::Bearer(output)),
        HttpCredentialScheme::Basic => match &credential.username {
            Some(login) => Some(Secret::Basic {
                login: login.clone(),
                password: output,
            }),
            None => match output.split_once(':') {
                Some((login, password)) => Some(Secret::Basic {
                    login: login.to_string(),
                    password: password.to_string(),
                }),
                None => {
                    warn_once!(
                        "http.credentials command for {key} uses scheme = \"basic\", so it must print `user:password`, or set `username` and print only the password"
                    );
                    None
                }
            },
        },
    }
}

fn bearer(key: &str, token: &str) -> Option<HeaderValue> {
    match tokens::bearer_header("http", token) {
        Ok(value) => Some(value),
        Err(err) => {
            warn_once!("http.credentials for {key}: {err}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries() -> IndexMap<String, HttpCredential> {
        let command = |c: &str| HttpCredential {
            command: Some(c.to_string()),
            ..Default::default()
        };
        IndexMap::from([
            ("Mirror.Example.com".to_string(), command("host")),
            ("mirror.example.com:8443".to_string(), command("port")),
        ])
    }

    fn command_of(found: Option<(&str, &HttpCredential)>) -> Option<String> {
        found.and_then(|(_, credential)| credential.command.clone())
    }

    #[test]
    fn a_port_entry_wins_for_its_port_and_the_host_entry_serves_the_rest() {
        let entries = entries();
        let find = |host, port| command_of(find_entry(&entries, host, port, false));
        assert_eq!(
            find("mirror.example.com", Some(8443)).as_deref(),
            Some("port")
        );
        assert_eq!(
            find("MIRROR.example.com", Some(443)).as_deref(),
            Some("host")
        );
        assert_eq!(find("mirror.example.com", None).as_deref(), Some("host"));
    }

    #[test]
    fn another_host_gets_nothing() {
        let entries = entries();
        assert!(find_entry(&entries, "evil.example.com", Some(443), false).is_none());
        // a name that merely ends with a configured host is another host
        assert!(find_entry(&entries, "notmirror.example.com", Some(443), false).is_none());
        assert!(find_entry(&entries, "mirror.example.com.evil.test", Some(443), false).is_none());
    }
}

/// The tests that run a shell command, which the Windows shell cannot run in this form.
#[cfg(all(test, unix))]
mod command_tests {
    use super::*;
    use confique::Layer as _;

    fn header(url: &str) -> Option<String> {
        crate::http::netrc_headers(&Url::parse(url).unwrap())
            .get(reqwest::header::AUTHORIZATION)
            .map(|value| value.to_str().unwrap().to_string())
    }

    fn basic(login: &str, password: &str) -> String {
        use base64::Engine;
        format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("{login}:{password}"))
        )
    }

    /// Run `test` with `credentials` as the `http.credentials` setting.
    fn with_credentials(credentials: &[(&str, HttpCredential)], test: impl FnOnce()) {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                crate::untrusted_hosts::reset();
                crate::testing::reset_settings(None);
            }
        }
        let _lock = crate::testing::lock_ignoring_poison(&crate::testing::SETTINGS_LOCK);
        let _reset = Reset;
        let mut settings = mise_settings::SettingsPartial::empty();
        settings.http.credentials = Some(
            credentials
                .iter()
                .map(|(host, credential)| (host.to_string(), credential.clone()))
                .collect(),
        );
        crate::testing::reset_settings(Some(settings));
        test();
    }

    fn command(command: &str) -> HttpCredential {
        HttpCredential {
            command: Some(command.to_string()),
            ..Default::default()
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_command_token_goes_to_its_host_only() {
        with_credentials(
            &[("cmd-bearer.example.com", command("printf s3cret"))],
            || {
                assert_eq!(
                    header("https://cmd-bearer.example.com/pkg.tgz").as_deref(),
                    Some("Bearer s3cret")
                );
                assert_eq!(header("https://other.example.com/pkg.tgz"), None);
                assert_eq!(header("https://cmd-bearer.example.com.evil.test/x"), None);
                // A login in the URL is the credential for that request.
                assert_eq!(header("https://u:p@cmd-bearer.example.com/x"), None);
            },
        );
    }

    #[cfg(unix)]
    #[test]
    fn basic_takes_user_and_password_from_the_command_or_a_username() {
        let combined = HttpCredential {
            scheme: Some(HttpCredentialScheme::Basic),
            ..command("printf 'alice:pw1'")
        };
        let split = HttpCredential {
            scheme: Some(HttpCredentialScheme::Basic),
            username: Some("bob".to_string()),
            ..command("printf pw2")
        };
        let malformed = HttpCredential {
            scheme: Some(HttpCredentialScheme::Basic),
            ..command("printf nocolon")
        };
        with_credentials(
            &[
                ("cmd-basic-a.example.com", combined),
                ("cmd-basic-b.example.com", split),
                ("cmd-basic-c.example.com", malformed),
            ],
            || {
                assert_eq!(
                    header("https://cmd-basic-a.example.com/x").as_deref(),
                    Some(basic("alice", "pw1").as_str())
                );
                assert_eq!(
                    header("https://cmd-basic-b.example.com/x").as_deref(),
                    Some(basic("bob", "pw2").as_str())
                );
                assert_eq!(header("https://cmd-basic-c.example.com/x"), None);
            },
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_failing_or_empty_command_sends_nothing() {
        with_credentials(
            &[
                ("cmd-fail.example.com", command("exit 1")),
                ("cmd-empty.example.com", command("printf ''")),
                ("cmd-none.example.com", HttpCredential::default()),
            ],
            || {
                assert_eq!(header("https://cmd-fail.example.com/x"), None);
                assert_eq!(header("https://cmd-empty.example.com/x"), None);
                assert_eq!(header("https://cmd-none.example.com/x"), None);
            },
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_host_a_project_named_gets_no_credential_in_safe_mode() {
        with_credentials(&[("cmd-denied.example.com", command("printf tok"))], || {
            crate::untrusted_hosts::deny_netrc_for_url("https://cmd-denied.example.com/x");
            assert_eq!(header("https://cmd-denied.example.com/x"), None);
        });
    }

    #[cfg(unix)]
    #[test]
    fn basic_login_is_for_basic_credentials_without_a_url_login() {
        let basic = HttpCredential {
            scheme: Some(HttpCredentialScheme::Basic),
            ..command("printf alice:pw1")
        };
        with_credentials(
            &[
                ("login-basic.example.com", basic),
                ("login-bearer.example.com", command("printf tok")),
            ],
            || {
                let login = |url: &str| basic_login(&Url::parse(url).unwrap());
                assert_eq!(
                    login("https://login-basic.example.com/simple/"),
                    Some(("alice".to_string(), "pw1".to_string()))
                );
                // another host, a bearer credential, and a URL with its own login
                assert_eq!(login("https://other.example.com/simple/"), None);
                assert_eq!(login("https://login-bearer.example.com/simple/"), None);
                assert_eq!(login("https://bob@login-basic.example.com/simple/"), None);
                assert_eq!(login("https://bob:x@login-basic.example.com/simple/"), None);
                // a URL that names this entry's user gets its password
                assert_eq!(
                    login("https://alice@login-basic.example.com/simple/"),
                    Some(("alice".to_string(), "pw1".to_string()))
                );
                // safe mode: a host a project named
                crate::untrusted_hosts::deny_netrc_for_url("https://login-basic.example.com/x");
                assert_eq!(login("https://login-basic.example.com/simple/"), None);
            },
        );
    }

    #[test]
    fn a_same_host_port_rewrite_takes_the_entry_for_the_new_port() {
        with_credentials(
            &[("port-rewrite.example.com:8443", command("printf tok"))],
            || {
                let original = Url::parse("https://port-rewrite.example.com/f").unwrap();
                let rewritten = Url::parse("https://port-rewrite.example.com:8443/f").unwrap();
                let rewrite = |url: &Url| {
                    crate::http::with_netrc_fallback(
                        reqwest::header::HeaderMap::new(),
                        &original,
                        url,
                    )
                    .unwrap()
                    .get(reqwest::header::AUTHORIZATION)
                    .map(|value| value.to_str().unwrap().to_string())
                };
                assert_eq!(rewrite(&rewritten).as_deref(), Some("Bearer tok"));
                // the original port has no entry, and nothing is carried over from it
                assert_eq!(rewrite(&original), None);
            },
        );
    }

    #[test]
    fn a_basic_header_is_marked_sensitive() {
        let basic = HttpCredential {
            scheme: Some(HttpCredentialScheme::Basic),
            ..command("printf alice:pw")
        };
        with_credentials(&[("sensitive.example.com", basic)], || {
            let headers =
                crate::http::netrc_headers(&Url::parse("https://sensitive.example.com/").unwrap());
            assert!(headers[reqwest::header::AUTHORIZATION].is_sensitive());
        });
    }

    #[test]
    fn a_same_host_port_rewrite_does_not_downgrade_to_http_with_a_credential() {
        with_credentials(
            &[("downgrade.example.com:8080", command("printf tok"))],
            || {
                let original = Url::parse("https://downgrade.example.com/f").unwrap();
                let rewrite = |url: &str| {
                    crate::http::with_netrc_fallback(
                        reqwest::header::HeaderMap::new(),
                        &original,
                        &Url::parse(url).unwrap(),
                    )
                };
                let err = rewrite("http://downgrade.example.com:8080/f").unwrap_err();
                assert!(err.to_string().contains("HTTPS-to-HTTP"), "{err}");
                // the same scheme on the other port is fine
                assert!(rewrite("https://downgrade.example.com:8080/f").is_ok());
            },
        );
    }

    #[test]
    fn a_port_rewrite_takes_only_an_entry_that_names_the_port() {
        with_credentials(&[("bare-host.example.com", command("printf tok"))], || {
            let original = Url::parse("https://bare-host.example.com/f").unwrap();
            let rewritten = Url::parse("https://bare-host.example.com:8443/f").unwrap();
            let headers = crate::http::with_netrc_fallback(
                reqwest::header::HeaderMap::new(),
                &original,
                &rewritten,
            )
            .unwrap();
            assert!(headers.get(reqwest::header::AUTHORIZATION).is_none());
        });
    }

    /// The helper does not run for a request whose `Authorization` stays.
    #[test]
    fn the_command_is_not_run_when_the_existing_authorization_wins() {
        let marker =
            std::env::temp_dir().join(format!("mise-http-cred-ran-{}", std::process::id()));
        let _ = std::fs::remove_file(&marker);
        let run = command(&format!("touch {}; printf tok", marker.display()));
        with_credentials(&[("skip-lookup.example.com", run)], || {
            let url = Url::parse("https://skip-lookup.example.com/f").unwrap();
            let mut existing = reqwest::header::HeaderMap::new();
            existing.insert(
                reqwest::header::AUTHORIZATION,
                reqwest::header::HeaderValue::from_static("Bearer forge"),
            );
            let headers = crate::http::with_netrc_fallback(existing, &url, &url).unwrap();
            assert_eq!(headers[reqwest::header::AUTHORIZATION], "Bearer forge");
            assert!(!marker.exists(), "the command ran");
            // without an Authorization it does run
            let headers =
                crate::http::with_netrc_fallback(reqwest::header::HeaderMap::new(), &url, &url)
                    .unwrap();
            assert_eq!(headers[reqwest::header::AUTHORIZATION], "Bearer tok");
            assert!(marker.exists());
        });
        let _ = std::fs::remove_file(&marker);
    }

    /// A redirect back to HTTP gets no credential when the request was rewritten to HTTPS.
    #[test]
    fn a_plugin_download_rewritten_to_https_gets_no_credential_on_a_redirect_to_http() {
        with_credentials(&[("rewritten.example.com", command("printf tok"))], || {
            let mut settings = mise_settings::SettingsPartial::empty();
            settings.http.credentials = Some(IndexMap::from([(
                "rewritten.example.com".to_string(),
                command("printf tok"),
            )]));
            settings.url_replacements = Some(IndexMap::from([(
                "http://rewritten.example.com/".to_string(),
                "https://rewritten.example.com/".to_string(),
            )]));
            crate::testing::reset_settings(Some(settings));
            let named = Url::parse("http://rewritten.example.com/plugin.lua").unwrap();
            let header = |request: &str| {
                crate::http::rewritten_request_netrc_headers(&Url::parse(request).unwrap(), &named)
                    .get(reqwest::header::AUTHORIZATION)
                    .map(|value| value.to_str().unwrap().to_string())
            };
            assert_eq!(
                header("https://rewritten.example.com/plugin.lua").as_deref(),
                Some("Bearer tok")
            );
            assert_eq!(header("http://rewritten.example.com/elsewhere"), None);
        });
    }

    #[test]
    fn a_bearer_entry_is_not_sent_for_a_url_that_names_a_user() {
        with_credentials(
            &[("bearer-user.example.com", command("printf tok"))],
            || {
                assert_eq!(
                    header("https://bearer-user.example.com/x").as_deref(),
                    Some("Bearer tok")
                );
                assert_eq!(header("https://bob@bearer-user.example.com/x"), None);
            },
        );
    }

    /// A rewrite of the same host to another port: only an entry that names the port is sent,
    /// and nothing goes to plain HTTP for a request that was for HTTPS.
    #[test]
    fn a_same_host_port_rewrite_takes_only_an_exact_entry_and_never_downgrades() {
        // holds the settings lock and resets the settings afterwards
        with_credentials(&[], || {
            let set = |rules: &[(&str, &str)], keys: &[&str]| {
                let mut settings = mise_settings::SettingsPartial::empty();
                settings.http.credentials = Some(
                    keys.iter()
                        .map(|key| (key.to_string(), command("printf tok")))
                        .collect(),
                );
                settings.url_replacements = Some(
                    rules
                        .iter()
                        .map(|(from, to)| (from.to_string(), to.to_string()))
                        .collect(),
                );
                crate::testing::reset_settings(Some(settings));
            };
            let header = |request: &str, named: &str| {
                crate::http::rewritten_request_netrc_headers(
                    &Url::parse(request).unwrap(),
                    &Url::parse(named).unwrap(),
                )
                .get(reqwest::header::AUTHORIZATION)
                .map(|value| value.to_str().unwrap().to_string())
            };
            let rule = [(
                "https://portmirror.example.com/",
                "https://portmirror.example.com:8443/",
            )];
            let named = "https://portmirror.example.com/x";
            let request = "https://portmirror.example.com:8443/x";
            // a bare-host entry was written for the server the request was meant for
            set(&rule, &["portmirror.example.com"]);
            assert_eq!(header(request, named), None);
            set(&rule, &["portmirror.example.com:8443"]);
            assert_eq!(header(request, named).as_deref(), Some("Bearer tok"));
            // HTTPS to HTTP on the same host sends nothing, even for an entry naming the port
            let downgrade = [(
                "https://portmirror.example.com/",
                "http://portmirror.example.com:8080/",
            )];
            set(&downgrade, &["portmirror.example.com:8080"]);
            assert_eq!(header("http://portmirror.example.com:8080/x", named), None);
        });
    }
}
