//! A key sealed by the TPM, served to ssh by `mise bootstrap ssh agent`.
//!
//! `~/.ssh/<name>.tpm` is the private key, encrypted to this machine's TPM.
//! `~/.ssh/<name>.pub` is its public half. There is no `~/.ssh/<name>`:
//! `IdentityFile ~/.ssh/<name>` reads the `.pub` file next to it, and ssh
//! asks the agent for that key.
//!
//! The `.tpm` file is in the TPM 2.0 key file format that OpenSSL and
//! `ssh-tpm-agent` use too, so either agent serves a key that the other
//! program made.

use std::os::unix::fs::MetadataExt;

use base64::Engine;
use nix::unistd::Uid;

use self::device::{DEVICE, Halves, PublicKey, Tpm};
use super::account::{Account, read};
use super::*;

pub(super) mod agent;
mod device;

const TPM_HEADER: &str = "-----BEGIN TSS2 PRIVATE KEY-----";
const TPM_FOOTER: &str = "-----END TSS2 PRIVATE KEY-----";

/// The object identifier of a key that a TPM can load, 2.23.133.10.1.3.
const LOADABLE_KEY: &[u8] = b"\x67\x81\x05\x0a\x01\x03";

const DER_BOOLEAN: u8 = 0x01;
const DER_INTEGER: u8 = 0x02;
const DER_BYTES: u8 = 0x04;
const DER_OBJECT_IDENTIFIER: u8 = 0x06;
const DER_TEXT: u8 = 0x0c;
const DER_SEQUENCE: u8 = 0x30;
/// Optional fields: whether the key has no password, and a comment.
const FIELD_EMPTY_AUTH: u8 = 0xa0;
const FIELD_DESCRIPTION: u8 = 0xa4;

const KEY_TYPE: &str = "ecdsa-sha2-nistp256";

/// Split the first element off DER data: its tag, its content, and the rest.
fn der_element(data: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&[tag, first], rest) = data.split_first_chunk::<2>()?;
    let (length, rest) = if first < 0x80 {
        (usize::from(first), rest)
    } else {
        // the length is in the next few bytes
        let (bytes, rest) = rest.split_at_checked(usize::from(first & 0x7f))?;
        let length = bytes.iter().try_fold(0usize, |length, byte| {
            length.checked_mul(256)?.checked_add(usize::from(*byte))
        })?;
        (length, rest)
    };
    let (content, rest) = rest.split_at_checked(length)?;
    Some((tag, content, rest))
}

fn der(tag: u8, content: &[u8]) -> Vec<u8> {
    let length = content.len().to_be_bytes();
    let zeros = length.iter().take_while(|byte| **byte == 0).count();
    let mut element = vec![tag];
    match &length[zeros..] {
        [] => element.push(0),
        [short @ ..0x80] => element.push(*short),
        long => {
            element.push(0x80 | u8::try_from(long.len()).expect("a length has at most 8 bytes"));
            element.extend_from_slice(long);
        }
    }
    element.extend_from_slice(content);
    element
}

/// What a `.tpm` file holds.
#[derive(Clone, Debug, Eq, PartialEq)]
struct SealedKey {
    /// What the private half is encrypted to: a hierarchy to derive the
    /// parent key in, or a key that stays in the TPM.
    parent: u32,
    halves: Halves,
    /// Why mise cannot sign with the key, if it cannot.
    unusable: Option<&'static str>,
}

