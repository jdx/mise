//! The few TPM 2.0 commands an SSH key needs, sent to the kernel's device.
//!
//! The formats are those of the TPM 2.0 Library Specification, part 3 for the
//! commands and part 2 for the structures. Every number is big-endian, and a
//! `TPM2B` is bytes with a two-byte length in front.
//!
//! A key is never stored in the TPM. Its private half leaves the TPM
//! encrypted to a parent key, which the TPM derives from its own seed
//! whenever it is asked with the same template. So each use derives the
//! parent, loads the key under it, and signs. The kernel's resource manager
//! drops both when the device is closed.

use std::io::{Read, Write};

use eyre::{Result, WrapErr, bail, ensure, eyre};

/// The TPM behind the kernel's resource manager, which several programs can
/// use at once.
pub(super) const DEVICE: &str = "/dev/tpmrm0";

const TAG_SESSIONS: u16 = 0x8002;
const TAG_HASH_CHECK: u16 = 0x8024;

const COMMAND_CREATE_PRIMARY: u32 = 0x131;
const COMMAND_CREATE: u32 = 0x153;
const COMMAND_LOAD: u32 = 0x157;
const COMMAND_SIGN: u32 = 0x15d;

/// The hierarchy whose keys belong to the machine's owner.
pub(super) const HANDLE_OWNER: u32 = 0x4000_0001;
const HANDLE_NULL: u32 = 0x4000_0007;
/// A session that is a password, here the empty one.
const HANDLE_PASSWORD: u32 = 0x4000_0009;

const ALG_RSA: u16 = 0x01;
const ALG_AES: u16 = 0x06;
const ALG_SHA256: u16 = 0x0b;
const ALG_NULL: u16 = 0x10;
const ALG_ECDSA: u16 = 0x18;
const ALG_ECC: u16 = 0x23;
const ALG_CFB: u16 = 0x43;
const CURVE_P256: u16 = 0x03;
const CURVE_P384: u16 = 0x04;
const CURVE_P521: u16 = 0x05;

/// Made in this TPM, usable only in it, and with the empty password. Without
/// a password there is nothing to guess, so `noDA` keeps wrong guesses at
/// other keys from locking this one.
const ATTRIBUTES: u32 = FIXED_TPM | FIXED_PARENT | SENSITIVE_DATA_ORIGIN | USER_WITH_AUTH | NO_DA;
const FIXED_TPM: u32 = 1 << 1;
const FIXED_PARENT: u32 = 1 << 4;
const SENSITIVE_DATA_ORIGIN: u32 = 1 << 5;
const USER_WITH_AUTH: u32 = 1 << 6;
const NO_DA: u32 = 1 << 10;
const RESTRICTED: u32 = 1 << 16;
const DECRYPT: u32 = 1 << 17;
const SIGN: u32 = 1 << 18;

/// The largest message the kernel passes on.
const BUFFER: usize = 4096;

/// Something that answers TPM commands.
pub(super) trait Tpm {
    fn transmit(&mut self, command: &[u8]) -> Result<Vec<u8>>;
}

impl Tpm for std::fs::File {
    fn transmit(&mut self, command: &[u8]) -> Result<Vec<u8>> {
        // the kernel takes a command in one write and gives its answer to
        // one read
        let written = self.write(command).wrap_err("failed to ask the TPM")?;
        ensure!(written == command.len(), "the TPM took part of a command");
        let mut response = vec![0; BUFFER];
        let length = self
            .read(&mut response)
            .wrap_err("failed to read from the TPM")?;
        response.truncate(length);
        Ok(response)
    }
}

pub(super) fn open() -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(DEVICE)
}

/// The two halves of a key as the TPM exchanges them, each without the length
/// in front.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Halves {
    pub(super) public: Vec<u8>,
    /// Encrypted to the parent.
    pub(super) private: Vec<u8>,
}

/// Make a new P-256 key for signing. It exists only in what this returns.
pub(super) fn create(tpm: &mut dyn Tpm) -> Result<Halves> {
    let parent = parent(tpm, HANDLE_OWNER)?;
    let template = Message::default()
        .u16(ALG_ECC)
        .u16(ALG_SHA256)
        .u32(ATTRIBUTES | SIGN)
        .sized(&[]) // no policy
        .u16(ALG_NULL) // not a parent itself
        .u16(ALG_NULL) // the scheme is chosen for each signature
        .u16(CURVE_P256)
        .u16(ALG_NULL)
        .sized(&[])
        .sized(&[]);
    let response = execute(
        tpm,
        COMMAND_CREATE,
        parent,
        creation_parameters(&template.0),
    )
    .wrap_err("the TPM did not create a key")?;
    let mut response = Reader(&response);
    response.u32()?; // the length of the parameters
    let private = response.sized()?.to_vec();
    let public = response.sized()?.to_vec();
    Ok(Halves { public, private })
}

