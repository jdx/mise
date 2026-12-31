//! `[bootstrap.ssh]`: the keys that may log in as each user, the current
//! user's client `Host` entries, and each user's hardware-held key
//! ([`hardware_keys`]).
//!
//! The first two sections write no files themselves. Each computes the content a file
//! should have and hands it to [`crate::managed_files`] as a generated
//! request, so owner, group and mode, symlink checks, and the privileged
//! helper for another user's files all work as they do for
//! `[bootstrap.files]`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use base64::Engine;
use indexmap::IndexMap;
use jdx_err::{Result, WrapErr, bail};
use serde::{Deserialize, Serialize};

use crate::host::Config;
use crate::managed_files::{ManagedDirectoryRequest, ManagedFileRequest};
use crate::resources::{ResourceAction, ResourceId, ResourceOrigin, ResourcePlan};

pub use mise_config::ssh::{
    AuthorizedKeysMode, AuthorizedKeysTomlConfig, HardwareKeyTomlConfig, SshHostTomlConfig,
};

pub mod hardware_keys;

use hardware_keys::HardwareKeyRequest;

/// The id of the marked region mise keeps in `~/.ssh/config`.
const SSH_CONFIG_BLOCK_ID: &str = "ssh";

const EXACT_HEADER: &str = "# managed by mise bootstrap ([bootstrap.ssh.authorized_keys]): keys not declared there are removed on apply\n";

/// The agent sockets of apps that hold keys in hardware, by the name
/// `identity_agent` accepts for them.
fn agent_alias(name: &str) -> Option<(&'static str, &'static str)> {
    match name {
        "secretive" if cfg!(target_os = "macos") => Some((
            "Secretive",
            "~/Library/Containers/com.maxgoedjen.Secretive.SecretAgent/Data/socket.ssh",
        )),
        "1password" if cfg!(target_os = "macos") => Some((
            "1Password",
            "~/Library/Group Containers/2BUA8C4S2C.com.1password/t/agent.sock",
        )),
        "1password" => Some(("1Password", "~/.1password/agent.sock")),
        _ => None,
    }
}

// --- authorized_keys lines -------------------------------------------------

/// One key line of an authorized_keys file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct AuthorizedKey {
    options: Option<String>,
    kind: String,
    blob: String,
    comment: String,
}

impl AuthorizedKey {
    /// The line as mise writes it: single spaces between the fields.
    fn line(&self) -> String {
        let mut line = String::new();
        if let Some(options) = &self.options {
            line.push_str(options);
            line.push(' ');
        }
        line.push_str(&self.kind);
        line.push(' ');
        line.push_str(&self.blob);
        if !self.comment.is_empty() {
            line.push(' ');
            line.push_str(&self.comment);
        }
        line
    }

    /// Why sshd may ignore this line for its options, if it may.
    fn suspect_options(&self) -> Option<String> {
        let options = self.options.as_deref()?;
        validate_options(options, &self.line(), true, true)
            .err()
            .map(|error| error.to_string())
    }

    fn same_key(&self, other: &Self) -> bool {
        self.kind == other.kind && self.blob == other.blob
    }

    /// The key and its options; the comment does not change what it authorizes.
    fn same_grant(&self, other: &Self) -> bool {
        self.same_key(other) && self.options == other.options
    }

    /// `SHA256:...`, as `ssh-keygen -l` prints it.
    fn fingerprint(&self) -> String {
        use sha2::Digest;
        let raw = base64::prelude::BASE64_STANDARD
            .decode(&self.blob)
            .unwrap_or_default();
        let digest = sha2::Sha256::digest(raw);
        format!(
            "SHA256:{}",
            base64::prelude::BASE64_STANDARD_NO_PAD.encode(digest)
        )
    }

    fn describe(&self) -> String {
        if self.comment.is_empty() {
            format!("{} {}", self.kind, self.fingerprint())
        } else {
            format!("{} {} {}", self.kind, self.fingerprint(), self.comment)
        }
    }

    /// Whether the comment holds another key: what appending a key to a file
    /// without a trailing newline produces.
    fn holds_glued_key(&self) -> bool {
        let mut words = self.comment.split_whitespace();
        while let Some(word) = words.next() {
            let glued = KEY_TYPES
                .iter()
                .any(|kind| word.len() > kind.len() && word.ends_with(kind));
            if (glued || is_key_type(word))
                && words.clone().next().is_some_and(|blob| {
                    base64::prelude::BASE64_STANDARD.decode(blob).is_ok() && blob.len() > 20
                })
            {
                return true;
            }
        }
        false
    }
}

const KEY_TYPES: &[&str] = &[
    "ssh-ed25519",
    "ssh-rsa",
    "ssh-dss",
    "ecdsa-sha2-nistp256",
    "ecdsa-sha2-nistp384",
    "ecdsa-sha2-nistp521",
    "sk-ecdsa-sha2-nistp256@openssh.com",
    "sk-ssh-ed25519@openssh.com",
];

fn is_key_type(word: &str) -> bool {
    KEY_TYPES.contains(&word)
        || word
            .strip_suffix("-cert-v01@openssh.com")
            .is_some_and(|base| {
                KEY_TYPES.contains(&base)
                    || KEY_TYPES.contains(&format!("{base}@openssh.com").as_str())
            })
}

/// Split off the first field of `line`, where double quotes keep spaces in
/// it, as in `from="a, b" ssh-ed25519 ...`.
fn split_field(line: &str) -> (&str, &str) {
    let mut quoted = false;
    let mut escaped = false;
    for (index, c) in line.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            c if c.is_whitespace() && !quoted => {
                return (&line[..index], line[index..].trim_start());
            }
            _ => {}
        }
    }
    (line, "")
}

/// The options sshd accepts before a key, as `auth-options.c` reads them;
/// the second field says whether the option takes a quoted value.
const KEY_OPTIONS: &[(&str, bool)] = &[
    ("agent-forwarding", false),
    ("cert-authority", false),
    ("command", true),
    ("environment", true),
    ("expiry-time", true),
    ("from", true),
    ("no-agent-forwarding", false),
    ("no-port-forwarding", false),
    ("no-pty", false),
    ("no-touch-required", false),
    ("no-user-rc", false),
    ("no-verify-required", false),
    ("no-x11-forwarding", false),
    ("permitlisten", true),
    ("permitopen", true),
    ("port-forwarding", false),
    ("principals", true),
    ("pty", false),
    ("restrict", false),
    ("touch-required", false),
    ("tunnel", true),
    ("user-rc", false),
    ("verify-required", false),
    ("x11-forwarding", false),
];

/// Check the options of a key line, so a misspelt one, which sshd answers by
/// ignoring the whole line, is not written.
///
/// With `allow_unknown`, as for a line already in a file, an option this
/// mise does not know is skipped, value and all, since a newer sshd may
/// accept it; the known ones are still checked.
fn validate_options(
    options: &str,
    line: &str,
    allow_unknown: bool,
    check_values: bool,
) -> Result<()> {
    let mut rest = options;
    while !rest.is_empty() {
        let name_end = rest.find(['=', ',']).unwrap_or(rest.len());
        let name = rest[..name_end].to_ascii_lowercase();
        let known = KEY_OPTIONS.iter().find(|(known, _)| *known == name);
        if known.is_none() && !allow_unknown {
            bail!(
                "unknown authorized_keys option '{}' in: {}",
                &rest[..name_end],
                abbreviate(line)
            );
        }
        // an unknown option takes a value when one follows it
        let takes_value = known.map_or(rest[name_end..].starts_with('='), |(_, takes)| *takes);
        rest = &rest[name_end..];
        if takes_value {
            let Some(value) = rest.strip_prefix("=\"") else {
                bail!(
                    "authorized_keys option '{name}' needs a quoted value in: {}",
                    abbreviate(line)
                );
            };
            let mut escaped = false;
            let Some(close) = value.char_indices().find_map(|(index, c)| {
                let found = !escaped && c == '"';
                escaped = !escaped && c == '\\';
                found.then_some(index)
            }) else {
                bail!("unterminated quoted value in: {}", abbreviate(line));
            };
            if known.is_some() && check_values {
                validate_option_value(&name, &value[..close], line)?;
            }
            rest = &value[close + 1..];
        } else if rest.starts_with('=') {
            bail!(
                "authorized_keys option '{name}' takes no value in: {}",
                abbreviate(line)
            );
        }
        // sshd allows a trailing comma: the options end at the blank after it
        match rest.strip_prefix(',') {
            Some(next) => rest = next,
            None if rest.is_empty() => {}
            None => bail!("malformed options in: {}", abbreviate(line)),
        }
    }
    Ok(())
}

