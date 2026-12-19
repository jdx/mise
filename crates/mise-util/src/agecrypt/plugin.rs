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
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use age::secrecy::{ExposeSecret, SecretBox, SecretString};
use age::{Decryptor, Identity};
use age_core::format::{FILE_KEY_BYTES, FileKey, Stanza};
use age_core::plugin::{Connection, IDENTITY_V1, RECIPIENT_V1, Reply, Response};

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
const CMD_RECIPIENT_STANZA: &str = "recipient-stanza";
const CMD_LABELS: &str = "labels";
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
    // the plugins with a mise registry entry on this platform, each named
    // after its binary (age-plugin-tpm is published for Linux only)
    const IN_REGISTRY: &[&str] = if cfg!(target_os = "linux") {
        &["se", "tpm", "yubikey"]
    } else {
        &["se", "yubikey"]
    };
    if IN_REGISTRY.contains(&plugin) {
        format!(
            "{binary} was not found on PATH or among the tools mise installed; install it with `mise use -g {binary}`"
        )
    } else {
        format!(
            "{binary} was not found on PATH or among the tools mise installed; install it and put it on PATH"
        )
    }
}

/// The first plugin binary in the absolute, non-shim entries of `path` that
/// is not `mise_bin`. A shim directory left on PATH from another `HOME` or
/// `MISE_DATA_DIR` is not one `search_dirs` knows, and its entry would run
/// mise again, so a candidate that is the mise binary is passed over.
fn find_on_path(path: &OsStr, plugin: &str, mise_bin: &Path) -> Option<PathBuf> {
    let names = file::executable_names(&binary_name(plugin));
    search_dirs(path).into_iter().find_map(|dir| {
        names.iter().map(|name| dir.join(name)).find(|candidate| {
            file::is_executable(candidate)
                && !same_file::is_same_file(candidate, mise_bin).unwrap_or(false)
        })
    })
}

/// The plugin binary: from PATH without the mise shim directories, else from
/// a tool mise installed. PATH is read now, not when mise started.
///
/// The installs fallback matters because `[env]` is resolved before mise
/// knows the toolset, so a plugin installed with `mise use -g` is on PATH only
/// in a shell where mise is already activated with its tool paths.
fn find_binary(plugin: &str) -> Option<PathBuf> {
    let on_path = std::env::var_os("PATH")
        .and_then(|path| find_on_path(&path, plugin, &crate::env::MISE_BIN));
    if on_path.is_some() || crate::testing::in_tests() {
        return on_path;
    }
    static INSTALLED: LazyLock<Mutex<HashMap<String, Option<PathBuf>>>> =
        LazyLock::new(Default::default);
    INSTALLED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(plugin.to_string())
        .or_insert_with(|| {
            let roots = Roots {
                installs: &crate::dirs::INSTALLS,
                state: &crate::dirs::STATE,
                cache: &crate::dirs::CACHE,
            };
            find_installed(&roots, plugin)
        })
        .clone()
}

/// The `PATH` entries a plugin may come from. The plugin spec forbids
/// searching relative entries: `.` or an empty entry would run a binary from
/// the project directory. Shim directories are left out because a shim runs
/// `mise exec`, which would decrypt the environment again.
fn search_dirs(path: &std::ffi::OsStr) -> Vec<PathBuf> {
    std::env::split_paths(path)
        .filter(|dir| dir.is_absolute() && !file::is_mise_dispatch_dir(dir))
        .collect()
}

/// Where mise keeps its tools and its marks of installs it has not finished.
struct Roots<'a> {
    installs: &'a Path,
    state: &'a Path,
    cache: &'a Path,
}

impl Roots<'_> {
    /// Whether mise started installing `tool`/`version` and has not finished:
    /// its marker in the state directory, or in the cache, where mise
    /// 2026.10.3 and earlier put it.
    fn is_incomplete(&self, tool: &std::ffi::OsStr, version: &std::ffi::OsStr) -> bool {
        self.state
            .join("incomplete-installs")
            .join(tool)
            .join(version)
            .join("incomplete")
            .exists()
            || self
                .cache
                .join(tool)
                .join(version)
                .join("incomplete")
                .exists()
    }
}