impl SealedKey {
    /// Read a TPM key file, or `None` when it is not a whole TPM key.
    ///
    /// The file is a DER sequence: the kind of key, optional fields, the
    /// parent, the public half in the clear and the encrypted private one.
    /// Each half starts with its own length.
    fn from_pem(pem: &str) -> Option<Self> {
        let body = pem
            .trim()
            .strip_prefix(TPM_HEADER)?
            .strip_suffix(TPM_FOOTER)?
            .split_whitespace()
            .collect::<String>();
        let data = base64::prelude::BASE64_STANDARD.decode(body).ok()?;
        let (DER_SEQUENCE, mut rest, []) = der_element(&data)? else {
            return None;
        };
        let mut elements = vec![];
        while !rest.is_empty() {
            let (tag, content, tail) = der_element(rest)?;
            elements.push((tag, content));
            rest = tail;
        }
        let [
            (DER_OBJECT_IDENTIFIER, LOADABLE_KEY),
            fields @ ..,
            (DER_INTEGER, parent),
            (DER_BYTES, public),
            (DER_BYTES, private),
        ] = elements.as_slice()
        else {
            return None;
        };
        let parent = parent.iter().try_fold(0u32, |parent, byte| {
            parent.checked_mul(256)?.checked_add(u32::from(*byte))
        })?;
        let half = |half: &[u8]| {
            let (length, data) = half.split_first_chunk::<2>()?;
            (!data.is_empty() && usize::from(u16::from_be_bytes(*length)) == data.len())
                .then(|| data.to_vec())
        };
        let halves = Halves {
            public: half(public)?,
            private: half(private)?,
        };
        let no_password = fields.iter().any(|(tag, content)| {
            *tag == FIELD_EMPTY_AUTH
                && matches!(der_element(content), Some((DER_BOOLEAN, [value], [])) if *value != 0)
        });
        let public_key = device::public_key(&halves.public);
        let Some(PublicKey::Ecdsa {
            bits: 256,
            other_scheme,
            ..
        }) = public_key
        else {
            return Some(Self {
                parent,
                halves,
                unusable: Some("it is not a P-256 key"),
            });
        };
        let unusable = if other_scheme {
            Some("it is bound to a scheme other than ECDSA with SHA-256")
        } else if !no_password {
            Some("it has a PIN")
        } else if fields
            .iter()
            .any(|(tag, _)| !matches!(*tag, FIELD_EMPTY_AUTH | FIELD_DESCRIPTION))
        {
            Some("it has a policy, which mise cannot meet")
        } else {
            None
        };
        Some(Self {
            parent,
            halves,
            unusable,
        })
    }

    /// The file for a key that mise made.
    fn to_pem(halves: &Halves, comment: &str) -> Result<String> {
        let half = |half: &[u8]| -> Result<Vec<u8>> {
            let length = u16::try_from(half.len())?.to_be_bytes();
            Ok(der(DER_BYTES, &[length.as_slice(), half].concat()))
        };
        let data = der(
            DER_SEQUENCE,
            &[
                der(DER_OBJECT_IDENTIFIER, LOADABLE_KEY),
                der(FIELD_EMPTY_AUTH, &der(DER_BOOLEAN, &[0xff])),
                der(FIELD_DESCRIPTION, &der(DER_TEXT, comment.as_bytes())),
                der(DER_INTEGER, &device::HANDLE_OWNER.to_be_bytes()),
                half(&halves.public)?,
                half(&halves.private)?,
            ]
            .concat(),
        );
        let text = base64::prelude::BASE64_STANDARD.encode(data);
        let mut pem = format!("{TPM_HEADER}\n");
        for line in text.as_bytes().chunks(64) {
            pem.push_str(std::str::from_utf8(line)?);
            pem.push('\n');
        }
        pem.push_str(TPM_FOOTER);
        pem.push('\n');
        Ok(pem)
    }

    /// The kind of key and its public half as ssh writes them, if ssh knows
    /// this kind.
    fn blob(&self) -> Option<(String, Vec<u8>)> {
        let mut blob = vec![];
        let kind = match device::public_key(&self.halves.public)? {
            PublicKey::Ecdsa { bits, x, y, .. } => {
                let kind = format!("ecdsa-sha2-nistp{bits}");
                agent::put(&mut blob, kind.as_bytes());
                agent::put(&mut blob, format!("nistp{bits}").as_bytes());
                agent::put(&mut blob, &[[4].as_slice(), &x, &y].concat());
                kind
            }
            PublicKey::Rsa { exponent, modulus } => {
                let kind = "ssh-rsa".to_string();
                agent::put(&mut blob, kind.as_bytes());
                agent::put_number(&mut blob, &exponent.to_be_bytes());
                agent::put_number(&mut blob, &modulus);
                kind
            }
        };
        Some((kind, blob))
    }

    /// The line of the `.pub` file, if ssh knows this kind of key.
    fn public_key(&self) -> Option<AuthorizedKey> {
        let (kind, blob) = self.blob()?;
        let blob = base64::prelude::BASE64_STANDARD.encode(blob);
        parse_public_file(&format!("{kind} {blob}"))
    }

    /// Whether `key`, from a `.pub` file, is the public half of this key.
    fn has_public_half(&self, key: &AuthorizedKey) -> bool {
        self.public_key()
            .is_some_and(|own| (own.kind, own.blob) == (key.kind.clone(), key.blob.clone()))
    }
}

