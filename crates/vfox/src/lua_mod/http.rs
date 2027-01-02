use std::future::Future;

use mlua::{BorrowedStr, ExternalResult, Lua, MultiValue, Result, Table, Value};
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue};
use reqwest::{RequestBuilder, Response};
use url::Url;

use crate::http::{
    HttpCancellation, choose_github_token, client, download_to_file, http_cancellation,
    http_retry_attempts, is_transient, retry_delay, should_retry_status, text_limited,
};

/// The `nil, err` result of the `try_*` functions.
fn try_failure(lua: &Lua, err: String) -> Result<MultiValue> {
    Ok(MultiValue::from_vec(vec![
        Value::Nil,
        Value::String(lua.create_string(err)?),
    ]))
}

async fn cancel_on_interrupt<T, F>(operation: F) -> Result<T>
where
    F: Future<Output = std::result::Result<T, reqwest::Error>>,
{
    let mut cancellation = http_cancellation().subscribe();
    cancel_on_signal(operation, cancellation.cancelled()).await
}

async fn cancel_on_signal<T, F, C>(operation: F, cancelled: C) -> Result<T>
where
    F: Future<Output = std::result::Result<T, reqwest::Error>>,
    C: Future<Output = ()>,
{
    tokio::select! {
        result = operation => result.into_lua_err(),
        () = cancelled => Err(mlua::Error::runtime("interrupted")),
    }
}

async fn send_with_retry(builder: RequestBuilder) -> std::result::Result<Response, reqwest::Error> {
    let url = builder
        .try_clone()
        .and_then(|b| b.build().ok())
        .map(|r| r.url().to_string())
        .unwrap_or_default();
    let Some(template) = builder.try_clone() else {
        return builder.send().await;
    };

    let attempts = http_retry_attempts().max(1);
    for attempt in 0..attempts {
        let response = template
            .try_clone()
            .expect("cloned request builder should remain cloneable")
            .send()
            .await;

        let transient_err: Option<String> = match response {
            Ok(resp) if should_retry_status(resp.status()) && attempt + 1 < attempts => {
                Some(format!("HTTP {}", resp.status()))
            }
            Ok(resp) => return Ok(resp),
            Err(err) if is_transient(&err) && attempt + 1 < attempts => Some(err.to_string()),
            Err(err) => return Err(err),
        };

        if let Some(msg) = transient_err {
            let delay = retry_delay(attempt);
            log::warn!(
                "HTTP {} attempt {} failed (transient): {}; retrying in {:?}",
                url,
                attempt + 1,
                msg,
                delay
            );
            tokio::time::sleep(delay).await;
        }
    }

    unreachable!("retry loop should always return a response or error")
}

pub(crate) fn mod_http(lua: &Lua) -> Result<()> {
    let package: Table = lua.globals().get("package")?;
    let loaded: Table = package.get("loaded")?;
    loaded.set(
        "http",
        lua.create_table_from(vec![
            (
                "request",
                lua.create_async_function(|lua, input| async move { request(&lua, input).await })?,
            ),
            (
                "try_request",
                lua.create_async_function(|lua, input| async move {
                    match request(&lua, input).await {
                        Ok(response) => Ok(MultiValue::from_vec(vec![
                            Value::Table(response),
                            Value::Nil,
                        ])),
                        Err(err) => try_failure(&lua, err.to_string()),
                    }
                })?,
            ),
            (
                "get",
                lua.create_async_function(|lua: mlua::Lua, input| async move {
                    get(&lua, input).await
                })?,
            ),
            (
                "try_get",
                lua.create_async_function(|lua: mlua::Lua, input| async move {
                    try_get(&lua, input).await
                })?,
            ),
            (
                "head",
                lua.create_async_function(|lua: mlua::Lua, input| async move {
                    head(&lua, input).await
                })?,
            ),
            (
                "try_head",
                lua.create_async_function(|lua: mlua::Lua, input| async move {
                    try_head(&lua, input).await
                })?,
            ),
            (
                "download_file",
                lua.create_async_function(|lua: mlua::Lua, input| async move {
                    download_file(&lua, input).await
                })?,
            ),
            (
                "try_download_file",
                lua.create_async_function(|lua: mlua::Lua, input| async move {
                    try_download_file(&lua, input).await
                })?,
            ),
        ])?,
    )
}