/// Sign a SHA-256 digest with ECDSA. Returns r and s.
pub(super) fn sign(
    tpm: &mut dyn Tpm,
    parent_handle: u32,
    key: &Halves,
    digest: &[u8; 32],
) -> Result<([u8; 32], [u8; 32])> {
    let parent = parent(tpm, parent_handle)?;
    let response = execute(
        tpm,
        COMMAND_LOAD,
        parent,
        Message::default().sized(&key.private).sized(&key.public),
    )
    .wrap_err("the TPM did not load the key")?;
    let handle = Reader(&response).u32()?;
    let parameters = Message::default()
        .sized(digest)
        .u16(ALG_ECDSA)
        .u16(ALG_SHA256)
        // no proof that the TPM made the digest, which only a restricted key
        // asks for
        .u16(TAG_HASH_CHECK)
        .u32(HANDLE_NULL)
        .sized(&[]);
    let response =
        execute(tpm, COMMAND_SIGN, handle, parameters).wrap_err("the TPM did not sign")?;
    let mut response = Reader(&response);
    response.u32()?; // the length of the parameters
    ensure!(
        (response.u16()?, response.u16()?) == (ALG_ECDSA, ALG_SHA256),
        "the TPM made another kind of signature"
    );
    Ok((number(response.sized()?)?, number(response.sized()?)?))
}

/// What a public half says about its key.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum PublicKey {
    /// A point on the NIST curve of this many bits, padded to its size.
    Ecdsa {
        bits: u16,
        x: Vec<u8>,
        y: Vec<u8>,
        /// The key is bound to something other than ECDSA with SHA-256.
        other_scheme: bool,
    },
    Rsa {
        exponent: u32,
        modulus: Vec<u8>,
    },
}

/// Read a public half, or `None` when it is no key for signing that ssh knows.
pub(super) fn public_key(public: &[u8]) -> Option<PublicKey> {
    let mut reader = Reader(public);
    let mut parse = || -> Result<_> {
        let kind = reader.u16()?;
        reader.u16()?; // the hash that names the key
        reader.u32()?; // attributes
        reader.sized()?; // policy
        ensure!(reader.u16()? == ALG_NULL, "a parent key");
        // a key may be bound to one scheme and hash
        let scheme = match reader.u16()? {
            ALG_NULL => None,
            scheme => Some((scheme, reader.u16()?)),
        };
        let key = match kind {
            ALG_ECC => {
                let (bits, size) = match reader.u16()? {
                    CURVE_P256 => (256, 32),
                    CURVE_P384 => (384, 48),
                    CURVE_P521 => (521, 66),
                    curve => bail!("the curve {curve:#x}"),
                };
                ensure!(reader.u16()? == ALG_NULL, "a key derivation scheme");
                PublicKey::Ecdsa {
                    bits,
                    x: pad(reader.sized()?, size)?,
                    y: pad(reader.sized()?, size)?,
                    other_scheme: scheme.is_some_and(|scheme| scheme != (ALG_ECDSA, ALG_SHA256)),
                }
            }
            ALG_RSA => {
                reader.u16()?; // bits
                let exponent = match reader.u32()? {
                    0 => 65537,
                    exponent => exponent,
                };
                PublicKey::Rsa {
                    exponent,
                    modulus: reader.sized()?.to_vec(),
                }
            }
            kind => bail!("a key of type {kind:#x}"),
        };
        ensure!(reader.0.is_empty(), "trailing data");
        Ok(key)
    };
    parse().ok()
}