/// What the files of one key say, before the TPM is asked anything.
fn state_of_files(
    path: &Path,
    plain_exists: bool,
    sealed: Option<&str>,
    public: Option<&str>,
) -> KeyState {
    let sealed_path = with_suffix(path, ".tpm");
    let public_path = with_suffix(path, ".pub");
    let blocked = |reason: String| KeyState::Blocked { reason };
    if plain_exists {
        return blocked(format!(
            "{} exists, and ssh would use it instead of the key in the TPM; move it away or set another name",
            path.display()
        ));
    }
    let Some(sealed) = sealed else {
        return match public {
            Some(_) => blocked(format!(
                "{} exists without {}; move it away or set another name",
                public_path.display(),
                sealed_path.display()
            )),
            None => KeyState::Missing { obstacle: None },
        };
    };
    let Some(sealed_key) = SealedKey::from_pem(sealed) else {
        return blocked(format!(
            "{} is not a TPM key, or it is damaged; move it away or set another name",
            sealed_path.display()
        ));
    };
    let Some(public) = public else {
        return KeyState::Incomplete {
            missing: public_path.display().to_string(),
        };
    };
    match parse_public_file(public) {
        Some(key) if sealed_key.has_public_half(&key) => KeyState::Present {
            public_key: key.line(),
        },
        _ => blocked(format!(
            "{} is not the public half of {}; move it away and run the apply again",
            public_path.display(),
            sealed_path.display()
        )),
    }
}

pub(super) fn check_account(_uid: Uid) -> Result<()> {
    Ok(())
}

/// The TPM is reached through a group, not a login session.
pub(super) fn login_session(_uid: Uid) -> Result<Option<Vec<String>>> {
    Ok(None)
}

/// Whether to reach your own key through the helper: `[bootstrap.users]` may
/// just have added you to the TPM's group, which a session that was already
/// open does not have. The helper takes the groups from the account database.
pub(super) fn needs_helper(account: &Account, mode: Mode) -> Result<Option<String>> {
    if mode == Mode::Inspect || device::open().is_ok() {
        return Ok(None);
    }
    let (Ok(device), Some(user)) = (
        std::fs::metadata(DEVICE),
        mise_util::unix_accounts::user_by_name(&account.name)?,
    ) else {
        return Ok(None);
    };
    let groups = crate::account_tools::supplementary_groups(&account.name, user.gid.as_raw())?;
    Ok(groups.contains(&device.gid()).then(|| {
        format!(
            "'{}' may open {DEVICE}, but this session started before it was allowed to; log in again, or let mise use sudo",
            account.name
        )
    }))
}

/// Why this process, which runs as `user`, cannot use the TPM, if it cannot.
fn device_obstacle(user: &str) -> Option<String> {
    let Err(error) = device::open() else {
        return None;
    };
    let device = match std::fs::metadata(DEVICE) {
        Ok(device) => device,
        Err(_) => {
            return Some(format!(
                "this machine has no TPM 2.0 that Linux can use ({DEVICE} does not exist), and mise does not fall back to a key on disk"
            ));
        }
    };
    if error.kind() != std::io::ErrorKind::PermissionDenied {
        return Some(format!("failed to open {DEVICE}: {error}"));
    }
    let group = mise_util::unix_accounts::group_by_gid(nix::unistd::Gid::from_raw(device.gid()))
        .ok()
        .flatten()
        .map(|group| group.name);
    Some(match group {
        Some(group) if group != "root" => format!(
            "'{user}' may not open {DEVICE}; add it to the group {group}, for example with groups = [\"{group}\"] in [bootstrap.users.{user}]"
        ),
        _ => format!(
            "'{user}' may not open {DEVICE}, which belongs to root; install your distribution's TPM udev rules (tpm-udev on Debian and Ubuntu, tpm2-tss elsewhere)"
        ),
    })
}

pub(super) fn inspect(account: &Account, name: &str) -> Result<KeyState> {
    let path = account.ssh_directory().join(name);
    let state = state_of_files(
        &path,
        path.symlink_metadata().is_ok(),
        read(&with_suffix(&path, ".tpm"))?.as_deref(),
        read(&with_suffix(&path, ".pub"))?.as_deref(),
    );
    Ok(match state {
        KeyState::Missing { .. } => KeyState::Missing {
            // Membership that only a new session has is not an obstacle:
            // `needs_helper` gets around it.
            obstacle: match needs_helper(account, Mode::Create)? {
                Some(_) => None,
                None => device_obstacle(&account.name),
            },
        },
        state => state,
    })
}

