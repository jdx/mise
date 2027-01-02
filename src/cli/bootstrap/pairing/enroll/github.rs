//! Only the offering computer talks to the deploy key API. Never send the
//! GitHub credential (or API error bodies) to the peer.
use jdx_err::{Result, bail, err};
use std::time::Duration;

pub(super) struct Registration {
    pub(super) id: u64,
    api: String,
    client: reqwest::Client,
}

#[derive(serde::Deserialize)]
struct Created {
    id: u64,
    read_only: bool,
    key: String,
}

impl Registration {
    pub(super) async fn create(repo: &str, key: &str, label: &str) -> Result<Self> {
        let (token, _) = mise_util::github::resolve_token("github.com")
            .ok_or_else(|| err!("no local GitHub credential"))?;
        let api = format!("https://api.github.com/repos/{repo}/keys");
        let mut headers = reqwest::header::HeaderMap::new();
        let mut authorization = reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))?;
        authorization.set_sensitive(true);
        headers.insert(reqwest::header::AUTHORIZATION, authorization);
        let client = mise_tls::build_client(|| {
            reqwest::Client::builder()
                .default_headers(headers.clone())
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(20))
                .user_agent("mise-bootstrap")
        })?;
        let result = client
            .post(&api)
            .json(&serde_json::json!({
                "title": format!("mise bootstrap {label}"),"key":key,"read_only":true
            }))
            .send()
            .await?;
        if result.status() != reqwest::StatusCode::CREATED {
            bail!("GitHub declined deploy key creation ({})", result.status());
        }
        let created: Created = result.json().await?;
        let grant = Self {
            id: created.id,
            api,
            client,
        };
        if !created.read_only || created.key.trim() != key {
            grant.revoke().await?;
            bail!("GitHub returned a different key or access level");
        }
        Ok(grant)
    }

    pub(super) async fn revoke(&self) -> Result<()> {
        let response = self
            .client
            .delete(format!("{}/{}", self.api, self.id))
            .send()
            .await?;
        if response.status() != reqwest::StatusCode::NO_CONTENT {
            bail!(
                "GitHub could not confirm key removal ({})",
                response.status()
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn only_an_explicit_failure_revokes_after_handoff() {
        for receipt in [None, Some(0), Some(1), Some(2)] {
            let (mut setup, mut offer) = tokio::io::duplex(128);
            let mut pending = Some(Registration {
                id: 23,
                api: String::new(),
                client: reqwest::Client::new(),
            });
            if let Some(byte) = receipt {
                setup.write_u8(byte).await.unwrap();
            }
            setup.shutdown().await.unwrap();
            let result = super::super::wait_for_install(&mut offer, Some(23), &mut pending).await;
            assert_eq!(result.is_ok(), receipt == Some(1));
            assert_eq!(pending.is_some(), receipt == Some(0));
            assert_eq!(
                super::super::read::<Option<u64>>(&mut setup).await.unwrap(),
                Some(23)
            );
        }
    }
}