/// A handle to the key that others are encrypted to.
///
/// `handle` is either a key that stays in the TPM or, as in every key mise
/// and `ssh-tpm-keygen` make, a hierarchy to derive the parent in. Another
/// template would derive another parent, so this one must never change: it is
/// the one `ssh-tpm-keygen` uses, and every existing key depends on it.
fn parent(tpm: &mut dyn Tpm, handle: u32) -> Result<u32> {
    if handle >> 24 == 0x81 {
        return Ok(handle);
    }
    let template = Message::default()
        .u16(ALG_ECC)
        .u16(ALG_SHA256)
        .u32(ATTRIBUTES | RESTRICTED | DECRYPT)
        .sized(&[])
        .u16(ALG_AES)
        .u16(128)
        .u16(ALG_CFB)
        .u16(ALG_NULL)
        .u16(CURVE_P256)
        .u16(ALG_NULL)
        .sized(&[])
        .sized(&[]);
    let response = execute(
        tpm,
        COMMAND_CREATE_PRIMARY,
        handle,
        creation_parameters(&template.0),
    )
    .wrap_err("the TPM did not derive the parent of its SSH keys")?;
    Reader(&response).u32()
}

/// What both ways to create a key take after the handle: an empty password,
/// no data, the template, and nothing to record.
fn creation_parameters(template: &[u8]) -> Message {
    Message::default()
        .sized(&[0, 0, 0, 0])
        .sized(template)
        .sized(&[])
        .u32(0)
}

/// Run a command on `handle`, authorized with the empty password, and return
/// what follows the header of the answer.
fn execute(tpm: &mut dyn Tpm, command: u32, handle: u32, parameters: Message) -> Result<Vec<u8>> {
    let session = Message::default()
        .u32(HANDLE_PASSWORD)
        .sized(&[]) // nonce
        .u8(0) // session attributes
        .sized(&[]); // password
    let body = Message::default()
        .u32(handle)
        .u32(session.0.len().try_into()?)
        .bytes(&session.0)
        .bytes(&parameters.0);
    let message = Message::default()
        .u16(TAG_SESSIONS)
        .u32((body.0.len() + 10).try_into()?)
        .u32(command)
        .bytes(&body.0);
    let response = tpm.transmit(&message.0)?;
    let mut reader = Reader(&response);
    let tag = reader.u16()?;
    let length = reader.u32()?;
    let code = reader.u32()?;
    if code != 0 {
        bail!("{}", describe(code));
    }
    ensure!(
        tag == TAG_SESSIONS && usize::try_from(length)? == response.len(),
        "the TPM gave an answer of the wrong length"
    );
    Ok(reader.0.to_vec())
}

/// What a response code means for an SSH key.
fn describe(code: u32) -> String {
    // Codes with bit 7 are about a handle, session or parameter, and say
    // which one in the bits left out here.
    let error = if code & 0x80 != 0 { code & 0xbf } else { code };
    let meaning = match error {
        0x9f => "the key was made by another TPM, or this TPM was cleared since",
        0x8e | 0xa2 => "a password is set where mise uses none, on the key or on the TPM's owner",
        0x85 => "the owner hierarchy is turned off in the firmware settings",
        0x921 => "it is locked after too many wrong passwords; try again later",
        0x100 => "the firmware has not started it",
        _ => return format!("TPM error {code:#x}"),
    };
    format!("{meaning} (TPM error {code:#x})")
}

/// A number of the TPM's in `size` bytes. A TPM may leave out zeros at its
/// start.
fn pad(bytes: &[u8], size: usize) -> Result<Vec<u8>> {
    let zeros = size
        .checked_sub(bytes.len())
        .ok_or_else(|| eyre!("the TPM gave a number that is too long"))?;
    Ok([&vec![0; zeros], bytes].concat())
}

/// Half of a P-256 signature.
fn number(bytes: &[u8]) -> Result<[u8; 32]> {
    Ok(pad(bytes, 32)?.as_slice().try_into()?)
}

#[derive(Default)]
struct Message(Vec<u8>);

impl Message {
    fn bytes(mut self, bytes: &[u8]) -> Self {
        self.0.extend_from_slice(bytes);
        self
    }

    fn u8(self, value: u8) -> Self {
        self.bytes(&[value])
    }

    fn u16(self, value: u16) -> Self {
        self.bytes(&value.to_be_bytes())
    }

    fn u32(self, value: u32) -> Self {
        self.bytes(&value.to_be_bytes())
    }

    /// A `TPM2B`. Everything sent here is far below the limit of its length:
    /// a key file is checked when it is read.
    fn sized(self, bytes: &[u8]) -> Self {
        let length = u16::try_from(bytes.len()).expect("a TPM structure fits in 64 KiB");
        self.u16(length).bytes(bytes)
    }
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn bytes(&mut self, length: usize) -> Result<&'a [u8]> {
        let (bytes, rest) = self
            .0
            .split_at_checked(length)
            .ok_or_else(|| eyre!("the TPM's answer ends too early"))?;
        self.0 = rest;
        Ok(bytes)
    }

    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_be_bytes(self.bytes(2)?.try_into()?))
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(self.bytes(4)?.try_into()?))
    }

    fn sized(&mut self) -> Result<&'a [u8]> {
        let length = self.u16()?;
        self.bytes(length.into())
    }
}

