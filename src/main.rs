#![allow(unknown_lints)]
#![deny(dead_code_pub_in_binary, unreachable_pub)]
// See the attribute in `src/lib.rs`. Here the longest one is the future of a task run, which
// can load tasks and resolve their environments and tools.
#![recursion_limit = "256"]

use crate::config::SettingsExt;
use std::{
    panic,
    process::ExitCode,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use crate::cli::Cli;
use crate::version::VERSION;
use color_eyre::{Section, SectionExt};
use eyre::Report;
use indoc::indoc;

#[macro_use]
extern crate mise;

// Everything outside `cli` lives in the `mise` library (`src/lib.rs`). Importing
// its root here lets `cli` keep addressing it as `crate::config`, `crate::toolset`
// and so on.
use mise::*;

mod cli;

// musl's allocator takes about a third of the time of `hook-env` and `env`.
// glibc's is about as fast as mimalloc for short commands, so it stays.
#[cfg(all(target_env = "musl", target_pointer_width = "64"))]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

use crate::ui::multi_progress_report::MultiProgressReport;

#[cfg(test)]
mod test {
    // See `mise::testing::init`; this is the same constructor for the binary's
    // own tests, which also need the frontend hooks that only `cli` can register.
    mise_util::run_before_main!(init);

    fn init() {
        #[cfg(nix_store)]
        if let Some(code) = crate::cli::nix::run_if_witness() {
            // SAFETY: ends this process, before the test harness has started.
            unsafe { nix::libc::_exit(code.into()) }
        }
        crate::cli::register_frontend();
        mise::testing::init();
    }
}

/// Raise the soft open-file limit. launchd starts agents with a soft limit of 256, which parallel
/// installs (aube's store import in particular) exhaust with "Too many open files". The soft limit
/// is unprivileged to raise up to the hard limit; macOS additionally rejects values above
/// OPEN_MAX (10240) even when the hard limit is unlimited.
#[cfg(unix)]
fn raise_nofile_limit() {
    use nix::sys::resource::{Resource, getrlimit, setrlimit};
    const TARGET: nix::libc::rlim_t = 10240;
    let Ok((soft, hard)) = getrlimit(Resource::RLIMIT_NOFILE) else {
        return;
    };
    let new = hard.min(TARGET);
    if soft < new {
        let _ = setrlimit(Resource::RLIMIT_NOFILE, new, hard);
    }
}

fn main() -> ExitCode {
    #[cfg(all(nix_store, target_os = "linux"))]
    if let Some(code) = crate::backend::nix_flake::maybe_reap_workers() {
        return ExitCode::from(code);
    }
    #[cfg(nix_store)]
    if let Some(code) = cli::nix::run_if_witness() {
        return ExitCode::from(code);
    }
    #[cfg(unix)]
    raise_nofile_limit();
    // First, while this is the only thread and before any command lookup has read it.
    env::default_missing_pathext();
    cli::register_frontend();
    register_util_hooks();
    // Same reason, different caller: `self-replace` spawns a copy of this binary under a generated
    // name to finish an update, and when its own init hook does not intercept that, mise would run
    // its shim path and report the generated name as a broken shim. There is nothing for `main` to
    // do here — the copy exists to be deleted — so leave before anything else starts.
    #[cfg(windows)]
    if env::invoked_as_self_replace_helper() {
        return ExitCode::SUCCESS;
    }
    // A timed-out command on Windows runs under this binary as its Ctrl+C group
    // leader, and exits with the command's full 32-bit exit code.
    #[cfg(windows)]
    if let Some(code) = mise_util::cmd::ctrl_c_group::try_run() {
        mise::exit::exit_with_windows_status(code as u32);
    }
    // Embedded aube lifecycle shims re-exec this binary with private commands
    // (notably `__node-gyp-bootstrap`). Hand those to aube before mise's
    // naked-run rewrite / clap parser can claim them.
    let early_args = env::args_safe();
    if let Some(code) = backend::aube_host::try_run_embedded_cli(&early_args) {
        return exit::status(code);
    }
    // A task with `shell = "mise"` runs its script in this binary, started with a private
    // argument. It needs none of mise's own setup.
    if let Some(code) = task::builtin_shell::try_run(&early_args) {
        // A Windows exit code is 32 bits wide, and the task's is passed on whole.
        #[cfg(windows)]
        mise::exit::exit_with_windows_status(code as u32);
        #[cfg(not(windows))]
        return exit::status(code);
    }
    // Before the hook-env fast path: anything that builds an `eyre::Report` there makes eyre
    // install its default handler, after which this install fails (mise#14954).
    if let Err(err) = install_error_hooks() {
        eprintln!("Error: {err:?}");
        return exit::status(1);
    }
    if cli::Cli::exit_early_for_unchanged_hook_env(&early_args) {
        return ExitCode::SUCCESS;
    }
    #[cfg(unix)]
    cli::Cli::replay_command_wrapper(&early_args);
    cli::init_agent_trust(&early_args);
    let nprocs = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or_default();
    // Tokio spawns every worker thread eagerly when the runtime is built, so
    // the default worker count is startup cost paid by every invocation —
    // clone + stack + TLS per thread before any work happens. Async I/O
    // doesn't need a worker per core (blocking work uses tokio's separate
    // on-demand pool), so cap the default on many-core machines. An explicit
    // MISE_JOBS still raises it without limit.
    let threads = crate::env::MISE_JOBS
        .unwrap_or_else(|| nprocs.min(16))
        .max(8);
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(threads)
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("Error: {err:?}");
            return exit::status(1);
        }
    };
    // pest 2.9.3+ fails parsing when `stacker::remaining_stack()` reports < 64 KiB. On musl (the
    // release binaries) `pthread_getattr_np` reports ~128 KiB for the main thread instead of its
    // real size, so little headroom is left and aqua version filters fail (mise#14449). `maybe_grow`
    // moves to a stack with known bounds when the detected space looks small and is a no-op otherwise.
    let result = stacker::maybe_grow(256 * 1024, 16 * 1024 * 1024, || runtime.block_on(main_()));
    let (code, requested_exit) = match result {
        Ok(()) => (0, false),
        Err(err) => match exit::requested_exit_code(&err) {
            Some(code) => {
                exit::kill_all();
                #[cfg(unix)]
                mise_util::wind_down::leave();
                (code, true)
            }
            None => {
                // Printed outside the logger, so redacted here as the logger would.
                eprintln!(
                    "Error: {}",
                    mise_util::redactions::redact_output(&format!("{err:?}"))
                );
                (1, false)
            }
        },
    };
    if requested_exit {
        // Blocking tasks cannot be cancelled and may ignore the signals sent
        // above. Bound the wait so an intentional exit cannot hang forever.
        runtime.shutdown_timeout(Duration::from_secs(1));
    } else {
        drop(runtime);
    }
    #[cfg(unix)]
    mise_util::wind_down::exit_if_terminated();
    if code == 0 {
        ExitCode::SUCCESS
    } else {
        exit::status(code)
    }
}

