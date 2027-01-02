#![allow(unknown_lints)]
#![deny(dead_code_pub_in_binary, unreachable_pub)]
// See the attribute in `src/lib.rs`. Here the longest one is the future of a task run, which
// can load tasks and resolve their environments and tools.
#![recursion_limit = "256"]

use crate::config::SettingsExt;
use std::{
    process::ExitCode,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use crate::cli::Cli;
use crate::version::VERSION;
use indoc::indoc;
use jdx_err::{ColorChoice, Mode, PanicHook, Renderer, Report};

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

/// The supervisor owns signals and redraws. Start it before creating the
/// runtime, only at the top of a tree. Never pipe a terminal implicitly.
#[cfg(unix)]
fn progress_host(args: &[String]) -> std::io::Result<Option<u8>> {
    use clx::execution::{Format, Host, protocol};
    use std::io::IsTerminal;
    let automatic = std::env::var_os("MISE_CLX").is_none();
    if protocol::attach()
        || std::env::var_os("__MISE_CLX_SSH").is_some()
        || (automatic
            && (std::io::stdin().is_terminal()
                || std::io::stdout().is_terminal()
                || std::io::stderr().is_terminal()
                || std::env::var_os("CLX_PROGRESS_FD").is_some()
                || env::var_is_true("MISE_RAW")
                || env::var_is_true("CLX_NO_PROGRESS")
                || !(env::var_is_true("CI")
                    || *env::AI_AGENT
                    || clx::execution::recording::enabled())))
        || !args
            .first()
            .is_some_and(|arg| env::is_mise_path(arg.as_ref()))
        || clx::progress::is_disabled()
    {
        return Ok(None);
    }
    let Some(label) = cli::progress_label(args) else {
        return Ok(None);
    };
    let format = match std::env::var("MISE_CLX").as_deref() {
        Err(std::env::VarError::NotPresent) | Ok("auto" | "1") => Format::detect(),
        Ok("agent") => Format::Agent,
        Ok("terminal") => Format::Terminal,
        Ok("ci") => Format::Ci,
        Ok("jsonl") => Format::Jsonl,
        Ok("0" | "off" | "") => return Ok(None),
        _ => {
            return Err(std::io::Error::other(
                "MISE_CLX expects auto, terminal, ci, agent, jsonl or off",
            ));
        }
    };
    let mut host = Host::new(label)
        .format(format)
        .rex(env::var_is_true("CLX_REX"));
    if let Some(path) = std::env::var_os("MISE_CLX_EVENTS") {
        host = host.events(path);
    }
    let mut cmd = std::process::Command::new(std::env::current_exe()?);
    cmd.args(std::env::args_os().skip(1))
        // Do not re-host if a worker deliberately drops its progress pipe.
        .env("MISE_CLX", "off")
        .env_remove("MISE_CLX_EVENTS");
    host.run(cmd).map(Some)
}

// Keep the controlling terminal and all three standard streams intact.
// In particular a task can decide to prompt after mise has parsed its flags.
#[cfg(unix)]
fn terminal_host(args: &[String]) -> Option<mise_ui::terminal_host::Host> {
    use std::io::IsTerminal;
    if std::env::var_os("MISE_CLX").is_some()
        || std::env::var_os("CLX_PROGRESS_FD").is_some()
        || !std::io::stdin().is_terminal()
        || !std::io::stdout().is_terminal()
        || !std::io::stderr().is_terminal()
        || std::env::var("TERM").as_deref() == Ok("dumb")
        || *env::AI_AGENT
        || env::var_is_true("CI")
        || env::var_is_true("MISE_RAW")
        || clx::progress::is_disabled()
        || !args
            .first()
            .is_some_and(|arg| env::is_mise_path(arg.as_ref()))
    {
        return None;
    }
    mise_ui::terminal_host::Host::start(cli::progress_label(args)?).ok()
}

fn main() -> ExitCode {
    // First, while this is the only thread and before anything can start a command.
    #[cfg(target_os = "macos")]
    mise_util::macos_fork::set_up_libnotify();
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
    crate::config::conf_d::take_review_dir();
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
    #[cfg(unix)]
    match progress_host(&early_args) {
        Ok(Some(code)) => return ExitCode::from(code),
        Ok(None) => {}
        Err(err) => {
            eprintln!("mise: cannot start progress display: {err}");
            return ExitCode::FAILURE;
        }
    }
    install_panic_hook();
    // While this is the only thread, and before anything below can start a command.
    mise_util::user_go::hand_on();
    if cli::Cli::exit_early_for_unchanged_hook_env(&early_args) {
        return ExitCode::SUCCESS;
    }
    #[cfg(unix)]
    cli::Cli::replay_command_wrapper(&early_args);
    cli::init_agent_trust(&early_args);
    if cli::Cli::replay_agent_env(&early_args) {
        return ExitCode::SUCCESS;
    }
    // A remote apply connects only after single-threaded startup has
    // finished normalizing the environment. Older controllers omit this.
    #[cfg(unix)]
    let _remote_progress = std::env::var_os("__MISE_CLX_SSH")
        .filter(|_| cli::progress_label(&early_args) == Some("mise bootstrap"))
        .and_then(|socket| {
            env::remove_var("__MISE_CLX_SSH");
            let sender = mise_ui::remote_progress::Sender::connect(socket.as_ref()).ok()?;
            clx::execution::protocol::attach().then_some(sender)
        });
    #[cfg(unix)]
    let terminal = terminal_host(&early_args);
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
    #[cfg(unix)]
    if let Some(terminal) = terminal {
        terminal.finish(
            result
                .as_ref()
                .err()
                .map_or(0, |err| exit::requested_exit_code(err).unwrap_or(1)),
        );
    }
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
                let rendered = make_renderer(Mode::Verbose).render(&err);
                safe_eprintln!("{rendered}");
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

fn color_choice() -> ColorChoice {
    match *env::CLICOLOR {
        Some(false) => ColorChoice::Never,
        Some(true) => ColorChoice::Always,
        None => ColorChoice::Auto,
    }
}

fn make_renderer(mode: Mode) -> Renderer {
    Renderer::new()
        .mode(mode)
        .color(color_choice())
        .redactor(mise_util::redactions::redact_output)
        .footer(format!("Version: {}", *VERSION))
}

async fn main_() -> jdx_err::Result<()> {
    let _downloads = http::InvocationDownloads;
    measure!("main", {
        let args = env::args_safe();
        match Cli::run(&args).await {
            Ok(()) => Ok(()),
            Err(err) => handle_err(err),
        }?;
    });
    if let Some(mpr) = MultiProgressReport::try_get() {
        mpr.stop()?;
    }
    Ok(())
}

fn handle_err(err: Report) -> jdx_err::Result<()> {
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
    // Not `err.is_broken_pipe()`: a connection or a command that breaks a pipe is a failure.
    if mise_util::output::is_output_closed(&err) {
        return Ok(());
    }
    if is_interrupted_io_error(&err) {
        stop_multi_progress();
        return Err(request_exit(130));
    }

    // Render source-span diagnostics (such as TOML parse errors) with snippets directly.
    if !err.labels().is_empty() {
        let mode = if *env::MISE_FRIENDLY_ERROR {
            Mode::Friendly
        } else {
            Mode::Verbose
        };
        safe_eprintln!("{}", make_renderer(mode).render(&err));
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
    if !async_backtrace.trim().is_empty() {
        return Err(err.verbose_section("Async Tasks", async_backtrace));
    }
    Err(err)
}

fn show_github_rate_limit_err(err: &Report) {
    let msg = format!("{err:#}");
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
    for help in err.help_messages() {
        error!("help: {help}");
    }
    for note in err.notes() {
        error!("note: {note}");
    }
    error!("Version: {}", *VERSION);
    let msg = ui::style::edim("Run with --verbose or MISE_VERBOSE=1 for more information");
    error!("{msg}");
}

fn is_interrupted_io_error(err: &Report) -> bool {
    err.is_cancelled()
}

fn stop_multi_progress() {
    if let Some(mpr) = MultiProgressReport::try_get() {
        let _ = mpr.stop();
    }
}

static ASYNC_PANIC_OCCURRED: AtomicBool = AtomicBool::new(false);

fn install_panic_hook() {
    PanicHook::new()
        .app("mise", VERSION.to_string())
        .issues_url("https://github.com/jdx/mise/issues")
        .color(color_choice())
        .on_panic(|| {
            // Serious release builds abort after this hook returns, so destructors
            // and catch_unwind cleanup will not run. Terminate registered child
            // process trees synchronously while we still can.
            #[cfg(panic = "abort")]
            cmd::kill_all_on_panic();
        })
        .extra_section(|_| {
            if tokio::runtime::Handle::try_current().is_ok()
                && !ASYNC_PANIC_OCCURRED.swap(true, Ordering::SeqCst)
            {
                let mut bt_buffer = String::new();
                if let Some(bt) = async_backtrace::backtrace() {
                    for (index, loc) in bt.iter().enumerate() {
                        bt_buffer.push_str(&format!("{index:3}: {loc:?}\n"));
                    }
                } else {
                    bt_buffer.push_str("[no accessible async backtrace]\n");
                }
                // An aborting panic cannot wait for every running task to reach a
                // frame boundary: some may be blocked on the panicking task, and
                // the process must return from this hook to reach abort.
                let all = async_backtrace::taskdump_tree(cfg!(panic = "unwind"));
                Some((
                    "Async Backtrace".to_string(),
                    format!("{bt_buffer}\n------- TASK DUMP TREE -------\n{all}"),
                ))
            } else {
                None
            }
        })
        .redactor(mise_util::redactions::redact_output)
        .install();
}

#[cfg(test)]
mod tests {
    use super::*;
    use jdx_err::err;

    #[test]
    fn detects_interrupted_io_error() {
        assert!(is_interrupted_io_error(&err!(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "user cancelled"
        ))));
        assert!(!is_interrupted_io_error(&err!(std::io::Error::other(
            "user cancelled"
        ))));
    }
}