#[cfg(test)]
pub(super) mod tests {
    use p256::ecdsa::signature::hazmat::{PrehashSigner, PrehashVerifier};
    use p256::ecdsa::{Signature, SigningKey, VerifyingKey};

    use super::*;

    /// What an error is answered with.
    const TAG_NO_SESSIONS: u16 = 0x8001;
    const PARENT: u32 = 0x8000_0000;
    const KEY: u32 = 0x8000_0001;
    /// What the fake TPM returns as the encrypted half.
    const SEALED: &[u8] = b"sealed";

    /// Enough of a TPM to answer the commands above. It holds one key, and
    /// checks what it is sent against bytes that a real TPM accepted.
    pub(in super::super) struct FakeTpm {
        key: SigningKey,
        /// Every command is answered with this error.
        pub(in super::super) error: Option<u32>,
    }

    impl FakeTpm {
        pub(in super::super) fn new(seed: u8) -> Self {
            Self {
                key: SigningKey::from_slice(&[seed; 32]).unwrap(),
                error: None,
            }
        }

        pub(in super::super) fn public(&self) -> Vec<u8> {
            let point = self.key.verifying_key().to_sec1_point(false);
            [
                hex::decode("0023000b0004047200000010001000030010").unwrap(),
                Message::default()
                    .sized(point.x().unwrap())
                    .sized(point.y().unwrap())
                    .0,
            ]
            .concat()
        }
    }

    impl Tpm for FakeTpm {
        fn transmit(&mut self, command: &[u8]) -> Result<Vec<u8>> {
            let mut reader = Reader(command);
            assert_eq!(reader.u16()?, TAG_SESSIONS);
            assert_eq!(usize::try_from(reader.u32()?)?, command.len());
            let code = reader.u32()?;
            let handle = reader.u32()?;
            // the empty password
            assert_eq!(
                reader.bytes(13)?,
                hex::decode("00000009400000090000000000")?.as_slice()
            );
            let (handles, parameters) = match (code, handle) {
                _ if self.error.is_some() => (vec![], vec![]),
                (COMMAND_CREATE_PRIMARY, HANDLE_OWNER) => {
                    assert_eq!(
                        hex::encode(reader.0),
                        "000400000000001a0023000b00030472000000060080004300100003001000000000000000000000"
                    );
                    (PARENT.to_be_bytes().to_vec(), vec![])
                }
                (COMMAND_CREATE, PARENT) => {
                    assert_eq!(
                        hex::encode(reader.0),
                        "00040000000000160023000b000404720000001000100003001000000000000000000000"
                    );
                    let halves = Message::default().sized(SEALED).sized(&self.public());
                    (vec![], halves.0)
                }
                (COMMAND_LOAD, PARENT) => {
                    if reader.sized()? != SEALED || reader.sized()? != self.public() {
                        return Ok(Message::default().u16(TAG_NO_SESSIONS).u32(10).u32(0x1df).0);
                    }
                    (KEY.to_be_bytes().to_vec(), vec![])
                }
                (COMMAND_SIGN, KEY) => {
                    let signature: Signature = self.key.sign_prehash(reader.sized()?)?;
                    assert_eq!(hex::encode(reader.0), "0018000b8024400000070000");
                    let (r, s) = signature.split_bytes();
                    let parameters = Message::default()
                        .u16(ALG_ECDSA)
                        .u16(ALG_SHA256)
                        .sized(&r)
                        .sized(&s);
                    (vec![], parameters.0)
                }
                other => panic!("unexpected command {other:x?}"),
            };
            if let Some(error) = self.error {
                return Ok(Message::default().u16(TAG_NO_SESSIONS).u32(10).u32(error).0);
            }
            let body = Message::default()
                .bytes(&handles)
                .u32(parameters.len().try_into()?)
                .bytes(&parameters)
                .bytes(&[0, 0, 1, 0, 0]);
            Ok(Message::default()
                .u16(TAG_SESSIONS)
                .u32((body.0.len() + 10).try_into()?)
                .u32(0)
                .bytes(&body.0)
                .0)
        }
    }

