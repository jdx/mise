//! age encryption shared by encrypted tracked files and the
//! experimental `[env]` age directives (`mise set --age-encrypt`, decrypted
//! when the environment is resolved).
//!
//! This module is the stable core: identity discovery (`MISE_AGE_KEY`, the
//! `age.*` settings, `~/.config/mise/age.txt`, the default SSH keys),
//! recipient parsing and byte-level encryption.
//! Nothing here is gated behind `settings.experimental`. The directive layer
//! in `directive` keeps its own gate and its own wording.

use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};

use age::ssh;
use age::{Decryptor, Encryptor, Identity, IdentityFile, Recipient};
use eyre::{Result, bail, eyre};
use indexmap::IndexSet;

use crate::file::{self, display_path, replace_path};
use crate::{dirs, env};
use mise_settings::Settings;

mod plugin;

pub use plugin::{MissingPlugin, PluginIdentity, PluginRecipient, install_hint};

pub const ZSTD_COMPRESSION_LEVEL: i32 = 3;

/// Why an SSH identity mise loaded cannot actually decrypt anything.
///
/// `ssh::Identity::from_buffer` succeeds for these keys, so they look loaded,
/// but age maps them to `None` when matching stanzas. The decryptor then
/// reports "No matching keys found", which blames the recipient when the real
/// problem is that the identity could not be read at all.
#[derive(Debug, PartialEq, Eq)]
pub enum UnusableSshIdentity {
    Passphrase,
    EncryptedPem,
    EncryptedCipher(String),
    Hardware(String),
    KeyType(String),
}

impl UnusableSshIdentity {
    fn classify(identity: &ssh::Identity) -> Option<Self> {
        match identity {
            ssh::Identity::Unencrypted(_) => None,
            ssh::Identity::Encrypted(_) => Some(Self::Passphrase),
            ssh::Identity::Unsupported(key) => Some(match key {
                ssh::UnsupportedKey::EncryptedPem => Self::EncryptedPem,
                ssh::UnsupportedKey::EncryptedSsh(cipher) => Self::EncryptedCipher(cipher.clone()),
                ssh::UnsupportedKey::Hardware(kind) => Self::Hardware(kind.clone()),
                ssh::UnsupportedKey::Type(kind) => Self::KeyType(kind.clone()),
            }),
        }
    }

    fn reason(&self) -> String {
        match self {
            Self::Passphrase => {
                "is protected by a passphrase, which mise does not prompt for".to_string()
            }
            Self::EncryptedPem => "is an encrypted PEM key, a format age cannot read".to_string(),
            Self::EncryptedCipher(cipher) => {
                format!("is encrypted with {cipher}, a cipher age does not support")
            }
            Self::Hardware(kind) => {
                format!("is a {kind} key held on a hardware security key")
            }
            Self::KeyType(kind) => format!("is a {kind} key, a type age does not support"),
        }
    }
}

/// Explain identities that were loaded but could not participate in decryption.
///
/// Only worth saying once decryption has already failed: an unreadable key
/// sitting beside a working one costs the user nothing.
pub fn unusable_identity_hint(unusable: &[(PathBuf, UnusableSshIdentity)]) -> String {
    if unusable.is_empty() {
        return String::new();
    }
    let mut hint = String::new();
    for (path, reason) in unusable {
        hint.push_str(&format!(
            "\nhint: {} {}, so it could not be used",
            display_path(path),
            reason.reason()
        ));
    }
    hint.push_str(
        "\nhint: use an identity mise can read, or set settings.age.key_file to an age key",
    );
    hint
}

/// Every identity this machine can decrypt with, in the order they were
/// found, plus what is known about the ones that cannot.
#[derive(Default)]
pub struct LoadedIdentities {
    pub identities: Vec<Box<dyn Identity + Send + Sync>>,
    pub unusable: Vec<(PathBuf, UnusableSshIdentity)>,
    /// The public keys of the native identities among them (`age1…` for
    /// x25519, `age1pq1…` for post-quantum), so a caller can tell whether
    /// this machine is among a set of recipients.
    pub native_public: Vec<String>,
    /// How many `AGE-PLUGIN-…` identity lines were found, loaded or not.
    pub plugins: usize,
    /// The plugin identities among `identities`, for [`LoadedIdentities::prefetch`].
    pub plugin_identities: Vec<PluginIdentity>,
    /// Plugin identities whose `age-plugin-<name>` binary is not installed.
    pub missing_plugins: Vec<MissingPlugin>,
}

impl LoadedIdentities {
    /// What to tell the user once decryption has failed: the identities that
    /// were found but could not be used, and the plugins that are missing.
    pub fn hint(&self) -> String {
        let mut hint = unusable_identity_hint(&self.unusable);
        for missing in &self.missing_plugins {
            hint.push_str(&format!(
                "\nhint: an identity needs the age plugin {}",
                install_hint(&missing.name)
            ));
        }
        hint
    }

    /// Unwraps, with one plugin process per plugin, the file keys of every
    /// ciphertext a plugin identity is needed for, so decrypting them after
    /// this asks for Touch ID or a PIN once instead of once per ciphertext.
    /// Does nothing when no plugin identity is loaded or nothing needs one.
    pub fn prefetch(&self, ciphertexts: &[Vec<u8>]) {
        plugin::prefetch(&self.plugin_identities, ciphertexts);
    }
}

/// Why `decrypt_bytes` could not produce the plaintext.
#[derive(Debug)]
pub enum DecryptError {
    /// No identity at all: nothing to try.
    NoIdentities,
    /// Identities were tried and none matched.
    Failed { error: String, hint: String },
    /// Not an age file, or a damaged one.
    Corrupt(String),
}