/// Check the value of an option whose form sshd checks, so a value it
/// rejects, which makes it ignore the line, is not written.
fn validate_option_value(name: &str, value: &str, line: &str) -> Result<()> {
    // a number, `*`, or a service name, which sshd looks up in /etc/services
    let port = |port: &str| {
        port == "*"
            || port.parse::<u16>().is_ok_and(|port| port > 0)
            || (port.starts_with(|c: char| c.is_ascii_alphabetic())
                && port
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
    };
    // `host:port` as sshd's `hpdelim` splits it: at the first colon, unless
    // the host is in brackets, as an IPv6 address must be
    let host_port = |entry: &str| -> Option<(String, String)> {
        if let Some(rest) = entry.strip_prefix('[') {
            let (host, rest) = rest.split_once(']')?;
            let port = rest.strip_prefix(':')?;
            Some((host.to_string(), port.to_string()))
        } else {
            let (host, port) = entry.split_once(':')?;
            Some((host.to_string(), port.to_string()))
        }
    };
    let valid = match name {
        "permitopen" => value.split(',').all(|entry| {
            host_port(entry.trim()).is_some_and(|(host, p)| !host.is_empty() && port(&p))
        }),
        "permitlisten" => value.split(',').all(|entry| {
            let entry = entry.trim();
            if entry.contains(':') {
                host_port(entry).is_some_and(|(host, p)| !host.is_empty() && port(&p))
            } else {
                port(entry)
            }
        }),
        "expiry-time" => {
            // sshd's `parse_absolute_time` takes a `Z` or `UTC` suffix, any case
            let lower = value.to_ascii_lowercase();
            let digits = lower
                .strip_suffix("utc")
                .or_else(|| lower.strip_suffix('z'))
                .unwrap_or(&lower);
            matches!(digits.len(), 8 | 12 | 14) && digits.bytes().all(|b| b.is_ascii_digit())
        }
        "tunnel" => value.eq_ignore_ascii_case("any") || value.parse::<u32>().is_ok(),
        "environment" => value.split_once('=').is_some_and(|(variable, _)| {
            !variable.is_empty()
                && variable
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        }),
        _ => !value.trim().is_empty() || name == "command",
    };
    if !valid {
        bail!(
            "invalid value for authorized_keys option '{name}' in: {}",
            abbreviate(line)
        );
    }
    Ok(())
}

/// Parse one declared authorized_keys line, options checked. Blank lines and
/// comments are `Ok(None)`.
pub(crate) fn parse_key_line(line: &str) -> Result<Option<AuthorizedKey>> {
    parse_line(line, true)
}

/// Parse one line of a file as it is. An option this mise does not know is
/// allowed, since it may come from a newer sshd, and option values are not
/// checked: a grant not recognised as one would look missing, and ensure
/// would add the key again without its restrictions. A value that looks
/// wrong is warned about instead (`AuthorizedKey::suspect_options`).
fn parse_existing_line(line: &str) -> Result<Option<AuthorizedKey>> {
    parse_line(line, false)
}

fn parse_line(line: &str, strict: bool) -> Result<Option<AuthorizedKey>> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return Ok(None);
    }
    let (first, rest) = split_field(line);
    let (options, kind, rest) = if is_key_type(first) {
        (None, first, rest)
    } else {
        let (kind, rest) = split_field(rest);
        if !is_key_type(kind) {
            bail!("not an SSH public key line: {}", abbreviate(line));
        }
        validate_options(first, line, !strict, strict)?;
        (Some(first.to_string()), kind, rest)
    };
    let (blob, comment) = split_field(rest);
    let decoded = base64::prelude::BASE64_STANDARD
        .decode(blob)
        .ok()
        .filter(|decoded| decoded.len() > 4);
    let Some(decoded) = decoded else {
        bail!(
            "the key in this line is not valid base64: {}",
            abbreviate(line)
        );
    };
    // The blob starts with its own type, length-prefixed; a mismatch means
    // the line was assembled from two keys.
    let length = u32::from_be_bytes([decoded[0], decoded[1], decoded[2], decoded[3]]) as usize;
    if decoded.get(4..4 + length) != Some(kind.as_bytes()) {
        bail!(
            "the key in this line is not a {kind} key: {}",
            abbreviate(line)
        );
    }
    if !blob_is_complete(kind, &decoded) {
        bail!(
            "the key in this line is truncated or malformed: {}",
            abbreviate(line)
        );
    }
    Ok(Some(AuthorizedKey {
        options,
        kind: kind.to_string(),
        blob: blob.to_string(),
        comment: comment.trim().to_string(),
    }))
}

/// Whether `decoded` holds every field of a `kind` public key, as RFC 4253,
/// RFC 5656 and OpenSSH's PROTOCOL.u2f lay them out, and nothing after them.
/// A certificate's fields are not all strings, so it only needs some data
/// after its type.
fn blob_is_complete(kind: &str, decoded: &[u8]) -> bool {
    let mut fields = vec![];
    let mut rest = decoded;
    while !rest.is_empty() {
        let Some(length) = rest
            .get(..4)
            .map(|bytes| u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize)
        else {
            return kind.ends_with("-cert-v01@openssh.com");
        };
        let Some(field) = rest.get(4..4 + length) else {
            return kind.ends_with("-cert-v01@openssh.com");
        };
        fields.push(field);
        rest = &rest[4 + length..];
    }
    let curve = |name: &str| fields.get(1) == Some(&name.as_bytes());
    let nonempty = |fields: &[&[u8]]| fields.iter().all(|field| !field.is_empty());
    match kind {
        "ssh-ed25519" => fields.len() == 2 && fields[1].len() == 32,
        "sk-ssh-ed25519@openssh.com" => fields.len() == 3 && fields[1].len() == 32,
        "ssh-rsa" => fields.len() == 3 && nonempty(&fields[1..]),
        "ssh-dss" => fields.len() == 5 && nonempty(&fields[1..]),
        "ecdsa-sha2-nistp256" | "ecdsa-sha2-nistp384" | "ecdsa-sha2-nistp521" => {
            fields.len() == 3 && curve(&kind["ecdsa-sha2-".len()..]) && !fields[2].is_empty()
        }
        "sk-ecdsa-sha2-nistp256@openssh.com" => {
            fields.len() == 4 && curve("nistp256") && nonempty(&fields[2..])
        }
        _ => decoded.len() > 4 + kind.len() + 4,
    }
}

fn abbreviate(line: &str) -> String {
    if line.chars().count() > 60 {
        format!("{}...", line.chars().take(57).collect::<String>())
    } else {
        line.to_string()
    }
}

/// The keys an existing file holds, and how many lines mise could not read.
fn parse_existing(text: &str) -> (Vec<AuthorizedKey>, usize) {
    let mut keys = vec![];
    let mut unreadable = 0;
    for line in text.lines() {
        match parse_existing_line(line) {
            Ok(Some(key)) => keys.push(key),
            Ok(None) => {}
            Err(_) => unreadable += 1,
        }
    }
    (keys, unreadable)
}

/// The content an `exact` file has: a header, then each declared key once.
pub(crate) fn exact_content(declared: &[AuthorizedKey]) -> String {
    let mut content = EXACT_HEADER.to_string();
    for key in declared {
        content.push_str(&key.line());
        content.push('\n');
    }
    content
}

/// The content an `ensure` file has: what it holds now, with the declared
/// keys it lacks appended on lines of their own. A file without a trailing
/// newline gets one first, so the next key is not glued to its last line.
pub(crate) fn ensure_content(current: Option<&str>, declared: &[AuthorizedKey]) -> String {
    let current = current.unwrap_or_default();
    let (existing, _) = parse_existing(current);
    let missing = declared
        .iter()
        .filter(|key| !existing.iter().any(|other| other.same_key(key)))
        .collect::<Vec<_>>();
    if missing.is_empty() {
        return current.to_string();
    }
    let mut content = current.to_string();
    if !content.is_empty() && !content.ends_with('\n') {
        content.push('\n');
    }
    for key in missing {
        content.push_str(&key.line());
        content.push('\n');
    }
    content
}

/// Why an `exact` apply could lock out the user running it, if it could.
///
/// `session` holds the keys this SSH session logged in with, when sshd
/// exposes them (`ExposeAuthInfo`) and mise can read every one of them;
/// otherwise any key authorized now counts. `unreadable` is the number of
/// lines in the file now that mise cannot read as keys: an exact apply drops
/// them, and without the session's keys mise cannot tell that the login does
/// not use one.
pub(crate) fn lockout_reason(
    declared: &[AuthorizedKey],
    current: &[AuthorizedKey],
    unreadable: usize,
    session: Option<&[AuthorizedKey]>,
) -> Option<String> {
    // A key keeps working when its grants in the file now open its declared
    // grants, with the same options and in the same order, and any new grant
    // of it comes after all of them. sshd tries the lines that hold a key in
    // order, skipping one whose `from=` refuses the client, and a changed,
    // dropped, reordered or inserted grant may change the one it settles on,
    // which mise cannot predict.
    let kept = |key: &AuthorizedKey| {
        // the first copy of a grant is the one sshd reaches; a repeat of it
        // changes nothing
        fn first_copies<'a>(
            grants: impl Iterator<Item = &'a AuthorizedKey>,
        ) -> Vec<&'a Option<String>> {
            let mut seen = vec![];
            for grant in grants {
                if !seen.contains(&&grant.options) {
                    seen.push(&grant.options);
                }
            }
            seen
        }
        let now = first_copies(current.iter().filter(|now| now.same_key(key)));
        let wanted = first_copies(declared.iter().filter(|declared| declared.same_key(key)));
        wanted.starts_with(&now)
    };
    if let Some(session) = session.filter(|session| !session.is_empty()) {
        // Every key the login needed must stay, since sshd can require more
        // than one (`AuthenticationMethods publickey,publickey`). A key that
        // this file does not authorize now came from elsewhere, so it only
        // has to be declared.
        let lost = session
            .iter()
            .filter(|key| {
                if current.iter().any(|now| now.same_key(key)) {
                    !kept(key)
                } else {
                    !declared.iter().any(|declared| declared.same_key(key))
                }
            })
            .map(AuthorizedKey::describe)
            .collect::<Vec<_>>();
        if lost.is_empty() {
            return None;
        }
        return Some(format!(
            "this session logged in with {}, which the declared keys drop or authorize with other options",
            lost.join(", ")
        ));
    }
    if unreadable > 0 {
        return Some(format!(
            "the file has {unreadable} line(s) mise cannot read as keys, which an exact apply removes; this session may log in with one of them"
        ));
    }
    if current.is_empty() || current.iter().any(kept) {
        return None;
    }
    Some("no key authorized now stays authorized with the same options".to_string())
}

