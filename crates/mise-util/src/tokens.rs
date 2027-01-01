use crate::cmd::{RunningPidGuard, prepare_noninteractive_child};
use crate::env;
use crate::yaml::{self, Value};
use jdx_err::{Result, err};
use mise_settings::Settings;
use reqwest::header::HeaderValue;
use serde::Deserialize;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::LazyLock as Lazy;

use crate::file::path_env_without_shims;

/// Cache for tokens obtained from `credential_command`.
/// Key format is `{provider}:{host}` to avoid cross-provider collisions and
/// preserve host-aware lookups (so different GitHub Enterprise instances
/// still spawn their own helper). Callers are responsible for not walking
/// equivalent hosts (e.g. `github.com` and `api.github.com`) on this path.
static CREDENTIAL_COMMAND_CACHE: Lazy<KeyedCache<Option<String>>> = Lazy::new(Default::default);

/// Cache for tokens obtained from `git credential fill`.
/// Key format is `{provider}:{protocol}://{host}`, so providers do not collide
/// and the origins Git tells apart stay apart.
static GIT_CREDENTIAL_CACHE: Lazy<KeyedCache<Option<GitCredential>>> = Lazy::new(Default::default);

/// Results kept per key for the life of the process. A key's helper runs under that key's own
/// lock, not one shared by every key, so a helper that stalls (a locked keychain, a prompt)
/// holds up only requests for the same entry and not another host's credential lookup.
struct KeyedCache<T>(
    std::sync::Mutex<HashMap<String, std::sync::Arc<std::sync::Mutex<Option<T>>>>>,
);

impl<T> Default for KeyedCache<T> {
    fn default() -> Self {
        Self(Default::default())
    }
}

impl<T: Clone> KeyedCache<T> {
    #[cfg(test)]
    fn get_or_compute(&self, key: &str, compute: impl FnOnce() -> T) -> T {
        self.get_or_compute_if(key, || (compute(), true))
    }

    /// Like [`Self::get_or_compute`], keeping the result only when `compute` says to: a helper
    /// that stalled may answer once it recovers, so that miss is not remembered.
    fn get_or_compute_if(&self, key: &str, compute: impl FnOnce() -> (T, bool)) -> T {
        let slot = self
            .0
            .lock()
            .expect("credential cache mutex poisoned")
            .entry(key.to_string())
            .or_default()
            .clone();
        let mut slot = slot.lock().expect("credential cache entry poisoned");
        if let Some(value) = slot.as_ref() {
            return value.clone();
        }
        let (value, keep) = compute();
        if keep {
            *slot = Some(value.clone());
        }
        value
    }
}

/// What `git credential fill` returned for a host.
#[derive(Clone)]
pub struct GitCredential {
    pub username: Option<String>,
    pub password: String,
}

#[derive(Deserialize)]
struct HostTokensFile {
    tokens: Option<HashMap<String, HostTokenEntry>>,
}

#[derive(Deserialize)]
struct HostTokenEntry {
    token: Option<String>,
}

pub fn parse_tokens_toml(contents: &str) -> Option<HashMap<String, String>> {
    let file: HostTokensFile = toml::from_str(contents).ok()?;
    Some(
        file.tokens?
            .into_iter()
            .filter_map(|(host, entry)| {
                // Match the env-var path (`env::scoped_var`), which trims and
                // drops empties: a token with a stray trailing newline is not
                // an HTTP header value.
                let token = entry.token?.trim().to_string();
                if token.is_empty() {
                    return None;
                }
                Some((host, token))
            })
            .collect(),
    )
}

pub fn read_tokens_toml(filename: &str, label: &str) -> Option<HashMap<String, String>> {
    let path = env::MISE_CONFIG_DIR.join(filename);
    let contents = match std::fs::read_to_string(&path) {
        Ok(c) => c,
        Err(e) => {
            trace!("{filename} not readable at {}: {e}", path.display());
            return None;
        }
    };
    match parse_tokens_toml(&contents) {
        Some(tokens) => Some(tokens),
        None => {
            debug!("failed to parse {label} at {}", path.display());
            None
        }
    }
}

/// Get a token by running a provider-specific `credential_command`.
///
/// The host and provider are passed through `MISE_CREDENTIAL_HOST` and
/// `MISE_CREDENTIAL_PROVIDER`. Results are cached per `{provider}:{host}`
/// for the lifetime of the process — repeated calls for the same host
/// reuse the cached value (positive or negative).
pub fn get_credential_command_token(provider: &str, cmd: &str, host: &str) -> Option<String> {
    // The host is often that of a URL chosen by a project's config or a
    // server's response, and a URL host may contain `&`, `;`, `"`, `$`, `(`
    // and more. The helper is a shell command line: `cmd` expands
    // `%MISE_CREDENTIAL_HOST%` before it parses the line, and a helper that
    // hands the host to another shell parses it again.
    if !is_plain_host(host) {
        debug!("{provider} credential_command skipped: {host:?} is not a plain host name");
        return None;
    }

    if credential_command_uses_legacy_host_arg(cmd) {
        deprecated_at!(
            "2026.11.0",
            "2027.11.0",
            "credential-command-shell-arg",
            "Use MISE_CREDENTIAL_HOST instead of $1/${{1}} in {provider} credential_command"
        );
    }

    CREDENTIAL_COMMAND_CACHE.get_or_compute_if(&format!("{provider}:{host}"), || {
        run_credential_command(provider, cmd, host)
    })
}

fn run_credential_command(provider: &str, cmd: &str, host: &str) -> (Option<String>, bool) {
    let Some(mut command) = credential_command_process(provider, cmd, host) else {
        return (None, true);
    };
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let ran = run_with_deadline(command, None, HELPER_DEADLINE);
    let keep = !matches!(ran, Err(HelperStop::TimedOut));
    let result = ran.ok().and_then(|output| {
        if !output.status.success() {
            if let Ok(err) = String::from_utf8(output.stderr)
                && !err.trim().is_empty()
            {
                debug!("{provider} credential_command stderr: {}", err.trim());
            }
            return None;
        }
        String::from_utf8(output.stdout)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    });

    trace!(
        "{provider} credential_command for {host}: {}",
        if result.is_some() {
            "found"
        } else {
            "not found"
        }
    );
    (result, keep)
}

