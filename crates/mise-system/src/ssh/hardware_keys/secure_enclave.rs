//! A key in the Mac's Secure Enclave, made with Apple's `sc_auth` and used by
//! ssh through `/usr/lib/ssh-keychain.dylib`.
//!
//! `sc_auth` keeps the key in the keychain of a login session, under a label.
//! `ssh-keygen -K` writes files for it: `~/.ssh/<name>` has the format of a
//! private key but only refers to the one in the Secure Enclave, and
//! `~/.ssh/<name>.pub` is its public half.
//!
//! What the tools do not say, as seen on macOS 15 and 27:
//!
//! - `sc_auth` uses the keychain of the login session it runs in, whoever it
//!   runs as: after `sudo -u other`, still that of the user who ran sudo.
//! - The key signs only while the account is logged in at the screen, which
//!   may be locked. After a logout it is still listed.
//! - It exits with status 0 when it fails, so the list of keys decides.
//! - `ssh-keygen -K` writes every key there is. macOS 15 names them all the
//!   same, and macOS 27 those that share a label.
//! - The list shows a date the key is valid to and "Valid: NO". Both are
//!   about a certificate that ssh does not use: the key works before and
//!   after that date.

use super::*;

/// One line of `sc_auth list-ctk-identities -t ssh`.
#[derive(Clone, Debug, Eq, PartialEq)]
struct Identity {
    key_type: String,
    fingerprint: String,
    label: String,
}

impl Identity {
    /// `p-256-ne`: a key that cannot leave the Secure Enclave. A `p-256` key
    /// is stored outside it, encrypted, and can be exported.
    fn is_held(&self) -> bool {
        self.key_type.ends_with("-ne")
    }
}

/// The keychain label of the key called `name`.
fn label(name: &str) -> String {
    format!("mise-{name}")
}

/// Read the table `sc_auth list-ctk-identities -t ssh` prints, or `None` when
/// this is not that table. The columns are aligned, and a label may hold
/// spaces, so the header says where each one starts.
fn parse_identities(text: &str) -> Option<Vec<Identity>> {
    let mut lines = text.lines();
    let header = lines.find(|line| line.contains("Public Key Hash"))?;
    let label_start = header.find(" Label ")? + 1;
    let label_end = header.find(" Common Name ")? + 1;
    let mut identities = vec![];
    for line in lines.filter(|line| !line.trim().is_empty()) {
        let mut words = line.split_whitespace();
        let (Some(key_type), Some(fingerprint)) = (words.next(), words.next()) else {
            continue;
        };
        // by character: a label need not be ASCII
        let label = line
            .chars()
            .skip(label_start)
            .take(label_end - label_start)
            .collect::<String>();
        identities.push(Identity {
            key_type: key_type.to_string(),
            fingerprint: fingerprint.to_string(),
            label: label.trim().to_string(),
        });
    }
    Some(identities)
}

/// The public key in an OpenSSH private key file, which holds it in the clear.
fn public_key_of(private: &str) -> Option<AuthorizedKey> {
    use base64::Engine;
    let body = private
        .trim()
        .strip_prefix("-----BEGIN OPENSSH PRIVATE KEY-----")?
        .strip_suffix("-----END OPENSSH PRIVATE KEY-----")?
        .split_whitespace()
        .collect::<String>();
    let raw = base64::prelude::BASE64_STANDARD.decode(body).ok()?;
    let mut rest = raw.strip_prefix(b"openssh-key-v1\0".as_slice())?;
    let mut field = || -> Option<&[u8]> {
        let (length, tail) = rest.split_first_chunk::<4>()?;
        let (value, tail) = tail.split_at_checked(u32::from_be_bytes(*length) as usize)?;
        rest = tail;
        Some(value)
    };
    // cipher, key derivation and its options
    for _ in 0..3 {
        field()?;
    }
    // the number of keys, always 1
    let rest = rest.strip_prefix(1u32.to_be_bytes().as_slice())?;
    let (length, tail) = rest.split_first_chunk::<4>()?;
    let blob = tail.get(..u32::from_be_bytes(*length) as usize)?;
    let (length, tail) = blob.split_first_chunk::<4>()?;
    let kind = std::str::from_utf8(tail.get(..u32::from_be_bytes(*length) as usize)?).ok()?;
    let line = format!("{kind} {}", base64::prelude::BASE64_STANDARD.encode(blob));
    super::super::parse_existing_line(&line).ok().flatten()
}