// --- requests -------------------------------------------------------------

#[derive(Clone, Debug)]
struct UserAccount {
    name: String,
    home: PathBuf,
    /// The owner and group to declare; `None` for the user running mise,
    /// whose files are written as themselves.
    owner: Option<String>,
    group: Option<String>,
}

#[derive(Clone, Debug)]
pub struct AuthorizedKeysRequest {
    pub user: String,
    pub path: PathBuf,
    pub mode: AuthorizedKeysMode,
    declared: Vec<AuthorizedKey>,
    current: Option<String>,
    current_keys: Vec<AuthorizedKey>,
    unreadable_lines: usize,
    /// Whether the file belongs to the user running mise, whose access the
    /// lockout guard protects.
    login_user: bool,
    origin: ResourceOrigin,
    account: UserAccount,
    /// The user does not exist yet: `[bootstrap.users]` creates it in this
    /// run, which a dry run does not do.
    pending: bool,
    directory: Option<ManagedDirectoryRequest>,
    file: Option<ManagedFileRequest>,
    backup: Option<ManagedFileRequest>,
}

#[derive(Clone, Debug)]
pub struct SshConfigRequest {
    pub path: PathBuf,
    hosts: Vec<String>,
    current_hosts: Option<usize>,
    agents: Vec<(&'static str, PathBuf)>,
    origin: ResourceOrigin,
    directory: ManagedDirectoryRequest,
    file: ManagedFileRequest,
}

#[derive(Clone, Debug, Default)]
pub struct SshRequests {
    pub authorized_keys: Vec<AuthorizedKeysRequest>,
    pub config: Option<SshConfigRequest>,
    pub hardware_keys: Vec<HardwareKeyRequest>,
}

impl SshRequests {
    pub fn is_empty(&self) -> bool {
        self.authorized_keys.is_empty() && self.config.is_none() && self.hardware_keys.is_empty()
    }
}

fn origin_for(cf: &dyn crate::host::ConfigFileView) -> ResourceOrigin {
    ResourceOrigin {
        config: cf.get_path().to_path_buf(),
        config_root: cf.config_root(),
        environment: crate::host::environments_for_config_path(cf.get_path()),
        source: None,
    }
}

fn os_matches(selectors: &[String]) -> bool {
    selectors.is_empty()
        || selectors
            .iter()
            .any(|entry| mise_util::platform::os_selector_matches(entry))
}

/// Each user's declaration, with the directory its key files are relative to.
type KeyDeclarations = IndexMap<String, (AuthorizedKeysTomlConfig, PathBuf, ResourceOrigin)>;
type HostDeclarations = IndexMap<String, (SshHostTomlConfig, ResourceOrigin)>;
type HardwareKeyDeclarations = IndexMap<String, (HardwareKeyTomlConfig, ResourceOrigin)>;

#[derive(Default)]
struct Declarations {
    keys: KeyDeclarations,
    hosts: HostDeclarations,
    hardware_keys: HardwareKeyDeclarations,
}

impl Declarations {
    fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.hosts.is_empty() && self.hardware_keys.is_empty()
    }
}

/// The declared sections, merged across config files: for each user and
/// each Host pattern, the most local declaration is used as a whole.
fn declarations(config: &Config) -> Result<Declarations> {
    let mut merged = Declarations::default();
    // Each independent bootstrap root merges by precedence on its own; two
    // roots that declare one user or pattern differently are a conflict.
    for config_files in config.bootstrap_config_maps() {
        let root = root_declarations(&config_files);
        merge_root(
            &mut merged.keys,
            root.keys,
            |user| format!("[bootstrap.ssh.authorized_keys.{user}]"),
            same_keys,
            |(_, _, origin)| origin,
        )?;
        merge_root(
            &mut merged.hosts,
            root.hosts,
            |pattern| format!("[bootstrap.ssh.config.\"{pattern}\"]"),
            |first, second| first.0 == second.0,
            |(_, origin)| origin,
        )?;
        merge_root(
            &mut merged.hardware_keys,
            root.hardware_keys,
            |user| format!("[bootstrap.ssh.hardware_keys.{user}]"),
            |first, second| first.0 == second.0,
            |(_, origin)| origin,
        )?;
    }
    Ok(merged)
}

/// Add one root's entries to `merged`, refusing a name both declare differently.
fn merge_root<T>(
    merged: &mut IndexMap<String, T>,
    root: IndexMap<String, T>,
    label: impl Fn(&str) -> String,
    same: impl Fn(&T, &T) -> bool,
    origin: impl Fn(&T) -> &ResourceOrigin,
) -> Result<()> {
    for (name, declaration) in root {
        match merged.get(&name) {
            Some(existing) if !same(existing, &declaration) => bail!(
                "conflicting {} declarations\n\n  first:\n    {}\n\n  second:\n    {}",
                label(&name),
                origin(existing).conflict_description(),
                origin(&declaration).conflict_description()
            ),
            Some(_) => {}
            None => {
                merged.insert(name, declaration);
            }
        }
    }
    Ok(())
}

/// Whether two roots declare the same keys: the same entry, with key files
/// that resolve to the same paths from each declaring directory.
fn same_keys(
    (first, first_base, _): &(AuthorizedKeysTomlConfig, PathBuf, ResourceOrigin),
    (second, second_base, _): &(AuthorizedKeysTomlConfig, PathBuf, ResourceOrigin),
) -> bool {
    let resolve = |entry: &AuthorizedKeysTomlConfig, base: &Path| {
        entry
            .key_files
            .iter()
            .map(|file| resolve_key_file(base, file))
            .collect::<Vec<_>>()
    };
    let without_files = |entry: &AuthorizedKeysTomlConfig| AuthorizedKeysTomlConfig {
        key_files: vec![],
        ..entry.clone()
    };
    without_files(first) == without_files(second)
        && resolve(first, first_base) == resolve(second, second_base)
}

/// One bootstrap root's declarations, the most local first.
fn root_declarations(config_files: &crate::host::ConfigMap) -> Declarations {
    let Declarations {
        mut keys,
        mut hosts,
        mut hardware_keys,
    } = Declarations::default();
    for cf in config_files.values() {
        let Some(bootstrap) = cf.bootstrap_config() else {
            continue;
        };
        let base = cf
            .get_path()
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let origin = origin_for(cf.as_ref());
        // The selectors have done their job once an entry applies, so they
        // must not make two roots' matching entries read as different.
        for (user, mut entry) in bootstrap.ssh.authorized_keys {
            if os_matches(&entry.os) {
                entry.os.clear();
                keys.entry(user)
                    .or_insert_with(|| (entry, base.clone(), origin.clone()));
            }
        }
        for (pattern, mut entry) in bootstrap.ssh.config {
            if os_matches(&entry.os) {
                entry.os.clear();
                hosts
                    .entry(pattern)
                    .or_insert_with(|| (entry, origin.clone()));
            }
        }
        for (user, mut entry) in bootstrap.ssh.hardware_keys {
            if os_matches(&entry.os) {
                entry.os.clear();
                hardware_keys
                    .entry(user)
                    .or_insert_with(|| (entry, origin.clone()));
            }
        }
    }
    Declarations {
        keys,
        hosts,
        hardware_keys,
    }
}

/// Whether any `[bootstrap.ssh]` entry applies to this machine.
pub fn configured(config: &Config) -> Result<bool> {
    Ok(!declarations(config)?.is_empty())
}

/// The users `[bootstrap.users]` declares present, which a dry run may not
/// have created yet.
fn pending_users(config: &Config) -> HashSet<String> {
    // Merged as `accounts::requests_from_config` merges them, the most local
    // declaration winning, so a local `absent` overrides a parent `present`.
    let mut users = IndexMap::new();
    for cf in config.config_files().values() {
        if let Some(bootstrap) = cf.bootstrap_config() {
            for (name, user) in bootstrap.users {
                users.entry(name).or_insert(user.state);
            }
        }
    }
    users
        .into_iter()
        .filter(|(_, state)| *state == mise_bootstrap::AccountState::Present)
        .map(|(name, _)| name)
        .collect()
}

/// Which `[bootstrap.ssh]` entries to read, before any is read or inspected.
#[derive(Clone, Debug, Default)]
pub struct SshSelection {
    /// Only `[bootstrap.ssh.authorized_keys]`, never your `~/.ssh/config` or a hardware key
    pub authorized_keys_only: bool,
    /// Accounts whose authorized keys are left as they are
    pub except_users: Vec<String>,
}

/// Read, check and inspect every `[bootstrap.ssh]` entry.
pub fn requests_from_config(config: &Config) -> Result<SshRequests> {
    selected_requests_from_config(config, &SshSelection::default())
}