/// How long a credential helper may run. A stuck keychain or a command waiting on a prompt
/// would otherwise keep the request that asked for the credential, and every request waiting on
/// the same entry, from ever being sent.
const HELPER_DEADLINE: std::time::Duration = std::time::Duration::from_secs(60);

/// How long to wait, once a helper has exited, for the end of its output, which a process it
/// started can hold open. Short in tests, which hold a pipe on purpose.
const PIPE_GRACE: std::time::Duration = if cfg!(test) {
    std::time::Duration::from_millis(200)
} else {
    std::time::Duration::from_secs(2)
};

/// Why a helper gave no output.
#[derive(Debug, PartialEq)]
enum HelperStop {
    /// It was still running at its deadline and was stopped.
    TimedOut,
    /// It could not be started, or its output could not be read.
    Failed,
}

/// [`run_with_deadline`] for a caller that does not care why there is no output.
#[cfg(all(test, unix))]
fn output_with_deadline(
    command: std::process::Command,
    input: Option<&[u8]>,
    deadline: std::time::Duration,
) -> Option<std::process::Output> {
    run_with_deadline(command, input, deadline).ok()
}

/// Run `command` (already given its stdio) with `input` on its stdin, and collect its output,
/// or kill it and report [`HelperStop::TimedOut`] once `deadline` has passed.
fn run_with_deadline(
    mut command: std::process::Command,
    input: Option<&[u8]>,
    deadline: std::time::Duration,
) -> Result<std::process::Output, HelperStop> {
    use HelperStop::Failed;
    use std::io::{Read, Write};
    if input.is_some() {
        command.stdin(std::process::Stdio::piped());
    }
    prepare_noninteractive_child(&mut command);
    let mut child = command.spawn().map_err(|_| Failed)?;
    let running_pid = RunningPidGuard::new(Some(child.id()));
    if let Some(input) = input {
        child
            .stdin
            .take()
            .ok_or(Failed)?
            .write_all(input)
            .map_err(|_| Failed)?;
    }
    // Read each pipe on its own thread so a full pipe never stalls the helper. The bytes go
    // into a buffer the reader and this function share, so what a helper wrote before it
    // exited is kept even when one of its own children holds the pipe open.
    type Drained = std::sync::Arc<(std::sync::Mutex<Vec<u8>>, std::sync::atomic::AtomicBool)>;
    fn drain(mut pipe: impl Read + Send + 'static) -> Drained {
        let shared: Drained = Default::default();
        let writer = shared.clone();
        std::thread::spawn(move || {
            let mut chunk = [0u8; 4096];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => writer.0.lock().unwrap().extend_from_slice(&chunk[..n]),
                    // A signal is not the end of the output.
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
            writer.1.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        shared
    }
    let stdout = child.stdout.take().map(drain);
    let stderr = child.stderr.take().map(drain);
    // A helper that starts other processes leaves them running if only it is killed, so the
    // whole group it runs in goes.
    let stop = |child: &mut std::process::Child| {
        #[cfg(unix)]
        crate::cmd::signal_child_tree(child.id(), nix::sys::signal::Signal::SIGKILL);
        #[cfg(windows)]
        crate::cmd::kill_child_tree(child.id());
        let _ = child.kill();
        let _ = child.wait();
    };
    let start = std::time::Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if start.elapsed() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Ok(None) => {
                debug!("credential helper did not finish within {deadline:?}; stopping it");
                stop(&mut child);
                return Err(HelperStop::TimedOut);
            }
            Err(_) => return Err(Failed),
        }
    };
    // The helper has exited and been reaped: its PID is no longer ours to signal, so the
    // global interruption cleanup must not keep it while the output is collected.
    drop(running_pid);
    // A helper's own child can hold the pipe open after the helper exits: wait a moment for
    // the end of the output, then take what has arrived.
    let until = std::time::Instant::now() + PIPE_GRACE;
    let collect = |drained: Option<Drained>| {
        let Some(drained) = drained else {
            return vec![];
        };
        while !drained.1.load(std::sync::atomic::Ordering::SeqCst)
            && std::time::Instant::now() < until
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        std::mem::take(&mut *drained.0.lock().unwrap())
    };
    Ok(std::process::Output {
        status,
        stdout: collect(stdout),
        stderr: collect(stderr),
    })
}

/// Whether `host` is spelled like a DNS name or an IP address, optionally with
/// a port: no character a shell reads as an operator, a quote or a
/// substitution, and no leading `-` for a program to read as an option.
fn is_plain_host(host: &str) -> bool {
    host.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '[')
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_:[]".contains(&b))
}

/// Build the process that runs a provider `credential_command` (or another
/// user-supplied shell command) with the default inline shell, with the
/// credential environment set. Returns `None` when no shell is configured.
pub(crate) fn credential_command_process(
    provider: &str,
    cmd: &str,
    host: &str,
) -> Option<std::process::Command> {
    credential_command_process_with_path(provider, cmd, host, &path_env_without_shims())
}

/// [`credential_command_process`] with the `PATH` the command runs with, which
/// also decides whether it can run without the shell.
fn credential_command_process_with_path(
    provider: &str,
    cmd: &str,
    host: &str,
    path_without_shims: &std::ffi::OsStr,
) -> Option<std::process::Command> {
    let (program, args) = match credential_command_shell(cmd, host) {
        Some(command) => command,
        None => {
            debug!("{provider} credential_command skipped: default inline shell is empty");
            return None;
        }
    };
    let mut command =
        crate::cmd::command_on_path(&program, path_without_shims, crate::git::detached_git_dir());
    command.args(&args);
    // On Windows, route a `cmd /c <credential-command>` through the verbatim
    // builder so inner double quotes survive (#9355). Other shells and Unix keep
    // the plain Command::new(program).args(args). The command body is the last
    // element of args (see credential_command_shell_from).
    #[cfg(windows)]
    if let Some((body, flags)) = args.split_last()
        && let Some(c) = crate::path::cmd_verbatim_command(&program, flags, body)
    {
        command = c;
    }
    command
        .env("PATH", path_without_shims)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("MISE_CREDENTIAL_HOST", host)
        .env("MISE_CREDENTIAL_PROVIDER", provider);
    // The command is the user's own, but the directory mise runs in may be a
    // project they have not trusted, and programs load code and config from
    // their working directory (`python3 -m`, git, `cmd` looking up `gh`). Run
    // it from the home directory, as `git credential fill` is run below. This
    // comes before `direct_command`, which copies the directory and environment.
    crate::git::detach_git_command(&mut command);
    // The helper's $0/$1 belong to sh, not to a directly executed program.
    if let Some(direct) = crate::inline_command::direct_command(
        &command,
        true,
        cmd,
        &[],
        crate::shells::implicit_inline_shell(),
    ) {
        command = direct;
    }
    Some(command)
}