impl std::fmt::Display for DecryptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoIdentities => write!(f, "no age identity is available on this machine"),
            Self::Failed { error, hint } => write!(f, "{error}{hint}"),
            Self::Corrupt(reason) => write!(f, "{reason}"),
        }
    }
}

impl std::error::Error for DecryptError {}

pub const MAX_ENCRYPTED_BYTES: u64 = 256 * 1024 * 1024;
pub const MAX_PLAINTEXT_BYTES: u64 = 1024 * 1024 * 1024;

pub fn read_bounded(reader: impl Read, limit: u64) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(std::io::Error::other(
            "encrypted content exceeds the size limit",
        ));
    }
    Ok(bytes)
}

/// zstd-compressed, then age-encrypted for `recipients`.
pub fn encrypt_bytes(
    plaintext: &[u8],
    recipients: &[Box<dyn Recipient + Send>],
) -> Result<Vec<u8>> {
    if recipients.is_empty() {
        bail!("no age recipients to encrypt for");
    }
    if plaintext.len() as u64 > MAX_PLAINTEXT_BYTES {
        bail!("plaintext exceeds the size limit");
    }
    let compressed = zstd::encode_all(plaintext, ZSTD_COMPRESSION_LEVEL)?;
    if compressed.len() as u64 > MAX_ENCRYPTED_BYTES {
        bail!("compressed payload exceeds the size limit");
    }
    let encryptor =
        Encryptor::with_recipients(recipients.iter().map(|r| r.as_ref() as &dyn Recipient))
            .map_err(|e| eyre!("creating the age encryptor: {e}"))?;
    let mut out = Vec::new();
    let mut writer = encryptor.wrap_output(&mut out)?;
    writer.write_all(&compressed)?;
    writer.finish()?;
    if out.len() as u64 > MAX_ENCRYPTED_BYTES {
        bail!("encrypted payload exceeds the size limit");
    }
    Ok(out)
}

pub async fn decrypt_bytes_mode(
    ciphertext: &[u8],
    interactive: bool,
) -> Result<Vec<u8>, DecryptError> {
    if ciphertext.len() as u64 > MAX_ENCRYPTED_BYTES {
        return Err(DecryptError::Corrupt(
            "encrypted payload exceeds the size limit".into(),
        ));
    }
    let loaded = load_identities(interactive).await;
    if loaded.identities.is_empty() {
        if loaded.plugins > 0 {
            return Err(DecryptError::Failed {
                error: "hardware identity requires an interactive restore with its age plugin installed".into(),
                hint: loaded.hint(),
            });
        }
        return Err(DecryptError::NoIdentities);
    }
    let decryptor = Decryptor::new(ciphertext)
        .map_err(|e| DecryptError::Corrupt(format!("not an age file: {e}")))?;
    let refs: Vec<&dyn Identity> = loaded
        .identities
        .iter()
        .map(|i| i.as_ref() as &dyn Identity)
        .collect();
    let mut reader = decryptor.decrypt(refs.into_iter()).map_err(|e| match e {
        // a header that does not parse or authenticate is damaged whatever
        // identity reads it; another key would not help
        age::DecryptError::InvalidHeader
        | age::DecryptError::InvalidMac
        | age::DecryptError::UnknownFormat => {
            DecryptError::Corrupt(format!("damaged age file: {e}"))
        }
        e => DecryptError::Failed {
            error: e.to_string(),
            hint: loaded.hint(),
        },
    })?;
    let compressed = read_bounded(&mut reader, MAX_ENCRYPTED_BYTES)
        .map_err(|e| DecryptError::Corrupt(format!("reading the age payload: {e}")))?;
    let decoder = zstd::stream::read::Decoder::new(&compressed[..])
        .map_err(|e| DecryptError::Corrupt(format!("decompressing the payload: {e}")))?;
    read_bounded(decoder, MAX_PLAINTEXT_BYTES)
        .map_err(|e| DecryptError::Corrupt(format!("decompressing the payload: {e}")))
}

/// The recipients this machine's own identities imply: the public key of
/// every native identity in the key file, and the `.pub` of every default
/// SSH key. Empty when there is none; not an error.
///
/// age will not encrypt to a post-quantum recipient alongside a classic one,
/// so when the key file holds a post-quantum identity only the post-quantum
/// recipients are used.
pub async fn default_recipient_strings() -> Result<Vec<String>> {
    let mut native = Vec::new();
    if let Some(key_file) = get_default_key_file().await
        && key_file.exists()
    {
        let content = file::read_to_string(&key_file)?;
        native.extend(content.lines().filter_map(NativeIdentity::parse));
    }
    let mut ssh = Vec::new();
    if !native.iter().any(NativeIdentity::is_post_quantum) {
        for path in get_default_ssh_key_paths() {
            if path.exists()
                && let Ok(recipient) = ssh_public_key_for_private(&path).await
            {
                ssh.push(recipient);
            }
        }
    }
    Ok(default_recipients(&native, ssh))
}

/// The public keys of `native`, then `ssh`, without duplicates; only the
/// post-quantum ones when there is any, because age cannot mix the kinds.
fn default_recipients(native: &[NativeIdentity], ssh: Vec<String>) -> Vec<String> {
    let post_quantum = native.iter().any(NativeIdentity::is_post_quantum);
    let mut recipients: IndexSet<String> = native
        .iter()
        .filter(|identity| !post_quantum || identity.is_post_quantum())
        .map(NativeIdentity::public_string)
        .collect();
    if !post_quantum {
        recipients.extend(ssh);
    }
    recipients.into_iter().collect()
}

