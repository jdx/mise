//! `mise bootstrap ssh agent`: an SSH agent for the keys that the TPM sealed.
//!
//! ssh can use a key it cannot read only through an agent, so this lists the
//! `.tpm` keys in `~/.ssh` and passes what ssh wants signed to the TPM. It
//! holds no secret and keeps no state: every request reads the files again,
//! so a new key needs no restart. Adding, removing and locking keys is
//! refused, as is every other request.
//!
//! The messages are those of the SSH agent protocol, draft-ietf-sshm-ssh-agent.

use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{Arc, Mutex, PoisonError};

use nix::errno::Errno;
use nix::fcntl::{Flock, FlockArg};
use nix::sys::socket;
use sha2::{Digest, Sha256};

use super::*;

const FAILURE: u8 = 5;
const REQUEST_IDENTITIES: u8 = 11;
const IDENTITIES_ANSWER: u8 = 12;
const SIGN_REQUEST: u8 = 13;
const SIGN_RESPONSE: u8 = 14;

/// OpenSSH's own limit for a message to or from an agent.
const LARGEST_MESSAGE: usize = 256 * 1024;

/// How many connections may be open at once. ssh needs one while it logs in.
const CONNECTIONS: usize = 128;

/// One signature at a time: a TPM does nothing in parallel, and many have
/// room for only three keys.
static TPM: Mutex<()> = Mutex::new(());

/// The socket when none is named, in `~/.ssh`.
const SOCKET: &str = "tpm-agent.sock";

/// A key in `~/.ssh` that this agent can sign with.
struct Identity {
    blob: Vec<u8>,
    key: SealedKey,
    comment: String,
}

/// Serve the keys in `directory`, an account's `~/.ssh`, until stopped.
pub(in super::super) fn serve(
    directory: &Path,
    socket: Option<PathBuf>,
    dry_run: bool,
) -> Result<()> {
    let default = socket.is_none();
    let socket = socket.unwrap_or_else(|| directory.join(SOCKET));
    if dry_run {
        miseprintln!(
            "would serve the TPM keys in {} on {}",
            directory.display(),
            socket.display()
        );
        return Ok(());
    }
    let user = nix::unistd::User::from_uid(nix::unistd::geteuid())?
        .map_or_else(|| "this user".to_string(), |user| user.name);
    if let Some(obstacle) = device_obstacle(&user) {
        bail!(obstacle);
    }
    if default {
        make_directory(directory)?;
    }
    let (listener, _lock) = listen(&socket)?;
    info!("ssh agent: listening on {}", socket.display());
    let identities = identities(directory, |path, reason| {
        warn!("ssh agent: not serving {}: {reason}", path.display());
    })?;
    if identities.is_empty() {
        info!(
            "ssh agent: no keys in {} yet; one that is added later needs no restart",
            directory.display()
        );
    }
    for identity in &identities {
        info!("ssh agent: serving {}", identity.comment);
    }
    let directory = directory.to_path_buf();
    accept(&listener, CONNECTIONS, move |request| {
        answer(&directory, request)
    });
    Ok(())
}

/// Answer each connection on a thread of its own, up to `limit` at a time.
///
/// There is no time limit: a program may keep its connection open for as long
/// as it runs. More than the limit are hung up on, and nothing that goes wrong
/// with one connection stops the others.
fn accept(
    listener: &UnixListener,
    limit: usize,
    answer: impl Fn(&[u8]) -> Vec<u8> + Clone + Send + 'static,
) {
    // each open connection holds a clone
    let open = Arc::new(());
    for stream in listener.incoming() {
        let stream = match stream {
            Ok(stream) => stream,
            Err(error) => {
                // out of file descriptors, for one, which passes
                warn!("ssh agent: failed to accept a connection: {error}");
                std::thread::sleep(std::time::Duration::from_millis(100));
                continue;
            }
        };
        if Arc::strong_count(&open) > limit {
            warn!("ssh agent: refused a connection, since {limit} are open");
            continue;
        }
        let (slot, answer) = (Arc::clone(&open), answer.clone());
        let thread = std::thread::Builder::new()
            .name("ssh-agent".to_string())
            .spawn(move || {
                let _slot = slot;
                if let Err(error) = converse(stream, answer) {
                    debug!("ssh agent: a connection ended: {error:#}");
                }
            });
        if let Err(error) = thread {
            warn!("ssh agent: refused a connection: {error}");
        }
    }
}