/// What the files and the keychain say about the key called `name`.
fn state_of(
    path: &Path,
    name: &str,
    private: Option<&str>,
    public: Option<&str>,
    identities: &[Identity],
) -> KeyState {
    let public_path = with_suffix(path, ".pub");
    let blocked = |reason: String| KeyState::Blocked { reason };
    let find = |key: &AuthorizedKey| {
        let fingerprint = key.fingerprint();
        identities
            .iter()
            .find(|identity| identity.fingerprint == fingerprint)
    };
    let exportable = |identity: &Identity| {
        blocked(format!(
            "the key labelled '{}' ({}) can be exported from this Mac, so it is not held in hardware; set another name",
            identity.label, identity.key_type
        ))
    };
    let public_key = public.map(parse_public_file);
    if let Some(private) = private {
        let Some(key) = public_key_of(private).filter(|key| key.kind.starts_with("sk-")) else {
            return blocked(format!(
                "{} is not a reference to a hardware key; move it away or set another name",
                path.display()
            ));
        };
        let Some(identity) = find(&key) else {
            return blocked(format!(
                "{} refers to a key that this Mac's Secure Enclave does not hold for this account; move it away or set another name",
                path.display()
            ));
        };
        if !identity.is_held() {
            return exportable(identity);
        }
        return match public_key {
            None => KeyState::Incomplete {
                missing: public_path.display().to_string(),
            },
            Some(Some(public)) if public.same_key(&key) => KeyState::Present {
                public_key: public.line(),
            },
            Some(_) => blocked(format!(
                "{} is not the public half of {}; move it away and run the apply again",
                public_path.display(),
                path.display()
            )),
        };
    }
    if let Some(public_key) = public_key {
        // The public half says which key this is, whatever its label.
        return match public_key.as_ref().and_then(find) {
            Some(identity) if identity.is_held() => KeyState::Incomplete {
                missing: path.display().to_string(),
            },
            Some(identity) => exportable(identity),
            None => blocked(format!(
                "{} exists without {}; move it away or set another name",
                public_path.display(),
                path.display()
            )),
        };
    }
    let labelled = identities
        .iter()
        .filter(|identity| identity.label == label(name))
        .collect::<Vec<_>>();
    match labelled.as_slice() {
        [] => KeyState::Missing { obstacle: None },
        [identity] if identity.is_held() => KeyState::Incomplete {
            missing: format!("{} and its .pub file", path.display()),
        },
        [identity] => exportable(identity),
        _ => blocked(format!(
            "this account has {} keys labelled '{}'; delete the ones you do not use with `sc_auth delete-ctk-identity -h <hash>`",
            labelled.len(),
            label(name)
        )),
    }
}

#[cfg(target_os = "macos")]
pub(super) use macos::*;

#[cfg(target_os = "macos")]
mod macos {
    use std::process::Output;

    use nix::unistd::{Uid, geteuid};

    use super::super::account::{Account, read};
    use super::*;

    const SC_AUTH: &str = "/usr/sbin/sc_auth";
    const SSH_KEYGEN: &str = "/usr/bin/ssh-keygen";
    const LAUNCHCTL: &str = "/bin/launchctl";
    const PROVIDER: &str = "/usr/lib/ssh-keychain.dylib";

    pub(in super::super) fn check_account(uid: Uid) -> Result<()> {
        if uid.is_root() {
            bail!(
                "root has no login session on macOS, so the Secure Enclave holds no keys for it; declare the key for an account that logs in"
            );
        }
        Ok(())
    }

