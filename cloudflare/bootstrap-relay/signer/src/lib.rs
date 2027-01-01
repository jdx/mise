//! Mint a relay-only grant for one ephemeral endpoint. Never expose the
//! project key or allow the caller to select other capabilities.
use iroh_services::{
    ApiSecret,
    caps::{Caps, create_api_token_from_secret_key},
};
use std::time::Duration;
use wasm_bindgen::prelude::*;

#[wasm_bindgen]
pub fn issue(secret: &str, id: &str) -> Option<String> {
    let secret = secret.parse::<ApiSecret>().ok()?;
    let token = create_api_token_from_secret_key(
        secret.secret,
        id.parse().ok()?,
        Duration::from_secs(120),
        Caps::relay_use(),
    );
    Some(
        data_encoding::BASE32_NOPAD
            .encode(&token.encode())
            .to_ascii_lowercase(),
    )
}