/// Make `~/.ssh` as ssh wants it, if it is missing: the agent may start before
/// there is any key.
fn make_directory(directory: &Path) -> Result<()> {
    match std::fs::DirBuilder::new().mode(0o700).create(directory) {
        Err(error) if error.kind() != ErrorKind::AlreadyExists => {
            Err(error).wrap_err_with(|| format!("failed to create {}", directory.display()))
        }
        _ => Ok(()),
    }
}

/// Bind `socket` for this user only, in place of one that nobody answers.
///
/// An agent holds the lock on a file next to its socket for as long as it runs,
/// so that of two that start together one gives up. The file stays, since
/// removing it would let a third agent lock another one.
fn listen(socket: &Path) -> Result<(UnixListener, Option<Flock<std::fs::File>>)> {
    let taken = || {
        jdx_err::err!(
            "another agent already listens on {}; stop it or set --socket",
            socket.display()
        )
    };
    let lock_path = with_suffix(socket, ".lock");
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&lock_path)
        .wrap_err_with(|| format!("failed to open {}", lock_path.display()))?;
    let lock = match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
        Ok(lock) => Some(lock),
        Err((_, Errno::EWOULDBLOCK)) => return Err(taken()),
        // Some network file systems cannot lock. Without it, only two agents
        // that start at the same moment can get in each other's way: one that
        // already listens is found below.
        Err((_, error)) => {
            warn!(
                "ssh agent: cannot lock {}: {error}; start only one agent for this socket",
                lock_path.display()
            );
            None
        }
    };
    match socket.symlink_metadata() {
        Ok(metadata) if !metadata.file_type().is_socket() => bail!(
            "{} exists and is not a socket; move it away or set --socket",
            socket.display()
        ),
        // another program's agent does not know about the lock
        Ok(_) => match UnixStream::connect(socket) {
            Ok(_) => return Err(taken()),
            Err(error) if error.kind() == ErrorKind::ConnectionRefused => {
                std::fs::remove_file(socket)
                    .wrap_err_with(|| format!("failed to replace {}", socket.display()))?;
            }
            Err(error) => {
                return Err(error)
                    .wrap_err_with(|| format!("failed to look at {}", socket.display()));
            }
        },
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).wrap_err_with(|| format!("failed to look at {}", socket.display()));
        }
    }
    let listener =
        bind(socket).wrap_err_with(|| format!("failed to listen on {}", socket.display()))?;
    Ok((listener, lock))
}

/// Bind a socket that only this user can connect to.
///
/// Nobody can connect before `listen`, so the permissions are set by then. A
/// umask would do that too, but it is the whole process's, and other threads
/// may be creating files.
fn bind(path: &Path) -> Result<UnixListener> {
    let socket = socket::socket(
        socket::AddressFamily::Unix,
        socket::SockType::Stream,
        socket::SockFlag::SOCK_CLOEXEC,
        None,
    )?;
    socket::bind(socket.as_raw_fd(), &socket::UnixAddr::new(path)?)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    socket::listen(&socket, socket::Backlog::MAXCONN)?;
    Ok(socket.into())
}

/// Answer requests until the other side hangs up.
fn converse(mut stream: UnixStream, answer: impl Fn(&[u8]) -> Vec<u8>) -> Result<()> {
    loop {
        let mut length = [0; 4];
        match stream.read_exact(&mut length) {
            Err(error) if error.kind() == ErrorKind::UnexpectedEof => return Ok(()),
            result => result?,
        }
        let length = usize::try_from(u32::from_be_bytes(length))?;
        if length > LARGEST_MESSAGE {
            bail!("a request of {length} bytes");
        }
        let mut request = vec![0; length];
        stream.read_exact(&mut request)?;
        let mut response = vec![];
        put(&mut response, &answer(&request));
        stream.write_all(&response)?;
    }
}

fn answer(directory: &Path, request: &[u8]) -> Vec<u8> {
    let sign = |identity: &Identity, digest: &[u8; 32]| {
        let _turn = TPM.lock().unwrap_or_else(PoisonError::into_inner);
        device::sign(
            &mut device::open().wrap_err_with(|| format!("failed to open {DEVICE}"))?,
            identity.key.parent,
            &identity.key.halves,
            digest,
        )
    };
    let identities = || identities(directory, |_, _| {});
    respond(request, identities, sign).unwrap_or_else(|error| {
        warn!("ssh agent: {error:#}");
        vec![FAILURE]
    })
}