    /// The user id whose login session this process is in.
    fn session_uid() -> Result<String> {
        let output = std::process::Command::new(LAUNCHCTL)
            .arg("manageruid")
            .stdin(std::process::Stdio::null())
            .output()
            .wrap_err("failed to run launchctl manageruid")?;
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    /// The command that enters the account's login session, through which
    /// `sc_auth` finds its keys. Needs root.
    pub(in super::super) fn login_session(uid: Uid) -> Result<Option<Vec<String>>> {
        let uid = uid.to_string();
        Ok((session_uid()? != uid).then(|| vec![LAUNCHCTL.to_string(), "asuser".to_string(), uid]))
    }

    /// Whether to reach your own key through the helper: this process may run
    /// as you inside another login session, as under `sudo -u`, where a key
    /// would end up in that session's keychain.
    pub(in super::super) fn needs_helper(account: &Account, _mode: Mode) -> Result<Option<String>> {
        Ok((session_uid()? != geteuid().to_string()).then(|| {
            format!(
                "mise runs as '{}' but not in its login session, which its Secure Enclave keys belong to; log in as '{}', or let mise use sudo",
                account.name, account.name
            )
        }))
    }

    fn identities(account: &Account) -> Result<Vec<Identity>> {
        let output = account.output(
            Path::new(SC_AUTH),
            &["list-ctk-identities", "-t", "ssh"],
            "",
        )?;
        parse_identities(&String::from_utf8_lossy(&output.stdout)).ok_or_else(|| {
            let message = message(&output);
            if message.contains("Usage:") {
                jdx_err::err!(
                    "this macOS cannot create Secure Enclave keys for ssh: its sc_auth has no list-ctk-identities"
                )
            } else {
                jdx_err::err!("sc_auth could not list the Secure Enclave keys: {message}")
            }
        })
    }

    fn message(output: &Output) -> String {
        let text = format!(
            "{}\n{}",
            String::from_utf8_lossy(&output.stderr),
            String::from_utf8_lossy(&output.stdout)
        );
        text.trim().to_string()
    }

    pub(in super::super) fn inspect(account: &Account, name: &str) -> Result<KeyState> {
        let path = account.ssh_directory().join(name);
        Ok(state_of(
            &path,
            name,
            read(&path)?.as_deref(),
            read(&with_suffix(&path, ".pub"))?.as_deref(),
            &identities(account)?,
        ))
    }

    pub(in super::super) fn create(account: &Account, name: &str, state: &KeyState) -> Result<()> {
        let path = account.ssh_directory().join(name);
        let public_path = with_suffix(&path, ".pub");
        if let Some(private) = read(&path)? {
            // only the public half is missing, and the reference holds it
            let Some(key) = public_key_of(&private) else {
                bail!("failed to read the public key in {}", path.display());
            };
            return account.write_public(&public_path, &key);
        }
        if let KeyState::Missing { .. } = state {
            create_identity(account, name)?;
        }
        // as in `state_of`: a public half that is left says which key it is
        let public = read(&public_path)?
            .as_deref()
            .and_then(parse_public_file)
            .map(|key| key.fingerprint());
        let label = label(name);
        let identities = identities(account)?;
        let Some(identity) = identities.iter().find(|identity| match &public {
            Some(fingerprint) => identity.fingerprint == *fingerprint,
            None => identity.label == label,
        }) else {
            bail!("the Secure Enclave has no key for {}", path.display());
        };
        let (directory, reference, key) = export(account, identity, identities.len())?;
        account.link(&reference, &path)?;
        drop(directory);
        if public.is_none() {
            account.write_public(&public_path, &key)?;
        }
        Ok(())
    }

    fn create_identity(account: &Account, name: &str) -> Result<()> {
        let label = label(name);
        let output = account.output(
            Path::new(SC_AUTH),
            &[
                "create-ctk-identity",
                "-l",
                &label,
                "-k",
                "p-256-ne",
                "-t",
                "none",
            ],
            "",
        )?;
        // its exit status is 0 either way
        if identities(account)?
            .iter()
            .any(|identity| identity.label == label)
        {
            return Ok(());
        }
        let message = message(&output);
        // errSecInteractionNotAllowed: the keychain that protects the
        // account's keys is open while it is logged in at the screen. An SSH
        // login does not open it, not even one with a password.
        if message.contains("-25308") {
            bail!(
                "the Secure Enclave keys of '{0}' are locked while '{0}' is not logged in at this Mac's screen; log in there, or turn on automatic login, and run the apply again",
                account.name
            );
        }
        bail!(
            "the Secure Enclave did not create a key, and mise does not fall back to a key on disk: {message}"
        );
    }

    /// Have `ssh-keygen` write the files for `identity`, one of `count` keys.
    ///
    /// It writes a file for every key and asks before it overwrites one that
    /// shares a name with an earlier key. Without an answer it stops there.
    /// So it runs again with one more "yes" each time, until the file left
    /// under some name is the one for `identity`.
    fn export(
        account: &Account,
        identity: &Identity,
        count: usize,
    ) -> Result<(tempfile::TempDir, PathBuf, AuthorizedKey)> {
        let mut last = String::new();
        for overwrites in 0..count.max(1) {
            let directory = account.temporary_directory()?;
            // the first line answers the prompt for a PIN, which there is none of
            let input = format!("\n{}", "y\n".repeat(overwrites));
            let output = account.output_in(
                Path::new(SSH_KEYGEN),
                &["-w", PROVIDER, "-K", "-N", ""],
                &input,
                directory.path(),
            )?;
            for entry in std::fs::read_dir(directory.path())? {
                let path = entry?.path();
                if path.extension().is_some_and(|extension| extension == "pub") {
                    continue;
                }
                let Some(key) = public_key_of(&read(&path)?.unwrap_or_default()) else {
                    continue;
                };
                if key.fingerprint() == identity.fingerprint {
                    return Ok((directory, path, key));
                }
            }
            last = message(&output);
        }
        bail!(
            "ssh-keygen wrote no file for the key {}: {last}",
            identity.fingerprint
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // as macOS 27 prints it, with the narrow space its times have
    const LIST: &str = "\
Key Type Public Key Hash                                    Prot Label             Common Name       Email Address Valid To          Valid 
p-256-ne SHA256:VzThf0zdwhbp/DcDatyIsFIsdOIkG3RJJx83aclzirw none mise-id_hardware  mise-id_hardware                12/28/28, 3:16\u{202f}PM NO    
p-256    SHA256:avwl0+3Hw2R5xo6o4Rstj9BsM9HdKw151eDcx4iQh64 bio  two words         two words                       12/28/28, 3:20\u{202f}PM NO    
";
    const PUBLIC: &str = "sk-ecdsa-sha2-nistp256@openssh.com AAAAInNrLWVjZHNhLXNoYTItbmlzdHAyNTZAb3BlbnNzaC5jb20AAAAIbmlzdHAyNTYAAABBBHj5wRoomprJWZRdosLmQhjlpBmGMtrDfGWItKINr8tyEzf6jVNqoQuqO/918gDMc2hCrg8x71Sfchcfbmh+j4EAAAAEc3NoOg== deploy@mac";
    const ORDINARY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIIdM/MDuMaebX95SANsoQ+GnX3Ogc4IDx6RAYmLvp933 deploy@mac";

    /// A private key file for `public`, with nothing where the secret goes.
    fn private(public: &str) -> String {
        use base64::Engine;
        let blob = base64::prelude::BASE64_STANDARD
            .decode(public.split(' ').nth(1).unwrap())
            .unwrap();
        let mut raw = b"openssh-key-v1\0".to_vec();
        for field in [b"none".as_slice(), b"none", b""] {
            raw.extend((field.len() as u32).to_be_bytes());
            raw.extend(field);
        }
        raw.extend(1u32.to_be_bytes());
        raw.extend((blob.len() as u32).to_be_bytes());
        raw.extend(blob);
        format!(
            "-----BEGIN OPENSSH PRIVATE KEY-----\n{}\n-----END OPENSSH PRIVATE KEY-----\n",
            base64::prelude::BASE64_STANDARD.encode(raw)
        )
    }

    fn state(private: Option<&str>, public: Option<&str>, identities: &[Identity]) -> KeyState {
        state_of(
            Path::new("/Users/deploy/.ssh/id_hardware"),
            "id_hardware",
            private,
            public,
            identities,
        )
    }

    fn reason(state: KeyState) -> String {
        match state {
            KeyState::Blocked { reason } => reason,
            state => panic!("not blocked: {state:?}"),
        }
    }

    #[test]
    fn reads_the_list_of_keys() {
        let identities = parse_identities(LIST).unwrap();
        assert_eq!(
            identities
                .iter()
                .map(|identity| (identity.label.as_str(), identity.is_held()))
                .collect::<Vec<_>>(),
            [("mise-id_hardware", true), ("two words", false)]
        );
        assert_eq!(
            identities[0].fingerprint,
            super::super::super::parse_existing_line(PUBLIC)
                .unwrap()
                .unwrap()
                .fingerprint()
        );
        // no keys: only the header, whose columns are then narrower
        let empty =
            "Key Type Public Key Hash Prot Label Common Name Email Address Valid To Valid \n";
        assert_eq!(parse_identities(empty), Some(vec![]));
        assert_eq!(parse_identities("Usage:\n    sc_auth pair\n"), None);
    }

    #[test]
    fn a_reference_this_mac_holds_is_present() {
        let held = parse_identities(LIST).unwrap();
        let file = private(PUBLIC);
        assert_eq!(
            state(Some(&file), Some(PUBLIC), &held),
            KeyState::Present {
                public_key: PUBLIC.to_string()
            }
        );
        // found by its fingerprint, whatever its label: a key made by hand
        let mut renamed = held.clone();
        renamed[0].label = "ssh".to_string();
        assert!(matches!(
            state(Some(&file), Some(PUBLIC), &renamed),
            KeyState::Present { .. }
        ));
        assert_eq!(
            state(Some(&file), None, &held),
            KeyState::Incomplete {
                missing: "/Users/deploy/.ssh/id_hardware.pub".to_string()
            }
        );
    }

    #[test]
    fn a_key_whose_files_are_gone_is_found_by_its_label() {
        let held = parse_identities(LIST).unwrap();
        assert!(matches!(
            state(None, None, &held),
            KeyState::Incomplete { .. }
        ));
        assert!(matches!(
            state(None, Some(PUBLIC), &held),
            KeyState::Incomplete { .. }
        ));
        // a key made by hand, under a label of its own, by its public half
        let mut renamed = held.clone();
        renamed[0].label = "ssh".to_string();
        assert_eq!(
            state(None, Some(PUBLIC), &renamed),
            KeyState::Incomplete {
                missing: "/Users/deploy/.ssh/id_hardware".to_string()
            }
        );
        assert_eq!(state(None, None, &[]), KeyState::Missing { obstacle: None });
        let twice = [held[0].clone(), held[0].clone()];
        assert!(reason(state(None, None, &twice)).contains("2 keys labelled"));
    }

    #[test]
    fn anything_else_in_the_way_is_left_alone() {
        let held = parse_identities(LIST).unwrap();
        let file = private(PUBLIC);
        assert!(reason(state(Some(&file), Some(PUBLIC), &[])).contains("does not hold"));
        assert!(
            reason(state(Some(&private(ORDINARY)), Some(ORDINARY), &held))
                .contains("not a reference to a hardware key")
        );
        assert!(reason(state(Some(&file), Some(ORDINARY), &held)).contains("not the public half"));
        assert!(reason(state(None, Some(ORDINARY), &held)).contains("exists without"));
        assert!(reason(state(None, Some(PUBLIC), &[])).contains("exists without"));
        let mut exportable = held;
        exportable[0].key_type = "p-256".to_string();
        assert!(reason(state(Some(&file), Some(PUBLIC), &exportable)).contains("can be exported"));
        assert!(reason(state(None, None, &exportable)).contains("can be exported"));
    }
}