/// `age1…` or `ssh-…`; `None` for anything else.
pub fn parse_recipient(recipient_str: &str) -> Result<Option<Box<dyn Recipient + Send>>> {
    parse_recipient_mode(recipient_str, true)
}

pub fn parse_recipient_mode(
    recipient_str: &str,
    interactive: bool,
) -> Result<Option<Box<dyn Recipient + Send>>> {
    let trimmed = recipient_str.trim();
    if trimmed.starts_with("age1tag1") {
        return classic::tag(trimmed).map(Some);
    }
    if trimmed.starts_with("age1tagpq1") {
        return trimmed
            .parse::<age::tagpq::Recipient>()
            .map(|r| Some(Box::new(r) as Box<dyn Recipient + Send>))
            .map_err(|e| eyre!("invalid tagged post-quantum age recipient: {e}"));
    }
    // `age1pq1…` is also a well-formed plugin recipient (for a plugin named
    // `pq`), so it has to be claimed before the plugin check below.
    if trimmed.starts_with("age1pq1") {
        return trimmed
            .parse::<age::pq::Recipient>()
            .map(|r| Some(Box::new(r) as Box<dyn Recipient + Send>))
            .map_err(|e| eyre!("invalid post-quantum age recipient {trimmed:?}: {e}"));
    }
    if trimmed.starts_with("age1") && trimmed.parse::<age::plugin::Recipient>().is_err() {
        classic::x25519(trimmed).map(Some)
    } else if trimmed.starts_with("ssh-") {
        classic::ssh(trimmed).map(Some)
    } else if let Ok(recipient) = trimmed.parse::<age::plugin::Recipient>() {
        if !interactive {
            return Err(eyre!(
                "plugin-dependent age recipients require interactive synchronization; use a native age, SSH, or tagged public recipient for background encryption"
            ));
        }
        let plugin = PluginRecipient::new(&recipient)
            .map_err(|hint| eyre!("cannot encrypt to {trimmed}: {hint}"))?;
        Ok(Some(Box::new(plugin)))
    } else {
        Ok(None)
    }
}

/// The pre-post-quantum recipient types: X25519 (`age1…`), tagged
/// (`age1tag1…`) and SSH. age 0.13 deprecates them for new keys, but mise
/// keeps encrypting to the ones users have already configured, as age itself
/// advises.
#[expect(
    deprecated,
    reason = "existing classic recipients must stay usable; age keeps them for compatibility"
)]
mod classic {
    use age::Recipient;
    use eyre::{Result, eyre};

    pub(super) fn x25519(s: &str) -> Result<Box<dyn Recipient + Send>> {
        s.parse::<age::x25519::Recipient>()
            .map(|r| Box::new(r) as Box<dyn Recipient + Send>)
            .map_err(|e| eyre!("invalid age recipient {s:?}: {e}"))
    }

    pub(super) fn tag(s: &str) -> Result<Box<dyn Recipient + Send>> {
        s.parse::<age::tag::Recipient>()
            .map(|r| Box::new(r) as Box<dyn Recipient + Send>)
            .map_err(|e| eyre!("invalid tagged age recipient: {e}"))
    }

    /// The age crate validates the key material.
    pub(super) fn ssh(s: &str) -> Result<Box<dyn Recipient + Send>> {
        s.parse::<age::ssh::Recipient>()
            .map(|r| Box::new(r) as Box<dyn Recipient + Send>)
            .map_err(|e| eyre!("invalid SSH recipient: {e:?}"))
    }
}

/// A native age secret key: x25519 (`AGE-SECRET-KEY-1…`) or post-quantum
/// (`AGE-SECRET-KEY-PQ-1…`, what `age-keygen` makes since age 1.4).
pub enum NativeIdentity {
    X25519(age::x25519::Identity),
    Pq(age::pq::Identity),
}

impl NativeIdentity {
    /// One line of a key file or `MISE_AGE_KEY`; `None` for anything that is
    /// not a native secret key (comments, plugin identities, garbage).
    pub fn parse(line: &str) -> Option<Self> {
        let line = line.trim();
        if line.starts_with("AGE-SECRET-KEY-PQ-") {
            line.parse().ok().map(Self::Pq)
        } else if line.starts_with("AGE-SECRET-KEY-") {
            line.parse().ok().map(Self::X25519)
        } else {
            None
        }
    }

    pub fn is_post_quantum(&self) -> bool {
        matches!(self, Self::Pq(_))
    }

    pub fn to_recipient(&self) -> Box<dyn Recipient + Send> {
        match self {
            Self::X25519(identity) => Box::new(identity.to_public()),
            Self::Pq(identity) => Box::new(identity.to_public()),
        }
    }

    pub fn public_string(&self) -> String {
        match self {
            Self::X25519(identity) => identity.to_public().to_string(),
            Self::Pq(identity) => identity.to_public().to_string(),
        }
    }

    pub fn into_identity(self) -> Box<dyn Identity + Send + Sync> {
        match self {
            Self::X25519(identity) => Box::new(identity),
            Self::Pq(identity) => Box::new(identity),
        }
    }
}

/// The public key beside an SSH private key: age cannot derive it, so the
/// `.pub` file must exist.
pub async fn ssh_public_key_for_private(path: &Path) -> Result<String> {
    let pub_path = path.with_extension("pub");
    if pub_path.exists() {
        let content = file::read_to_string(&pub_path)?;
        let trimmed = content.trim();
        if trimmed.starts_with("ssh-") {
            return Ok(trimmed.to_string());
        }
    }
    bail!(
        "no public key for the SSH private key at {}; expected {}",
        display_path(path),
        display_path(&pub_path)
    )
}