/// The answer to one request, with `sign` making the signature.
fn respond(
    request: &[u8],
    identities: impl Fn() -> Result<Vec<Identity>>,
    sign: impl Fn(&Identity, &[u8; 32]) -> Result<([u8; 32], [u8; 32])>,
) -> Result<Vec<u8>> {
    match request.split_first() {
        Some((&REQUEST_IDENTITIES, _)) => {
            let identities = identities()?;
            let mut response = vec![IDENTITIES_ANSWER];
            response.extend(u32::try_from(identities.len())?.to_be_bytes());
            for identity in identities {
                put(&mut response, &identity.blob);
                put(&mut response, identity.comment.as_bytes());
            }
            Ok(response)
        }
        Some((&SIGN_REQUEST, mut rest)) => {
            let (Some(blob), Some(data)) = (take(&mut rest), take(&mut rest)) else {
                bail!("a sign request ended too early");
            };
            // the flags that follow choose a hash for RSA keys
            let identities = identities()?;
            let Some(identity) = identities.iter().find(|identity| identity.blob == blob) else {
                // ssh asks every agent for the keys it is configured to use
                return Ok(vec![FAILURE]);
            };
            let (r, s) = sign(identity, &Sha256::digest(data).into())
                .wrap_err_with(|| format!("failed to sign with {}", identity.comment))?;
            let mut numbers = vec![];
            put_number(&mut numbers, &r);
            put_number(&mut numbers, &s);
            let mut signature = vec![];
            put(&mut signature, KEY_TYPE.as_bytes());
            put(&mut signature, &numbers);
            let mut response = vec![SIGN_RESPONSE];
            put(&mut response, &signature);
            Ok(response)
        }
        _ => Ok(vec![FAILURE]),
    }
}

/// The keys in `directory` this agent can sign with, by file name. `skipped`
/// hears about the others.
fn identities(directory: &Path, skipped: impl Fn(&Path, &str)) -> Result<Vec<Identity>> {
    let entries = match std::fs::read_dir(directory) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(vec![]),
        entries => entries.wrap_err_with(|| format!("failed to read {}", directory.display()))?,
    };
    let mut paths = entries
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| path.extension().is_some_and(|extension| extension == "tpm"))
        .collect::<Vec<_>>();
    paths.sort();
    let mut identities = vec![];
    for path in paths {
        let key = match read(&path) {
            Ok(text) => text.and_then(|text| SealedKey::from_pem(&text)),
            Err(error) => {
                skipped(&path, &format!("{error:#}"));
                continue;
            }
        };
        let Some(key) = key else {
            skipped(&path, "it is not a TPM key, or it is damaged");
            continue;
        };
        if let Some(reason) = key.unusable {
            skipped(&path, reason);
            continue;
        }
        let Some((_, blob)) = key.blob() else {
            continue;
        };
        identities.push(Identity {
            blob,
            key,
            comment: path.display().to_string(),
        });
    }
    Ok(identities)
}

/// Append bytes with their length in front.
pub(super) fn put(message: &mut Vec<u8>, bytes: &[u8]) {
    let length = u32::try_from(bytes.len()).expect("a message is far below 4 GiB");
    message.extend(length.to_be_bytes());
    message.extend(bytes);
}

/// Append a positive number: without zeros at its start, but with one where
/// its first bit would make it negative.
pub(super) fn put_number(message: &mut Vec<u8>, number: &[u8]) {
    let zeros = number.iter().take_while(|byte| **byte == 0).count();
    let mut number = number[zeros..].to_vec();
    if number.first().is_some_and(|byte| byte & 0x80 != 0) {
        number.insert(0, 0);
    }
    put(message, &number);
}

