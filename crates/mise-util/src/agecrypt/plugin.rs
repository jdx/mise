//! Hardware-backed age identities, through age plugins such as
//! `age-plugin-se` (Secure Enclave), `age-plugin-tpm` and `age-plugin-yubikey`.
//!
//! An `AGE-PLUGIN-<NAME>-1…` identity line names a plugin binary,
//! `age-plugin-<name>`, which holds the key and unwraps file keys over the
//! [age plugin protocol](https://c2sp.org/age-plugin). mise speaks the
//! `identity-v1` state machine itself, with `age_core::plugin::Connection`,
//! rather than through `age::plugin::IdentityPluginV1`, for two reasons:
//!
//! - `IdentityPluginV1` unwraps one file per plugin process. Every `[env]`
//!   value is its own age file with its own file key, so resolving an
//!   environment would start the plugin, and ask for Touch ID or a PIN, once
//!   per variable. The protocol allows many files in one session, which
//!   [`prefetch`] uses.
//! - `IdentityPluginV1` finds the binary on `PATH` as is, mise shims
//!   included. A shim runs `mise exec`, which resolves the environment and
//!   decrypts again; mise looks the plugin up with the shim directories left
//!   out.
//!
//! A plugin process starts only when a header has a stanza no native
//! identity can read, and file keys it returns are kept for the rest of the
//! process, keyed by the header stanzas. That is safe: the header MAC is
//! still checked against the key, so a key only opens the file it came from.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};

use age::secrecy::{ExposeSecret, SecretBox, SecretString};
use age::{Decryptor, Identity};
use age_core::format::{FILE_KEY_BYTES, FileKey, Stanza};
use age_core::plugin::{Connection, IDENTITY_V1};

use crate::file;

/// Stanza types age decrypts with its own identities. A header made only of
/// these (and grease) never needs a plugin.
const NATIVE_TAGS: &[&str] = &[
    "X25519",
    "ssh-ed25519",
    "ssh-rsa",
    "scrypt",
    "mlkem768x25519",
];

const CMD_MSG: &str = "msg";
const CMD_CONFIRM: &str = "confirm";
const CMD_REQUEST_PUBLIC: &str = "request-public";
const CMD_REQUEST_SECRET: &str = "request-secret";
const CMD_FILE_KEY: &str = "file-key";
const CMD_ERROR: &str = "error";

/// A header, as the cache key: its stanzas, serialized.
type HeaderKey = Vec<u8>;

/// File keys plugins have unwrapped in this process.
static FILE_KEYS: LazyLock<Mutex<HashMap<HeaderKey, SecretBox<[u8; FILE_KEY_BYTES]>>>> =
    LazyLock::new(Default::default);

/// What a plugin said about a header it could not unwrap, so a value a
/// batched session already failed on is not asked for again.
#[derive(Clone)]
enum Outcome {
    /// None of the plugin's identities matched.
    NoMatch,
    /// The plugin failed, or the user cancelled.
    Failed(String),
}

static OUTCOMES: LazyLock<Mutex<HashMap<(String, HeaderKey), Outcome>>> =
    LazyLock::new(Default::default);

/// `age-plugin-<name>`.
pub fn binary_name(plugin: &str) -> String {
    format!("age-plugin-{plugin}")
}

/// How to get a plugin binary, for an error that says it is missing.
pub fn install_hint(plugin: &str) -> String {
    let binary = binary_name(plugin);
    let tool = match plugin {
        "se" => Some("github:remko/age-plugin-se"),
        "yubikey" => Some("age-plugin-yubikey"),
        "tpm" if cfg!(target_os = "linux") => Some("github:Foxboron/age-plugin-tpm"),
        _ => None,
    };
    match tool {
        Some(tool) => format!(
            "{binary} was not found on PATH or among the tools mise installed; install it with `mise use -g {tool}`"
        ),
        None => format!(
            "{binary} was not found on PATH or among the tools mise installed; install it and put it on PATH"
        ),
    }
}