/// Every identity this machine has: `MISE_AGE_KEY`, the identity files
/// named by the settings and the default `age.txt`, and the SSH keys named
/// by the settings and the default `~/.ssh/id_ed25519` / `id_rsa`.
///
/// Plugin identities (`AGE-PLUGIN-…`) are included, after the others. None
/// is started here: a plugin runs only when a header has a stanza that no
/// native identity reads, so loading costs no Touch ID or PIN prompt.
pub async fn load_all_identities() -> LoadedIdentities {
    load_identities(true).await
}

async fn load_identities(interactive: bool) -> LoadedIdentities {
    let identity_files = get_all_identity_files().await;
    let ssh_identity_files = get_all_ssh_identity_files();
    let mut loaded = LoadedIdentities::default();
    let mut plugin_sources = Vec::new();

    if let Ok(age_key) = env::var("MISE_AGE_KEY")
        && !age_key.is_empty()
    {
        plugin_sources.push(age_key.clone());
        let age_key = software_identity_text(&age_key);
        // raw secret keys first
        for line in age_key.lines() {
            if let Some(identity) = NativeIdentity::parse(line) {
                loaded.native_public.push(identity.public_string());
                loaded.identities.push(identity.into_identity());
            }
        }
        // else the whole value as an identity file
        if loaded.identities.is_empty()
            && let Ok(identity_file) = IdentityFile::from_buffer(age_key.as_bytes())
            && let Ok(mut file_identities) = identity_file.into_identities()
        {
            loaded.identities.append(&mut file_identities);
        }
    }

    for path in identity_files {
        if !path.exists() {
            continue;
        }
        match file::read_to_string(&path) {
            Ok(content) => {
                plugin_sources.push(content.clone());
                let content = software_identity_text(&content);
                if let Ok(identity_file) = IdentityFile::from_buffer(content.as_bytes())
                    && let Ok(mut file_identities) = identity_file.into_identities()
                {
                    loaded.identities.append(&mut file_identities);
                }
                for line in content.lines() {
                    if let Some(identity) = NativeIdentity::parse(line) {
                        loaded.native_public.push(identity.public_string());
                    }
                }
            }
            Err(e) => {
                debug!("age: failed to read identity file {:?}: {}", path, e);
            }
        }
    }

    for path in ssh_identity_files {
        if !path.exists() {
            continue;
        }
        match std::fs::File::open(&path) {
            Ok(file) => {
                let mut reader = BufReader::new(file);
                match ssh::Identity::from_buffer(&mut reader, Some(path.display().to_string())) {
                    Ok(identity) => {
                        if let Some(reason) = UnusableSshIdentity::classify(&identity) {
                            // Still keep it: dropping the only identity would
                            // report "no identities" instead, which is just
                            // as misleading as the message being fixed here.
                            loaded.unusable.push((path.clone(), reason));
                        }
                        loaded.identities.push(Box::new(identity));
                    }
                    Err(e) => {
                        debug!("age: failed to parse SSH identity from {:?}: {}", path, e);
                    }
                }
            }
            Err(e) => {
                debug!("age: failed to read SSH identity file {:?}: {}", path, e);
            }
        }
    }

    // Try software recovery identities before touching hardware.
    add_plugin_identities(&plugin_sources, interactive, &mut loaded);
    loaded
}

fn software_identity_text(text: &str) -> String {
    text.lines()
        .filter(|line| !line.trim().starts_with("AGE-PLUGIN-"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn add_plugin_identities(texts: &[String], interactive: bool, loaded: &mut LoadedIdentities) {
    loaded.plugins += texts
        .iter()
        .flat_map(|text| text.lines())
        .filter(|line| line.trim().starts_with("AGE-PLUGIN-"))
        .count();
    // Hardware plugins can display native dialogs without asking callbacks.
    // Never start them during background work or routine diagnostics.
    if !interactive || loaded.plugins == 0 {
        return;
    }
    let (found, missing) = plugin::plugin_identities(texts);
    for identity in &found {
        loaded.identities.push(Box::new(identity.clone()));
    }
    loaded.plugin_identities = found;
    loaded.missing_plugins = missing;
}

/// Sync's Git reconciliation is synchronous; isolate the identity loader's
/// runtime rather than nesting a runtime on a Tokio worker.
pub fn decrypt_sync(ciphertext: &[u8], interactive: bool) -> Result<Vec<u8>> {
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?
                    .block_on(decrypt_bytes_mode(ciphertext, interactive))
                    .map_err(Into::into)
            })
            .join()
            .map_err(|_| eyre!("age decryption worker failed"))?
    })
}

async fn get_default_key_file() -> Option<PathBuf> {
    Settings::get()
        .age
        .key_file
        .clone()
        .map(replace_path)
        .or_else(|| {
            let default_path = dirs::CONFIG.join("age.txt");
            if default_path.exists() {
                Some(default_path)
            } else {
                None
            }
        })
}

async fn get_all_identity_files() -> Vec<PathBuf> {
    identity_paths_age()
}

pub fn identity_paths() -> Vec<PathBuf> {
    let mut paths = identity_paths_age();
    paths.extend(get_all_ssh_identity_files());
    paths
}

fn identity_paths_age() -> Vec<PathBuf> {
    let mut files = Vec::new();

    if let Some(ref identity_files) = Settings::get().age.identity_files {
        for path in identity_files {
            // Apply path expansion for tilde and environment variables
            files.push(replace_path(path.clone()));
        }
    }

    if let Some(key_file) = Settings::get().age.key_file.clone() {
        files.push(replace_path(key_file));
    }

    let default_age_txt = dirs::CONFIG.join("age.txt");
    if default_age_txt.exists() && !files.contains(&default_age_txt) {
        files.push(default_age_txt);
    }

    files
}