/// The plugin binary inside a tool mise installed, such as
/// `github-remko-age-plugin-se/0.2.1/age-plugin-se`. Installs mise has not
/// finished are skipped. Of several installed versions, the one whose install
/// directory was created last wins: version strings are not compared, and a
/// binary's own timestamp comes from its release archive.
fn find_installed(roots: &Roots<'_>, plugin: &str) -> Option<PathBuf> {
    let binary = binary_name(plugin);
    let names = file::executable_names(&binary);
    let mut found: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    let tools = std::fs::read_dir(roots.installs).ok()?;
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
            if version.file_type().is_ok_and(|t| t.is_symlink())
                || !path.is_dir()
                || roots.is_incomplete(&tool.file_name(), &version.file_name())
            {
                continue;
            }
            let installed_at = std::fs::metadata(&path)
                .and_then(|m| m.created().or_else(|_| m.modified()))
                .unwrap_or(std::time::UNIX_EPOCH);
            for candidate in walk_for(&path, &names, 3) {
                found.push((installed_at, candidate));
            }
        }
    }
    found.into_iter().max_by_key(|(t, _)| *t).map(|(_, p)| p)
}

/// Executables named one of `names` in `dir`, down to `depth` levels.
fn walk_for(dir: &Path, names: &[String], depth: usize) -> Vec<PathBuf> {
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
    !crate::testing::in_tests()
        && !crate::env::prompts_disabled()
        && console::user_attended_stderr()
}

/// Forgets every file key and outcome, for tests that decrypt the same
/// ciphertext under different plugin behavior.
#[cfg(all(test, unix))]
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

/// Whether a header has a stanza no native identity reads.
fn has_foreign_stanza(stanzas: &[Stanza]) -> bool {
    stanzas
        .iter()
        .any(|s| !NATIVE_TAGS.contains(&s.tag.as_str()) && !s.tag.ends_with("-grease"))
}