/// The plugin binary: from PATH without the mise shim directories, else from
/// a tool mise installed. PATH is read now, not when mise started.
///
/// The installs fallback matters because `[env]` is resolved before mise
/// knows the toolset, so a plugin installed with `mise use -g` is on PATH only
/// in a shell where mise is already activated with its tool paths.
fn find_binary(plugin: &str) -> Option<PathBuf> {
    let names = file::executable_names(&binary_name(plugin));
    let on_path = std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .filter(|dir| !file::is_mise_dispatch_dir(dir))
            .find_map(|dir| {
                names
                    .iter()
                    .map(|name| dir.join(name))
                    .find(|candidate| file::is_executable(candidate))
            })
    });
    if on_path.is_some() || crate::testing::in_tests() {
        return on_path;
    }
    static INSTALLED: LazyLock<Mutex<HashMap<String, Option<PathBuf>>>> =
        LazyLock::new(Default::default);
    INSTALLED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(plugin.to_string())
        .or_insert_with(|| find_installed(&crate::dirs::INSTALLS, plugin))
        .clone()
}

/// The plugin binary inside a tool mise installed under `installs`, such as
/// `github-remko-age-plugin-se/0.2.1/age-plugin-se`. Of several installed
/// versions, the one installed last wins: version strings are not compared.
fn find_installed(installs: &std::path::Path, plugin: &str) -> Option<PathBuf> {
    let binary = binary_name(plugin);
    let names = file::executable_names(&binary);
    let mut found: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    let tools = std::fs::read_dir(installs).ok()?;
    for tool in tools.flatten() {
        if !tool.file_name().to_string_lossy().contains(&binary) {
            continue;
        }
        let Ok(versions) = std::fs::read_dir(tool.path()) else {
            continue;
        };
        for version in versions.flatten() {
            let path = version.path();
            // `latest` and prefix links point at another version directory
            if version.file_type().is_ok_and(|t| t.is_symlink()) || !path.is_dir() {
                continue;
            }
            for candidate in walk_for(&path, &names, 3) {
                let modified = std::fs::metadata(&candidate)
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::UNIX_EPOCH);
                found.push((modified, candidate));
            }
        }
    }
    found.into_iter().max_by_key(|(t, _)| *t).map(|(_, p)| p)
}

/// Executables named one of `names` in `dir`, down to `depth` levels.
fn walk_for(dir: &std::path::Path, names: &[String], depth: usize) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            if depth > 0 {
                out.extend(walk_for(&path, names, depth - 1));
            }
        } else if names.iter().any(|n| entry.file_name() == n.as_str())
            && file::is_executable(&path)
        {
            out.push(path);
        }
    }
    out
}

/// Whether mise can prompt on a terminal. Never in unit tests, whose
/// stderr may be the developer's terminal.
fn has_terminal() -> bool {
    !crate::testing::in_tests() && console::user_attended_stderr()
}

/// Forgets every file key and outcome, for tests that decrypt the same
/// ciphertext under different plugin behavior.
#[cfg(test)]
pub(super) fn forget() {
    FILE_KEYS.lock().unwrap().clear();
    OUTCOMES.lock().unwrap().clear();
}

/// Every identity line of one plugin, found in the identity sources.
#[derive(Clone)]
pub struct PluginIdentity {
    pub name: String,
    binary: PathBuf,
    identities: Vec<String>,
}

/// An identity line naming a plugin, whose binary is not installed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingPlugin {
    pub name: String,
}