fn get_all_ssh_identity_files() -> Vec<PathBuf> {
    let mut files = Vec::new();

    if let Some(ref ssh_identity_files) = Settings::get().age.ssh_identity_files {
        for path in ssh_identity_files {
            // Apply path expansion for tilde and environment variables
            files.push(replace_path(path.clone()));
        }
    }

    files.extend(get_default_ssh_key_paths());
    files
}

fn get_default_ssh_key_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let home = &*dirs::HOME;
    let ssh_dir = home.join(".ssh");
    paths.push(ssh_dir.join("id_ed25519"));
    paths.push(ssh_dir.join("id_rsa"));
    paths
}

/// Fixed X25519 identities for tests. Plugin recipients carry no labels, and
/// age will not put one in a file beside a post-quantum recipient, so tests
/// that mix a software key with a plugin use classic keys. age 0.13
/// deprecates generating those, so they are parsed.
#[cfg(test)]
fn classic_test_identity(which: usize) -> age::x25519::Identity {
    [
        "AGE-SECRET-KEY-1F9KKUD7Z3YM3T3MNTS8WF9Z80K9JPVLKW7N2UL365R3JQVKN4G9SAV3NYZ",
        "AGE-SECRET-KEY-17MASMF7X4DVMH6M7G63X6SKEJCRF4D8MV9TC6XS2LE8XUY63QSLSFNAW3L",
    ][which]
        .parse()
        .expect("a valid X25519 identity")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_classify_unsupported_ssh_identities() {
        // `Encrypted` needs a real parsed key, so it is covered end-to-end by
        // e2e/env/test_env_age_ssh_passphrase instead. These variants carry
        // only a string, so the mapping can be checked directly.
        let cases = [
            (
                ssh::UnsupportedKey::EncryptedPem,
                UnusableSshIdentity::EncryptedPem,
            ),
            (
                ssh::UnsupportedKey::EncryptedSsh("aes256-cbc".into()),
                UnusableSshIdentity::EncryptedCipher("aes256-cbc".into()),
            ),
            (
                ssh::UnsupportedKey::Hardware("sk-ssh-ed25519".into()),
                UnusableSshIdentity::Hardware("sk-ssh-ed25519".into()),
            ),
            (
                ssh::UnsupportedKey::Type("ssh-dss".into()),
                UnusableSshIdentity::KeyType("ssh-dss".into()),
            ),
        ];
        for (key, expected) in cases {
            let identity = ssh::Identity::Unsupported(key);
            assert_eq!(UnusableSshIdentity::classify(&identity), Some(expected));
        }
    }

    #[test]
    fn test_unusable_identity_hint_stays_quiet_when_every_key_is_readable() {
        assert_eq!(unusable_identity_hint(&[]), "");
    }

    #[test]
    fn test_unusable_identity_hint_names_the_file_and_the_way_out() {
        let path = PathBuf::from("/keys/id_ed25519");
        let hint = unusable_identity_hint(&[(path.clone(), UnusableSshIdentity::Passphrase)]);
        // Compare against the rendered form: display_path uses the host
        // separator, so a literal "/keys/..." never matches on Windows.
        assert!(hint.contains(&display_path(&path)), "{hint}");
        assert!(hint.contains("passphrase"), "{hint}");
        assert!(hint.contains("settings.age.key_file"), "{hint}");
    }

    #[test]
    fn test_parse_recipient() -> Result<()> {
        let age_recipient = "age1ql3z7hjy54pw3hyww5ayyfg7zqgvc7w3j2elw8zmrj2kg5sfn9aqmcac8p";
        assert!(parse_recipient(age_recipient)?.is_some());
        // Current age-plugin-tpm exports native tagged recipients. Encryption
        // must not look for an age-plugin-tag executable or access the TPM.
        let tpm_recipient = "age1tag1q096edfp3ty6n36fj5kyq0yuesp7rdcmm7sjswzdcrekh6ash8n3uys987t";
        let tagged = parse_recipient(tpm_recipient)?.unwrap();
        assert!(encrypt_bytes(b"TPM public recipient", &[tagged]).is_ok());
        let ssh_recipient =
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJmkfJ8VZq4m5k7tJVts7+nR01fbRvLHLgeQCF6FWYr5";
        assert!(parse_recipient(ssh_recipient)?.is_some());
        assert!(parse_recipient("invalid_recipient")?.is_none());
        let err = match parse_recipient("age1notakey") {
            Err(err) => err.to_string(),
            Ok(_) => panic!("age1notakey was accepted"),
        };
        assert!(!err.contains("experimental"), "{err}");
        Ok(())
    }

    /// `age-keygen` makes post-quantum keys since age 1.4. `age1pq1…` also
    /// reads as a recipient for a plugin named `pq`, which does not exist.
    #[test]
    fn test_parse_post_quantum_recipient_and_identity() -> Result<()> {
        use age::secrecy::ExposeSecret;
        let identity = age::pq::Identity::generate();
        let public = identity.to_public().to_string();
        assert!(public.starts_with("age1pq1"), "{public}");
        let recipient = parse_recipient_mode(&public, false)?.expect("a recipient");
        let ciphertext = encrypt_bytes(b"post-quantum", &[recipient])?;

        let secret = identity.to_string().expose_secret().to_string();
        let parsed = NativeIdentity::parse(&format!("  {secret}  ")).expect("an identity");
        assert_eq!(parsed.public_string(), public);
        let mut reader = Decryptor::new(&ciphertext[..])?.decrypt(std::iter::once(
            parsed.into_identity().as_ref() as &dyn Identity,
        ))?;
        let compressed = read_bounded(&mut reader, MAX_ENCRYPTED_BYTES)?;
        assert_eq!(zstd::decode_all(&compressed[..])?, b"post-quantum");

        assert!(NativeIdentity::parse("# public key: age1pq1…").is_none());

        // defaults never mix the kinds, which age would refuse to encrypt to
        let classic = NativeIdentity::X25519(super::classic_test_identity(0));
        let ssh =
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJmkfJ8VZq4m5k7tJVts7+nR01fbRvLHLgeQCF6FWYr5";
        let classic_public = classic.public_string();
        assert_eq!(
            default_recipients(std::slice::from_ref(&classic), vec![ssh.to_string()]),
            vec![classic_public.clone(), ssh.to_string()]
        );
        let pq = NativeIdentity::parse(&secret).expect("an identity");
        let defaults = default_recipients(&[classic, pq], vec![ssh.to_string()]);
        assert_eq!(defaults, vec![public.clone()]);
        let recipients = defaults
            .iter()
            .map(|r| parse_recipient(r).map(|r| r.expect("a recipient")))
            .collect::<Result<Vec<_>>>()?;
        encrypt_bytes(b"defaults", &recipients)?;
        assert!(parse_recipient("age1pq1notakey").is_err());
        Ok(())
    }

    #[tokio::test]
    async fn test_encrypt_bytes_round_trips_and_compresses() -> Result<()> {
        use age::secrecy::ExposeSecret;
        let key = age::pq::Identity::generate();
        let recipients: Vec<Box<dyn Recipient + Send>> = vec![Box::new(key.to_public())];

        let small = b"a few bytes".to_vec();
        let ciphertext = encrypt_bytes(&small, &recipients)?;
        assert_ne!(ciphertext, small);

        // compressible: the ciphertext ends up shorter than the plaintext
        let large = "the same line again\n".repeat(5000).into_bytes();
        let large_ciphertext = encrypt_bytes(&large, &recipients)?;
        assert!(large_ciphertext.len() < large.len());

        let mut vars = crate::testing::EnvVarGuard::new();
        vars.set("MISE_AGE_KEY", key.to_string().expose_secret());
        let decrypted = decrypt_bytes_mode(&ciphertext, false).await;
        let decrypted_large = decrypt_bytes_mode(&large_ciphertext, false).await;
        vars.remove("MISE_AGE_KEY");
        assert_eq!(decrypted.unwrap(), small);
        assert_eq!(decrypted_large.unwrap(), large);
        Ok(())
    }

    #[tokio::test]
    async fn test_decrypt_bytes_reports_the_wrong_identity() -> Result<()> {
        use age::secrecy::ExposeSecret;
        let key = age::pq::Identity::generate();
        let other = age::pq::Identity::generate();
        let recipients: Vec<Box<dyn Recipient + Send>> = vec![Box::new(key.to_public())];
        let ciphertext = encrypt_bytes(b"payload", &recipients)?;

        let mut vars = crate::testing::EnvVarGuard::new();
        vars.set("MISE_AGE_KEY", other.to_string().expose_secret());
        let result = decrypt_bytes_mode(&ciphertext, false).await;
        let corrupt = decrypt_bytes_mode(b"not an age file at all", false).await;
        // the right key, but a header whose MAC does not verify
        vars.set("MISE_AGE_KEY", key.to_string().expose_secret());
        let mut tampered = ciphertext.clone();
        let mac = tampered
            .windows(4)
            .position(|w| w == b"--- ")
            .expect("age header MAC line")
            + 4;
        tampered[mac] = if tampered[mac] == b'A' { b'B' } else { b'A' };
        let damaged = decrypt_bytes_mode(&tampered, false).await;
        vars.remove("MISE_AGE_KEY");
        assert!(
            matches!(damaged, Err(DecryptError::Corrupt(_))),
            "{damaged:?}"
        );
        assert!(
            matches!(result, Err(DecryptError::Failed { .. })),
            "{result:?}"
        );
        assert!(
            matches!(corrupt, Err(DecryptError::Corrupt(_))),
            "{corrupt:?}"
        );
        Ok(())
    }

    #[test]
    fn test_encrypt_bytes_needs_a_recipient() {
        let err = encrypt_bytes(b"x", &[]).unwrap_err().to_string();
        assert!(err.contains("no age recipients"), "{err}");
        assert!(!err.contains("experimental"), "{err}");
    }
}