fn credential_command_shell(cmd: &str, host: &str) -> Option<(String, Vec<String>)> {
    let shell = match crate::shells::default_inline_shell(&Settings::get()) {
        Ok(shell) => shell,
        Err(e) => {
            debug!("failed to parse default inline shell for credential_command: {e}");
            return None;
        }
    };
    credential_command_shell_from(&shell, cmd, host)
}

fn credential_command_shell_from(
    shell: &[String],
    cmd: &str,
    host: &str,
) -> Option<(String, Vec<String>)> {
    let (program, shell_args) = shell.split_first()?;
    let mut args = shell_args.to_vec();
    args.push(cmd.to_string());
    if shell_supports_posix_c_arg_passing(program) {
        args.push("mise-credential-helper".to_string()); // $0
        args.push(host.to_string()); // deprecated $1 compatibility
    }
    Some((program.to_string(), args))
}

fn shell_supports_posix_c_arg_passing(program: &str) -> bool {
    const SHELLS: &[&str] = &["ash", "bash", "dash", "ksh", "sh", "zsh"];
    let basename = program.rsplit(['/', '\\']).next().unwrap_or(program);
    let stem = match basename.rsplit_once('.') {
        Some((stem, ext)) if ext.eq_ignore_ascii_case("exe") => stem,
        _ => basename,
    };
    SHELLS.iter().any(|shell| stem.eq_ignore_ascii_case(shell))
}

fn credential_command_uses_legacy_host_arg(cmd: &str) -> bool {
    cmd.contains("$1") || cmd.contains("${1}")
}

/// The `host` Git keeps a credential under: an IPv6 address in brackets, as in
/// a URL, so that the port that follows stays apart from it.
fn credential_host(host: &str, port: Option<u16>) -> String {
    let host = match host.parse::<std::net::Ipv6Addr>() {
        Ok(address) => format!("[{address}]"),
        Err(_) => host.to_string(),
    };
    match port {
        Some(port) => format!("{host}:{port}"),
        None => host,
    }
}

/// The name `server` has in a file of tokens: its host, with the port unless it
/// is the usual one, as another port can be another service.
pub fn server_key(server: &url::Url) -> Option<String> {
    Some(credential_host(server.host_str()?, server.port()))
}

/// Whether `name`, a key of a file of tokens, is `server`, or with `any_port` a
/// server on the same host.
pub fn names_server(name: &str, server: &url::Url, any_port: bool) -> bool {
    url::Url::parse(&format!("{}://{name}", server.scheme()))
        .is_ok_and(|named| is_same_server(&named, server, any_port))
}

/// Whether both are one server, or with `any_port` on the same host.
pub fn is_same_server(one: &url::Url, other: &url::Url, any_port: bool) -> bool {
    one.host_str() == other.host_str() && (any_port || one.port() == other.port())
}

/// Get a token by running `git credential fill`.
///
/// Git identifies a credential by protocol and by host including any port, so
/// `url`, the request the token is for, supplies both: the credential stored
/// for `https://host` is not the one for `http://host:3000`, and Git would not
/// send it there. `host` is the name to ask about, which a caller may have
/// mapped from the URL's own (`api.github.com` to `github.com`). Without a
/// `url` the question is about `https://<host>`.
///
/// Results are cached per provider and origin so the subprocess is only
/// spawned once.
pub fn get_git_credential_token(
    provider: &str,
    host: &str,
    url: Option<&url::Url>,
) -> Option<String> {
    get_git_credential(provider, host, url, None).map(|credential| credential.password)
}

/// [`get_git_credential_token`] with the user name Git returned too, for
/// callers that send HTTP Basic authentication. `username` is the account a
/// URL names (`https://bob@host/`), which Git is asked for rather than the
/// host's default one.
pub fn get_git_credential(
    provider: &str,
    host: &str,
    url: Option<&url::Url>,
    username: Option<&str>,
) -> Option<GitCredential> {
    // The user name is written into a line of Git's input, so one with a line break would add
    // fields of its own.
    if username.is_some_and(|name| name.contains(['\n', '\r', '\0'])) {
        return None;
    }
    let protocol = url.map_or("https", |url| url.scheme());
    let host = credential_host(host, url.and_then(|url| url.port()));
    let cache_key = match username {
        Some(name) => format!("{provider}:{protocol}://{name}@{host}"),
        None => format!("{provider}:{protocol}://{host}"),
    };
    GIT_CREDENTIAL_CACHE.get_or_compute_if(&cache_key, || {
        run_git_credential_fill(provider, protocol, &host, username)
    })
}

/// Set on the `git credential fill` child so a mise run by a credential helper can tell.
const GIT_CREDENTIAL_FILL_ENV: &str = "__MISE_GIT_CREDENTIAL_FILL";