/// Groups the `AGE-PLUGIN-…` lines of `texts` by plugin, in the order the
/// plugins first appear. No plugin is started.
pub fn plugin_identities(texts: &[String]) -> (Vec<PluginIdentity>, Vec<MissingPlugin>) {
    let mut found: Vec<PluginIdentity> = Vec::new();
    let mut missing: Vec<MissingPlugin> = Vec::new();
    for line in texts
        .iter()
        .flat_map(|text| text.lines())
        .map(str::trim)
        .filter(|line| line.starts_with("AGE-PLUGIN-"))
    {
        let identity = match line.parse::<age::plugin::Identity>() {
            Ok(identity) => identity,
            Err(_) => {
                warn!("age: ignoring an invalid plugin identity line");
                continue;
            }
        };
        let name = identity.plugin().to_string();
        if let Some(group) = found.iter_mut().find(|g| g.name == name) {
            if !group.identities.iter().any(|i| i == line) {
                group.identities.push(line.to_string());
            }
            continue;
        }
        if missing.iter().any(|m| m.name == name) {
            continue;
        }
        match find_binary(&name) {
            Some(binary) => found.push(PluginIdentity {
                name,
                binary,
                identities: vec![line.to_string()],
            }),
            None => missing.push(MissingPlugin { name }),
        }
    }
    (found, missing)
}

fn needs_plugin(stanzas: &[Stanza]) -> bool {
    stanzas
        .iter()
        .any(|s| !NATIVE_TAGS.contains(&s.tag.as_str()) && !s.tag.ends_with("-grease"))
}

fn header_key(stanzas: &[Stanza]) -> HeaderKey {
    let mut key = Vec::new();
    for stanza in stanzas {
        key.extend_from_slice(stanza.tag.as_bytes());
        for arg in &stanza.args {
            key.push(b' ');
            key.extend_from_slice(arg.as_bytes());
        }
        key.push(b'\n');
        key.extend_from_slice(&(stanza.body.len() as u64).to_le_bytes());
        key.extend_from_slice(&stanza.body);
    }
    key
}

fn cached_file_key(header: &HeaderKey) -> Option<FileKey> {
    let keys = FILE_KEYS.lock().unwrap_or_else(|e| e.into_inner());
    keys.get(header)
        .map(|key| FileKey::init_with_mut(|out| out.copy_from_slice(key.expose_secret())))
}

fn cache_file_key(header: HeaderKey, key: &FileKey) {
    let secret = SecretBox::new(Box::new(*key.expose_secret()));
    FILE_KEYS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(header, secret);
}

fn record_outcome(plugin: &str, header: HeaderKey, outcome: Outcome) {
    OUTCOMES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert((plugin.to_string(), header), outcome);
}

fn recorded_outcome(plugin: &str, header: &HeaderKey) -> Option<Outcome> {
    OUTCOMES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&(plugin.to_string(), header.clone()))
        .cloned()
}

/// The result of one `identity-v1` session.
#[derive(Default)]
struct Session {
    keys: HashMap<usize, FileKey>,
    /// Errors the plugin reported, or a prompt mise could not show.
    errors: Vec<String>,
}