#[cfg(test)]
mod limits_tests {
    use super::*;

    #[test]
    fn bounded_reader_accepts_limit_and_refuses_next_byte() {
        assert_eq!(read_bounded(&b"1234"[..], 4).unwrap(), b"1234");
        assert!(read_bounded(&b"12345"[..], 4).is_err());
        let compressed = zstd::encode_all(&vec![0u8; 10000][..], 1).unwrap();
        let decoder = zstd::stream::read::Decoder::new(&compressed[..]).unwrap();
        assert!(read_bounded(decoder, 100).is_err());
    }
}

#[cfg(all(test, unix))]
mod plugin_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[tokio::test]
    async fn plugin_protocol_roundtrip_and_software_recovery() {
        use age::secrecy::ExposeSecret;
        let tmp = tempfile::tempdir().unwrap();
        let executable = tmp.path().join("age-plugin-se");
        std::fs::write(
            &executable,
            include_str!("agecrypt/fixtures/age-plugin-se.py"),
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut vars = crate::testing::EnvVarGuard::new();
        vars.remove("MISE_TEST_PLUGIN_MODE");
        let old_path = env::var("PATH").unwrap();
        vars.set("PATH", format!("{}:{old_path}", tmp.path().display()));
        let identity = age::plugin::Identity::default_for_plugin("se")
            .unwrap()
            .to_string();
        vars.set("MISE_AGE_KEY", &identity);
        let recipient = "age1se1qfn44rsw0xvmez3pky46nghmnd5up0jpj97nd39zptlh83a0nja6skde3ak";
        let refused = parse_recipient_mode(recipient, false).err().unwrap();
        assert!(
            refused
                .to_string()
                .contains("require interactive synchronization")
        );
        let software = super::classic_test_identity(0);
        let recipients: Vec<Box<dyn Recipient + Send>> = vec![
            parse_recipient(recipient).unwrap().unwrap(),
            Box::new(software.to_public()),
        ];
        let ciphertext = encrypt_bytes(b"plugin protocol test", &recipients).unwrap();
        let locked = decrypt_bytes_mode(&ciphertext, false).await;
        assert!(locked.is_err());
        assert_eq!(
            decrypt_bytes_mode(&ciphertext, true).await.unwrap(),
            b"plugin protocol test"
        );
        // the file key is kept for the process; forget it to reach the plugin
        plugin::forget();
        vars.set("MISE_TEST_PLUGIN_MODE", "malformed");
        assert!(decrypt_bytes_mode(&ciphertext, true).await.is_err());
        vars.set("MISE_TEST_PLUGIN_MODE", "cancel");
        assert!(encrypt_bytes(b"cancelled request", &recipients).is_err());
        let plugin_identity = identity.parse::<age::plugin::Identity>().unwrap();
        let noninteractive =
            age::plugin::IdentityPluginV1::new("se", &[plugin_identity], age::NoCallbacks).unwrap();
        assert!(
            Decryptor::new(&ciphertext[..])
                .unwrap()
                .decrypt(std::iter::once(&noninteractive as &dyn Identity))
                .is_err()
        );
        vars.remove("MISE_TEST_PLUGIN_MODE");
        std::fs::remove_file(&executable).unwrap();
        assert!(parse_recipient(recipient).is_err());
        assert!(decrypt_bytes_mode(&ciphertext, true).await.is_err());
        vars.set("MISE_AGE_KEY", software.to_string().expose_secret());
        assert_eq!(
            decrypt_bytes_mode(&ciphertext, false).await.unwrap(),
            b"plugin protocol test"
        );
    }
}