fn run_git_credential_fill(
    provider: &str,
    protocol: &str,
    host: &str,
    username: Option<&str>,
) -> (Option<GitCredential>, bool) {
    // A helper that is a mise shim (`!~/.local/share/mise/shims/gh auth git-credential`)
    // runs mise again, which may install the tool and ask git for a credential to do so.
    // That second ask would wait on the install lock the first one holds, so a mise started
    // by a helper skips the lookup and downloads unauthenticated.
    if std::env::var_os(GIT_CREDENTIAL_FILL_ENV).is_some() {
        trace!("{provider} git credential fill skipped: already inside one");
        return (None, true);
    }
    let path_without_shims = path_env_without_shims();
    let input = match username {
        Some(name) => format!("protocol={protocol}\nhost={host}\nusername={name}\n\n"),
        None => format!("protocol={protocol}\nhost={host}\n\n"),
    };
    let mut command =
        crate::cmd::command_on_path("git", &path_without_shims, crate::git::detached_git_dir());
    command
        .args(["credential", "fill"])
        .env("PATH", &path_without_shims)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env(GIT_CREDENTIAL_FILL_ENV, "1")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    // A `credential.helper` from the repository mise happens to run in is a
    // shell command chosen by that project; use only the user's own helpers.
    crate::git::detach_git_command(&mut command);
    let ran = run_with_deadline(command, Some(input.as_bytes()), HELPER_DEADLINE);
    let keep = !matches!(ran, Err(HelperStop::TimedOut));
    let result = ran.ok().and_then(|output| {
        if !output.status.success() {
            return None;
        }
        let stdout = String::from_utf8(output.stdout).ok()?;
        let field = |name: &str| {
            stdout
                .lines()
                .find_map(|line| line.strip_prefix(name))
                .map(str::to_string)
        };
        Some(GitCredential {
            // An empty user name is the answer for a helper that stores a bare token.
            username: field("username="),
            password: field("password=").filter(|password| !password.is_empty())?,
        })
    });

    trace!(
        "{provider} git credential fill for {protocol}://{host}: {}",
        if result.is_some() {
            "found"
        } else {
            "not found"
        }
    );
    (result, keep)
}

/// Build an `Authorization: Bearer <token>` header value.
///
/// Tokens reach mise from environment variables, credential helpers, config
/// files and `gh`/`glab` config, so a value containing a character that is
/// illegal in an HTTP header (a newline, say) is a user-configuration problem,
/// not a bug. Returning an error keeps it from aborting the process, and the
/// token never appears in the message.
pub fn bearer_header(provider: &str, token: &str) -> Result<HeaderValue> {
    let mut value = HeaderValue::from_str(format!("Bearer {token}").as_str()).map_err(|_| {
        err!(
            "invalid {provider} token: it contains characters that cannot be sent in an HTTP header (token redacted)"
        )
    })?;
    value.set_sensitive(true);
    Ok(value)
}

pub fn mask_token(token: &str) -> String {
    let len = token.chars().count();
    if len <= 4 {
        "*".repeat(len)
    } else if len <= 8 {
        let prefix: String = token.chars().take(4).collect();
        format!("{prefix}…")
    } else {
        let prefix: String = token.chars().take(4).collect();
        let suffix: String = token.chars().skip(len - 4).collect();
        format!("{prefix}…{suffix}")
    }
}

pub fn yaml_hosts_to_tokens(contents: &str) -> Option<HashMap<String, String>> {
    let doc: Value = yaml::from_str(contents).ok()?;
    let mut out = HashMap::new();
    if let Some(map) = doc.as_mapping() {
        collect_mapping_tokens(map, &mut out);

        if let Some(hosts_value) = map.get(&Value::from("hosts"))
            && let Some(hosts) = hosts_value.as_mapping()
        {
            collect_mapping_tokens(hosts, &mut out);
        }

        if let Some(logins_value) = map.get(&Value::from("logins")) {
            collect_list_tokens(logins_value, &mut out);
        }
    }
    if out.is_empty() { None } else { Some(out) }
}

fn collect_mapping_tokens(map: &yaml::Mapping, out: &mut HashMap<String, String>) {
    for (k, v) in map {
        let Some(host) = k.as_str() else {
            continue;
        };
        let Some(entry) = v.as_mapping() else {
            continue;
        };

        if let Some(token) = token_from_entry(entry) {
            out.insert(host.to_string(), token);
        }
    }
}

fn collect_list_tokens(v: &Value, out: &mut HashMap<String, String>) {
    let Some(entries) = v.as_sequence() else {
        return;
    };
    for entry in entries {
        let Some(map) = entry.as_mapping() else {
            continue;
        };
        let host = map
            .get(&Value::from("name"))
            .and_then(Value::as_str)
            .or_else(|| map.get(&Value::from("host")).and_then(Value::as_str))
            .or_else(|| map.get(&Value::from("url")).and_then(Value::as_str));
        if let (Some(host), Some(token)) = (host, token_from_entry(map)) {
            out.insert(host.to_string(), token);
        }
    }
}

pub(crate) fn token_from_entry(entry: &yaml::Mapping) -> Option<String> {
    ["oauth_token", "token", "access_token", "access-token"]
        .iter()
        .find_map(|k| {
            entry
                .get(&Value::from(*k))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
        })
}

/// First candidate that is a regular file, else `fallback`.
///
/// Forge CLIs (`gh`, `glab`) each keep their config under a platform-dependent directory, and
/// mise probes the plausible ones in priority order. Factored out so that order is one rule with
/// one set of tests instead of a copy per forge — the copies are exactly how the Windows location
/// came to be missing from both.
///
/// `is_file` rather than `exists`: every caller hands the result to `read_to_string`, so a
/// directory that happens to be named `hosts.yml` must not shadow a real config further down the
/// list. Symlinks are followed, so a symlinked config still matches.
pub fn first_existing_file(candidates: Vec<PathBuf>, fallback: PathBuf) -> PathBuf {
    candidates
        .into_iter()
        .find(|p| p.is_file())
        .unwrap_or(fallback)
}

/// `server`, a URL or a host with or without a port, which https is for.
pub fn server_url(server: &str) -> Option<url::Url> {
    let url = match server.contains("://") {
        true => server.to_string(),
        false => format!("https://{server}"),
    };
    url::Url::parse(&url)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https") && url.has_host())
}

/// Whether token environment variables, which name no server, are for `server`:
/// it is the one `named` in the environment, or the `public` one when that
/// names none.
pub fn env_tokens_are_for(named: Option<&url::Url>, public: &str, server: &url::Url) -> bool {
    match named {
        Some(named) => named.origin() == server.origin(),
        None => server.origin().ascii_serialization() == format!("https://{public}"),
    }
}

