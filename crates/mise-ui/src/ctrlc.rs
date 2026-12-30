use std::sync::atomic::{AtomicBool, Ordering};

use console::Term;
use mise_util::cmd::CmdLineRunner;
use mise_util::wind_down;

static EXIT: AtomicBool = AtomicBool::new(true);
static SHOW_CURSOR: AtomicBool = AtomicBool::new(false);
// static HANDLERS: OnceCell<Vec<Box<dyn Fn() + Send + Sync + 'static>>> = OnceCell::new();

/// 128 + SIGINT, the conventional status for a process interrupted by Ctrl-C.
/// Shells use it to tell an interrupt from an ordinary failure.
const INTERRUPTED_EXIT_CODE: i32 = 130;

pub async fn exit_signal() -> i32 {
    if crate::in_tests() {
        return std::future::pending().await;
    }
    mise_util::cmd::track_sigint();
    loop {
        tokio::select! {
            interrupt = tokio::signal::ctrl_c() => interrupt.unwrap(),
            // `main` then ends mise with that signal.
            () = wind_down::terminated() => {
                finish_guarded_work().await;
                return 128 + wind_down::termination_signal().unwrap_or(nix::libc::SIGTERM);
            }
        }
        if SHOW_CURSOR.load(Ordering::Relaxed) {
            let _ = Term::stderr().show_cursor();
        }
        // Record the first task-mode interrupt before signalling children so
        // their exit handlers can distinguish cancellation from task failure.
        let should_exit = EXIT.load(Ordering::Relaxed) || mise_util::cancel::mark();
        crate::run_interrupt_hook();
        CmdLineRunner::kill_all(nix::sys::signal::SIGINT);
        if should_exit {
            log::debug!("Ctrl-C pressed, exiting...");
            finish_guarded_work().await;
            return INTERRUPTED_EXIT_CODE;
        }
        log::debug!(
            "Ctrl-C pressed, waiting for running commands to exit (pid {})",
            std::process::id()
        );
    }
}

/// Let builds end in order, unless Ctrl-C is pressed (again).
async fn finish_guarded_work() {
    tokio::select! {
        done = wind_down::finished() => if !done && wind_down::only_installations() {
            log::warn!("an installation did not stop in time. The next one of the same tool removes what is left of it");
        } else if !done {
            log::warn!("a build did not stop in time, so it may still be running");
        },
        _ = tokio::signal::ctrl_c() => {}
    }
}

pub fn exit_on_ctrl_c(do_exit: bool) {
    if crate::in_tests() {
        return;
    }
    EXIT.store(do_exit, Ordering::Relaxed);
    mise_util::cancel::reset();
}

/// Returns true if ctrl-c has been received
pub fn is_cancelled() -> bool {
    if crate::in_tests() {
        return false;
    }
    mise_util::cancel::is_cancelled()
}

/// ensures cursor is displayed on ctrl-c
pub fn show_cursor_after_ctrl_c() {
    if crate::in_tests() {
        return;
    }
    SHOW_CURSOR.store(true, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[tokio::test]
    async fn a_second_interrupt_does_not_wait_for_a_build() {
        // Handle the signal before anything sends it.
        let interrupt = tokio::signal::unix::SignalKind::interrupt();
        let _handler = tokio::signal::unix::signal(interrupt).unwrap();
        let build = wind_down::guard();
        let started = Instant::now();
        let second = async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            nix::sys::signal::raise(nix::sys::signal::Signal::SIGINT).unwrap();
        };
        tokio::join!(finish_guarded_work(), second);
        assert!(wind_down::active() && started.elapsed() < wind_down::LIMIT / 2);
        wind_down::leave();
        drop(build);
        finish_guarded_work().await;
    }
}