#[cfg(all(test, unix))]
mod plugin_session_tests {
    use super::*;
    use age::secrecy::ExposeSecret;
    use std::os::unix::fs::PermissionsExt;

    const SE_RECIPIENT: &str = "age1se1qfn44rsw0xvmez3pky46nghmnd5up0jpj97nd39zptlh83a0nja6skde3ak";

    /// The fake `age-plugin-se` on PATH, logging each run to a file.
    struct FakePlugin {
        dir: tempfile::TempDir,
        log: PathBuf,
        vars: crate::testing::EnvVarGuard,
    }

    impl FakePlugin {
        fn install() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let executable = dir.path().join("age-plugin-se");
            std::fs::write(
                &executable,
                include_str!("agecrypt/fixtures/age-plugin-se.py"),
            )
            .unwrap();
            std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
            let log = dir.path().join("runs.log");
            let mut vars = crate::testing::EnvVarGuard::new();
            vars.remove("MISE_TEST_PLUGIN_MODE");
            vars.set("MISE_TEST_PLUGIN_COUNT", log.to_str().unwrap());
            let old_path = env::var("PATH").unwrap();
            vars.set("PATH", format!("{}:{old_path}", dir.path().display()));
            Self { dir, log, vars }
        }

        /// How many times the plugin ran to decrypt.
        fn identity_runs(&self) -> usize {
            std::fs::read_to_string(&self.log)
                .unwrap_or_default()
                .lines()
                .filter(|l| l.contains("identity-v1"))
                .count()
        }

