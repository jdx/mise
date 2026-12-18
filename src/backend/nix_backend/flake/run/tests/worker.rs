use super::*;

#[test]
fn successful_launcher_leaves_prefix_and_marker_for_live_worker() -> Result<()> {
    let root = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    check_live_worker(&root.path().canonicalize()?, false)
}

pub(super) fn check_live_worker(root: &Path, interrupt: bool) -> Result<()> {
    use std::io::{Read, Write};
    let cache = runtime::Runtime::open(root, "test")?;
    let mut dir = Prefix::new(root, &cache.lease)?;
    drop(cache);
    let file = dir.path.join("input");
    fs::write(&file, "test")?;
    // A background shell may redirect stdin to /dev/null. Give it a
    // separate read end on fd 1 and release it only after dropping Prefix.
    let (wait, mut release) = io::pipe()?;
    let (mut result, reply) = io::pipe()?;
    let mut command = workers::command("/bin/sh");
    // The intermediate parent exits before the terminal interrupt.
    let script = if interrupt {
        r#"
        trap 'exit 130' INT
        ( (trap '' INT; read -r line <&1 && test -f "$1" && echo present >&2) & )
        : > send
        read -r line
        exit 91
        "#
    } else {
        r#"(read -r line <&1 && test -f "$1" && echo present >&2) & exit 0"#
    };
    command
        .current_dir(root)
        .args(["-c", script, "sh"])
        .arg(&file)
        .stdout(wait)
        .stderr(reply);
    let status = run_app(command, &mut dir);
    if interrupt {
        assert_eq!(
            crate::exit::requested_exit_code(&status.unwrap_err()),
            Some(130)
        );
    } else {
        assert!(status?.success());
    }
    drop(dir);
    #[cfg(target_os = "linux")]
    if !interrupt {
        assert!(matches!(
            fs::File::open(root)?.try_lock(),
            Err(fs::TryLockError::WouldBlock)
        ));
    }
    assert!(fs::read_dir(root.join("runtime/store"))?.any(|e| {
        e.unwrap()
            .file_name()
            .as_encoded_bytes()
            .starts_with(b".mise-running-")
    }));
    writeln!(release, "check")?;
    drop(release);
    let mut answer = String::new();
    result.read_to_string(&mut answer)?;
    assert_eq!(answer, "present\n");
    #[cfg(target_os = "linux")]
    if !interrupt {
        let start = std::time::Instant::now();
        while fs::read_dir(root.join("runtime/store"))?.count() > 0 {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "worker cleanup timed out"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!file.parent().unwrap().exists());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn launch_detached_child() -> Result<()> {
    use std::os::unix::process::CommandExt;
    const INPUT: &str = "__MISE_TEST_DETACHED_WORKER";
    if let Some(file) = std::env::var_os(INPUT) {
        // Model a launcher that starts a new session and closes every
        // inherited descriptor except standard streams before double fork.
        let mut app = Command::new("/bin/sh");
        app.args([
            "-c",
            r#"
            exec 3<&0
            ( (read -r line <&3 && test -f "$1" && echo present >&2) & )
            exit 42
        "#,
            "sh",
        ])
        .arg(file);
        // SAFETY: affect only the disposable launcher immediately before exec.
        unsafe {
            app.pre_exec(|| {
                nix::unistd::setsid()?;
                if nix::libc::syscall(
                    nix::libc::SYS_close_range,
                    3u32,
                    u32::MAX,
                    nix::libc::CLOSE_RANGE_CLOEXEC,
                ) == -1
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        return Err(app.exec().into());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn detached_worker_without_inherited_fds() -> Result<()> {
    use std::io::{Read, Write};
    use std::process::Stdio;
    const INPUT: &str = "__MISE_TEST_DETACHED_WORKER";
    let temp = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let root = temp.path().canonicalize()?;
    let cache = runtime::Runtime::open(&root, "test")?;
    let mut dir = Prefix::new(&root, &cache.lease)?;
    drop(cache);
    let file = dir.path.join("input");
    fs::write(&file, "test")?;
    let (wait, mut release) = io::pipe()?;
    let (mut result, reply) = io::pipe()?;
    let name = concat!(module_path!(), "::launch_detached_child");
    let mut command = workers::command(std::env::current_exe()?);
    command
        .args(["--exact", name.split_once("::").unwrap().1])
        .env(INPUT, &file)
        .stdin(wait)
        .stdout(Stdio::null())
        .stderr(reply);
    let mut sibling = Command::new("/bin/sh")
        .args(["-c", "read -r line && exit 23"])
        .stdin(Stdio::piped())
        .spawn()?;
    let previous = nix::sys::prctl::get_child_subreaper()?;
    assert_eq!(run_app(command, &mut dir)?.code(), Some(42));
    assert_eq!(nix::sys::prctl::get_child_subreaper()?, previous);
    drop(dir);
    let store = root.join("runtime/store");
    assert_eq!(fs::read_dir(&store)?.count(), 1);
    writeln!(release, "check")?;
    drop(release);
    let mut answer = String::new();
    result.read_to_string(&mut answer)?;
    assert_eq!(answer, "present\n");
    let start = std::time::Instant::now();
    while fs::read_dir(&store)?.count() > 0 {
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!file.parent().unwrap().exists());
    assert!(sibling.try_wait()?.is_none());
    writeln!(sibling.stdin.take().unwrap(), "exit")?;
    assert_eq!(sibling.wait()?.code(), Some(23));
    Ok(())
}