fn into_headers(table: &Table) -> Result<HeaderMap> {
    let mut map = HeaderMap::new();
    for entry in table.pairs::<BorrowedStr, BorrowedStr>() {
        let (k, v) = entry?;
        map.insert(
            HeaderName::from_bytes(k.as_bytes()).into_lua_err()?,
            HeaderValue::from_str(&v).into_lua_err()?,
        );
    }
    Ok(map)
}

/// The GitHub token for a request to the API at `host`.
fn github_token(lua: &Lua, host: &str) -> Option<String> {
    github_token_with_env(lua, host, &|key| std::env::var(key).ok())
}

fn github_token_with_env(
    lua: &Lua,
    host: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    let resolver = lua
        .named_registry_value::<mlua::Function>("github_token_fn")
        .ok();
    // The resolver is asked about the host of this request: the token for
    // github.com is not the token for `api.<tenant>.ghe.com`.
    let resolve = resolver
        .as_ref()
        .map(|resolver| move || resolver.call::<String>(host).ok());
    let configured = lua.named_registry_value::<String>("github_token").ok();
    choose_github_token(
        resolve
            .as_ref()
            .map(|resolve| resolve as &dyn Fn() -> Option<String>),
        configured.as_deref(),
        env,
    )
}

fn add_default_headers(lua: &Lua, url: &str, mut headers: HeaderMap) -> HeaderMap {
    if headers.contains_key(AUTHORIZATION) {
        return headers;
    }

    let Ok(url) = Url::parse(url) else {
        return headers;
    };

    let Some(host) = url.host_str() else {
        return headers;
    };

    // Only attach auth to GitHub REST API URLs. Sending auth to github.com
    // release-download URLs causes GitHub to 302 to objects.githubusercontent.com
    // (instead of the public release-assets host), which then 401s once
    // reqwest strips the Authorization header on the cross-origin redirect.
    // Mirrors src/github.rs::is_github_api_url. The token is looked up by host
    // alone, so it goes only to that API over https on the default port, never
    // in clear text or to another port of the host.
    let is_api = url.scheme() == "https"
        && url.port().is_none()
        && (host == "api.github.com" || (host.starts_with("api.") && host.ends_with(".ghe.com")));

    if is_api && let Some(token) = github_token(lua, host) {
        if let Ok(value) = HeaderValue::from_str(&format!("Bearer {token}")) {
            headers.insert(AUTHORIZATION, value);
        }
        headers.insert(
            "x-github-api-version",
            HeaderValue::from_static("2022-11-28"),
        );
    }

    headers
}

fn add_default_headers_for_request(
    lua: &Lua,
    original_url: &str,
    request_url: &str,
    headers: HeaderMap,
) -> HeaderMap {
    let same_origin = Url::parse(original_url)
        .ok()
        .zip(Url::parse(request_url).ok())
        .is_some_and(|(original, request)| original.origin() == request.origin());

    // Do not forward credentials selected for the original origin, but retain
    // non-sensitive plugin headers that may be required by the replacement.
    let headers = if !same_origin {
        headers
            .iter()
            .filter(|(name, _)| !is_sensitive_header(name))
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect()
    } else {
        add_default_headers(lua, original_url, headers)
    };

    add_resolved_headers(lua, request_url, original_url, headers)
}

/// Adds the headers the resolver gives for a request to `url`, which the plugin named as
/// `original_url`, unless the request already sets them.
fn add_resolved_headers(
    lua: &Lua,
    url: &str,
    original_url: &str,
    mut headers: HeaderMap,
) -> HeaderMap {
    let Ok(resolver) =
        lua.named_registry_value::<mlua::Function>(crate::http::HTTP_HEADERS_RESOLVER_REGISTRY_KEY)
    else {
        return headers;
    };
    let Ok(table) = resolver.call::<Table>((url, original_url)) else {
        return headers;
    };
    let Ok(resolved) = into_headers(&table) else {
        return headers;
    };
    for (name, value) in resolved {
        if let Some(name) = name {
            headers.entry(name).or_insert(value);
        }
    }
    headers
}