/// Whether anyone on the way to `server` could read a token: it has plain http,
/// is not on this computer, and is not `named` as such in the environment.
pub fn sent_in_the_clear(named: Option<&url::Url>, server: &url::Url) -> bool {
    let local = match server.host() {
        Some(url::Host::Domain(host)) => host == "localhost" || host.ends_with(".localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    server.scheme() != "https"
        && !local
        && named.is_none_or(|named| named.origin() != server.origin())
}

/// Where a request to `url` that carries a token goes once `url_replacements`
/// are applied. None when the HTTP client does not send it: another server does not
/// get the token, and a rule that turns https into http is refused.
pub fn token_destination(url: &url::Url) -> Option<url::Url> {
    let mut to = url.clone();
    crate::http::apply_url_replacements(&mut to);
    let sent = crate::http::same_server(url, &to)
        && crate::http::ensure_secure_url_replacement(url, &to, true).is_ok();
    sent.then_some(to)
}

/// Warns that a token of `forge` goes to `server` in the clear, which `variable`
/// can allow by naming that server. `id` is that of the deprecation.
pub fn warn_sent_in_the_clear(
    id: &'static str,
    forge: &str,
    source: &dyn std::fmt::Display,
    variable: &str,
    server: &url::Url,
) {
    let server = server.origin().ascii_serialization();
    deprecated_at!(
        "2026.12.21",
        "2027.12.21",
        id,
        "Use https for {server}, or set {variable}={server} to keep using it as it is. The {forge} token from {source} goes there without encryption, so anyone on the way can read it."
    );
}

#[cfg(test)]
mod tests {
    #[test]
    fn env_tokens_go_only_to_the_server_they_are_for() {
        let url = |url: &str| url::Url::parse(url).unwrap();
        let named = |server: &str| super::server_url(server).unwrap();
        for (env, server, expected) in [
            (None, "https://gitlab.com", true),
            (None, "http://gitlab.com", false),
            (None, "https://gitlab.com:443", true),
            (None, "https://gitlab.com:8443", false),
            (None, "https://git.example.com", false),
            (Some("git.example.com"), "https://git.example.com", true),
            (Some("git.example.com"), "https://gitlab.com", false),
            // Neither in the clear nor to another port of the host.
            (Some("git.example.com"), "http://git.example.com", false),
            (
                Some("git.example.com"),
                "https://git.example.com:8443",
                false,
            ),
            (
                Some("git.example.com:8443"),
                "https://git.example.com:8443",
                true,
            ),
            (Some("http://127.0.0.1:80"), "http://127.0.0.1", true),
        ] {
            let env = env.map(named);
            assert_eq!(
                super::env_tokens_are_for(env.as_ref(), "gitlab.com", &url(server)),
                expected,
                "{env:?} {server}"
            );
        }
        assert!(super::server_url("ssh://git.example.com").is_none());
        for (env, server, expected) in [
            (None, "https://git.example.com", false),
            (None, "http://git.example.com", true),
            (Some("git.example.com"), "http://git.example.com", true),
            (
                Some("http://git.example.com"),
                "http://git.example.com",
                false,
            ),
            (None, "http://127.0.0.1:8080", false),
            (None, "http://[::1]", false),
            (None, "http://localhost:3000", false),
        ] {
            let env = env.map(named);
            assert_eq!(
                super::sent_in_the_clear(env.as_ref(), &url(server)),
                expected,
                "{env:?} {server}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_helper_that_outlives_its_deadline_is_stopped() {
        let started = std::time::Instant::now();
        let mut command = std::process::Command::new("sh");
        command
            .args(["-c", "sleep 30"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let output = output_with_deadline(command, None, std::time::Duration::from_millis(200));
        assert!(output.is_none());
        assert!(started.elapsed() < std::time::Duration::from_secs(10));

        let mut command = std::process::Command::new("sh");
        command
            .args(["-c", "cat; printf done >&2"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let output =
            output_with_deadline(command, Some(b"echo"), std::time::Duration::from_secs(10))
                .unwrap();
        assert_eq!(output.stdout, b"echo");
        assert_eq!(output.stderr, b"done");
    }

    /// What a helper started is stopped with it, and what it wrote is kept when one of those
    /// holds its output open after it exits.
    #[cfg(unix)]
    #[test]
    fn a_helper_that_starts_other_processes_is_stopped_whole() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let mut command = std::process::Command::new("sh");
        command
            .args([
                "-c",
                &format!("sleep 30 & echo $! > {}; wait", pidfile.display()),
            ])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        assert!(
            output_with_deadline(command, None, std::time::Duration::from_millis(300)).is_none()
        );
        let pid = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .to_string();
        // A killed process that nothing has reaped yet is a zombie: gone, as far as this goes.
        let running = || {
            let out = std::process::Command::new("ps")
                .args(["-o", "stat=", "-p", &pid])
                .output()
                .unwrap();
            let state = String::from_utf8_lossy(&out.stdout);
            let state = state.trim();
            !state.is_empty() && !state.starts_with('Z')
        };
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while running() && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(!running(), "the helper's own child outlived it");

        let mut command = std::process::Command::new("sh");
        command
            .args(["-c", "printf token; sleep 5 & exit 0"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let output =
            output_with_deadline(command, None, std::time::Duration::from_secs(10)).unwrap();
        assert_eq!(output.stdout, b"token");
    }

    /// Counts the `fork` calls of this thread. `posix_spawn` does not run these handlers.
    #[cfg(target_os = "macos")]
    fn forks_of_this_thread() -> u32 {
        thread_local!(static FORKS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) });
        extern "C" fn count() {
            FORKS.set(FORKS.get() + 1);
        }
        static REGISTER: std::sync::Once = std::sync::Once::new();
        // SAFETY: the handler only touches a thread-local that needs no initialization.
        REGISTER.call_once(|| unsafe {
            assert_eq!(nix::libc::pthread_atfork(Some(count), None, None), 0);
        });
        FORKS.get()
    }

    /// `fork` can crash in the child on macOS while another thread is in a system library, and
    /// mise then goes on without the token (#18074).
    #[cfg(target_os = "macos")]
    #[test]
    fn credential_helpers_are_started_without_fork() {
        let tmp = tempfile::tempdir().unwrap();
        let global = tmp.path().join("gitconfig");
        std::fs::write(
            &global,
            "[credential]\n\thelper = \"!echo username=x; echo password=from-helper; :\"\n",
        )
        .unwrap();
        let mut env = crate::testing::EnvVarGuard::new();
        env.set("GIT_CONFIG_GLOBAL", &global);
        env.set("GIT_CONFIG_NOSYSTEM", "1");

        let before = forks_of_this_thread();
        // The count is worth something only if it notices a fork.
        std::process::Command::new("true")
            .env("PATH", "/usr/bin:/bin")
            .status()
            .unwrap();
        assert_eq!(forks_of_this_thread(), before + 1);

        let git = get_git_credential_token("no-fork", "no-fork.example.invalid", None);
        assert_eq!(git.as_deref(), Some("from-helper"));
        assert_eq!(forks_of_this_thread(), before + 1, "git credential fill");

        let shell = get_credential_command_token("no-fork", "printf '%s' token", "example.com");
        assert_eq!(shell.as_deref(), Some("token"));
        assert_eq!(forks_of_this_thread(), before + 1, "credential_command");
    }

    /// The helper gets a process group of its own, which mise stops as a whole at the deadline,
    /// and git may not ask on the terminal.
    #[cfg(unix)]
    #[test]
    fn git_credential_fill_runs_in_its_own_group_without_prompts() {
        let tmp = tempfile::tempdir().unwrap();
        let global = tmp.path().join("gitconfig");
        std::fs::write(
            &global,
            "[credential \"https://group.example.invalid\"]\n\thelper = \"!echo \
             username=$GIT_TERMINAL_PROMPT; echo password=$MISE_TASK_PGID_MANAGED/$(ps -o pgid= \
             -p $$); :\"\n",
        )
        .unwrap();
        let mut env = crate::testing::EnvVarGuard::new();
        env.set("GIT_CONFIG_GLOBAL", &global);
        env.set("GIT_CONFIG_NOSYSTEM", "1");
        env.remove("GIT_ASKPASS");
        env.remove("SSH_ASKPASS");

        let answer = get_git_credential("group", "group.example.invalid", None, None).unwrap();
        assert_eq!(answer.username.as_deref(), Some("0"));
        let (managed, group) = answer.password.split_once('/').unwrap();
        let own = nix::unistd::getpgrp().to_string();
        // A mise that started these tests keeps their children in the group it manages.
        let nested = std::env::var_os("MISE_TASK_PGID_MANAGED").is_some();
        let leads_session = nix::unistd::getsid(None) == Ok(nix::unistd::getpid());
        // One that leads its session leaves them in its group too, without the mark.
        assert_eq!(managed, if nested || !leads_session { "1" } else { "" });
        if !nested && !leads_session {
            assert_ne!(group.trim(), own);
        }

        // Without a helper, git would ask here for a user name if it could.
        let started = std::time::Instant::now();
        assert!(get_git_credential("prompt", "prompt.example.invalid", None, None).is_none());
        assert!(started.elapsed() < std::time::Duration::from_secs(30));
    }

    /// A helper that stalled may answer once it recovers, so that miss is not remembered.
    #[test]
    fn a_result_marked_not_to_keep_is_computed_again() {
        let cache: KeyedCache<u32> = Default::default();
        assert_eq!(cache.get_or_compute_if("k", || (1, false)), 1);
        assert_eq!(cache.get_or_compute_if("k", || (2, true)), 2);
        assert_eq!(cache.get_or_compute_if("k", || unreachable!()), 2);
    }

    /// A helper that stalls holds up its own key and no other.
    #[test]
    fn a_stalled_helper_does_not_block_another_key() {
        use std::sync::mpsc;
        let cache: std::sync::Arc<KeyedCache<String>> = Default::default();
        let (started, started_rx) = mpsc::channel();
        let (release, release_rx) = mpsc::channel::<()>();
        let slow = {
            let cache = cache.clone();
            std::thread::spawn(move || {
                cache.get_or_compute("slow", || {
                    started.send(()).unwrap();
                    release_rx.recv().unwrap();
                    "slow-result".to_string()
                })
            })
        };
        started_rx.recv().unwrap();
        // the other key answers while "slow" is still running, and a repeat is cached
        assert_eq!(
            cache.get_or_compute("fast", || "fast-result".into()),
            "fast-result"
        );
        assert_eq!(
            cache.get_or_compute("fast", || unreachable!()),
            "fast-result"
        );
        release.send(()).unwrap();
        assert_eq!(slow.join().unwrap(), "slow-result");
        assert_eq!(
            cache.get_or_compute("slow", || unreachable!()),
            "slow-result"
        );
    }

    #[test]
    fn a_git_user_name_with_a_line_break_is_refused() {
        assert!(get_git_credential("test", "example.com", None, Some("bob\nhost=evil")).is_none());
    }

    use super::*;

    #[test]
    fn test_bearer_header_marks_the_value_sensitive() {
        let value = bearer_header("GitHub", "ghp_abc123").unwrap();
        assert_eq!(value, "Bearer ghp_abc123");
        assert!(
            value.is_sensitive(),
            "the Authorization value must be redacted from reqwest's debug output"
        );
    }

    /// #13471: this used to be `HeaderValue::from_str(..).unwrap()`, which
    /// aborted the process on a token containing a newline.
    #[test]
    fn test_bearer_header_rejects_invalid_characters_without_leaking_the_token() {
        for token in [
            "ghp_a\nsecret_value",
            "ghp_a\rsecret_value",
            "ghp_a\0secret_value",
        ] {
            let err = bearer_header("GitHub", token)
                .expect_err("{token:?} is not a legal header value")
                .to_string();
            assert!(err.contains("invalid GitHub token"), "{err}");
            assert!(
                !err.contains("secret_value"),
                "token leaked into error: {err}"
            );
        }
    }

    #[test]
    fn test_parse_tokens_toml_trims_and_drops_blank_tokens() {
        let tokens = parse_tokens_toml(
            r#"
[tokens."github.com"]
token = "  ghp_abc123\n"

[tokens."blank.example.com"]
token = "   "
"#,
        )
        .unwrap();

        assert_eq!(
            tokens.get("github.com").map(String::as_str),
            Some("ghp_abc123")
        );
        assert!(
            !tokens.contains_key("blank.example.com"),
            "a whitespace-only token is no token at all"
        );
    }

    #[test]
    fn test_first_existing_file_prefers_the_earliest_that_exists() {
        let dir = tempfile::tempdir().unwrap();
        let second = dir.path().join("second");
        let third = dir.path().join("third");
        std::fs::write(&second, "").unwrap();
        std::fs::write(&third, "").unwrap();
        assert_eq!(
            first_existing_file(
                vec![dir.path().join("first"), second.clone(), third],
                dir.path().join("fallback")
            ),
            second,
            "a missing earlier candidate must be skipped, not short-circuit the search"
        );
    }

    #[test]
    fn test_first_existing_file_skips_a_directory_of_the_same_name() {
        // A directory named like the config file must not shadow a real one further down:
        // the result is handed straight to `read_to_string`.
        let dir = tempfile::tempdir().unwrap();
        let decoy = dir.path().join("early").join("config.yml");
        std::fs::create_dir_all(&decoy).unwrap();
        let real = dir.path().join("late-config.yml");
        std::fs::write(&real, "").unwrap();
        assert_eq!(
            first_existing_file(vec![decoy, real.clone()], dir.path().join("fallback")),
            real
        );
    }

    #[test]
    fn test_first_existing_file_falls_back_when_none_exist() {
        let dir = tempfile::tempdir().unwrap();
        let fallback = dir.path().join("fallback");
        assert_eq!(
            first_existing_file(
                vec![dir.path().join("a"), dir.path().join("b")],
                fallback.clone()
            ),
            fallback,
            "the fallback is returned even though it does not exist -- callers use it to name \
             the conventional location in a trace message"
        );
    }

    #[test]
    fn test_first_existing_file_with_no_candidates() {
        let dir = tempfile::tempdir().unwrap();
        let fallback = dir.path().join("fallback");
        assert_eq!(first_existing_file(vec![], fallback.clone()), fallback);
    }

    #[test]
    fn test_parse_tokens_toml() {
        let toml = r#"
[tokens."example.com"]
token = "abc"
"#;
        let result = parse_tokens_toml(toml).unwrap();
        assert_eq!(result.get("example.com").unwrap(), "abc");
    }

    #[test]
    fn test_yaml_hosts_to_tokens_with_hosts_map() {
        let yaml = r#"
hosts:
  gitlab.com:
    token: glab-token
  codeberg.org:
    oauth_token: tea-token
"#;
        let result = yaml_hosts_to_tokens(yaml).unwrap();
        assert_eq!(result.get("gitlab.com").unwrap(), "glab-token");
        assert_eq!(result.get("codeberg.org").unwrap(), "tea-token");
    }

    #[test]
    fn test_yaml_hosts_to_tokens_with_logins_list() {
        let yaml = r#"
logins:
  - name: codeberg.org
    token: token1
  - host: forgejo.local
    access_token: token2
"#;
        let result = yaml_hosts_to_tokens(yaml).unwrap();
        assert_eq!(result.get("codeberg.org").unwrap(), "token1");
        assert_eq!(result.get("forgejo.local").unwrap(), "token2");
    }

    #[test]
    fn test_credential_command_shell_preserves_sh_host_arg() {
        let shell = shell_words::split("sh -o errexit -c").unwrap();
        let (program, args) =
            credential_command_shell_from(&shell, "echo token-for-$1", "ghe.example.com").unwrap();

        assert_eq!(program, "sh");
        assert_eq!(
            args,
            vec![
                "-o",
                "errexit",
                "-c",
                "echo token-for-$1",
                "mise-credential-helper",
                "ghe.example.com"
            ]
        );
    }

    #[test]
    fn test_credential_command_shell_does_not_append_args_for_cmd() {
        let shell = shell_words::split("cmd /c").unwrap();
        let (program, args) =
            credential_command_shell_from(&shell, "echo %MISE_CREDENTIAL_HOST%", "github.com")
                .unwrap();

        assert_eq!(program, "cmd");
        assert_eq!(args, vec!["/c", "echo %MISE_CREDENTIAL_HOST%"]);
    }

    #[test]
    fn test_shell_supports_posix_c_arg_passing_matches_windows_bash_path() {
        assert!(shell_supports_posix_c_arg_passing("ash"));
        assert!(shell_supports_posix_c_arg_passing(
            r"C:\Program Files\Git\bin\BASH.EXE"
        ));
        assert!(!shell_supports_posix_c_arg_passing("cmd.exe"));
    }

    #[cfg(unix)]
    #[test]
    fn test_get_credential_command_token_caches_per_host() {
        // Same host on repeat calls must reuse the cached result (1 spawn).
        // Different hosts get their own cache entries — important for
        // multi-instance setups (e.g. github.com vs a GHE instance).
        let dir = tempfile::tempdir().unwrap();
        let counter = dir.path().join("counter");
        let cmd = format!(
            "echo invocation >> {} && echo \"token-for-$MISE_CREDENTIAL_HOST\"",
            counter.display()
        );
        let provider = "test-per-host";

        let a1 = get_credential_command_token(provider, &cmd, "host-a.example.com").unwrap();
        let a2 = get_credential_command_token(provider, &cmd, "host-a.example.com").unwrap();
        let b1 = get_credential_command_token(provider, &cmd, "host-b.example.com").unwrap();

        assert_eq!(a1, "token-for-host-a.example.com");
        assert_eq!(a2, "token-for-host-a.example.com");
        assert_eq!(b1, "token-for-host-b.example.com");

        let invocations = std::fs::read_to_string(&counter).unwrap().lines().count();
        assert_eq!(
            invocations, 2,
            "1 spawn per host: 1 for host-a, 1 for host-b"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_credential_command_runs_outside_the_current_directory() {
        let cwd = std::env::current_dir().unwrap().canonicalize().unwrap();
        let home = crate::env::HOME.canonicalize().unwrap();
        // `pwd` is a shell builtin, so this runs through the shell.
        let pwd = get_credential_command_token("test-cwd", "pwd -P", "cwd.example.com")
            .expect("pwd prints the directory");
        assert_ne!(std::path::PathBuf::from(&pwd), cwd);
        assert_eq!(std::path::PathBuf::from(&pwd), home);
        // `env` is run without the shell, which must keep the directory.
        for cmd in ["pwd -P", "env"] {
            let command = credential_command_process("test-cwd", cmd, "example.com").unwrap();
            assert_eq!(
                command
                    .get_current_dir()
                    .map(|dir| dir.canonicalize().unwrap()),
                Some(home.clone()),
                "{cmd} would run in the directory mise was called in"
            );
        }
    }

    /// Assumes the host has a POSIX shell, the default inline shell, on PATH.
    /// The direct check also needs an `env` the helper can run without the
    /// shell, and is skipped when there is none; other PATH layouts are not
    /// this test's concern.
    #[cfg(unix)]
    #[test]
    fn test_credential_command_does_not_inherit_git_dir() {
        let inherited = "/inherited/git-dir";
        let mut env = crate::testing::EnvVarGuard::new();
        env.set("GIT_DIR", inherited)
            .set("GIT_WORK_TREE", inherited);
        // Shell startup variables and exported functions send even a plain
        // command through the shell, so they are cleared for the direct case.
        let functions: Vec<_> = std::env::vars_os()
            .map(|(key, _)| key)
            .filter(|key| key.to_string_lossy().starts_with("BASH_FUNC_"))
            .collect();
        for key in ["ENV", "BASH_ENV", "SHELLOPTS", "BASHOPTS"]
            .map(std::ffi::OsString::from)
            .into_iter()
            .chain(functions)
        {
            env.remove(key);
        }
        // A relative entry in PATH sends even `env` through the shell, so the
        // commands get the caller's PATH with each entry made absolute against
        // the current directory, and nothing else changed.
        let caller_path = std::env::var_os("PATH").unwrap_or_default();
        let cwd = std::env::current_dir().unwrap();
        let path =
            std::env::join_paths(std::env::split_paths(&caller_path).map(|dir| cwd.join(dir)))
                .unwrap();
        let path = path.as_os_str();
        // Whether the helper can run `env` itself, decided by its own lookup on
        // the PATH it gets.
        let has_env = crate::inline_command::direct_program("env", path).is_some();
        // The first runs through the shell, the second without it. Only the
        // second needs a runnable `env` on that PATH.
        for (cmd, direct) in [
            ("echo \"[$GIT_DIR][$GIT_WORK_TREE]\"", false),
            ("env", true),
        ] {
            if direct && !has_env {
                eprintln!("skipped the direct check: no PATH entry has an `env` to run directly");
                continue;
            }
            let mut command =
                credential_command_process_with_path("test-git-dir", cmd, "example.com", path)
                    .unwrap();
            assert_eq!(
                std::path::Path::new(command.get_program()).file_name() == Some("env".as_ref()),
                direct,
                "{cmd} took an unexpected path"
            );
            let output = command.output().unwrap();
            // `env` prints the whole environment, which can hold credentials,
            // so a failure names variables and never shows their values.
            assert!(output.status.success(), "{cmd} failed: {}", output.status);
            let stdout = String::from_utf8(output.stdout).unwrap();
            let inherited_in: Vec<&str> = stdout
                .lines()
                .filter(|line| line.contains(inherited))
                .map(|line| line.split_once('=').map_or(line, |(name, _)| name))
                .collect();
            assert!(
                inherited_in.is_empty(),
                "{cmd} inherited it in {inherited_in:?}"
            );
        }
    }

    #[test]
    fn a_server_is_named_with_a_port_of_its_own() {
        for (server, key) in [
            ("https://git.example.com", "git.example.com"),
            ("https://git.example.com:443", "git.example.com"),
            ("https://git.example.com:8443", "git.example.com:8443"),
            ("https://[2001:db8::1]:8443", "[2001:db8::1]:8443"),
        ] {
            let server = url::Url::parse(server).unwrap();
            assert_eq!(super::server_key(&server).as_deref(), Some(key));
        }
        let server = url::Url::parse("https://git.example.com").unwrap();
        for (name, same, on_host) in [
            ("git.example.com", true, true),
            ("git.example.com:443", true, true),
            ("git.example.com:8443", false, true),
            ("git.example.com.evil.example", false, false),
        ] {
            assert_eq!(super::names_server(name, &server, false), same, "{name}");
            assert_eq!(super::names_server(name, &server, true), on_host, "{name}");
        }
        let server = url::Url::parse("http://git.example.com:443").unwrap();
        assert!(super::names_server("git.example.com:443", &server, false));
    }

    #[test]
    fn test_is_plain_host() {
        for host in [
            "github.com",
            "acme.ghe.com",
            "GHE.Example.com",
            "xn--bcher-kva.example",
            "my_host.internal",
            "localhost:8080",
            "127.0.0.1",
            "[::1]",
            "[2001:db8::1]:8443",
        ] {
            assert!(is_plain_host(host), "{host}");
        }
        for host in [
            "",
            "a&evil.bat&b.ghe.com",
            "a;{touch,x};b.ghe.com",
            "a\"b.ghe.com",
            "$(id).ghe.com",
            "`id`.ghe.com",
            "a'b.ghe.com",
            "a=b.ghe.com",
            "a b.ghe.com",
            "a%PATH%.ghe.com",
            "a\nb.ghe.com",
            "-h.ghe.com",
            ".ghe.com",
            "bücher.example",
        ] {
            assert!(!is_plain_host(host), "{host}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_get_credential_command_token_skips_a_host_a_shell_would_parse() {
        // The helper stands in for `cmd /c "... %MISE_CREDENTIAL_HOST%"`: the
        // host is substituted into text that a shell then parses.
        let dir = tempfile::tempdir().unwrap();
        let ran = dir.path().join("ran");
        let cmd = format!(
            "echo helper >> {} && sh -c \"echo token-for-$MISE_CREDENTIAL_HOST\"",
            ran.display()
        );
        let provider = "test-shell-host";

        assert_eq!(
            get_credential_command_token(provider, &cmd, "a;echo${IFS}injected;b.ghe.com"),
            None
        );
        assert!(!ran.exists(), "the helper must not run for such a host");
        assert_eq!(
            get_credential_command_token(provider, &cmd, "acme.ghe.com").as_deref(),
            Some("token-for-acme.ghe.com")
        );
    }

    #[test]
    fn test_credential_command_uses_legacy_host_arg() {
        assert!(credential_command_uses_legacy_host_arg("echo token-for-$1"));
        assert!(credential_command_uses_legacy_host_arg(
            "echo token-for-${1}"
        ));
        assert!(!credential_command_uses_legacy_host_arg(
            "echo $MISE_CREDENTIAL_HOST"
        ));
    }
}