pub(super) fn create(account: &Account, name: &str, state: &KeyState) -> Result<()> {
    let path = account.ssh_directory().join(name);
    let sealed_path = with_suffix(&path, ".tpm");
    let public_path = with_suffix(&path, ".pub");
    if let KeyState::Incomplete { .. } = state {
        let key = read(&sealed_path)?
            .and_then(|pem| SealedKey::from_pem(&pem)?.public_key())
            .ok_or_else(|| {
                jdx_err::err!(
                    "{} is a kind of key that ssh does not know, so it has no .pub file",
                    sealed_path.display()
                )
            })?;
        return account.write_public(&public_path, &key);
    }
    if let Some(obstacle) = device_obstacle(&account.name) {
        bail!(obstacle);
    }
    let (pem, key) = new_key(&mut device::open()?, &account.comment())?;
    account.write_new(&sealed_path, &pem, 0o600)?;
    account.write_public(&public_path, &key)
}

/// Make a key: the content of its `.tpm` file, and its public half.
fn new_key(tpm: &mut dyn Tpm, comment: &str) -> Result<(String, AuthorizedKey)> {
    let pem = SealedKey::to_pem(&device::create(tpm)?, comment)?;
    // read back what is about to be written, since it is all there is
    let key = SealedKey::from_pem(&pem)
        .filter(|key| key.unusable.is_none())
        .and_then(|key| key.public_key())
        .ok_or_else(|| jdx_err::err!("the TPM made a key that mise cannot use"))?;
    Ok((pem, key))
}

#[cfg(test)]
mod tests {
    use super::device::tests::FakeTpm;
    use super::*;

    /// A TPM key file and its `.pub` line.
    fn files(seed: u8) -> (String, String) {
        let (pem, key) = new_key(&mut FakeTpm::new(seed), "deploy@host").unwrap();
        let key = AuthorizedKey {
            comment: "deploy@host".to_string(),
            ..key
        };
        (pem, key.line())
    }

    fn pem(der: &[u8]) -> String {
        format!(
            "{TPM_HEADER}\n{}\n{TPM_FOOTER}\n",
            base64::prelude::BASE64_STANDARD.encode(der)
        )
    }

    /// A key file with these optional fields, parent and halves.
    fn file(fields: &[u8], parent: &[u8], public: &[u8], private: &[u8]) -> Vec<u8> {
        let half = |half: &[u8]| {
            let length = u16::try_from(half.len()).unwrap().to_be_bytes();
            der(DER_BYTES, &[length.as_slice(), half].concat())
        };
        der(
            DER_SEQUENCE,
            &[
                der(DER_OBJECT_IDENTIFIER, LOADABLE_KEY),
                fields.to_vec(),
                der(DER_INTEGER, parent),
                half(public),
                half(private),
            ]
            .concat(),
        )
    }

    const NO_PASSWORD: &[u8] = b"\xa0\x03\x01\x01\xff";
    const OWNER: &[u8] = b"\x40\x00\x00\x01";

    fn state(plain: bool, sealed: Option<&str>, public: Option<&str>) -> KeyState {
        state_of_files(
            Path::new("/home/deploy/.ssh/id_hardware"),
            plain,
            sealed,
            public,
        )
    }

    fn reason(state: KeyState) -> String {
        match state {
            KeyState::Blocked { reason } => reason,
            state => panic!("not blocked: {state:?}"),
        }
    }

    #[test]
    fn a_sealed_key_and_its_public_half_are_present() {
        let (sealed, public) = files(7);
        assert_eq!(
            state(false, Some(&sealed), Some(&public)),
            KeyState::Present {
                public_key: public.clone()
            }
        );
        assert_eq!(
            state(false, Some(&sealed), None),
            KeyState::Incomplete {
                missing: "/home/deploy/.ssh/id_hardware.pub".to_string()
            }
        );
        assert_eq!(
            state(false, None, None),
            KeyState::Missing { obstacle: None }
        );
    }