fn is_sensitive_header(name: &HeaderName) -> bool {
    let name = name.as_str();
    let normalized: String = name.chars().filter(|c| c.is_ascii_alphanumeric()).collect();

    matches!(
        name,
        "authorization"
            | "cookie"
            | "cookie2"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "set-cookie"
            | "www-authenticate"
    ) || normalized.ends_with("auth")
        || [
            "accesskey",
            "accesstoken",
            "apikey",
            "apitoken",
            "authtoken",
            "authentication",
            "authorization",
            "bearertoken",
            "credential",
            "githubtoken",
            "gitlabtoken",
            "idtoken",
            "privatekey",
            "privatetoken",
            "refreshtoken",
            "secret",
            "secretkey",
            "sessionid",
            "sessionkey",
            "sessiontoken",
            "subscriptionkey",
            "vaulttoken",
        ]
        .iter()
        .any(|marker| normalized.contains(marker))
}

fn rewrite_url(lua: &Lua, url: &str) -> Result<String> {
    match lua.named_registry_value::<mlua::Function>(crate::http::URL_REWRITER_REGISTRY_KEY) {
        Ok(rewriter) => rewriter.call(url),
        Err(_) => Ok(url.to_string()),
    }
}

async fn text_response(
    lua: &Lua,
    resp: Response,
    mut cancellation: crate::http::HttpCancellationReceiver,
) -> Result<Table> {
    let t = lua.create_table()?;
    t.set("status_code", resp.status().as_u16())?;
    t.set("headers", get_headers(lua, resp.headers())?)?;
    let body = cancel_on_signal(text_limited(resp), cancellation.cancelled())
        .await?
        .map_err(mlua::Error::RuntimeError)?;
    t.set("body", body)?;
    Ok(t)
}

async fn request(lua: &Lua, input: Value) -> Result<Table> {
    let mut cancellation = http_cancellation().subscribe();
    let Value::Table(input) = input else {
        return Err(mlua::Error::runtime("http.request expects a table"));
    };
    let method = match input.get::<String>("method")?.to_ascii_uppercase().as_str() {
        "POST" => reqwest::Method::POST,
        "PUT" => reqwest::Method::PUT,
        "DELETE" => reqwest::Method::DELETE,
        _ => return Err(mlua::Error::runtime("expected POST, PUT or DELETE")),
    };
    let url: String = input.get("url")?;
    let target = Url::parse(&rewrite_url(lua, &url)?).into_lua_err()?;
    // A body can itself carry credentials. Dropping sensitive headers as for
    // GET would not be enough to make a cross-origin replacement safe.
    if target.origin() != Url::parse(&url).into_lua_err()?.origin() {
        return Err(mlua::Error::runtime(
            "http.request cannot change origin through url_replacements",
        ));
    }
    let client = crate::http::write_client().map_err(mlua::Error::RuntimeError)?;
    let mut builder = client.request(method, target);
    // Writes require explicit authorization, even on the GitHub API.
    if let Some(headers) = input.get::<Option<Table>>("headers")? {
        builder = builder.headers(into_headers(&headers)?);
    }
    if let Some(body) = input.get::<Option<mlua::LuaString>>("body")? {
        builder = builder.body(body.as_bytes().to_vec());
    }
    if let Some(seconds) = input.get::<Option<f64>>("timeout")? {
        let timeout = std::time::Duration::try_from_secs_f64(seconds)
            .ok()
            .filter(|d| !d.is_zero() && std::time::Instant::now().checked_add(*d).is_some())
            .ok_or_else(|| mlua::Error::runtime("expected a positive timeout in seconds"))?;
        builder = builder.timeout(timeout);
    }
    let resp = cancel_on_signal(builder.send(), cancellation.cancelled()).await?;
    text_response(lua, resp, cancellation).await
}

async fn get(lua: &Lua, input: Table) -> Result<Table> {
    get_with_cancellation(lua, input, http_cancellation()).await
}

