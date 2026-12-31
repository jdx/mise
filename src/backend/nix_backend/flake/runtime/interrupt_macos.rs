//! Ends the builders of a build when a signal ends mise. Each has a process group of its
//! own on macOS, so Ctrl-C doesn't reach it, and nothing ends it with mise.
//!
//! jdix kills the group and removes the folders of the build in /tmp. A process can have
//! left the group. So the marker of the build only goes if no process is left in a sandbox
//! like that of a build, see [super::sandboxed_macos] and [super::lease].
use jdx_err::{Result, ensure};
use mise_util::wind_down;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const TICK: Duration = Duration::from_millis(50);
/// How long to wait for a process that has left its build. It is not killed, as nothing tells
/// whose build it is of.
const CONFIRM: Duration = Duration::from_secs(2);

static BUILDS: Mutex<Builds> = Mutex::new(Builds {
    count: 0,
    watched: false,
});
static CHANGED: Condvar = Condvar::new();

struct Builds {
    count: usize,
    watched: bool,
}

fn builds() -> MutexGuard<'static, Builds> {
    BUILDS.lock().unwrap_or_else(|err| err.into_inner())
}

/// A build with builders. Make it before the first one starts, and drop it after what the
/// build leaves behind is cleaned up: an interrupted mise waits for that.
#[must_use]
pub(in super::super) struct Build {
    _guard: wind_down::Guard,
}

/// It is an error if mise already exits, as it no longer waits for a build then.
pub(in super::super) fn build() -> Result<Build> {
    let guard = wind_down::guard();
    // Not before there is a guard: from then on an exiting mise waits.
    ensure!(!wind_down::ending(), "mise was interrupted");
    let mut builds = builds();
    builds.count += 1;
    if !builds.watched {
        // Without the thread a signal still ends mise, and the builder goes on.
        builds.watched = std::thread::Builder::new().spawn(watch).is_ok();
    }
    Ok(Build { _guard: guard })
}

impl Drop for Build {
    fn drop(&mut self) {
        let mut builds = builds();
        builds.count -= 1;
        if builds.count == 0 {
            CHANGED.notify_all();
        }
    }
}

/// Runs while there is a build, and ends the builders once a signal ends mise.
fn watch() {
    let mut asked = None;
    loop {
        let (mut builds, _) = CHANGED
            .wait_timeout_while(builds(), TICK, |builds| builds.count != 0)
            .unwrap_or_else(|err| err.into_inner());
        if builds.count == 0 {
            builds.watched = false;
            return;
        }
        drop(builds);
        // Not if Ctrl-C only stops what a command runs: jdix can't build any more after this.
        if !wind_down::ending() {
            continue;
        }
        let asked = *asked.get_or_insert_with(Instant::now);
        jdix_nix_build::stop_builds(wind_down::LIMIT);
        // Normally `main` does this. Whatever keeps it from that must not keep mise alive.
        if asked.elapsed() > wind_down::LIMIT + Duration::from_secs(3) {
            wind_down::exit_if_terminated();
        }
    }
}

/// Wait until no process that a build started is left. The error says why that is not known.
/// Only once mise ends, as jdix can't build any more after this.
pub(super) fn confirm_gone() -> Result<()> {
    ensure!(
        jdix_nix_build::stop_builds(wind_down::LIMIT),
        "a build has not ended yet"
    );
    super::sandboxed_macos::confirm_none(CONFIRM)
}