    #[test]
    fn anything_else_in_the_way_is_left_alone() {
        let (sealed, public) = files(7);
        // ssh would read a plain file before it asks the agent
        assert!(reason(state(true, Some(&sealed), Some(&public))).contains("instead of the key"));
        assert!(reason(state(false, None, Some(&public))).contains("exists without"));
        assert!(
            reason(state(
                false,
                Some("-----BEGIN OPENSSH PRIVATE KEY-----\n"),
                Some(&public)
            ))
            .contains("not a TPM key")
        );
        // a key without its private half could never log in
        let half = FakeTpm::new(7).public();
        let whole = file(NO_PASSWORD, OWNER, &half, b"sealed");
        for damaged in [
            pem(&file(NO_PASSWORD, OWNER, &half, b"")),
            pem(&whole[..whole.len() - 1]),
            pem(&half),
            sealed.replace(TPM_FOOTER, ""),
        ] {
            assert!(reason(state(false, Some(&damaged), Some(&public))).contains("damaged"));
        }
        // another key's public half: other machines would authorize that one
        let (_, other) = files(8);
        for wrong in [other.as_str(), "junk"] {
            assert!(
                reason(state(false, Some(&sealed), Some(wrong))).contains("not the public half")
            );
        }
    }

    #[test]
    fn a_key_file_keeps_the_layout_other_programs_read() {
        let (sealed, _) = files(7);
        let description = der(FIELD_DESCRIPTION, &der(DER_TEXT, b"deploy@host"));
        let expected = file(
            &[NO_PASSWORD, &description].concat(),
            OWNER,
            &FakeTpm::new(7).public(),
            b"sealed",
        );
        let lines = sealed.lines().collect::<Vec<_>>();
        let [TPM_HEADER, body @ .., TPM_FOOTER] = lines.as_slice() else {
            panic!("{sealed}");
        };
        assert!(body.iter().all(|line| line.len() <= 64));
        assert_eq!(
            base64::prelude::BASE64_STANDARD
                .decode(body.concat())
                .unwrap(),
            expected
        );
    }

    #[test]
    fn keys_of_other_programs_are_read() {
        let public = FakeTpm::new(7).public();
        let read = |fields: &[u8], parent: &[u8], public: &[u8]| {
            SealedKey::from_pem(&pem(&file(fields, parent, public, &[7; 300]))).unwrap()
        };
        let key = read(NO_PASSWORD, b"\x00\x81\x00\x00\x01", &public);
        assert_eq!((key.parent, key.unusable), (0x8100_0001, None));
        assert_eq!(key.halves.private, [7; 300]);

        assert_eq!(read(b"", OWNER, &public).unusable, Some("it has a PIN"));
        let policy = [NO_PASSWORD, b"\xa1\x00"].concat();
        assert!(
            read(&policy, OWNER, &public)
                .unusable
                .unwrap()
                .contains("policy")
        );

        // bound to Schnorr signatures, which ssh cannot use
        let schnorr = [&public[..12], b"\x00\x1c\x00\x0b", &public[14..]].concat();
        let schnorr = read(NO_PASSWORD, OWNER, &schnorr);
        assert!(schnorr.unusable.unwrap().contains("other than ECDSA"));

        // An RSA key, which only another agent serves, still has a .pub file
        let half = |modulus: u8| {
            let mut half = b"\x00\x01\x00\x0b\x00\x04\x00\x72\x00\x00".to_vec();
            half.extend(b"\x00\x10\x00\x10\x08\x00\x00\x00\x00\x00\x01\x00");
            half.extend([modulus; 256]);
            half
        };
        let rsa = read(NO_PASSWORD, OWNER, &half(0x99));
        assert_eq!(rsa.unusable, Some("it is not a P-256 key"));
        let mut blob = vec![];
        agent::put(&mut blob, b"ssh-rsa");
        agent::put(&mut blob, &[1, 0, 1]);
        agent::put(&mut blob, &[vec![0], vec![0x99; 256]].concat());
        let key = rsa.public_key().unwrap();
        assert_eq!(key.kind, "ssh-rsa");
        assert_eq!(key.blob, base64::prelude::BASE64_STANDARD.encode(blob));
        assert!(rsa.has_public_half(&key));
        assert!(!read(NO_PASSWORD, OWNER, &half(0x98)).has_public_half(&key));
    }

    #[test]
    fn long_der_lengths_survive() {
        for length in [0, 1, 0x7f, 0x80, 0xff, 0x100, 70_000] {
            let content = vec![1; length];
            let element = der(DER_BYTES, &content);
            assert_eq!(
                der_element(&element),
                Some((DER_BYTES, content.as_slice(), [].as_slice()))
            );
        }
    }
}
