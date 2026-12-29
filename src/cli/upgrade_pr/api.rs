//! Requests with a token that no other server may get.

use jdx_err::{Result, WrapErr, bail};
use reqwest::{Method, StatusCode};
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::REMOTE;

/// The API of a `service`, such as "GitLab", with the `token` for the server.
pub(super) struct Api<'a> {
    pub service: &'a str,
    pub token: String,
}

impl Api<'_> {
    /// Sends a request and returns the answer's status and text, whatever it
    /// is. A redirect is not followed: it can lead to another server, which
    /// must not get the token, or to where the repository moved, which git and
    /// the rest of the run would not know.
    pub(super) async fn send(
        &self,
        method: Method,
        url: url::Url,
        body: Option<Value>,
    ) -> Result<(StatusCode, String)> {
        let service = self.service;
        let mut request = crate::http::HTTP
            .without_redirects()?
            .request(method.clone(), url.clone())
            .header(
                reqwest::header::AUTHORIZATION,
                mise_util::tokens::bearer_header(service, &self.token)?,
            );
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request
            .send()
            .await
            .wrap_err_with(|| format!("{method} {url}"))?;
        let status = response.status();
        if status.is_redirection() {
            bail!(
                "{service} answered {status} to {method} {url}, so the repository may have moved; set the {REMOTE} remote to its address"
            );
        }
        Ok((status, response.text().await?))
    }

    /// [`Self::send`], and reads the answer to a request that worked.
    pub(super) async fn request<T: DeserializeOwned>(
        &self,
        method: Method,
        url: url::Url,
        body: Option<Value>,
    ) -> Result<T> {
        let (status, text) = self.send(method.clone(), url.clone(), body).await?;
        let service = self.service;
        if !status.is_success() {
            bail!("{service} answered {status} to {method} {url}: {text}");
        }
        serde_json::from_str(&text)
            .wrap_err_with(|| format!("reading {service}'s answer to {method} {url}"))
    }
}
