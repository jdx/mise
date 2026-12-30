use super::*;
use std::os::unix::fs::{PermissionsExt, symlink};

fn state() -> tempfile::TempDir {
    tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap()
}

#[test]
fn first_use_is_serialized_and_offline_reads_never_bootstrap() {
    let tmp = state();
    let state = tmp.path().join("state");
    assert!(open(&state, false).is_err());
    assert!(!state.exists());
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                let client = open(&state, true).unwrap();
                assert_eq!(client.checkpoint().unwrap().to_string(), FLOOR);
            });
        }
    });
    let client = open(&state, false).unwrap();
    assert!(
        client
            .with_cached("jq", "x86_64-linux", now, |_| panic!("no shard"))
            .is_err()
    );
    roots::private(&state.join(INDEX)).unwrap();
}

#[test]
fn interrupted_first_use_resumes_only_online_with_a_valid_staged_checkpoint() {
    let tmp = state();
    let state = tmp.path();
    let marker = state.join(MARKER);
    let staged = marker.join(INDEX);
    let root = state.join(INDEX);
    let mut key = [0; 32];
    hex::decode_to_slice(KEY, &mut key).unwrap();
    drop(lock_index(&state.join(LOCK), true).unwrap());
    stage_index(state, &marker, key).unwrap();
    let original = staged.metadata().unwrap().ino();
    assert!(open(state, false).is_err());
    assert!(!root.exists());
    assert_eq!(
        open(state, true).unwrap().checkpoint().unwrap().to_string(),
        FLOOR
    );
    assert_eq!(root.metadata().unwrap().ino(), original);
    assert!(!staged.exists());
    open(state, false).unwrap();

    fs::DirBuilder::new().mode(0o700).create(&staged).unwrap();
    assert!(open(state, true).is_err());
    assert_eq!(root.metadata().unwrap().ino(), original);
    fs::remove_dir_all(&root).unwrap();
    assert!(open(state, true).is_err());
    assert!(!root.exists());
}

#[test]
fn missing_or_corrupt_rollback_state_never_reinitializes() {
    let tmp = state();
    let state = tmp.path();
    open(state, true).unwrap();
    let root = state.join(INDEX);
    let namespace = root.join("a55dc89a3f9014a8c32357f7850cee8485690f535fe73db71e2ca09ad20b8d48");
    let checkpoint = namespace.join("checkpoint");
    fs::write(&checkpoint, b"broken").unwrap();
    assert!(open(state, true).is_err());
    assert_eq!(fs::read(&checkpoint).unwrap(), b"broken");
    fs::remove_dir_all(namespace).unwrap();
    assert!(open(state, true).is_err());
    fs::remove_dir(root).unwrap();
    assert!(open(state, true).is_err());
    assert!(!state.join(INDEX).exists());
}

#[test]
fn index_must_be_private_and_must_not_be_a_link() {
    let tmp = state();
    let state = tmp.path();
    fs::set_permissions(state, fs::Permissions::from_mode(0o777)).unwrap();
    assert!(open(state, true).is_err());
    fs::set_permissions(state, fs::Permissions::from_mode(0o700)).unwrap();
    open(state, true).unwrap();
    let root = state.join(INDEX);
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(open(state, true).is_err());
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let target = state.join("elsewhere");
    fs::rename(&root, &target).unwrap();
    symlink(target, &root).unwrap();
    assert!(open(state, true).is_err());
    fs::remove_dir(state.join(MARKER)).unwrap();
    assert!(open(state, true).is_err());
    assert!(root.is_symlink());
}

#[test]
fn only_bucket_absence_is_an_unsupported_target() {
    let unsupported = |error| {
        matches!(
            lookup_error("gum", "aarch64-darwin", error).downcast_ref::<crate::errors::Error>(),
            Some(crate::errors::Error::UnsupportedTarget(_))
        )
    };
    assert!(unsupported(jdix_index::Error::Missing.into()));
    assert!(!unsupported(
        io::Error::from(io::ErrorKind::NotFound).into()
    ));
    assert!(!unsupported(jdix_index::Error::Bucket.into()));
    assert!(!unsupported(jdix_index::feed::Error::Rollback.into()));
}

#[test]
fn index_reads_can_share_the_installation_data_directory() {
    let tmp = state();
    let state = tmp.path();
    open(state, true).unwrap();
    std::thread::scope(|scope| {
        let publication = roots::lock_publication(state).unwrap();
        let (send, recv) = std::sync::mpsc::channel();
        scope.spawn(move || {
            let _ = send.send(open(state, false).is_ok());
        });
        let result = recv.recv_timeout(std::time::Duration::from_secs(5));
        // Always release the publication lock before joining a blocked reader.
        drop(publication);
        assert_eq!(result, Ok(true));
    });
}

#[test]
fn index_lock_must_not_alias_another_file() {
    let tmp = state();
    let state = tmp.path();
    let other = state.join("other");
    File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&other)
        .unwrap();
    let lock = state.join(LOCK);
    symlink(&other, &lock).unwrap();
    assert!(open(state, true).is_err());
    fs::remove_file(&lock).unwrap();
    fs::hard_link(other, lock).unwrap();
    assert!(open(state, true).is_err());
    assert!(!state.join(MARKER).exists());
}