/// [`requests_from_config`] for the entries `selection` names only. The
/// others are never read, so one that cannot be (a symlinked
/// `~/.ssh/config`, an agent this platform lacks) does not stop the rest.
pub fn selected_requests_from_config(
    config: &Config,
    selection: &SshSelection,
) -> Result<SshRequests> {
    let mut declared = declarations(config)?;
    declared
        .keys
        .retain(|user, _| !selection.except_users.contains(user));
    if selection.authorized_keys_only {
        declared.hosts.clear();
        declared.hardware_keys.clear();
    }
    if declared.is_empty() {
        return Ok(SshRequests::default());
    }
    let Declarations {
        keys,
        hosts,
        hardware_keys,
    } = declared;
    let pending = pending_users(config);
    if cfg!(windows) {
        bail!("[bootstrap.ssh] is only supported on Linux and macOS");
    }
    let mut requests = SshRequests::default();
    for (user, (entry, base, origin)) in keys {
        requests
            .authorized_keys
            .push(AuthorizedKeysRequest::declare(
                user, entry, &base, origin, &pending,
            )?);
    }
    read_current_keys(&mut requests.authorized_keys)?;
    // Milliseconds keep two quick applies apart; apply still refuses to
    // replace a backup that exists.
    let backup_suffix = jiff::ZonedDateTime::now()
        .strftime("%Y%m%dT%H%M%S%.3f")
        .to_string();
    for request in &mut requests.authorized_keys {
        request.compute(&backup_suffix);
    }
    if !hosts.is_empty() {
        requests.config = Some(SshConfigRequest::declare(hosts)?);
    }
    inspect(&mut requests)?;
    for (user, (entry, origin)) in hardware_keys {
        requests
            .hardware_keys
            .push(HardwareKeyRequest::declare(user, entry, origin, &pending)?);
    }
    Ok(requests)
}

fn inspect(requests: &mut SshRequests) -> Result<()> {
    let mut files = vec![];
    let mut directories = vec![];
    for request in &requests.authorized_keys {
        directories.extend(request.directory.clone());
        files.extend(request.backup.clone());
        files.extend(request.file.clone());
    }
    if let Some(request) = &requests.config {
        directories.push(request.directory.clone());
        files.push(request.file.clone());
    }
    crate::managed_files::inspect_requests(&mut files, &mut directories)?;
    let mut files = files.into_iter();
    let mut directories = directories.into_iter();
    for request in &mut requests.authorized_keys {
        if request.directory.is_some() {
            request.directory = directories.next();
        }
        if request.backup.is_some() {
            request.backup = files.next();
        }
        if request.file.is_some() {
            request.file = files.next();
        }
    }
    if let Some(request) = &mut requests.config {
        request.directory = directories.next().expect("inspected the ssh directory");
        request.file = files.next().expect("inspected ~/.ssh/config");
    }
    Ok(())
}

#[cfg(unix)]
fn lookup_account(name: &str) -> Result<Option<UserAccount>> {
    let Some(user) = mise_util::unix_accounts::user_by_name(name)
        .wrap_err_with(|| format!("failed to look up user '{name}'"))?
    else {
        return Ok(None);
    };
    // Your own keys live under $HOME, like ~/.ssh/config; another user's
    // under the home directory the account database names, as sshd reads it.
    let current = nix::unistd::geteuid();
    let (home, owner, group) = if user.uid == current {
        (own_home(&user.dir), None, None)
    } else {
        let group = mise_util::unix_accounts::group_by_gid(user.gid)?
            .map(|group| group.name)
            .ok_or_else(|| {
                jdx_err::err!("user '{name}' has a primary group with no name; mise cannot set it")
            })?;
        (user.dir, Some(user.name.clone()), Some(group))
    };
    Ok(Some(UserAccount {
        name: user.name,
        home,
        owner,
        group,
    }))
}

/// The directory that holds the running user's own `~/.ssh`: `$HOME` when
/// that user owns it, which keeps a test's or a container's home in use, and
/// otherwise `passwd_home`. Under sudo, `$HOME` is often the invoking user's
/// home, and root must not write its files there.
#[cfg(unix)]
fn own_home(passwd_home: &Path) -> PathBuf {
    use std::os::unix::fs::MetadataExt;
    let home = mise_util::dirs::HOME.to_path_buf();
    match std::fs::metadata(&home) {
        Ok(metadata) if metadata.uid() == nix::unistd::geteuid().as_raw() => home,
        _ => passwd_home.to_path_buf(),
    }
}

/// The running user's home, as [`own_home`] picks it.
fn current_home() -> PathBuf {
    #[cfg(unix)]
    if let Ok(Some(user)) = mise_util::unix_accounts::user_by_uid(nix::unistd::geteuid()) {
        return own_home(&user.dir);
    }
    mise_util::dirs::HOME.to_path_buf()
}

#[cfg(not(unix))]
fn lookup_account(_name: &str) -> Result<Option<UserAccount>> {
    bail!("[bootstrap.ssh] is only supported on Linux and macOS")
}

/// The user whose SSH access an apply must not cut: the one who ran sudo,
/// or the user running mise.
#[cfg(unix)]
fn login_user() -> Option<String> {
    if mise_ui::sudo::is_root()
        && let Ok(user) = std::env::var("SUDO_USER")
        && !user.is_empty()
    {
        return Some(user);
    }
    mise_util::unix_accounts::user_by_uid(nix::unistd::geteuid())
        .ok()
        .flatten()
        .map(|user| user.name)
}

#[cfg(not(unix))]
fn login_user() -> Option<String> {
    None
}

/// Whether mise may be running in an SSH session. sudo drops the `SSH_*`
/// variables, so running under sudo counts too.
fn remote_session() -> bool {
    ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY", "SUDO_USER"]
        .iter()
        .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
}

/// The keys this SSH session authenticated with, from the file sshd names
/// in `SSH_USER_AUTH` when `ExposeAuthInfo yes` is set, and whether mise
/// read every one of them.
fn session_keys() -> Option<(Vec<AuthorizedKey>, bool)> {
    let path = std::env::var_os("SSH_USER_AUTH")?;
    let text = std::fs::read_to_string(path).ok()?;
    let mut keys = vec![];
    let mut complete = true;
    for line in text
        .lines()
        .filter_map(|line| line.strip_prefix("publickey "))
    {
        match parse_existing_line(line) {
            Ok(Some(key)) => keys.push(key),
            _ => complete = false,
        }
    }
    Some((keys, complete))
}

impl AuthorizedKeysRequest {
    fn declare(
        user: String,
        entry: AuthorizedKeysTomlConfig,
        base: &Path,
        origin: ResourceOrigin,
        pending: &HashSet<String>,
    ) -> Result<Self> {
        let label = format!("[bootstrap.ssh.authorized_keys.{user}]");
        let mut declared: Vec<AuthorizedKey> = vec![];
        for (index, key) in entry.keys.iter().enumerate() {
            if key.trim().is_empty() {
                bail!("{label}: keys[{index}] is empty");
            }
            for line in key.lines() {
                declare_key(&mut declared, line, &format!("{label}: keys[{index}]"))?;
            }
        }
        for file in &entry.key_files {
            let path = resolve_key_file(base, file);
            let text = std::fs::read_to_string(&path)
                .wrap_err_with(|| format!("{label}: failed to read {}", path.display()))?;
            let from = format!("{label}: {}", path.display());
            let mut found = false;
            for line in text.lines() {
                found |= declare_key(&mut declared, line, &from)?;
            }
            if !found {
                bail!("{from} holds no public key");
            }
        }
        let (account, pending) = match lookup_account(&user)? {
            Some(account) => (account, false),
            // `[bootstrap.users]` creates it before this step runs; a dry
            // run has not, so it plans the file without reading it.
            None if pending.contains(&user) => (
                UserAccount {
                    name: user.clone(),
                    home: PathBuf::from(format!("~{user}")),
                    owner: Some(user.clone()),
                    group: None,
                },
                true,
            ),
            None => bail!(
                "{label}: user '{user}' does not exist; create it first, for example with [bootstrap.users]"
            ),
        };
        let path = account.home.join(".ssh").join("authorized_keys");
        Ok(Self {
            pending,
            login_user: login_user().as_deref() == Some(account.name.as_str()),
            user,
            path,
            mode: entry.mode,
            declared,
            current: None,
            current_keys: vec![],
            unreadable_lines: 0,
            origin,
            account,
            directory: None,
            file: None,
            backup: None,
        })
    }

    fn compute(&mut self, backup_suffix: &str) {
        if self.pending {
            return;
        }
        let (keys, unreadable) = parse_existing(self.current.as_deref().unwrap_or_default());
        self.current_keys = keys;
        self.unreadable_lines = unreadable;
        let desired = match self.mode {
            AuthorizedKeysMode::Exact => exact_content(&self.declared),
            AuthorizedKeysMode::Ensure => ensure_content(self.current.as_deref(), &self.declared),
        };
        // An `ensure` entry whose keys are all there, in a file that does
        // not exist, has nothing to write.
        if self.current.is_none() && self.mode == AuthorizedKeysMode::Ensure && desired.is_empty() {
            return;
        }
        let owner = self.account.owner.clone();
        let group = self.account.group.clone();
        self.directory = Some(ManagedDirectoryRequest::generated(
            self.path
                .parent()
                .expect("authorized_keys has a parent")
                .to_path_buf(),
            owner.clone(),
            group.clone(),
            0o700,
            self.origin.clone(),
        ));
        if self.mode == AuthorizedKeysMode::Exact
            && let Some(current) = self.current.as_ref().filter(|current| **current != desired)
            && !current.trim().is_empty()
        {
            self.backup = Some(ManagedFileRequest::generated(
                self.path
                    .with_file_name(format!("authorized_keys.mise-backup-{backup_suffix}")),
                current.clone(),
                owner.clone(),
                group.clone(),
                Some(0o600),
                None,
                self.origin.clone(),
            ));
        }
        self.file = Some(ManagedFileRequest::generated(
            self.path.clone(),
            desired,
            owner,
            group,
            Some(0o600),
            None,
            self.origin.clone(),
        ));
    }