/// Hardware plugins whose identities only read their own stanza types, never
/// native ones, so a header with only native stanzas is not theirs and need
/// not cost a Touch ID or PIN prompt. Other plugins, such as
/// age-plugin-sshagent, can decrypt native `X25519` stanzas and are offered
/// every header the software identities could not open.
const HARDWARE_ONLY: &[&str] = &["se", "tpm", "yubikey"];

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
    /// Whether this plugin could unwrap a header with these stanzas.
    fn may_unwrap(&self, stanzas: &[Stanza]) -> bool {
        !HARDWARE_ONLY.contains(&self.name.as_str()) || has_foreign_stanza(stanzas)
    }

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
            |command, reply| match command.tag.as_str() {
                CMD_MSG | CMD_CONFIRM | CMD_REQUEST_PUBLIC | CMD_REQUEST_SECRET => {
                    callbacks.answer(&command, reply, &mut session.errors)
                }
                CMD_FILE_KEY => {
                    let index = command
                        .args
                        .first()
                        .and_then(|i| i.parse::<usize>().ok())
                        .filter(|i| *i < files.len() && !session.keys.contains_key(i));
                    match index {
                        Some(index) if command.body.len() == FILE_KEY_BYTES => {
                            let key =
                                FileKey::init_with_mut(|out| out.copy_from_slice(&command.body));
                            session.keys.insert(index, key);
                            reply.ok(None)
                        }
                        _ => reply.fail(),
                    }
                }
                CMD_ERROR => {
                    let body = String::from_utf8_lossy(&command.body);
                    session.errors.push(format!("{binary_name}: {body}"));
                    reply.ok(None)
                }
                _ => reply.fail(),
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
        if !self.may_unwrap(stanzas) {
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

/// A plugin recipient (`age1se1…`, `age1yubikey1…`), wrapped by the plugin
/// mise found with [`find_binary`], so encrypting never runs a mise shim.
pub struct PluginRecipient {
    name: String,
    binary: PathBuf,
    recipient: String,
}

impl PluginRecipient {
    /// The recipient, or an error naming the plugin it needs and how to
    /// install it.
    pub fn new(recipient: &age::plugin::Recipient) -> Result<Self, String> {
        let name = recipient.plugin().to_string();
        match find_binary(&name) {
            Some(binary) => Ok(Self {
                name,
                binary,
                recipient: recipient.to_string(),
            }),
            None => Err(install_hint(&name)),
        }
    }

    fn wrap(&self, file_key: &FileKey) -> io::Result<(Vec<Stanza>, HashSet<String>)> {
        let binary_name = binary_name(&self.name);
        let died = |e: io::Error| match e.kind() {
            io::ErrorKind::UnexpectedEof => io::Error::other(format!(
                "{binary_name} exited unexpectedly; run with AGEDEBUG=plugin to see its output"
            )),
            _ => io::Error::other(format!("{binary_name}: {e}")),
        };
        let mut conn = Connection::open(&self.binary, RECIPIENT_V1).map_err(died)?;
        conn.unidir_send(|mut phase| {
            phase.send("add-recipient", &[self.recipient.as_str()], &[])?;
            phase.send("extension-labels", &[], &[])?;
            phase.send("wrap-file-key", &[], file_key.expose_secret())
        })
        .map_err(died)?;

        let callbacks = PluginCallbacks::new(&self.name);
        let mut stanzas = Vec::new();
        let mut labels = HashSet::new();
        let mut errors = Vec::new();
        conn.bidir_receive(
            &[
                CMD_MSG,
                CMD_CONFIRM,
                CMD_REQUEST_PUBLIC,
                CMD_REQUEST_SECRET,
                CMD_RECIPIENT_STANZA,
                CMD_LABELS,
                CMD_ERROR,
            ],
            |command, reply| match command.tag.as_str() {
                CMD_MSG | CMD_CONFIRM | CMD_REQUEST_PUBLIC | CMD_REQUEST_SECRET => {
                    callbacks.answer(&command, reply, &mut errors)
                }
                CMD_RECIPIENT_STANZA => {
                    // `recipient-stanza <file index> <tag> <args…>`; one file
                    if command.args.len() >= 2 && command.args[0] == "0" {
                        stanzas.push(Stanza {
                            tag: command.args[1].clone(),
                            args: command.args[2..].to_vec(),
                            body: command.body,
                        });
                    } else {
                        errors.push(format!("{binary_name} sent a malformed recipient stanza"));
                    }
                    reply.ok(None)
                }
                CMD_LABELS => {
                    labels.extend(command.args);
                    reply.ok(None)
                }
                CMD_ERROR => {
                    let body = String::from_utf8_lossy(&command.body);
                    errors.push(format!("{binary_name}: {body}"));
                    reply.ok(None)
                }
                _ => reply.fail(),
            },
        )
        .map_err(died)?;
        if !errors.is_empty() {
            return Err(io::Error::other(errors.join("\n")));
        }
        if stanzas.is_empty() {
            return Err(io::Error::other(format!(
                "{binary_name} did not wrap the file key for {}",
                self.recipient
            )));
        }
        Ok((stanzas, labels))
    }
}

impl age::Recipient for PluginRecipient {
    fn wrap_file_key(
        &self,
        file_key: &FileKey,
    ) -> Result<(Vec<Stanza>, HashSet<String>), age::EncryptError> {
        self.wrap(file_key).map_err(age::EncryptError::Io)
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
    let pending: Vec<(HeaderKey, Vec<Stanza>)> = ciphertexts
        .iter()
        .filter_map(|c| header_stanzas(c))
        .filter(|stanzas| plugins.iter().any(|p| p.may_unwrap(stanzas)))
        .map(|stanzas| (header_key(&stanzas), stanzas))
        .filter(|(header, _)| cached_file_key(header).is_none() && seen.insert(header.clone()))
        .collect();
    // A single value gains nothing from a batch; decrypting it starts the
    // plugin the same way.
    if pending.len() < 2 {
        return;
    }
    for plugin in plugins {
        // This plugin's batch: what it may read, is not yet unwrapped, and it
        // has not already answered. `pending` itself is left alone, so what
        // one plugin answered never hides a header from the next.
        let batch: Vec<&(HeaderKey, Vec<Stanza>)> = pending
            .iter()
            .filter(|(header, stanzas)| {
                plugin.may_unwrap(stanzas)
                    && cached_file_key(header).is_none()
                    && recorded_outcome(&plugin.name, header).is_none()
            })
            .collect();
        if batch.len() < 2 {
            continue;
        }
        let files: Vec<&[Stanza]> = batch.iter().map(|(_, s)| s.as_slice()).collect();
        let mut session = match plugin.run_session(&files) {
            Ok(session) => session,
            Err(e) => {
                // The plugin died or broke the protocol mid-session, most
                // likely with the prompt still open: remember it, or the
                // decryption that follows starts it again for every value.
                let error = format!("{} failed: {e}", binary_name(&plugin.name));
                debug!("age: {error}");
                for (header, _) in &batch {
                    record_outcome(&plugin.name, header.clone(), Outcome::Failed(error.clone()));
                }
                continue;
            }
        };
        let unwrapped_any = !session.keys.is_empty();
        for (index, (header, _)) in batch.iter().enumerate() {
            if let Some(key) = session.keys.remove(&index) {
                cache_file_key(header.clone(), &key);
            }
        }
        // An error with nothing unwrapped is most likely a cancelled prompt:
        // do not ask again for each value. Anything else is left for the
        // decryption that follows to try one file at a time, since a plugin
        // may answer only the first file of a session.
        if !unwrapped_any && !session.errors.is_empty() {
            let error = session.errors.join("\n");
            for (header, _) in &batch {
                if cached_file_key(header).is_none() {
                    record_outcome(&plugin.name, header.clone(), Outcome::Failed(error.clone()));
                }
            }
        }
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

    /// Answers a `msg`, `confirm`, `request-public` or `request-secret`
    /// command, adding to `errors` what mise could not ask.
    fn answer<R: io::Read, W: io::Write>(
        &self,
        command: &Stanza,
        reply: Reply<'_, R, W>,
        errors: &mut Vec<String>,
    ) -> Response {
        let body = String::from_utf8_lossy(&command.body);
        let result = match command.tag.as_str() {
            CMD_MSG => {
                self.display_message(&body);
                return reply.ok(None);
            }
            CMD_CONFIRM => {
                let decode = |arg: Option<&String>| {
                    arg.and_then(|a| {
                        base64::Engine::decode(&base64::engine::general_purpose::STANDARD_NO_PAD, a)
                            .ok()
                    })
                    .map(|s| String::from_utf8_lossy(&s).into_owned())
                };
                let Some(yes) = decode(command.args.first()) else {
                    return reply.fail();
                };
                let no = decode(command.args.get(1));
                match self.confirm(&body, &yes, no.as_deref()) {
                    Ok(answer) => {
                        return reply.ok_with_metadata(&[if answer { "yes" } else { "no" }], None);
                    }
                    Err(error) => Err(error),
                }
            }
            CMD_REQUEST_PUBLIC => self.request(&body, false),
            CMD_REQUEST_SECRET => self.request(&body, true),
            _ => return reply.fail(),
        };
        match result {
            Ok(value) => reply.ok(Some(value.expose_secret().as_bytes())),
            Err(error) => {
                errors.push(error);
                reply.fail()
            }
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn executable(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn roots(dir: &Path) -> (PathBuf, PathBuf, PathBuf) {
        (dir.join("installs"), dir.join("state"), dir.join("cache"))
    }

    fn find(dir: &Path, plugin: &str) -> Option<PathBuf> {
        let (installs, state, cache) = roots(dir);
        find_installed(
            &Roots {
                installs: &installs,
                state: &state,
                cache: &cache,
            },
            plugin,
        )
    }

    #[test]
    fn finds_a_plugin_mise_installed_but_not_on_path() {
        let dir = tempfile::tempdir().unwrap();
        let installs = roots(dir.path()).0;
        let binary = installs.join("github-remko-age-plugin-se/0.2.1/age-plugin-se");
        executable(&binary);
        // another tool's binary of the same name is not taken
        executable(&installs.join("other-tool/1.0/bin/age-plugin-yubikey"));
        assert_eq!(find(dir.path(), "se"), Some(binary));
        assert_eq!(find(dir.path(), "yubikey"), None);
        assert_eq!(find(dir.path(), "tpm"), None);
    }

    #[test]
    fn a_link_to_a_version_is_not_a_second_candidate() {
        let dir = tempfile::tempdir().unwrap();
        let tool = roots(dir.path()).0.join("age-plugin-yubikey");
        let binary = tool.join("0.5.1/bin/age-plugin-yubikey");
        executable(&binary);
        std::os::unix::fs::symlink(tool.join("0.5.1"), tool.join("latest")).unwrap();
        assert_eq!(find(dir.path(), "yubikey"), Some(binary));
    }

    #[test]
    fn an_unfinished_install_is_not_used() {
        let dir = tempfile::tempdir().unwrap();
        let (installs, state, cache) = roots(dir.path());
        let tool = installs.join("github-remko-age-plugin-se");
        let finished = tool.join("0.2.0/age-plugin-se");
        executable(&finished);
        // installed later, but not finished: marked in the state directory
        std::thread::sleep(std::time::Duration::from_millis(20));
        executable(&tool.join("0.2.1/age-plugin-se"));
        let marker = state.join("incomplete-installs/github-remko-age-plugin-se/0.2.1");
        std::fs::create_dir_all(&marker).unwrap();
        std::fs::write(marker.join("incomplete"), "").unwrap();
        assert_eq!(find(dir.path(), "se"), Some(finished.clone()));
        // or in the cache, as mise 2026.10.3 and earlier marked it
        std::fs::remove_dir_all(state.join("incomplete-installs")).unwrap();
        let legacy = cache.join("github-remko-age-plugin-se/0.2.1");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("incomplete"), "").unwrap();
        assert_eq!(find(dir.path(), "se"), Some(finished));
    }

    #[test]
    fn the_version_installed_last_wins_whatever_its_number() {
        let dir = tempfile::tempdir().unwrap();
        let tool = roots(dir.path()).0.join("github-remko-age-plugin-se");
        executable(&tool.join("0.2.1/age-plugin-se"));
        std::thread::sleep(std::time::Duration::from_millis(20));
        // a downgrade, installed after the newer release
        let older = tool.join("0.1.4/age-plugin-se");
        executable(&older);
        assert_eq!(find(dir.path(), "se"), Some(older));
    }

    #[test]
    fn a_mise_shim_from_another_data_dir_is_passed_over() {
        let tmp = tempfile::tempdir().unwrap();
        let mise_bin = tmp.path().join("mise");
        executable(&mise_bin);
        let foreign_shims = tmp.path().join("old-home/shims");
        std::fs::create_dir_all(&foreign_shims).unwrap();
        std::os::unix::fs::symlink(&mise_bin, foreign_shims.join("age-plugin-se")).unwrap();
        let bin = tmp.path().join("bin");
        let plugin = bin.join("age-plugin-se");
        executable(&plugin);
        let path = std::env::join_paths([&foreign_shims, &bin]).unwrap();
        assert_eq!(find_on_path(&path, "se", &mise_bin), Some(plugin));
        let only_shims = std::env::join_paths([&foreign_shims]).unwrap();
        assert_eq!(find_on_path(&only_shims, "se", &mise_bin), None);
    }

    #[test]
    fn relative_path_entries_are_not_searched() {
        let path = std::env::join_paths([".", "bin", "/usr/bin"]).unwrap();
        assert_eq!(search_dirs(&path), vec![PathBuf::from("/usr/bin")]);
        let empty_entry = std::ffi::OsString::from(":/usr/bin");
        assert_eq!(search_dirs(&empty_entry), vec![PathBuf::from("/usr/bin")]);
    }
}