fn install_error_hooks() -> eyre::Result<()> {
    // Configure color-eyre based on color preferences
    let hook_builder = if *env::CLICOLOR == Some(false) {
        // Use blank theme (no colors) when colors are disabled
        color_eyre::config::HookBuilder::new().theme(color_eyre::config::Theme::new())
    } else {
        color_eyre::config::HookBuilder::default()
    };
    // The hook below wraps color-eyre's, so a captured backtrace starts with the
    // frames of both closures and the boxed calls between them. color-eyre hides
    // its own frames by name but not these, so drop everything up to the last of
    // them. A panic never passes through the wrapper, so this leaves its trace as is.
    let hook_builder = hook_builder.add_frame_filter(Box::new(|frames| {
        let wrapper = frames.iter().rposition(|frame| {
            frame.name.as_deref().is_some_and(|name| {
                name.contains("install_error_hooks") || name.contains("EyreHandler")
            })
        });
        if let Some(last) = wrapper {
            frames.drain(..=last);
        }
    }));
    let (panic_hook, eyre_hook) = hook_builder.into_hooks();
    // color-eyre resolves a backtrace for every report when RUST_BACKTRACE or
    // RUST_LIB_BACKTRACE is set, which reads the symbols of the whole binary.
    // A requested exit is a report nobody prints, so it skips the hook.
    let eyre_hook = eyre_hook.into_eyre_hook();
    eyre::set_hook(Box::new(move |err| {
        if mise_util::exit::is_exit_request(err) {
            Box::new(ExitRequestHandler)
        } else {
            eyre_hook(err)
        }
    }))?;
    install_panic_hook(panic_hook);
    Ok(())
}

/// The eyre handler for a requested exit: just its message, no backtrace.
struct ExitRequestHandler;

