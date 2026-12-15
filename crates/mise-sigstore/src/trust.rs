use super::*;

type TufMirror = (String, Option<HeaderValue>);

static TUF_URL_OVERRIDE: std::sync::RwLock<Option<String>> = std::sync::RwLock::new(None);

tokio::task_local! {
    static TUF_MIRROR: Option<TufMirror>;
}

/// Override the Sigstore public-good TUF URL (e.g. a mirror derived from mise's
/// `settings.url_replacements`). Passing a mirror URL still bootstraps from the
/// embedded production root ([`SigstoreInstance::tuf_root`]), so a mirror cannot forge
/// the chain of trust — TUF verifies all fetched metadata against that pinned
/// root. Passing `None` restores the default behavior.
pub fn set_tuf_url(url: Option<String>) {
    *TUF_URL_OVERRIDE.write().unwrap_or_else(|e| e.into_inner()) = url;
}

/// Bind the public-good TUF route and mirror-only authorization to one future.
/// A scoped `None` uses the default rather than the legacy URL override.
pub async fn with_tuf_mirror<F: Future>(
    mirror: Option<(String, Option<HeaderValue>)>,
    verification: F,
) -> F::Output {
    TUF_MIRROR.scope(mirror, verification).await
}

fn current_tuf_mirror() -> Option<TufMirror> {
    TUF_MIRROR.try_with(Clone::clone).unwrap_or_else(|_| {
        TUF_URL_OVERRIDE
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|url| (url.clone(), None))
    })
}

/// Build the [`TufConfig`] for the Sigstore public-good root, honoring an
/// optional URL override.
pub(crate) fn select_tuf_config(
    mirror: Option<(String, Option<HeaderValue>)>,
) -> Result<TufConfig> {
    let config = match mirror {
        // SECURITY: pin the embedded production root even when fetching from a
        // mirror. A custom URL has no embedded-root fallback, and the mirror
        // serves identical TUF content; bootstrapping with the production root
        // means every metadata file is verified against the canonical root.
        Some((url, fallback)) => {
            let (url, credentials) = credentials_as_header(url)?;
            let config = TufConfig::custom(
                url,
                TufBootstrap::trusted(SigstoreInstance::PublicGood.tuf_root()),
            );
            with_http_client(config, credentials.or(fallback))?
        }
        // Equivalent to `TrustedRoot::production()` (which is itself
        // `from_tuf(TufConfig::production())`) — the default path is unchanged.
        None => with_http_client(TufConfig::production(), None)?,
    };
    Ok(config)
}

/// The TUF client picks its own HTTP client unless it is given one. That one
/// connects over either IP family, sends no mirror credentials, and cannot fall
/// back to the bundled roots when the system has no CA certificates, so
/// `config` always gets mise's.
pub(crate) fn with_http_client(
    config: TufConfig,
    credentials: Option<HeaderValue>,
) -> Result<TufConfig> {
    Ok(config.with_http_client(tuf_http_client(credentials)?))
}

/// Move a mirror URL's userinfo (a `url_replacements` target such as
/// `https://user:password@mirror/tuf`) into an `Authorization` header value.
/// The TUF client names its cache directory after the URL it is given and
/// repeats the URL in its errors, so it must only ever see the URL without it.
fn credentials_as_header(url: String) -> Result<(String, Option<HeaderValue>)> {
    let Ok(mut parsed) = reqwest::Url::parse(&url) else {
        return Ok((url, None));
    };
    if parsed.username().is_empty() && parsed.password().is_none() {
        return Ok((url, None));
    }
    let decode = |s: &str| {
        percent_encoding::percent_decode_str(s)
            .decode_utf8()
            .map(|s| s.into_owned())
            .map_err(|e| {
                AttestationError::TrustRoot(format!("invalid credentials in TUF URL: {e}"))
            })
    };
    let user = decode(parsed.username())?;
    let password = decode(parsed.password().unwrap_or_default())?;
    let basic = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
    let mut value = HeaderValue::from_str(&format!("Basic {basic}"))
        .map_err(|e| AttestationError::TrustRoot(e.to_string()))?;
    value.set_sensitive(true);
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    Ok((parsed.to_string(), Some(value)))
}

/// The TUF client's own default HTTP client (the same timeouts, so a mirror
/// cannot hang the refresh), plus the mirror's credentials. An authenticated
/// request may only redirect within the same origin.
fn tuf_http_client(credentials: Option<HeaderValue>) -> Result<reqwest::Client> {
    let mut headers = HeaderMap::new();
    let authenticated = credentials.is_some();
    if let Some(mut credentials) = credentials {
        credentials.set_sensitive(true);
        headers.insert(AUTHORIZATION, credentials);
    }
    mise_tls::build_client(|| {
        let mut client = reqwest::Client::builder();
        if authenticated {
            client = client.redirect(reqwest::redirect::Policy::custom(|attempt| {
                if let Some(original) = attempt.previous().first()
                    && original.origin() != attempt.url().origin()
                {
                    return attempt
                        .error("refusing cross-origin redirect for authenticated TUF mirror");
                }
                reqwest::redirect::Policy::default().redirect(attempt)
            }));
        }
        client
            .default_headers(headers.clone())
            .connect_timeout(Duration::from_secs(30))
            .read_timeout(Duration::from_secs(60))
            .timeout(Duration::from_secs(120))
            .user_agent(sigstore_verify::types::USER_AGENT)
    })
    .map_err(|e| AttestationError::TrustRoot(model::error_chain(&e)))
}