    /// The declared keys the file lacks, and the keys an apply removes.
    fn changes(&self) -> (Vec<&AuthorizedKey>, Vec<&AuthorizedKey>) {
        let added = self
            .declared
            .iter()
            .filter(|key| !self.current_keys.iter().any(|other| other.same_key(key)))
            .collect();
        let removed = match self.mode {
            AuthorizedKeysMode::Ensure => vec![],
            AuthorizedKeysMode::Exact => self
                .current_keys
                .iter()
                .filter(|key| !self.declared.iter().any(|other| other.same_grant(key)))
                .collect(),
        };
        (added, removed)
    }

    /// Why this apply could lock out the user running it, if it could.
    fn lockout(&self) -> Option<String> {
        if self.mode != AuthorizedKeysMode::Exact || !self.login_user || !remote_session() {
            return None;
        }
        let reason = |session| {
            lockout_reason(
                &self.declared,
                &self.current_keys,
                self.unreadable_lines,
                session,
            )
        };
        match session_keys() {
            Some((keys, true)) => reason(Some(&keys)),
            // Every key the session used that mise can read must still stay;
            // the one it cannot read leaves the decision to the file.
            Some((keys, false)) => reason(Some(&keys)).or_else(|| reason(None)),
            None => reason(None),
        }
    }

    pub fn plan(&self) -> Result<ResourcePlan> {
        let id = ResourceId::new("ssh-authorized-keys", &self.user);
        if self.pending {
            return Ok(ResourcePlan::new(
                id,
                "user not created yet",
                format!("{} key(s)", self.declared.len()),
                ResourceAction::Create,
            )
            .with_origin(self.origin.clone()));
        }
        let current = match &self.current {
            None => "absent".to_string(),
            Some(_) => {
                let mut current = format!("{} key(s)", self.current_keys.len());
                if self.unreadable_lines > 0 {
                    current.push_str(&format!(", {} unreadable line(s)", self.unreadable_lines));
                }
                current
            }
        };
        let (added, removed) = self.changes();
        let mut desired = match self.mode {
            AuthorizedKeysMode::Exact => format!("exactly {} key(s)", self.declared.len()),
            AuthorizedKeysMode::Ensure => format!("{} key(s) present", self.declared.len()),
        };
        if !added.is_empty() || !removed.is_empty() {
            desired.push_str(&format!(" (+{} -{})", added.len(), removed.len()));
        }
        let mut action = ResourceAction::Noop;
        for plan in self
            .directory
            .iter()
            .map(ManagedDirectoryRequest::plan)
            .chain(self.file.iter().map(ManagedFileRequest::plan))
        {
            action = combine(action, plan?.action);
        }
        if action == ResourceAction::Update && self.current.is_none() {
            action = ResourceAction::Create;
        }
        Ok(ResourcePlan::new(id, current, desired, action).with_origin(self.origin.clone()))
    }
}

/// Add the key on `line` to `declared` unless it is there already. Returns
/// whether the line held a key.
fn declare_key(declared: &mut Vec<AuthorizedKey>, line: &str, from: &str) -> Result<bool> {
    let Some(key) = parse_key_line(line).wrap_err_with(|| from.to_string())? else {
        return Ok(false);
    };
    if key.holds_glued_key() {
        bail!("{from}: this line holds two keys run together; put each key on its own line");
    }
    if !declared.iter().any(|other| other.same_grant(&key)) {
        declared.push(key);
    }
    Ok(true)
}

fn combine(left: ResourceAction, right: ResourceAction) -> ResourceAction {
    use ResourceAction::*;
    match (left, right) {
        (Unknown, _) | (_, Unknown) => Unknown,
        (Noop, other) | (other, Noop) => other,
        (Create, _) | (_, Create) => Create,
        (left, _) => left,
    }
}

fn resolve_key_file(base: &Path, file: &str) -> PathBuf {
    if let Some(rest) = file.strip_prefix("~/") {
        mise_util::dirs::HOME.join(rest)
    } else {
        base.join(file)
    }
}

/// Read each target's current authorized_keys: directly when mise can, and
/// through the privileged helper for another user's file it cannot read.
fn read_current_keys(requests: &mut [AuthorizedKeysRequest]) -> Result<()> {
    let mut privileged = vec![];
    for (index, request) in requests.iter_mut().enumerate() {
        if request.pending {
            continue;
        }
        match read_ssh_file(&request.path) {
            Ok(current) => request.current = current,
            // Your own file is read where mise plans to write it, under
            // $HOME; the helper, running as root, would read the account
            // database's home instead.
            Err(error)
                if crate::managed_files::is_permission_denied(&error)
                    && request.account.owner.is_some() =>
            {
                privileged.push(index);
            }
            Err(error) if crate::managed_files::is_permission_denied(&error) => {
                return Err(error.wrap_err(format!(
                    "cannot read your own {}; fix its owner or permissions",
                    request.path.display()
                )));
            }
            Err(error) => return Err(error),
        }
    }
    if privileged.is_empty() {
        return Ok(());
    }
    let input = PrivilegedReadPlan {
        users: privileged
            .iter()
            .map(|index| requests[*index].account.name.clone())
            .collect(),
    };
    let executable = std::env::current_exe()?.to_string_lossy().to_string();
    let output = crate::sudo::run_with_input_output(
        &executable,
        &[
            "--no-config".to_string(),
            "--no-env".to_string(),
            "--no-hooks".to_string(),
            "bootstrap".to_string(),
            "__read-authorized-keys".to_string(),
        ],
        &serde_json::to_vec(&input)?,
    )?;
    let contents: Vec<Option<String>> = serde_json::from_slice(&output)?;
    if contents.len() != privileged.len() {
        bail!("privileged authorized_keys read returned an unexpected result count");
    }
    for (index, content) in privileged.into_iter().zip(contents) {
        requests[index].current = content;
    }
    Ok(())
}

#[cfg(unix)]
fn read_ssh_file(path: &Path) -> Result<Option<String>> {
    // A missing ~/.ssh means no file yet; a directory mise cannot search
    // reads as permission denied, not missing.
    if let Some(parent) = path.parent() {
        match std::fs::symlink_metadata(parent) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
            Ok(_) => {}
        }
    }
    crate::managed_files::read_regular_file(path)
}

#[cfg(not(unix))]
fn read_ssh_file(_path: &Path) -> Result<Option<String>> {
    bail!("[bootstrap.ssh] is only supported on Linux and macOS")
}

#[derive(Debug, Serialize, Deserialize)]
struct PrivilegedReadPlan {
    users: Vec<String>,
}

/// The privileged helper behind `mise bootstrap __read-authorized-keys`: it
/// takes user names, not paths, so it reads nothing but authorized_keys.
pub fn read_privileged_authorized_keys_from_stdin() -> Result<()> {
    use std::io::Read;
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input)?;
    let plan: PrivilegedReadPlan = serde_json::from_str(&input)?;
    let contents = plan
        .users
        .iter()
        .map(|user| {
            let Some(account) = lookup_account(user)? else {
                bail!("user '{user}' does not exist");
            };
            read_ssh_file(&account.home.join(".ssh").join("authorized_keys"))
        })
        .collect::<Result<Vec<_>>>()?;
    mise_util::stdoutln!("{}", serde_json::to_string(&contents)?)?;
    Ok(())
}

// --- ~/.ssh/config --------------------------------------------------------

/// A value as ssh_config reads it back as one argument: quoted when it holds
/// a space or an apostrophe (which ssh would read as an opening quote) or
/// would start a comment, with each backslash doubled, since ssh's argument
/// splitter takes `\\` as an escape.
fn config_value(field: &str, pattern: &str, value: &str) -> Result<String> {
    if value.is_empty() || value.contains('"') || value.chars().any(char::is_control) {
        bail!(
            "[bootstrap.ssh.config.\"{pattern}\"]: {field} must be non-empty, on one line, and without double quotes"
        );
    }
    let escaped = value.replace('\\', "\\\\");
    Ok(
        if value.starts_with('#') || value.contains('\'') || value.chars().any(char::is_whitespace)
        {
            format!("\"{escaped}\"")
        } else {
            escaped
        },
    )
}

