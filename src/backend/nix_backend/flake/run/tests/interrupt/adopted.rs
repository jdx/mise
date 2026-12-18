use super::*;
use crate::backend::nix_backend::flake::run::supervisor::handshake;
use std::sync::atomic::Ordering;

#[test]
fn adopted_worker_interrupts() -> Result<()> {
    interrupt_cases(&["adopted", "after-exit"])
}

// The intermediate process exits. Starting the worker directly here avoids
// the shell's implicit SIG_IGN for asynchronous commands.
#[test]
fn orphan_launcher() -> Result<()> {
    if let Some(mode) = std::env::var_os("__MISE_TEST_ADOPTED") {
        let mut worker = Command::new("/bin/sh");
        worker
            .args([
                "-c",
                r#"
            trap 'echo INT >> hits; /bin/sleep 0.1; echo done > cleaned; exit' INT
            if [ "$1" = after-exit ]; then trap '' INT; fi
            echo $$ > worker
            read -r line
        "#,
                "sh",
            ])
            .arg(mode);
        // This disposable launcher deliberately orphans the child for
        // the dedicated subreaper. The fixture holds stdin open.
        drop(worker.spawn()?);
    }
    Ok(())
}

pub(super) fn exercise(root: &Path, mode: &str) -> Result<()> {
    track_sigint();
    let cache = runtime::Runtime::open(root, "test")?;
    let mut dir = Prefix::new(root, &cache.lease)?;
    let prefix = dir.path.clone();
    drop(cache);
    let name = concat!(module_path!(), "::orphan_launcher");
    let mut command = workers::command("/bin/sh");
    command
        .current_dir(root)
        .env("__MISE_TEST_ADOPTED", mode)
        .args([
            "-c",
            r#"
            echo $$ > launcher
            "$1" --exact "$2" || exit 2
            echo ready > started
            if [ "$3" = after-exit ]; then exit 0; fi
            read -r line
        "#,
            "sh",
        ])
        .arg(std::env::current_exe()?)
        .arg(name.split_once("::").unwrap().1)
        .arg(mode);
    if mode == "after-exit" {
        handshake::HOLD.store(true, Ordering::SeqCst);
    }
    let start = Instant::now();
    let result = thread::scope(|scope| {
        scope.spawn(|| {
            while !root.join("started").exists() || !root.join("worker").exists() {
                assert!(start.elapsed() < Duration::from_secs(3));
                thread::sleep(Duration::from_millis(1));
            }
            if mode == "after-exit" {
                // Interrupt only after the waiter has read the launcher's
                // status. The hold keeps the normal 100 ms wait open.
                while !handshake::REPORTED.load(Ordering::SeqCst) {
                    assert!(start.elapsed() < Duration::from_secs(3));
                    thread::sleep(Duration::from_millis(1));
                }
            }
            interrupt_parent();
            CmdLineRunner::kill_all(SIGINT);
            crate::exit::kill_all();
        });
        run_app(command, &mut dir)
    });
    drop(dir);
    assert_eq!(
        crate::exit::requested_exit_code(&result.unwrap_err()),
        Some(130)
    );
    if mode == "adopted" {
        assert_eq!(fs::read_to_string(root.join("hits"))?, "INT\n");
        assert!(root.join("cleaned").is_file());
    } else {
        assert!(start.elapsed() >= Duration::from_millis(500));
    }
    assert!(!prefix.exists());
    assert_eq!(fs::read_dir(root.join("runtime/store"))?.count(), 0);
    Ok(())
}