/// Take bytes with their length in front.
fn take<'a>(message: &mut &'a [u8]) -> Option<&'a [u8]> {
    let (length, rest) = message.split_first_chunk::<4>()?;
    let length = usize::try_from(u32::from_be_bytes(*length)).ok()?;
    let (bytes, rest) = rest.split_at_checked(length)?;
    *message = rest;
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::super::device::tests::{FakeTpm, verifies};
    use super::*;

    /// A `~/.ssh` with a key of `FakeTpm::new(7)`, and things to skip.
    fn directory() -> tempfile::TempDir {
        let directory = tempfile::tempdir().unwrap();
        let (pem, _) = new_key(&mut FakeTpm::new(7), "deploy@host").unwrap();
        let write = |name: &str, text: &str| {
            std::fs::write(directory.path().join(name), text).unwrap();
        };
        write("id_hardware.tpm", &pem);
        write("damaged.tpm", "junk");
        write("id_ed25519", "junk");
        directory
    }

    fn ask(directory: &Path, request: &[u8]) -> Vec<u8> {
        respond(
            request,
            || identities(directory, |_, _| {}),
            |identity, digest| {
                device::sign(
                    &mut FakeTpm::new(7),
                    identity.key.parent,
                    &identity.key.halves,
                    digest,
                )
            },
        )
        .unwrap()
    }

    #[test]
    fn a_listed_key_signs() {
        let directory = directory();
        let response = ask(directory.path(), &[REQUEST_IDENTITIES]);
        let mut rest = response
            .strip_prefix(&[IDENTITIES_ANSWER, 0, 0, 0, 1])
            .unwrap();
        let blob = take(&mut rest).unwrap();
        assert!(take(&mut rest).unwrap().ends_with(b"/id_hardware.tpm"));
        assert!(rest.is_empty());

        let mut request = vec![SIGN_REQUEST];
        put(&mut request, blob);
        put(&mut request, b"data");
        request.extend([0; 4]);
        let response = ask(directory.path(), &request);
        let mut rest = response.strip_prefix(&[SIGN_RESPONSE]).unwrap();
        let mut signature = take(&mut rest).unwrap();
        assert_eq!(take(&mut signature).unwrap(), KEY_TYPE.as_bytes());
        let mut numbers = take(&mut signature).unwrap();
        let mut number = || {
            let number = take(&mut numbers).unwrap();
            // back to 32 bytes
            let padded = [&[0; 32], number].concat();
            <[u8; 32]>::try_from(&padded[padded.len() - 32..]).unwrap()
        };
        let signature = (number(), number());
        assert!(verifies(
            &FakeTpm::new(7).public(),
            &Sha256::digest(b"data"),
            signature
        ));
    }

    #[test]
    fn a_key_bound_to_another_scheme_is_neither_listed_nor_used() {
        let directory = directory();
        let listed = ask(directory.path(), &[REQUEST_IDENTITIES]);
        let mut request = vec![SIGN_REQUEST];
        // a second key: ECDSA with SHA-256 is as good as none, Schnorr is not
        for (scheme, usable) in [(b"\x00\x18\x00\x0b", true), (b"\x00\x1c\x00\x0b", false)] {
            let public = FakeTpm::new(8).public();
            let halves = device::Halves {
                public: [&public[..12], scheme, &public[14..]].concat(),
                private: b"sealed".to_vec(),
            };
            let path = directory.path().join("id_bound.tpm");
            let pem = SealedKey::to_pem(&halves, "deploy@host").unwrap();
            std::fs::write(&path, &pem).unwrap();
            if usable {
                let (_, blob) = SealedKey::from_pem(&pem).unwrap().blob().unwrap();
                put(&mut request, &blob);
                put(&mut request, b"data");
                request.extend([0; 4]);
            }

            let response = ask(directory.path(), &[REQUEST_IDENTITIES]);
            assert_eq!(
                response[..5],
                [IDENTITIES_ANSWER, 0, 0, 0, 1 + u8::from(usable)]
            );
            assert_eq!(response == listed, !usable);
            let signs = || {
                let sign = |_: &Identity, _: &_| Ok(([1; 32], [1; 32]));
                respond(&request, || identities(directory.path(), |_, _| {}), sign).unwrap()
            };
            assert_eq!(signs() == [FAILURE], !usable);

            let reasons = std::cell::RefCell::new(vec![]);
            identities(directory.path(), |skipped, reason| {
                if skipped == path {
                    reasons.borrow_mut().push(reason.to_string());
                }
            })
            .unwrap();
            let reasons = reasons.into_inner().concat();
            assert_eq!(reasons.contains("other than ECDSA"), !usable, "{reasons}");
        }
    }

    #[test]
    fn everything_else_is_refused() {
        let directory = directory();
        let mut unknown = vec![SIGN_REQUEST];
        put(&mut unknown, b"another key");
        put(&mut unknown, b"data");
        // no message, add a key, remove all, lock, an extension
        for request in [&[][..], &[17], &[19], &[22], &[27], &unknown] {
            assert_eq!(ask(directory.path(), request), [FAILURE]);
        }
        let cut = &unknown[..unknown.len() - 1];
        assert!(respond(cut, || Ok(vec![]), |_, _| unreachable!()).is_err());
        // no ~/.ssh yet
        let missing = directory.path().join("missing");
        assert_eq!(
            ask(&missing, &[REQUEST_IDENTITIES]),
            [IDENTITIES_ANSWER, 0, 0, 0, 0]
        );
    }

    #[test]
    fn numbers_are_positive_and_short() {
        for (number, expected) in [
            (&[0, 0, 1][..], &[0, 0, 0, 1, 1][..]),
            (&[0x80, 1], &[0, 0, 0, 3, 0, 0x80, 1]),
            (&[0, 0], &[0, 0, 0, 0]),
        ] {
            let mut message = vec![];
            put_number(&mut message, number);
            assert_eq!(message, expected);
        }
    }

    #[test]
    fn the_socket_is_private_and_replaces_only_a_dead_one() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("agent.sock");
        let agent = listen(&socket).unwrap();
        let mode = socket.metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let refused = || {
            let error = listen(&socket).unwrap_err().to_string();
            assert!(error.contains("another agent"), "{error}");
        };
        refused();
        // the socket stays when an agent ends
        drop(agent);
        drop(listen(&socket).unwrap());
        // an agent that takes no lock
        std::fs::remove_file(&socket).unwrap();
        let _other = UnixListener::bind(&socket).unwrap();
        refused();

        let file = directory.path().join("file");
        std::fs::write(&file, "mine").unwrap();
        assert!(listen(&file).is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "mine");
    }

    #[test]
    fn an_agent_can_start_before_there_is_a_directory() {
        let home = tempfile::tempdir().unwrap();
        let directory = home.path().join(".ssh");
        let mode = || directory.metadata().unwrap().permissions().mode() & 0o777;
        make_directory(&directory).unwrap();
        assert_eq!(mode(), 0o700);
        listen(&directory.join(SOCKET)).unwrap();
        // one that exists stays as it is
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o750)).unwrap();
        make_directory(&directory).unwrap();
        assert_eq!(mode(), 0o750);
        assert!(make_directory(&home.path().join("missing/.ssh")).is_err());
    }

    #[test]
    fn a_socket_path_may_be_as_long_as_the_system_allows() {
        let directory = tempfile::tempdir().unwrap();
        // 107 bytes and the zero that ends them
        let length = 106 - directory.path().as_os_str().len();
        let socket = directory.path().join("s".repeat(length));
        assert_eq!(socket.as_os_str().len(), 107);
        listen(&socket).unwrap();
        assert!(listen(&with_suffix(&socket, "s")).is_err());
    }

    #[test]
    fn of_agents_that_start_together_one_gets_the_socket() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("agent.sock");
        let start = std::sync::Barrier::new(8);
        let listeners = std::thread::scope(|scope| {
            let agents = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        listen(&socket).ok()
                    })
                })
                .collect::<Vec<_>>();
            agents
                .into_iter()
                .filter_map(|agent| agent.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(listeners.len(), 1);
        assert!(UnixStream::connect(&socket).is_ok());
    }

    #[test]
    fn connections_over_the_limit_are_hung_up_on() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("agent.sock");
        let (listener, _lock) = listen(&socket).unwrap();
        std::thread::spawn(move || accept(&listener, 1, <[u8]>::to_vec));
        // whether a new connection is answered
        let connect = || {
            let mut stream = UnixStream::connect(&socket).unwrap();
            let mut response = [0; 5];
            let answered = stream.write_all(b"\0\0\0\x01a").is_ok()
                && stream.read_exact(&mut response).is_ok();
            answered.then_some(stream)
        };
        let first = connect().unwrap();
        assert!(connect().is_none());
        drop(first);
        // its thread ends soon after
        assert!((0..100).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(5));
            connect().is_some()
        }));
    }

    #[test]
    fn a_connection_carries_many_requests() {
        let (mut ours, theirs) = UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || {
            converse(theirs, |request| request.iter().rev().copied().collect())
        });
        for _ in 0..2 {
            ours.write_all(b"\0\0\0\x02ab").unwrap();
            let mut response = [0; 6];
            ours.read_exact(&mut response).unwrap();
            assert_eq!(&response, b"\0\0\0\x02ba");
        }
        // a length that no request has ends the connection
        ours.write_all(&[0xff; 4]).unwrap();
        assert_eq!(ours.read(&mut [0]).unwrap(), 0);
        assert!(server.join().unwrap().is_err());
    }
}