impl PluginIdentity {
    /// Unwraps the file keys of `files`, each a header's stanzas, in one plugin
    /// process.
    fn run_session(&self, files: &[&[Stanza]]) -> io::Result<Session> {
        let binary_name = binary_name(&self.name);
        let died = |e: io::Error| match e.kind() {
            io::ErrorKind::UnexpectedEof => io::Error::other(format!(
                "{binary_name} exited unexpectedly; run with AGEDEBUG=plugin to see its output"
            )),
            _ => io::Error::other(format!("{binary_name}: {e}")),
        };
        let mut conn = Connection::open(&self.binary, IDENTITY_V1).map_err(died)?;
        conn.unidir_send(|mut phase| {
            for identity in &self.identities {
                phase.send("add-identity", &[identity.as_str()], &[])?;
            }
            for (index, stanzas) in files.iter().enumerate() {
                let index = index.to_string();
                for stanza in stanzas.iter() {
                    phase.send_stanza("recipient-stanza", &[index.as_str()], stanza)?;
                }
            }
            Ok(())
        })
        .map_err(died)?;

        let callbacks = PluginCallbacks::new(&self.name);
        let mut session = Session::default();
        conn.bidir_receive(
            &[
                CMD_MSG,
                CMD_CONFIRM,
                CMD_REQUEST_PUBLIC,
                CMD_REQUEST_SECRET,
                CMD_FILE_KEY,
                CMD_ERROR,
            ],
            |command, reply| {
                let body = String::from_utf8_lossy(&command.body);
                match command.tag.as_str() {
                    CMD_MSG => {
                        callbacks.display_message(&body);
                        reply.ok(None)
                    }
                    CMD_CONFIRM => {
                        let decode = |arg: Option<&String>| {
                            arg.and_then(|a| {
                                base64::Engine::decode(
                                    &base64::engine::general_purpose::STANDARD_NO_PAD,
                                    a,
                                )
                                .ok()
                            })
                            .map(|s| String::from_utf8_lossy(&s).into_owned())
                        };
                        let Some(yes) = decode(command.args.first()) else {
                            return reply.fail();
                        };
                        let no = decode(command.args.get(1));
                        match callbacks.confirm(&body, &yes, no.as_deref()) {
                            Ok(answer) => {
                                reply.ok_with_metadata(&[if answer { "yes" } else { "no" }], None)
                            }
                            Err(error) => {
                                session.errors.push(error);
                                reply.fail()
                            }
                        }
                    }
                    CMD_REQUEST_PUBLIC => match callbacks.request(&body, false) {
                        Ok(value) => reply.ok(Some(value.expose_secret().as_bytes())),
                        Err(error) => {
                            session.errors.push(error);
                            reply.fail()
                        }
                    },
                    CMD_REQUEST_SECRET => match callbacks.request(&body, true) {
                        Ok(value) => reply.ok(Some(value.expose_secret().as_bytes())),
                        Err(error) => {
                            session.errors.push(error);
                            reply.fail()
                        }
                    },
                    CMD_FILE_KEY => {
                        let index = command
                            .args
                            .first()
                            .and_then(|i| i.parse::<usize>().ok())
                            .filter(|i| *i < files.len() && !session.keys.contains_key(i));
                        match index {
                            Some(index) if command.body.len() == FILE_KEY_BYTES => {
                                let key = FileKey::init_with_mut(|out| {
                                    out.copy_from_slice(&command.body)
                                });
                                session.keys.insert(index, key);
                                reply.ok(None)
                            }
                            _ => reply.fail(),
                        }
                    }
                    CMD_ERROR => {
                        session.errors.push(format!("{binary_name}: {body}"));
                        reply.ok(None)
                    }
                    _ => reply.fail(),
                }
            },
        )
        .map_err(died)?;
        Ok(session)
    }
}

impl Identity for PluginIdentity {
    fn unwrap_stanza(&self, stanza: &Stanza) -> Option<Result<FileKey, age::DecryptError>> {
        Identity::unwrap_stanzas(self, std::slice::from_ref(stanza))
    }

    fn unwrap_stanzas(&self, stanzas: &[Stanza]) -> Option<Result<FileKey, age::DecryptError>> {
        if !needs_plugin(stanzas) {
            return None;
        }
        let header = header_key(stanzas);
        if let Some(key) = cached_file_key(&header) {
            return Some(Ok(key));
        }
        match recorded_outcome(&self.name, &header) {
            Some(Outcome::NoMatch) => return None,
            Some(Outcome::Failed(error)) => {
                return Some(Err(age::DecryptError::Io(io::Error::other(error))));
            }
            None => {}
        }
        let mut session = match self.run_session(&[stanzas]) {
            Ok(session) => session,
            Err(e) => {
                record_outcome(&self.name, header, Outcome::Failed(e.to_string()));
                return Some(Err(e.into()));
            }
        };
        if let Some(key) = session.keys.remove(&0) {
            cache_file_key(header, &key);
            return Some(Ok(key));
        }
        if session.errors.is_empty() {
            record_outcome(&self.name, header, Outcome::NoMatch);
            return None;
        }
        let error = session.errors.join("\n");
        record_outcome(&self.name, header, Outcome::Failed(error.clone()));
        Some(Err(age::DecryptError::Io(io::Error::other(error))))
    }
}