pub(crate) async fn production_trusted_root() -> Result<TrustedRoot> {
    TrustedRoot::from_tuf(select_tuf_config(current_tuf_mirror())?)
        .await
        .map_err(|e| AttestationError::TrustRoot(model::error_chain(&e)))
}

pub(crate) fn github_embedded_trusted_root() -> Result<TrustedRoot> {
    Ok(TrustedRoot::from_embedded(SigstoreInstance::GitHub)?)
}

pub(crate) async fn github_tuf_trusted_root() -> Result<TrustedRoot> {
    TrustedRoot::from_tuf(with_http_client(TufConfig::github(), None)?)
        .await
        .map_err(|e| AttestationError::TrustRoot(model::error_chain(&e)))
}

/// Per-process cache so we only fetch the Sigstore TUF root or parse the
/// GitHub trusted roots once per `verify_*` invocation. Each is loaded lazily:
/// GitHub bundles use the embedded root first and only fetch GitHub's TUF root
/// after an embedded-root verification failure.
///
/// A TUF root that could not be loaded is cached too. Callers ask for a root
/// once per bundle or provenance line, and whoever serves those picks how many
/// there are, so a failed refresh must not be repeated for each of them.
#[derive(Default)]
pub(crate) struct TrustRoots {
    sigstore: Option<TufRoot>,
    pub(crate) github_embedded: Option<TrustedRoot>,
    pub(crate) github_tuf: Option<TufRoot>,
}

/// The outcome of loading a TUF trust root: the root, or the message of the
/// [`AttestationError::TrustRoot`] it failed with.
type TufRoot = std::result::Result<TrustedRoot, String>;

/// The root in `slot`, which `load` fills on the first call only, whether it
/// succeeds or fails.
pub(crate) async fn load_once(
    slot: &mut Option<TufRoot>,
    load: impl Future<Output = Result<TrustedRoot>>,
) -> Result<&TrustedRoot> {
    if slot.is_none() {
        *slot = Some(load.await.map_err(|e| match e {
            AttestationError::TrustRoot(message) => message,
            e => e.to_string(),
        }));
    }
    slot.as_ref()
        .unwrap()
        .as_ref()
        .map_err(|message| AttestationError::TrustRoot(message.clone()))
}

impl TrustRoots {
    /// Roots with the public Sigstore root already loaded, so a test verifies
    /// against the embedded copy instead of fetching it over TUF.
    #[cfg(test)]
    pub(crate) fn with_sigstore_root(root: TrustedRoot) -> Self {
        Self {
            sigstore: Some(Ok(root)),
            ..Default::default()
        }
    }

    pub(crate) async fn sigstore_root(&mut self) -> Result<&TrustedRoot> {
        load_once(&mut self.sigstore, production_trusted_root()).await
    }

    pub(crate) fn github_embedded_root(&mut self) -> Result<&TrustedRoot> {
        if self.github_embedded.is_none() {
            self.github_embedded = Some(github_embedded_trusted_root()?);
        }
        Ok(self.github_embedded.as_ref().unwrap())
    }

    pub(crate) async fn github_tuf_root(&mut self) -> Result<&TrustedRoot> {
        load_once(&mut self.github_tuf, github_tuf_trusted_root()).await
    }
}

pub(crate) fn verify_signer_workflow_identity(
    identity: Option<&str>,
    signer_workflow: Option<&str>,
) -> Result<()> {
    let Some(expected) = signer_workflow else {
        return Ok(());
    };
    let Some(identity) = identity.filter(|identity| !identity.is_empty()) else {
        return Err(AttestationError::WorkflowMismatch(format!(
            "expected '{expected}', found no certificate identity"
        )));
    };
    if !identity_ends_with_workflow(identity, expected) {
        return Err(AttestationError::WorkflowMismatch(format!(
            "expected '{expected}', found certificate identity: {identity:?}"
        )));
    }
    Ok(())
}

/// Whether the workflow path in a certificate identity ends with `expected`.
///
/// The identity is `https://github.com/<owner>/<repo>/<workflow path>@<ref>`.
/// `expected` may be the workflow file alone or include the repository, so it
/// must match a whole trailing run of path segments. Matching anywhere in the
/// identity would accept a longer file name (`release.yml.evil.yml`) or text in
/// the ref, which the signer controls.
fn identity_ends_with_workflow(identity: &str, expected: &str) -> bool {
    if expected.is_empty() {
        return false;
    }
    // A GitHub Actions ref always starts with `refs/`, and a workflow file name
    // cannot contain `/`, so the first `@refs/` is the real boundary even when the
    // file name contains `@`. Anything else falls back to the first `@`.
    let path = identity
        .split_once("@refs/")
        .or_else(|| identity.split_once('@'))
        .map_or(identity, |(path, _)| path);
    let Some(prefix) = path.strip_suffix(expected) else {
        return false;
    };
    prefix.is_empty() || prefix.ends_with('/') || expected.starts_with('/')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn overlapping_tuf_verifications_keep_their_own_mirror_authorization() {
        let url = "https://mirror.example.test/tuf".to_string();
        let authorized = Some(HeaderValue::from_static("Basic dGVzdDp0ZXN0"));
        let check = |authorization: Option<HeaderValue>| {
            let mirror = (url.clone(), authorization);
            with_tuf_mirror(Some(mirror.clone()), async move {
                assert_eq!(current_tuf_mirror(), Some(mirror.clone()));
                tokio::task::yield_now().await;
                assert_eq!(current_tuf_mirror(), Some(mirror));
            })
        };
        tokio::join!(check(authorized), check(None));
        assert!(TUF_MIRROR.try_with(|_| ()).is_err());
    }
}