async fn get_with_cancellation(
    lua: &Lua,
    input: Table,
    cancellation: &HttpCancellation,
) -> Result<Table> {
    let mut cancellation = cancellation.subscribe();
    let url: String = input.get("url").into_lua_err()?;
    let headers = match input.get::<Option<Table>>("headers").into_lua_err()? {
        Some(tbl) => into_headers(&tbl)?,
        None => HeaderMap::default(),
    };
    let request_url = rewrite_url(lua, &url)?;
    let headers = add_default_headers_for_request(lua, &url, &request_url, headers);
    let client = client().map_err(mlua::Error::RuntimeError)?;
    let resp = cancel_on_signal(
        send_with_retry(client.get(&request_url).headers(headers)),
        cancellation.cancelled(),
    )
    .await?;
    text_response(lua, resp, cancellation).await
}

async fn download_file(lua: &Lua, input: MultiValue) -> Result<()> {
    let t: &Table = input.iter().next().unwrap().as_table().unwrap();
    let url: String = t.get("url").into_lua_err()?;
    let headers = match t.get::<Option<Table>>("headers").into_lua_err()? {
        Some(tbl) => into_headers(&tbl)?,
        None => HeaderMap::default(),
    };
    let request_url = rewrite_url(lua, &url)?;
    let headers = add_default_headers_for_request(lua, &url, &request_url, headers);
    let path: String = input.iter().nth(1).unwrap().to_string()?;
    let client = client().map_err(mlua::Error::RuntimeError)?;
    // Create the parent directory so plugins don't have to shell out to `mkdir`
    // before downloading into a fresh install path.
    if let Some(parent) = std::path::Path::new(&path).parent() {
        tokio::fs::create_dir_all(parent).await.into_lua_err()?;
    }
    // Retry the whole flow (request + body) so a mid-stream drop restarts the
    // download instead of failing.
    cancel_on_interrupt(download_to_file(
        &request_url,
        std::path::Path::new(&path),
        None,
        || async {
            client
                .get(&request_url)
                .headers(headers.clone())
                .send()
                .await
                .map(Some)
        },
    ))
    .await?
    .into_lua_err()?;
    Ok(())
}

async fn head(lua: &Lua, input: Table) -> Result<Table> {
    let url: String = input.get("url").into_lua_err()?;
    let headers = match input.get::<Option<Table>>("headers").into_lua_err()? {
        Some(tbl) => into_headers(&tbl)?,
        None => HeaderMap::default(),
    };
    let request_url = rewrite_url(lua, &url)?;
    let headers = add_default_headers_for_request(lua, &url, &request_url, headers);
    let client = client().map_err(mlua::Error::RuntimeError)?;
    let resp =
        cancel_on_interrupt(send_with_retry(client.head(&request_url).headers(headers))).await?;
    let t = lua.create_table()?;
    t.set("status_code", resp.status().as_u16())?;
    t.set("headers", get_headers(lua, resp.headers())?)?;
    Ok(t)
}

async fn try_get(lua: &Lua, input: Table) -> Result<MultiValue> {
    try_get_with_cancellation(lua, input, http_cancellation()).await
}

async fn try_get_with_cancellation(
    lua: &Lua,
    input: Table,
    cancellation: &HttpCancellation,
) -> Result<MultiValue> {
    let mut cancellation = cancellation.subscribe();
    let url: String = input.get("url").into_lua_err()?;
    let headers = match input.get::<Option<Table>>("headers").into_lua_err()? {
        Some(tbl) => into_headers(&tbl)?,
        None => HeaderMap::default(),
    };
    let request_url = rewrite_url(lua, &url)?;
    let headers = add_default_headers_for_request(lua, &url, &request_url, headers);
    let client = match client() {
        Ok(client) => client,
        Err(e) => return try_failure(lua, e),
    };
    let resp = match cancel_on_signal(
        send_with_retry(client.get(&request_url).headers(headers)),
        cancellation.cancelled(),
    )
    .await
    {
        Ok(resp) => resp,
        Err(e) => {
            return Ok(MultiValue::from_vec(vec![
                Value::Nil,
                Value::String(lua.create_string(e.to_string())?),
            ]));
        }
    };
    let t = lua.create_table()?;
    t.set("status_code", resp.status().as_u16())?;
    t.set("headers", get_headers(lua, resp.headers())?)?;
    match cancel_on_signal(text_limited(resp), cancellation.cancelled()).await {
        Ok(Ok(body)) => t.set("body", body)?,
        Ok(Err(e)) => return try_failure(lua, e),
        Err(e) => {
            return Ok(MultiValue::from_vec(vec![
                Value::Nil,
                Value::String(lua.create_string(e.to_string())?),
            ]));
        }
    }
    Ok(MultiValue::from_vec(vec![Value::Table(t), Value::Nil]))
}