/// The body of the managed region: one `Host` entry per pattern, in the
/// order declared, except that a catch-all `Host *` goes last, since
/// ssh takes the first value it finds for each option.
pub(crate) fn render_hosts(
    hosts: &IndexMap<String, SshHostTomlConfig>,
) -> Result<(String, Vec<(&'static str, PathBuf)>)> {
    let mut body = String::new();
    let mut agents = vec![];
    let mut ordered = hosts.iter().collect::<Vec<_>>();
    ordered.sort_by_key(|(pattern, _)| pattern.trim() == "*");
    for (pattern, entry) in ordered {
        let pattern = pattern.trim();
        if pattern.is_empty()
            || pattern.contains(['"', '\''])
            || pattern.starts_with('#')
            || pattern.chars().any(char::is_control)
        {
            bail!("[bootstrap.ssh.config]: invalid Host pattern {pattern:?}");
        }
        if !body.is_empty() {
            body.push('\n');
        }
        body.push_str(&format!("Host {pattern}\n"));
        let mut option = |name: &str, field: &str, value: Option<String>| -> Result<()> {
            if let Some(value) = value {
                body.push_str(&format!(
                    "  {name} {}\n",
                    config_value(field, pattern, &value)?
                ));
            }
            Ok(())
        };
        option("HostName", "hostname", entry.hostname.clone())?;
        option("User", "user", entry.user.clone())?;
        if entry.port == Some(0) {
            bail!("[bootstrap.ssh.config.\"{pattern}\"]: port must be between 1 and 65535");
        }
        option("Port", "port", entry.port.map(|port| port.to_string()))?;
        let agent = match entry.identity_agent.as_deref() {
            Some(name @ ("secretive" | "1password")) => {
                let Some((app, socket)) = agent_alias(name) else {
                    bail!(
                        "[bootstrap.ssh.config.\"{pattern}\"]: identity_agent = \"{name}\" is only available on macOS"
                    );
                };
                agents.push((app, expand_home(socket)));
                Some(socket.to_string())
            }
            other => other.map(str::to_string),
        };
        option("IdentityAgent", "identity_agent", agent)?;
        option("IdentityFile", "identity_file", entry.identity_file.clone())?;
        option(
            "IdentitiesOnly",
            "identities_only",
            entry
                .identities_only
                .map(|only| if only { "yes" } else { "no" }.to_string()),
        )?;
        option(
            "SecurityKeyProvider",
            "security_key_provider",
            entry.security_key_provider.clone(),
        )?;
        if entry.hostname.is_none()
            && entry.user.is_none()
            && entry.port.is_none()
            && entry.identity_agent.is_none()
            && entry.identity_file.is_none()
            && entry.identities_only.is_none()
            && entry.security_key_provider.is_none()
        {
            bail!("[bootstrap.ssh.config.\"{pattern}\"]: declare at least one option");
        }
    }
    // The end marker is only a comment: without this, your settings after
    // the region would belong to its last Host entry, and changing the
    // region would change which hosts they apply to.
    if !body.is_empty() {
        body.push_str(&format!("\n{REGION_RESET}\n"));
    }
    Ok((body, agents))
}

fn expand_home(path: &str) -> PathBuf {
    match path.strip_prefix("~/") {
        Some(rest) => current_home().join(rest),
        None => PathBuf::from(path),
    }
}

/// The last lines of the managed region: they match every host, so what
/// follows the region applies to every host, as it would without the region.
const REGION_RESET: &str = "# what follows applies to every host again\nMatch all";

/// How many `Host` lines the managed region of `text` holds, or `None`
/// when it has none.
pub(crate) fn managed_host_count(text: &str) -> Option<usize> {
    let begin = format!(">>> mise:{SSH_CONFIG_BLOCK_ID} >>>");
    let end = format!("<<< mise:{SSH_CONFIG_BLOCK_ID} <<<");
    let mut lines = text.lines().skip_while(|line| !line.contains(&begin));
    lines.next()?;
    Some(
        lines
            .take_while(|line| !line.contains(&end))
            .filter(|line| line.trim_start().starts_with("Host "))
            .count(),
    )
}

impl SshConfigRequest {
    fn declare(hosts: HostDeclarations) -> Result<Self> {
        let origin = hosts
            .values()
            .next()
            .map(|(_, origin)| origin.clone())
            .expect("at least one host");
        let entries = hosts
            .iter()
            .map(|(pattern, (entry, _))| (pattern.clone(), entry.clone()))
            .collect::<IndexMap<_, _>>();
        let (body, agents) = render_hosts(&entries)?;
        let directory = current_home().join(".ssh");
        let path = directory.join("config");
        // a regular file only, since reading a FIFO there would block; a
        // missing ~/.ssh is a first run
        let current_hosts = read_ssh_file(&path)?.and_then(|text| managed_host_count(&text));
        Ok(Self {
            hosts: entries.keys().cloned().collect(),
            current_hosts,
            agents,
            directory: ManagedDirectoryRequest::generated(
                directory,
                None,
                None,
                0o700,
                origin.clone(),
            ),
            file: ManagedFileRequest::generated(
                path.clone(),
                body,
                None,
                None,
                None,
                Some(SSH_CONFIG_BLOCK_ID),
                origin.clone(),
            ),
            path,
            origin,
        })
    }

    pub fn plan(&self) -> Result<ResourcePlan> {
        let id = ResourceId::new("ssh-config", self.path.to_string_lossy());
        let current = match self.current_hosts {
            Some(count) => format!("{count} managed host(s)"),
            None => "no managed region".to_string(),
        };
        let desired = format!(
            "{} managed host(s): {}",
            self.hosts.len(),
            self.hosts.join(", ")
        );
        let action = combine(self.directory.plan()?.action, self.file.plan()?.action);
        Ok(ResourcePlan::new(id, current, desired, action).with_origin(self.origin.clone()))
    }

    fn warn_missing_agents(&self) {
        for (app, socket) in &self.agents {
            if !socket.exists() {
                warn!(
                    "ssh: {app}'s agent socket {} does not exist yet; install and open {app} so ssh can reach its keys",
                    socket.display()
                );
            }
        }
    }
}

// --- status and apply ------------------------------------------------------

/// The status rows of every request.
pub fn plans(requests: &SshRequests) -> Result<Vec<ResourcePlan>> {
    let mut plans = requests
        .authorized_keys
        .iter()
        .map(AuthorizedKeysRequest::plan)
        .collect::<Result<Vec<_>>>()?;
    if let Some(config) = &requests.config {
        plans.push(config.plan()?);
    }
    plans.extend(requests.hardware_keys.iter().map(HardwareKeyRequest::plan));
    Ok(plans)
}

/// Warnings about the current state that an apply does not change by itself.
pub fn warn_about_current(requests: &SshRequests) {
    for request in &requests.authorized_keys {
        if request
            .current_keys
            .iter()
            .any(AuthorizedKey::holds_glued_key)
        {
            warn!(
                "ssh: {} has a line that holds two keys run together, as appending to a file without a trailing newline leaves it; only the first key on that line works",
                request.path.display()
            );
        }
        for key in &request.current_keys {
            if let Some(reason) = key.suspect_options() {
                warn!(
                    "ssh: {} has a line for {} that sshd may ignore: {reason}",
                    request.path.display(),
                    key.describe()
                );
            }
        }
        if request.mode == AuthorizedKeysMode::Ensure {
            for key in &request.declared {
                if !request
                    .current_keys
                    .iter()
                    .any(|other| other.same_grant(key))
                    && request.current_keys.iter().any(|other| other.same_key(key))
                {
                    warn!(
                        "ssh: {} already authorizes {} with other options; mise keeps that line (use mode = \"exact\" to replace it)",
                        request.path.display(),
                        key.describe()
                    );
                }
            }
        }
    }
    if let Some(config) = &requests.config {
        config.warn_missing_agents();
    }
    for request in &requests.hardware_keys {
        request.warn_about_current();
    }
}

/// Apply every request. `force` lets an `exact` entry remove the keys the
/// running SSH session may depend on.
pub fn apply(requests: &SshRequests, dry_run: bool, yes: bool, force: bool) -> Result<()> {
    let mut refusals = vec![];
    for request in &requests.authorized_keys {
        if let Some(reason) = request.lockout() {
            if force {
                warn!(
                    "ssh: replacing {} although {reason} (--force)",
                    request.path.display()
                );
            } else {
                refusals.push(format!("{}: {reason}", request.path.display()));
            }
        }
    }
    if !refusals.is_empty() && !dry_run {
        bail!(
            "refusing to apply [bootstrap.ssh.authorized_keys] in exact mode, which could lock you out of this SSH session:\n  {}\nAdd a key you log in with to the config, or run `mise bootstrap ssh apply --force` if you have another way in.",
            refusals.join("\n  ")
        );
    }
    for refusal in &refusals {
        warn!(
            "ssh: apply would refuse {refusal}; add a key you log in with, or apply with --force"
        );
    }
    warn_about_current(requests);
    for request in &requests.authorized_keys {
        // The removals are warned about; any change to the file, an added
        // key included, shows its diff and where the old file is saved.
        if request.mode != AuthorizedKeysMode::Exact {
            continue;
        }
        let (_, removed) = request.changes();
        if !removed.is_empty() {
            warn!(
                "ssh: exact authorized_keys for {} removes {} key(s) the config does not declare:",
                request.user,
                removed.len()
            );
        }
        for key in &removed {
            warn!("ssh:   - {}", key.describe());
        }
        if request.unreadable_lines > 0 {
            warn!(
                "ssh: exact authorized_keys for {} also removes {} line(s) mise cannot read as keys",
                request.user, request.unreadable_lines
            );
        }
        if let (Some(current), Some(backup)) = (&request.current, &request.backup) {
            if dry_run {
                let desired = exact_content(&request.declared);
                let path = request.path.display().to_string();
                let mut options = diffy::DiffOptions::new();
                options.set_original_filename(path.clone());
                options.set_modified_filename(format!("{path} (desired)"));
                let patch = options.create_patch(current, &desired);
                miseprint!("{}", diffy::PatchFormatter::new().fmt_patch(&patch))?;
            }
            info!(
                "ssh: the current file is saved to {} first",
                backup.path.display()
            );
        }
    }
    // Your own files and the ones another user owns go in separate
    // batches: once a write for another user needs the privileged helper,
    // everything after it runs as root, and your own files, which carry no
    // owner, would come out owned by root.
    let mut own = Batch::default();
    let mut others = Batch::default();
    for request in &requests.authorized_keys {
        let batch = if request.account.owner.is_none() {
            &mut own
        } else {
            &mut others
        };
        if let Some(directory) = &request.directory {
            batch.add_directory(directory);
        }
        batch.files.extend(request.backup.clone());
        batch.files.extend(request.file.clone());
    }
    if let Some(config) = &requests.config {
        own.add_directory(&config.directory);
        own.files.push(config.file.clone());
    }
    for request in requests.authorized_keys.iter().filter(|r| r.pending) {
        if !dry_run {
            bail!(
                "[bootstrap.ssh.authorized_keys.{}]: user '{}' does not exist",
                request.user,
                request.user
            );
        }
        miseprintln!(
            "would write the authorized_keys of {} once [bootstrap.users] creates the account",
            request.user
        );
    }
    // With no file to change, the file step only says "already converged",
    // which is wrong while a hardware key is still to be created.
    let keys_only = hardware_keys::pending(requests) && files_match(requests)?;
    if dry_run {
        // The same two batches as apply below, so the caller's own files are
        // never shown going through sudo with other users'.
        if !keys_only && (!own.files.is_empty() || others.files.is_empty()) {
            crate::managed_files::apply_labeled(
                &own.files,
                &own.directories,
                "ssh",
                &[],
                true,
                yes,
                false,
            )?;
        }
        if !keys_only && !others.files.is_empty() {
            crate::managed_files::apply_labeled(
                &others.files,
                &others.directories,
                "ssh",
                &[],
                true,
                yes,
                true,
            )?;
        }
        return hardware_keys::apply(requests, true);
    }
    for backup in requests
        .authorized_keys
        .iter()
        .filter_map(|r| r.backup.as_ref())
    {
        if backup.plan()?.action != ResourceAction::Create {
            bail!(
                "refusing to overwrite the existing backup {}; run the apply again",
                backup.path.display()
            );
        }
    }
    let changes = plans(requests)?
        .iter()
        .filter(|plan| plan.action != ResourceAction::Noop)
        .count();
    if changes > 0
        && mise_ui::prompt::should_ask(yes)
        && !mise_ui::prompt::confirm(format!("ssh: apply {changes} change(s)?"))?.is_yes()
    {
        info!("ssh: skipped");
        return Ok(());
    }
    // The content was computed from a read made before the prompt; a key
    // added since then would be lost, so stop instead of writing over it.
    let mut fresh = requests.authorized_keys.clone();
    read_current_keys(&mut fresh)?;
    for (before, now) in requests.authorized_keys.iter().zip(&fresh) {
        if !before.pending && before.current != now.current {
            bail!(
                "{} changed since mise read it; run the apply again",
                before.path.display()
            );
        }
    }
    // An empty batch would only add a second "already converged" line.
    if !keys_only && (!own.files.is_empty() || others.files.is_empty()) {
        crate::managed_files::apply_labeled(
            &own.files,
            &own.directories,
            "ssh",
            &[],
            false,
            true,
            false,
        )?;
    }
    if !keys_only && !others.files.is_empty() {
        crate::managed_files::apply_labeled(
            &others.files,
            &others.directories,
            "ssh",
            &[],
            false,
            true,
            true,
        )?;
    }
    // Last, so that a machine whose hardware cannot hold a key still gets
    // the files that decide who may log in to it.
    hardware_keys::apply(requests, false)
}

/// Whether every file already has the declared content, leaving hardware keys out.
fn files_match(requests: &SshRequests) -> Result<bool> {
    for request in &requests.authorized_keys {
        if request.plan()?.action != ResourceAction::Noop {
            return Ok(false);
        }
    }
    match &requests.config {
        Some(config) => Ok(config.plan()?.action == ResourceAction::Noop),
        None => Ok(true),
    }
}

/// Files and directories one [`crate::managed_files::apply_labeled`] call writes.
#[derive(Default)]
struct Batch {
    files: Vec<ManagedFileRequest>,
    directories: Vec<ManagedDirectoryRequest>,
}

impl Batch {
    fn add_directory(&mut self, directory: &ManagedDirectoryRequest) {
        if !self.directories.iter().any(|d| d.path == directory.path) {
            self.directories.push(directory.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ECDSA: &str = "ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBDF8ui0ORl/Abze/g20BYijE4hFFtXr6pII+T5NyQBsfwp8cemP10sSOp7+a7r4mAMDMRX74VnzU+QD5x+Nv1tU=";
    const ED25519: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIIdM/MDuMaebX95SANsoQ+GnX3Ogc4IDx6RAYmLvp933";
    const ED25519_B: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIIt6VsE03GmzktEJtJP5RihheGAEt9LD85ALwirUmZOJ";

    fn key(line: &str) -> AuthorizedKey {
        parse_key_line(line).unwrap().unwrap()
    }

    #[test]
    fn parses_options_types_and_comments() {
        let parsed = key(&format!(
            "from=\"10.0.0.0/8, 192.168.0.1\",no-pty {ECDSA} jdx@bamboo-tpm->jdx-win-ci 2026-11-28"
        ));
        assert_eq!(
            parsed.options.as_deref(),
            Some("from=\"10.0.0.0/8, 192.168.0.1\",no-pty")
        );
        assert_eq!(parsed.kind, "ecdsa-sha2-nistp256");
        assert_eq!(parsed.comment, "jdx@bamboo-tpm->jdx-win-ci 2026-11-28");
        assert!(parse_key_line("  # a comment").unwrap().is_none());
        assert!(parse_key_line("").unwrap().is_none());
        assert!(parse_key_line("not a key").is_err());
        assert!(parse_key_line("ssh-ed25519 !!!!").is_err());
        // a blob with the type but no key is rejected
        assert!(parse_key_line("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5").is_err());
        let truncated = &ECDSA[..ECDSA.len() - 12];
        assert!(parse_key_line(truncated).is_err());
        // a blob of another type is rejected
        let mismatched = ED25519.replacen("ssh-ed25519", "ssh-rsa", 1);
        assert!(parse_key_line(&mismatched).is_err());
    }

    #[test]
    fn detects_keys_glued_by_a_missing_newline() {
        let glued = key(&format!("{ED25519} jdx@old{ED25519_B} jdx@new"));
        assert!(glued.holds_glued_key());
        assert!(!key(&format!("{ED25519} jdx@old")).holds_glued_key());
    }

    #[test]
    fn ensure_adds_missing_keys_on_their_own_line() {
        let declared = vec![key(ED25519), key(&format!("{ECDSA} bamboo"))];
        // no trailing newline: the next key must not be glued on
        let current = format!("{ED25519_B} other");
        let content = ensure_content(Some(&current), &declared);
        assert_eq!(
            content,
            format!("{ED25519_B} other\n{ED25519}\n{ECDSA} bamboo\n")
        );
        let (keys, unreadable) = parse_existing(&content);
        assert_eq!((keys.len(), unreadable), (3, 0));
        // a grant with options this mise does not check is still that key's
        // grant, kept rather than added again unrestricted
        let restricted = format!(
            "from=\"10.0.0.0/8\",no-verify-required,future-option {ED25519}\n{ECDSA} bamboo\n"
        );
        assert_eq!(ensure_content(Some(&restricted), &declared), restricted);
        assert!(parse_key_line(&format!("no-verify-required {ED25519}")).is_ok());
        // a known option with a value that looks wrong: the grant is kept,
        // rather than the key added again without its restrictions, and
        // status warns about it
        let broken = format!("permitopen=\"host\" {ED25519}\n{ECDSA} bamboo\n");
        let (keys, unreadable) = parse_existing(&broken);
        assert_eq!(unreadable, 0);
        assert!(keys[0].suspect_options().is_some());
        assert!(keys[1].suspect_options().is_none());
        assert_eq!(ensure_content(Some(&broken), &declared), broken);
        // value forms sshd accepts
        for accepted in [
            "expiry-time=\"20270101UTC\"",
            "expiry-time=\"202701011200z\"",
            "tunnel=\"ANY\"",
            "permitopen=\"db:ssh\"",
            "permitlisten=\"https\"",
        ] {
            let line = format!("from=\"10.0.0.0/8\",{accepted} {ED25519}\n");
            assert!(parse_key_line(line.trim()).is_ok(), "{accepted}");
            assert_eq!(
                ensure_content(Some(&line), &declared[..1]),
                line,
                "{accepted}"
            );
        }
        assert!(parse_existing_line(&format!("future=\"x, y\",no-pty {ED25519}")).is_ok());
        // sshd accepts a trailing comma after the last option
        let trailing = format!("from=\"10.0.0.0/8\", {ED25519}\n{ECDSA} bamboo\n");
        assert_eq!(parse_existing(&trailing).1, 0);
        assert_eq!(ensure_content(Some(&trailing), &declared), trailing);
        assert!(parse_key_line(&format!("future-option {ED25519}")).is_err());
        // nothing missing: the file is left exactly as it is
        let same = format!("{ED25519} renamed comment\n{ECDSA}");
        assert_eq!(ensure_content(Some(&same), &declared), same);
        assert_eq!(ensure_content(None, &declared[..1]), format!("{ED25519}\n"));
    }

    #[test]
    fn exact_writes_only_the_declared_keys() {
        let declared = vec![key(ED25519), key(ECDSA)];
        let content = exact_content(&declared);
        assert!(content.starts_with("# managed by mise"));
        assert!(content.ends_with(&format!("{ED25519}\n{ECDSA}\n")));
        assert_eq!(parse_existing(&content).0, declared);
    }

    #[test]
    fn lockout_guard() {
        let declared = vec![key(ED25519)];
        // an authorized key stays: fine
        assert!(lockout_reason(&declared, &[key(ED25519), key(ECDSA)], 0, None).is_none());
        // none of the current keys stays
        assert!(lockout_reason(&declared, &[key(ECDSA)], 0, None).is_some());
        // nothing authorized now: no key to lose
        assert!(lockout_reason(&declared, &[], 0, None).is_none());
        // the session's own key decides when sshd exposes it
        assert!(lockout_reason(&declared, &[key(ED25519)], 0, Some(&[key(ECDSA)])).is_some());
        assert!(lockout_reason(&declared, &[key(ECDSA)], 0, Some(&[key(ED25519)])).is_none());
        // every key a multi-key login used must stay
        let both = [key(ED25519), key(ECDSA)];
        assert!(lockout_reason(&declared, &both, 0, Some(&both)).is_some());
        assert!(lockout_reason(&both, &both, 0, Some(&both)).is_none());
        // the same key with new restrictions may refuse the next login
        let restricted = vec![key(&format!("from=\"10.0.0.0/8\" {ED25519}"))];
        assert!(lockout_reason(&restricted, &[key(ED25519)], 0, Some(&[key(ED25519)])).is_some());
        assert!(lockout_reason(&restricted, &[key(ED25519)], 0, None).is_some());
        assert!(lockout_reason(&restricted, &restricted, 0, Some(&[key(ED25519)])).is_none());
        // with an open and a restricted grant of one key, keeping only the
        // restricted one may refuse the client
        let two_grants = [key(ED25519), restricted[0].clone()];
        assert!(lockout_reason(&restricted, &two_grants, 0, Some(&[key(ED25519)])).is_some());
        assert!(lockout_reason(&restricted, &two_grants, 0, None).is_some());
        assert!(lockout_reason(&two_grants, &two_grants, 0, Some(&[key(ED25519)])).is_none());
        // the same grants in another order change which one sshd uses
        let reversed = [two_grants[1].clone(), two_grants[0].clone()];
        assert!(lockout_reason(&reversed, &two_grants, 0, Some(&[key(ED25519)])).is_some());
        assert!(lockout_reason(&reversed, &two_grants, 0, None).is_some());
        // a new grant ahead of the current one changes the grant sshd uses
        let verify = key(&format!("verify-required {ED25519}"));
        let no_verify = key(&format!("no-verify-required {ED25519}"));
        let ahead = [verify.clone(), no_verify.clone()];
        let behind = [no_verify.clone(), verify];
        let only_no_verify = std::slice::from_ref(&no_verify);
        assert!(lockout_reason(&ahead, only_no_verify, 0, Some(&[key(ED25519)])).is_some());
        assert!(lockout_reason(&ahead, only_no_verify, 0, None).is_some());
        // nor between two grants it keeps, which a client that one `from=`
        // refuses would reach
        let ranged = key(&format!("from=\"10.0.0.0/8\",no-verify-required {ED25519}"));
        let now = [ranged.clone(), no_verify.clone()];
        let between = [
            ranged.clone(),
            key(&format!("verify-required {ED25519}")),
            no_verify.clone(),
        ];
        assert!(lockout_reason(&between, &now, 0, Some(&[key(ED25519)])).is_some());
        assert!(lockout_reason(&between, &now, 0, None).is_some());
        let after = [
            ranged,
            no_verify.clone(),
            key(&format!("verify-required {ED25519}")),
        ];
        assert!(lockout_reason(&after, &now, 0, Some(&[key(ED25519)])).is_none());
        assert!(lockout_reason(&behind, &[no_verify], 0, Some(&[key(ED25519)])).is_none());
        // a repeated identical grant does not count as another order
        let repeated = [key(ED25519), key(ED25519), restricted[0].clone()];
        assert!(lockout_reason(&two_grants, &repeated, 0, Some(&[key(ED25519)])).is_none());
        assert!(lockout_reason(&two_grants, &repeated, 0, None).is_none());

        // a line mise cannot read may be how this session logs in: an exact
        // apply drops it, so only a fully read session can clear it
        assert!(lockout_reason(&declared, &[key(ED25519)], 1, None).is_some());
        assert!(lockout_reason(&declared, &[], 1, None).is_some());
        assert!(lockout_reason(&declared, &[key(ED25519)], 1, Some(&[key(ED25519)])).is_none());
    }

    #[test]
    fn validates_key_options() {
        assert!(parse_key_line(&format!("no-pty,restrict {ED25519}")).is_ok());
        assert!(parse_key_line(&format!("NO-PTY {ED25519}")).is_ok());
        assert!(
            parse_key_line(&format!(
                "command=\"echo \\\"hi\\\"\",from=\"10.0.0.0/8, 192.168.0.1\" {ED25519}"
            ))
            .is_ok()
        );
        assert!(
            parse_key_line(&format!(
                "permitopen=\"host:22,[2001:db8::1]:22\",permitlisten=\"8080\",expiry-time=\"20270101\",environment=\"A_B=c\",tunnel=\"0\" {ED25519}"
            ))
            .is_ok()
        );
        for bad in [
            "permitopen=\"invalid\"",
            "permitopen=\"2001:db8::1:22\"",
            "permitlisten=\"host:0\"",
            "expiry-time=\"2027\"",
            "environment=\"no-equals\"",
            "tunnel=\"x\"",
            "from=\"\"",
            "no-ptty",
            "from=10.0.0.0/8",
            "no-pty=\"x\"",
            "from=\"10.0.0.0/8",
        ] {
            assert!(
                parse_key_line(&format!("{bad} {ED25519}")).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn renders_host_entries_with_catch_all_last() {
        let mut hosts = IndexMap::new();
        hosts.insert(
            "*".to_string(),
            SshHostTomlConfig {
                identity_agent: Some("~/My Agent/agent.sock".into()),
                ..Default::default()
            },
        );
        hosts.insert(
            "m1 m2".to_string(),
            SshHostTomlConfig {
                hostname: Some("10.0.0.5".into()),
                user: Some("jdx".into()),
                identity_agent: Some("~/.ssh/tpm-agent.sock".into()),
                identity_file: Some("~/.ssh/id_ecdsa_tpm.pub".into()),
                identities_only: Some(true),
                security_key_provider: Some("/usr/lib/ssh-keychain.dylib".into()),
                ..Default::default()
            },
        );
        let (body, agents) = render_hosts(&hosts).unwrap();
        assert_eq!(
            body,
            "Host m1 m2\n  HostName 10.0.0.5\n  User jdx\n  IdentityAgent ~/.ssh/tpm-agent.sock\n  IdentityFile ~/.ssh/id_ecdsa_tpm.pub\n  IdentitiesOnly yes\n  SecurityKeyProvider /usr/lib/ssh-keychain.dylib\n\nHost *\n  IdentityAgent \"~/My Agent/agent.sock\"\n\n# what follows applies to every host again\nMatch all\n"
        );
        assert!(agents.is_empty());
        let mut empty = IndexMap::new();
        empty.insert("x".to_string(), SshHostTomlConfig::default());
        let error = render_hosts(&empty).unwrap_err().to_string();
        assert!(error.contains("declare at least one option"), "{error}");
        let mut quoted = IndexMap::new();
        quoted.insert(
            "y".to_string(),
            SshHostTomlConfig {
                user: Some("a\"b".into()),
                ..Default::default()
            },
        );
        let error = render_hosts(&quoted).unwrap_err().to_string();
        assert!(error.contains("without double quotes"), "{error}");
        let mut zero = IndexMap::new();
        zero.insert(
            "z".to_string(),
            SshHostTomlConfig {
                port: Some(0),
                ..Default::default()
            },
        );
        assert!(render_hosts(&zero).is_err());
        // a value that would read as a comment, and backslashes, round-trip
        let mut odd = IndexMap::new();
        odd.insert(
            "w".to_string(),
            SshHostTomlConfig {
                identity_file: Some("#ci-key".into()),
                identity_agent: Some(r"C:\agent".into()),
                user: Some("o'brien".into()),
                ..Default::default()
            },
        );
        let (body, _) = render_hosts(&odd).unwrap();
        assert!(body.contains("  IdentityFile \"#ci-key\"\n"), "{body}");
        // ssh reads an unquoted apostrophe as an opening quote
        assert!(body.contains("  User \"o'brien\"\n"), "{body}");
        let mut apostrophe = IndexMap::new();
        apostrophe.insert(
            "o'brien-*".to_string(),
            SshHostTomlConfig {
                user: Some("jdx".into()),
                ..Default::default()
            },
        );
        assert!(render_hosts(&apostrophe).is_err());
        assert!(body.contains(r"  IdentityAgent C:\\agent"), "{body}");
    }

    #[test]
    fn managed_region_keeps_the_users_content() {
        let mut hosts = IndexMap::new();
        hosts.insert(
            "ci".to_string(),
            SshHostTomlConfig {
                user: Some("jdx".into()),
                ..Default::default()
            },
        );
        let (body, _) = render_hosts(&hosts).unwrap();
        let mine = "Host personal\n  User me";
        let once =
            crate::edits::splice_block(mine, "#", SSH_CONFIG_BLOCK_ID, &body, "config").unwrap();
        assert!(once.starts_with("Host personal\n  User me\n# >>> mise:ssh >>>"));
        assert_eq!(managed_host_count(&once), Some(1));
        assert_eq!(managed_host_count(mine), None);
        // reapplying a changed body replaces only the region
        hosts.insert(
            "ci2".to_string(),
            SshHostTomlConfig {
                port: Some(2222),
                ..Default::default()
            },
        );
        let (body, _) = render_hosts(&hosts).unwrap();
        let twice =
            crate::edits::splice_block(&once, "#", SSH_CONFIG_BLOCK_ID, &body, "config").unwrap();
        assert!(twice.starts_with("Host personal\n  User me\n# >>> mise:ssh >>>"));
        assert_eq!(managed_host_count(&twice), Some(2));
        assert_eq!(twice.matches(">>> mise:ssh >>>").count(), 1);
    }
}