        fn identity_line() -> String {
            age::plugin::Identity::default_for_plugin("se")
                .unwrap()
                .to_string()
        }
    }

    #[tokio::test]
    async fn one_plugin_session_unwraps_every_value() {
        let mut fake = FakePlugin::install();
        fake.vars.set("MISE_AGE_KEY", FakePlugin::identity_line());
        let recipients = vec![parse_recipient(SE_RECIPIENT).unwrap().unwrap()];
        let ciphertexts: Vec<Vec<u8>> = (0..3)
            .map(|i| encrypt_bytes(format!("value {i}").as_bytes(), &recipients).unwrap())
            .collect();

        let loaded = load_all_identities().await;
        assert_eq!(loaded.plugin_identities.len(), 1);
        loaded.prefetch(&ciphertexts);
        assert_eq!(fake.identity_runs(), 1);
        for (i, ciphertext) in ciphertexts.iter().enumerate() {
            assert_eq!(
                decrypt_bytes_mode(ciphertext, true).await.unwrap(),
                format!("value {i}").into_bytes()
            );
        }
        // every key came from the batch; decrypting started nothing more
        assert_eq!(fake.identity_runs(), 1);
        drop(fake.dir);
    }

    #[tokio::test]
    async fn a_value_is_unwrapped_by_the_plugin_once_per_process() {
        let mut fake = FakePlugin::install();
        fake.vars.set("MISE_AGE_KEY", FakePlugin::identity_line());
        let recipients = vec![parse_recipient(SE_RECIPIENT).unwrap().unwrap()];
        let ciphertext = encrypt_bytes(b"cached", &recipients).unwrap();
        for _ in 0..3 {
            assert_eq!(
                decrypt_bytes_mode(&ciphertext, true).await.unwrap(),
                b"cached"
            );
        }
        assert_eq!(fake.identity_runs(), 1);
    }

    #[tokio::test]
    async fn the_plugin_does_not_start_when_no_value_needs_it() {
        let mut fake = FakePlugin::install();
        let software = super::classic_test_identity(0);
        let other = super::classic_test_identity(1);
        fake.vars.set(
            "MISE_AGE_KEY",
            format!(
                "{}\n{}",
                software.to_string().expose_secret(),
                FakePlugin::identity_line()
            ),
        );
        // software and hardware recipient: the software identity opens it
        let both: Vec<Box<dyn Recipient + Send>> = vec![
            parse_recipient(SE_RECIPIENT).unwrap().unwrap(),
            Box::new(software.to_public()),
        ];
        let ciphertext = encrypt_bytes(b"software first", &both).unwrap();
        assert_eq!(
            decrypt_bytes_mode(&ciphertext, true).await.unwrap(),
            b"software first"
        );
        // only someone else's x25519 key: no stanza a plugin could read
        let foreign: Vec<Box<dyn Recipient + Send>> = vec![Box::new(other.to_public())];
        let foreign = encrypt_bytes(b"not ours", &foreign).unwrap();
        assert!(decrypt_bytes_mode(&foreign, true).await.is_err());
        assert_eq!(fake.identity_runs(), 0);
    }

    #[tokio::test]
    async fn a_missing_plugin_says_how_to_install_it() {
        let mut fake = FakePlugin::install();
        let recipients = vec![parse_recipient(SE_RECIPIENT).unwrap().unwrap()];
        let ciphertext = encrypt_bytes(b"hardware only", &recipients).unwrap();
        std::fs::remove_file(fake.dir.path().join("age-plugin-se")).unwrap();
        fake.vars.set("MISE_AGE_KEY", FakePlugin::identity_line());

        let err = decrypt_bytes_mode(&ciphertext, true)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("age-plugin-se was not found"), "{err}");
        assert!(err.contains("mise use -g age-plugin-se"), "{err}");
        let err = match parse_recipient(SE_RECIPIENT) {
            Err(err) => err.to_string(),
            Ok(_) => panic!("encrypted to a plugin that is not installed"),
        };
        assert!(err.contains("age-plugin-se was not found"), "{err}");
    }

    #[tokio::test]
    async fn a_prompt_without_a_terminal_fails_with_what_was_asked() {
        let mut fake = FakePlugin::install();
        fake.vars.set("MISE_AGE_KEY", FakePlugin::identity_line());
        let recipients = vec![parse_recipient(SE_RECIPIENT).unwrap().unwrap()];
        let ciphertext = encrypt_bytes(b"needs a PIN", &recipients).unwrap();
        fake.vars.set("MISE_TEST_PLUGIN_MODE", "cancel");
        let err = decrypt_bytes_mode(&ciphertext, true)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("asked for \"Test PIN\""), "{err}");
        assert!(err.contains("no terminal"), "{err}");
        assert!(err.contains("authorization cancelled"), "{err}");
    }

    #[tokio::test]
    async fn a_plugin_answering_only_the_first_file_still_decrypts_the_rest() {
        let mut fake = FakePlugin::install();
        fake.vars.set("MISE_AGE_KEY", FakePlugin::identity_line());
        let recipients = vec![parse_recipient(SE_RECIPIENT).unwrap().unwrap()];
        let ciphertexts: Vec<Vec<u8>> = (0..3)
            .map(|i| encrypt_bytes(format!("first-only {i}").as_bytes(), &recipients).unwrap())
            .collect();
        fake.vars.set("MISE_TEST_PLUGIN_MODE", "first-only");
        load_all_identities().await.prefetch(&ciphertexts);
        for (i, ciphertext) in ciphertexts.iter().enumerate() {
            assert_eq!(
                decrypt_bytes_mode(ciphertext, true).await.unwrap(),
                format!("first-only {i}").into_bytes()
            );
        }
        // one batch, then one session for each file it left
        assert_eq!(fake.identity_runs(), 3);
    }

    #[tokio::test]
    async fn a_plugin_that_dies_in_a_batch_is_not_started_again_for_each_value() {
        let mut fake = FakePlugin::install();
        fake.vars.set("MISE_AGE_KEY", FakePlugin::identity_line());
        let recipients = vec![parse_recipient(SE_RECIPIENT).unwrap().unwrap()];
        let ciphertexts: Vec<Vec<u8>> = (0..3)
            .map(|i| encrypt_bytes(format!("crash {i}").as_bytes(), &recipients).unwrap())
            .collect();
        fake.vars.set("MISE_TEST_PLUGIN_MODE", "crash");
        load_all_identities().await.prefetch(&ciphertexts);
        for ciphertext in &ciphertexts {
            let err = decrypt_bytes_mode(ciphertext, true)
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("age-plugin-se failed"), "{err}");
        }
        assert_eq!(fake.identity_runs(), 1);
    }

    #[tokio::test]
    async fn a_plugin_that_may_read_native_stanzas_is_offered_them() {
        let mut fake = FakePlugin::install();
        // the same fixture, as a plugin mise does not know to be hardware-only
        std::fs::copy(
            fake.dir.path().join("age-plugin-se"),
            fake.dir.path().join("age-plugin-misetest"),
        )
        .unwrap();
        let identity = age::plugin::Identity::default_for_plugin("misetest")
            .unwrap()
            .to_string();
        fake.vars.set("MISE_AGE_KEY", &identity);
        let other = super::classic_test_identity(1);
        let native: Vec<Box<dyn Recipient + Send>> = vec![Box::new(other.to_public())];
        let ciphertext = encrypt_bytes(b"native only", &native).unwrap();
        // the fixture cannot read X25519, so this fails, but only after asking it
        assert!(decrypt_bytes_mode(&ciphertext, true).await.is_err());
        assert_eq!(fake.identity_runs(), 1);
    }
}