#[test]
fn fallback_is_reserved_for_authenticated_absence() {
    let absent = |e| {
        lookup_error("other", "x86_64-linux", e)
            .wrap_err("refresh")
            .is::<Absent>()
    };
    assert!(absent(jdix_index::Error::Missing.into()));
    assert!(!absent(io::Error::from(io::ErrorKind::NotFound).into()));
    assert!(!absent(jdix_index::Error::Bucket.into()));
    assert!(!absent(jdix_index::feed::Error::Rollback.into()));
}

#[test]
fn failed_index_validation_and_later_fetches_never_authorize_a_switch() {
    use jdix_index::feed::Error;
    for error in [
        Error::Index(jdix_index::Error::Digest),
        Error::Signature,
        Error::Expired,
        Error::Rollback,
        Error::Checkpoint,
        Error::Snapshot,
    ] {
        let error = lookup_error("hello", "x86_64-linux", error.into());
        assert!(!error.is::<Absent>() && !error.is::<Unavailable>());
    }
    // A shard named by a manifest is mandatory even if its transport
    // returns the very same status as a channel outage.
    let error = io::Error::other(install::HttpStatus(
        reqwest::StatusCode::SERVICE_UNAVAILABLE,
    ));
    let error = lookup_error("hello", "x86_64-linux", error.into());
    assert!(!error.is::<Absent>() && !error.is::<Unavailable>());
}

#[test]
fn only_a_source_without_an_answer_is_unreachable() {
    use jdix_index::feed::Error;
    let status = |code: u16| {
        let code = reqwest::StatusCode::from_u16(code).unwrap();
        ClientError::from(io::Error::other(install::HttpStatus(code)))
    };
    let unreachable = |e| is_unreachable(&lookup_error("other", "x86_64-linux", e));
    assert!(unreachable(status(503)));
    for error in [
        status(404),
        io::Error::other("certificate").into(),
        io::Error::from(io::ErrorKind::PermissionDenied).into(),
        jdix_index::Error::Missing.into(),
        Error::Index(jdix_index::Error::Digest).into(),
        Error::Signature.into(),
        Error::Expired.into(),
        Error::Rollback.into(),
    ] {
        assert!(!unreachable(error));
    }
}

#[test]
fn a_locked_tool_uses_the_saved_index_whenever_the_server_has_no_answer() {
    let fetch = |code: u16| {
        let code = reqwest::StatusCode::from_u16(code).unwrap();
        outage::pointer(|_| Err(io::Error::other(install::HttpStatus(code)))).unwrap_err()
    };
    assert!(no_pointer(&fetch(503)) && no_pointer(&fetch(500)));
    assert!(!fetch(500).is::<Unavailable>());
    assert!(!no_pointer(&fetch(403)) && !no_pointer(&fetch(404)));
    let wrong = outage::pointer(|_| Err(io::Error::other("certificate"))).unwrap_err();
    assert!(!no_pointer(&wrong));
}

#[test]
fn a_state_folder_of_somebody_else_says_what_to_do() {
    let said = |owner, user, own| not_yours(Path::new("/h/a b/mise"), owner, user, own);
    let root = said(1000, 0, false);
    assert!(root.contains("Run mise without `sudo`") && root.contains("`sudo -H`"));
    let message = said(0, 1000, true);
    assert!(
        message.ends_with("Run `sudo chown -R 1000 '/h/a b/mise'`"),
        "{message}"
    );
    // Never a command for a folder that isn't the user's, such as / or the home itself.
    for message in [said(0, 1000, false), said(1001, 1000, true)] {
        assert!(!message.contains("chown"), "{message}");
        assert!(message.contains("MISE_STATE_DIR"), "{message}");
    }
    assert!(said(1000, 1000, true).contains("`chmod go-w '/h/a b/mise'`"));
    let error = opened(Err(Untrusted("only this".into()).into()), "opening");
    assert_eq!(format!("{:#}", error.err().unwrap()), "only this");
}

#[tokio::test]
async fn a_server_that_cannot_be_reached_is_the_whole_message() {
    // Nothing listens on a port that was just closed.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let request = client.get(format!("http://127.0.0.1:{port}/a.narinfo"));
    let error = io::Error::other(request.send().await.unwrap_err());
    let error = jdx_err::Report::new(error).wrap_err("cannot find out whether there are man pages");
    let error = explain_no_connection(error);
    let message = format!("{error:#}");
    assert!(message.starts_with("can't reach 127.0.0.1: "), "{message}");
    assert!(
        message.ends_with("Check the network connection"),
        "{message}"
    );
    assert!(!message.contains("man pages") && is_unreachable(&error));
    // An answer is something else.
    let status = io::Error::other(install::HttpStatus(reqwest::StatusCode::FORBIDDEN));
    let status = explain_no_connection(jdx_err::Report::new(status).wrap_err("step"));
    assert!(!status.is::<NoConnection>());
}

#[test]
fn a_state_folder_that_cannot_be_created_names_the_folder_above() {
    // Root can write anywhere.
    if nix::unistd::geteuid().is_root() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let above = tmp.path().join("state");
    fs::create_dir(&above).unwrap();
    fs::set_permissions(&above, fs::Permissions::from_mode(0o500)).unwrap();
    let error = opened(open(&above.join("mise"), true), "opening").err();
    fs::set_permissions(&above, fs::Permissions::from_mode(0o700)).unwrap();
    let message = format!("{:#}", error.unwrap());
    let expected = format!("no permission to write in {}", above.display());
    assert!(message.ends_with(&expected), "{message}");
}