/// The stanzas of an age header, without decrypting anything.
fn header_stanzas(ciphertext: &[u8]) -> Option<Vec<Stanza>> {
    struct Collect(Mutex<Option<Vec<Stanza>>>);
    impl Identity for Collect {
        fn unwrap_stanza(&self, _: &Stanza) -> Option<Result<FileKey, age::DecryptError>> {
            None
        }
        fn unwrap_stanzas(&self, stanzas: &[Stanza]) -> Option<Result<FileKey, age::DecryptError>> {
            let copies = stanzas
                .iter()
                .map(|s| Stanza {
                    tag: s.tag.clone(),
                    args: s.args.clone(),
                    body: s.body.clone(),
                })
                .collect();
            *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(copies);
            None
        }
    }
    let collect = Collect(Mutex::new(None));
    let decryptor = Decryptor::new(ciphertext).ok()?;
    let _ = decryptor.decrypt(std::iter::once(&collect as &dyn Identity));
    collect.0.into_inner().ok().flatten()
}

/// Unwraps, in one session per plugin, the file keys of every ciphertext that
/// needs a plugin, so decrypting them afterwards asks for Touch ID or a PIN
/// once rather than once per value. Errors are recorded for the decryption
/// that follows to report; nothing is returned.
pub fn prefetch(plugins: &[PluginIdentity], ciphertexts: &[Vec<u8>]) {
    if plugins.is_empty() {
        return;
    }
    let mut seen = HashSet::new();
    let mut pending: Vec<(HeaderKey, Vec<Stanza>)> = ciphertexts
        .iter()
        .filter_map(|c| header_stanzas(c))
        .filter(|stanzas| needs_plugin(stanzas))
        .map(|stanzas| (header_key(&stanzas), stanzas))
        .filter(|(header, _)| cached_file_key(header).is_none() && seen.insert(header.clone()))
        .collect();
    // A single value gains nothing from a batch; decrypting it starts the
    // plugin the same way.
    if pending.len() < 2 {
        return;
    }
    for plugin in plugins {
        pending.retain(|(header, _)| recorded_outcome(&plugin.name, header).is_none());
        if pending.is_empty() {
            break;
        }
        let files: Vec<&[Stanza]> = pending.iter().map(|(_, s)| s.as_slice()).collect();
        let mut session = match plugin.run_session(&files) {
            Ok(session) => session,
            Err(e) => {
                debug!("age: {} failed: {e}", binary_name(&plugin.name));
                for (header, _) in &pending {
                    record_outcome(&plugin.name, header.clone(), Outcome::Failed(e.to_string()));
                }
                continue;
            }
        };
        let error = session.errors.join("\n");
        let any_key = !session.keys.is_empty();
        let mut rest = Vec::new();
        for (index, (header, stanzas)) in pending.into_iter().enumerate() {
            if let Some(key) = session.keys.remove(&index) {
                cache_file_key(header, &key);
                continue;
            }
            // An error with nothing unwrapped is most likely a cancelled
            // prompt: do not ask again for each value. An error beside keys
            // it did unwrap is about some file; leave those to be retried.
            let outcome = match (error.is_empty(), any_key) {
                (true, _) => Some(Outcome::NoMatch),
                (false, false) => Some(Outcome::Failed(error.clone())),
                (false, true) => None,
            };
            if let Some(outcome) = outcome {
                record_outcome(&plugin.name, header.clone(), outcome);
            }
            rest.push((header, stanzas));
        }
        pending = rest;
    }
}

/// Plugin requests mise answers: messages to stderr, prompts on the terminal.
/// Without a terminal a prompt fails with an error naming what was asked.
/// Touch ID and similar confirmations are the plugin's own dialogs.
struct PluginCallbacks {
    binary_name: String,
}