async fn try_head(lua: &Lua, input: Table) -> Result<MultiValue> {
    let url: String = input.get("url").into_lua_err()?;
    let headers = match input.get::<Option<Table>>("headers").into_lua_err()? {
        Some(tbl) => into_headers(&tbl)?,
        None => HeaderMap::default(),
    };
    let request_url = rewrite_url(lua, &url)?;
    let headers = add_default_headers_for_request(lua, &url, &request_url, headers);
    let client = match client() {
        Ok(client) => client,
        Err(e) => return try_failure(lua, e),
    };
    let resp = match cancel_on_interrupt(send_with_retry(
        client.head(&request_url).headers(headers),
    ))
    .await
    {
        Ok(resp) => resp,
        Err(e) => {
            return Ok(MultiValue::from_vec(vec![
                Value::Nil,
                Value::String(lua.create_string(e.to_string())?),
            ]));
        }
    };
    let t = lua.create_table()?;
    t.set("status_code", resp.status().as_u16())?;
    t.set("headers", get_headers(lua, resp.headers())?)?;
    Ok(MultiValue::from_vec(vec![Value::Table(t), Value::Nil]))
}

async fn try_download_file(lua: &Lua, input: MultiValue) -> Result<MultiValue> {
    let t = match input.front().and_then(|v| v.as_table()) {
        Some(t) => t,
        None => {
            return Ok(MultiValue::from_vec(vec![
                Value::Nil,
                Value::String(lua.create_string("first argument must be a table")?),
            ]));
        }
    };
    let url: String = t.get("url").into_lua_err()?;
    let headers = match t.get::<Option<Table>>("headers").into_lua_err()? {
        Some(tbl) => into_headers(&tbl)?,
        None => HeaderMap::default(),
    };
    let request_url = rewrite_url(lua, &url)?;
    let headers = add_default_headers_for_request(lua, &url, &request_url, headers);
    let path = match input.get(1).and_then(|v| v.to_string().ok()) {
        Some(p) => p,
        None => {
            return Ok(MultiValue::from_vec(vec![
                Value::Nil,
                Value::String(lua.create_string("second argument must be a string path")?),
            ]));
        }
    };
    let client = match client() {
        Ok(client) => client,
        Err(e) => return try_failure(lua, e),
    };
    // Create the parent directory so plugins don't have to shell out to `mkdir`
    // before downloading into a fresh install path.
    if let Some(parent) = std::path::Path::new(&path).parent()
        && let Err(e) = tokio::fs::create_dir_all(parent).await
    {
        return try_failure(lua, e.to_string());
    }
    let downloaded = cancel_on_interrupt(download_to_file(
        &request_url,
        std::path::Path::new(&path),
        None,
        || async {
            client
                .get(&request_url)
                .headers(headers.clone())
                .send()
                .await
                .map(Some)
        },
    ))
    .await;
    match downloaded {
        Ok(Ok(_)) => Ok(MultiValue::from_vec(vec![Value::Boolean(true), Value::Nil])),
        Ok(Err(e)) => try_failure(lua, e.to_string()),
        Err(e) => try_failure(lua, e.to_string()),
    }
}

fn get_headers(lua: &Lua, headers: &reqwest::header::HeaderMap) -> Result<Table> {
    let t = lua.create_table()?;
    for (name, value) in headers.iter() {
        t.set(name.as_str(), lua.create_string(value.as_bytes())?)?;
    }
    Ok(t)
}

#[cfg(test)]
mod tests;