    pub(in super::super) fn verifies(
        public: &[u8],
        digest: &[u8],
        (r, s): ([u8; 32], [u8; 32]),
    ) -> bool {
        let Some(PublicKey::Ecdsa {
            bits: 256, x, y, ..
        }) = public_key(public)
        else {
            panic!("not a P-256 key");
        };
        let point = [[4].as_slice(), &x, &y].concat();
        VerifyingKey::from_sec1_bytes(&point)
            .unwrap()
            .verify_prehash(digest, &Signature::from_scalars(r, s).unwrap())
            .is_ok()
    }

    #[test]
    fn a_created_key_signs() {
        let mut tpm = FakeTpm::new(7);
        let key = create(&mut tpm).unwrap();
        assert_eq!(key.private, SEALED);
        let digest = [3; 32];
        let signature = sign(&mut tpm, HANDLE_OWNER, &key, &digest).unwrap();
        assert!(verifies(&key.public, &digest, signature));
    }

    #[test]
    fn numbers_get_back_the_zeros_a_tpm_leaves_out() {
        assert_eq!(number(&[1; 32]).unwrap(), [1; 32]);
        assert_eq!(number(&[1; 31]).unwrap()[..2], [0, 1]);
        assert!(number(&[1; 33]).is_err());
    }

    #[test]
    fn errors_say_what_to_do() {
        let key = create(&mut FakeTpm::new(7)).unwrap();
        // the same file on another machine
        let error = sign(&mut FakeTpm::new(8), HANDLE_OWNER, &key, &[0; 32]).unwrap_err();
        assert!(format!("{error:#}").contains("made by another TPM"));
        for (code, text) in [
            (0x9a2, "a password is set"),
            (0x185, "turned off"),
            (0x921, "too many wrong passwords"),
            (0x902, "TPM error 0x902"),
        ] {
            let mut tpm = FakeTpm::new(7);
            tpm.error = Some(code);
            let error = format!("{:#}", create(&mut tpm).unwrap_err());
            assert!(error.contains(text), "{error}");
        }
    }

    #[test]
    fn answers_that_make_no_sense_are_errors() {
        struct Answer(Vec<u8>);
        impl Tpm for Answer {
            fn transmit(&mut self, _command: &[u8]) -> Result<Vec<u8>> {
                Ok(self.0.clone())
            }
        }
        for answer in ["", "8002", "80020000000a00000000", "80020000000b00000000"] {
            let mut tpm = Answer(hex::decode(answer).unwrap());
            assert!(create(&mut tpm).is_err(), "{answer:?}");
        }
    }

    #[test]
    fn public_halves_are_read() {
        let public = FakeTpm::new(7).public();
        assert!(public_key(&public).is_some());
        assert!(public_key(&public[..public.len() - 1]).is_none());
        assert!(public_key(&[public.as_slice(), b"\0"].concat()).is_none());
        // a curve that ssh does not know, and a key type of its own
        for (at, value) in [(15, 0x10), (1, 0x08)] {
            let mut other = public.clone();
            other[at] = value;
            assert!(public_key(&other).is_none());
        }

        // P-384, bound to ECDSA with SHA-384, without a zero at the start of x
        let p384 = Message::default()
            .bytes(&hex::decode("0023000b00040072000000100018000c00040010").unwrap())
            .sized(&[1; 47])
            .sized(&[2; 48]);
        assert_eq!(
            public_key(&p384.0),
            Some(PublicKey::Ecdsa {
                bits: 384,
                x: [vec![0], vec![1; 47]].concat(),
                y: vec![2; 48],
                other_scheme: true,
            })
        );

        // P-256 bound to a scheme: ECDSA, and Schnorr, which ssh cannot use
        for (scheme, other) in [("0018000b", false), ("001c000b", true)] {
            let bound = [&public[..12], &hex::decode(scheme).unwrap(), &public[14..]].concat();
            let Some(PublicKey::Ecdsa { other_scheme, .. }) = public_key(&bound) else {
                panic!("{scheme}");
            };
            assert_eq!(other_scheme, other, "{scheme}");
        }

        // RSA with the usual exponent, which is written as 0
        let rsa = Message::default()
            .bytes(&hex::decode("0001000b00040072000000100010080000000000").unwrap())
            .sized(&[9; 256]);
        assert_eq!(
            public_key(&rsa.0),
            Some(PublicKey::Rsa {
                exponent: 65537,
                modulus: vec![9; 256],
            })
        );
    }
}