impl eyre::EyreHandler for ExitRequestHandler {
    fn debug(
        &self,
        error: &(dyn std::error::Error + 'static),
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        write!(f, "{error}")
    }
}

async fn main_() -> eyre::Result<()> {
    let _downloads = http::InvocationDownloads;
    measure!("main", {
        let args = env::args_safe();
        match Cli::run(&args)
            .await
            .with_section(|| VERSION.to_string().header("Version:"))
        {
            Ok(()) => Ok(()),
            Err(err) => handle_err(err),
        }?;
    });
    if let Some(mpr) = MultiProgressReport::try_get() {
        mpr.stop()?;
    }
    Ok(())
}

fn handle_err(err: Report) -> eyre::Result<()> {
    // Startup queues warnings found before the logger exists and flushes them once CLI flags are
    // known. Half a dozen steps sit between those two points and any of them can fail — a bad flag,
    // an unusable `--cd`, an untrusted config — so this is where a queued diagnostic gets its last
    // chance to be seen. Before the exit-code check: a requested exit leaves just as finally.
    //
    // Re-init the logger first so the flush below runs at whatever level is knowable now.
    // `auto_update` and `trust_active_config` fail *after* `add_cli_matches` but before startup
    // reaches its second `logger::init()`, so without this `--quiet` would not reach them. It
    // cannot help a command whose flags never parsed; `MISE_QUIET` still can, since that is read
    // from the environment during the first settings build. If the settings cannot be built at all,
    // `init` leaves the level where it is rather than resetting it to the default.
    crate::logger::init();
    crate::config::Settings::flush_pending_warnings_before_exit();
    if exit::requested_exit_code(&err).is_some() {
        return Err(err);
    }
    if let Some(err) = err.downcast_ref::<std::io::Error>()
        && err.kind() == std::io::ErrorKind::BrokenPipe
    {
        return Ok(());
    }
    if is_interrupted_io_error(&err) {
        stop_multi_progress();
        return Err(request_exit(130));
    }

    // Check for miette diagnostic errors and render them specially
    if let Some(diagnostic) = err.downcast_ref::<config::config_file::diagnostic::MiseDiagnostic>()
    {
        safe_eprintln!(
            "{}",
            mise_util::redactions::redact_output(diagnostic.render())
        );
        return Err(request_exit(1));
    }

    if !config::Settings::is_package_query() {
        show_github_rate_limit_err(&err);
    }
    if *env::MISE_FRIENDLY_ERROR {
        display_friendly_err(&err);
        return Err(request_exit(1));
    }
    let async_backtrace = async_backtrace::taskdump_tree(true);
    Err(err.section(async_backtrace.header("Async Tasks")))
}

fn show_github_rate_limit_err(err: &Report) {
    let msg = format!("{err:?}");
    if msg.contains("HTTP status client error (403 Forbidden) for url (https://api.github.com") {
        warn!(
            "GitHub API returned a 403 Forbidden error. This is most commonly caused by exceeding the rate limit, though other causes (e.g. insufficient token permissions) are possible."
        );
        if github::resolve_token("github.com").is_none() {
            warn!(indoc!(
                r#"No GitHub token was found, so mise is making unauthenticated requests to GitHub which have a much lower rate limit.
                   Create a token at https://github.com/settings/tokens (no scopes required) and set it as GITHUB_TOKEN in your environment.
                   See https://mise.jdx.dev/dev-tools/github-tokens.html for all supported token sources (env vars, gh CLI, credential_command, etc.)."#
            ));
        }
    }
}

fn display_friendly_err(err: &Report) {
    for message in errors::cause_messages(err) {
        error!("{message}");
    }
    error!("Version: {}", *VERSION);
    let msg = ui::style::edim("Run with --verbose or MISE_VERBOSE=1 for more information");
    error!("{msg}");
}

fn is_interrupted_io_error(err: &Report) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|e| e.kind() == std::io::ErrorKind::Interrupted)
    })
}

fn stop_multi_progress() {
    if let Some(mpr) = MultiProgressReport::try_get() {
        let _ = mpr.stop();
    }
}

static ASYNC_PANIC_OCCURRED: AtomicBool = AtomicBool::new(false);

fn install_panic_hook(panic_hook: color_eyre::config::PanicHook) {
    panic::set_hook(Box::new(move |panic_info| {
        // Serious release builds abort after this hook returns, so destructors
        // and catch_unwind cleanup will not run. Terminate registered child
        // process trees synchronously while we still can.
        #[cfg(panic = "abort")]
        cmd::kill_all_on_panic();

        if tokio::runtime::Handle::try_current().is_ok()
            && !ASYNC_PANIC_OCCURRED.swap(true, Ordering::SeqCst)
        {
            let bt = async_backtrace::backtrace();
            let mut bt_buffer = String::new();
            if let Some(bt) = bt {
                let locations = &*bt;
                for (index, loc) in locations.iter().enumerate() {
                    bt_buffer.push_str(&format!("{index:3}: {loc:?}\n"));
                }
            } else {
                bt_buffer.push_str("[no accessible async backtrace]");
            }
            // An aborting panic cannot wait for every running task to reach a
            // frame boundary: some may be blocked on the panicking task, and
            // the process must return from this hook to reach abort.
            let all = async_backtrace::taskdump_tree(cfg!(panic = "unwind"));
            // A panic hook must never panic: a panic while the hook runs
            // aborts the process with SIGABRT.
            safe_eprintln!(
                "=== Async Backtrace (panic occurred in tokio runtime) ===\n\
                {bt_buffer}\n\
                ------- TASK DUMP TREE -------\n\
                {all}\n\
                === End Async Backtrace ===\n"
            );
        }

        // color_eyre's own panic hook prints its report with eprintln!, which
        // panics when stderr is unwritable — render the report ourselves
        // instead of chaining to it
        safe_eprintln!("{}", panic_hook.panic_report(panic_info));
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use eyre::eyre;

    #[test]
    fn detects_interrupted_io_error() {
        assert!(is_interrupted_io_error(&eyre!(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "user cancelled"
        ))));
        assert!(!is_interrupted_io_error(&eyre!(std::io::Error::other(
            "user cancelled"
        ))));
    }
}