impl PluginCallbacks {
    fn new(plugin: &str) -> Self {
        Self {
            binary_name: binary_name(plugin),
        }
    }

    fn display_message(&self, message: &str) {
        eprintln!("{}: {message}", self.binary_name);
    }

    fn no_terminal(&self, what: &str) -> String {
        format!(
            "{} asked for {what}, but there is no terminal to ask on; run the command in a terminal",
            self.binary_name
        )
    }

    fn confirm(&self, message: &str, yes: &str, no: Option<&str>) -> Result<bool, String> {
        if !has_terminal() {
            return Err(self.no_terminal(&format!("confirmation ({message})")));
        }
        let mut confirm =
            demand::Confirm::new(format!("{}: {message}", self.binary_name)).affirmative(yes);
        if let Some(no) = no {
            confirm = confirm.negative(no);
        }
        confirm
            .run()
            .map_err(|e| format!("{}: {e}", self.binary_name))
    }

    fn request(&self, description: &str, secret: bool) -> Result<SecretString, String> {
        if !has_terminal() {
            return Err(self.no_terminal(&format!("\"{description}\"")));
        }
        demand::Input::new(format!("{}: {description}", self.binary_name))
            .password(secret)
            .run()
            .map(Into::into)
            .map_err(|e| format!("{}: {e}", self.binary_name))
    }
}

/// The callbacks for plugins mise runs through the age crate, which is how it
/// encrypts to plugin recipients.
#[derive(Clone)]
pub struct AgeCallbacks {
    binary_name: String,
}

impl AgeCallbacks {
    pub fn new(plugin: &str) -> Self {
        Self {
            binary_name: binary_name(plugin),
        }
    }

    fn inner(&self) -> PluginCallbacks {
        PluginCallbacks {
            binary_name: self.binary_name.clone(),
        }
    }
}

impl age::Callbacks for AgeCallbacks {
    fn display_message(&self, message: &str) {
        self.inner().display_message(message);
    }

    fn confirm(&self, message: &str, yes: &str, no: Option<&str>) -> Option<bool> {
        self.inner()
            .confirm(message, yes, no)
            .map_err(|e| eprintln!("{e}"))
            .ok()
    }

    fn request_public_string(&self, description: &str) -> Option<String> {
        self.inner()
            .request(description, false)
            .map(|s| s.expose_secret().to_string())
            .map_err(|e| eprintln!("{e}"))
            .ok()
    }

    fn request_passphrase(&self, description: &str) -> Option<SecretString> {
        self.inner()
            .request(description, true)
            .map_err(|e| eprintln!("{e}"))
            .ok()
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn executable(path: &std::path::Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn finds_a_plugin_mise_installed_but_not_on_path() {
        let installs = tempfile::tempdir().unwrap();
        let binary = installs
            .path()
            .join("github-remko-age-plugin-se/0.2.1/age-plugin-se");
        executable(&binary);
        // another tool's binary of the same name is not taken
        executable(
            &installs
                .path()
                .join("other-tool/1.0/bin/age-plugin-yubikey"),
        );
        assert_eq!(find_installed(installs.path(), "se"), Some(binary));
        assert_eq!(find_installed(installs.path(), "yubikey"), None);
        assert_eq!(find_installed(installs.path(), "tpm"), None);
    }

    #[test]
    fn a_link_to_a_version_is_not_a_second_candidate() {
        let installs = tempfile::tempdir().unwrap();
        let tool = installs.path().join("age-plugin-yubikey");
        let binary = tool.join("0.5.1/bin/age-plugin-yubikey");
        executable(&binary);
        std::os::unix::fs::symlink(tool.join("0.5.1"), tool.join("latest")).unwrap();
        assert_eq!(find_installed(installs.path(), "yubikey"), Some(binary));
    }
}
