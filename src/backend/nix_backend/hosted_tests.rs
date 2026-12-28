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
