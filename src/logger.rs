use crate::config::{Settings, SettingsExt};
use jdx_err::Result;
use std::collections::HashSet;
use std::fs::{File, OpenOptions, create_dir_all};
use std::path::Path;
use std::sync::{LazyLock, Mutex};
use std::thread;
use std::{io::Write, sync::OnceLock};

use crate::{env, ui};
use log::{Level, LevelFilter, Metadata, Record};
use mise_ui::multi_progress_report::print_above_progress;

#[derive(Debug)]
struct Logger {
    /// `MISE_LOG_FILE_LEVEL`. Unset, the file follows the terminal's level.
    file_level: Option<LevelFilter>,
    log_file: Option<Mutex<File>>,
}

/// Root crate names of third-party dependencies that emit very noisy debug
/// and trace logs (often per HTTP/2 frame, per socket read, etc.) and would
/// otherwise overwhelm `-v`/`-vv` output. Debug and Trace records from these
/// crates are dropped entirely unless `MISE_LOG_VERBOSE_DEPS=1` is set.
/// Info/Warn/Error still pass through — those are rare and worth seeing.
static NOISY_DEP_TARGETS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    [
        "h2",
        "hyper",
        "hyper_util",
        "mio",
        "reqwest",
        "rustls",
        "tokio_util",
        "tower",
        "want",
    ]
    .into_iter()
    .collect()
});

fn is_noisy_dep_target(target: &str) -> bool {
    // `log` targets default to the module path (e.g. "h2::proto::streams").
    // Match on the crate-root segment so we don't accidentally match an
    // unrelated crate whose name happens to start with one of ours
    // (e.g. "h2extra") — zero allocation: just splits the input slice.
    let root = target.split_once("::").map_or(target, |(r, _)| r);
    NOISY_DEP_TARGETS.contains(root)
}

impl log::Log for Logger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        metadata.level() <= self.max_level(env::term_log_level())
    }

    fn log(&self, record: &Record) {
        // Drop Debug/Trace spam from noisy third-party crates (e.g. h2 logging
        // every received DATA frame) regardless of terminal/file level. Opt
        // back in with MISE_LOG_VERBOSE_DEPS=1.
        if matches!(record.level(), Level::Debug | Level::Trace)
            && !*env::MISE_LOG_VERBOSE_DEPS
            && is_noisy_dep_target(record.target())
        {
            return;
        }

        // iroh's info spans include every UDP send and its addresses.
        if record.level() >= Level::Info
            && !*env::MISE_LOG_VERBOSE_DEPS
            && matches!(
                record
                    .module_path()
                    .unwrap_or(record.target())
                    .split("::")
                    .next(),
                Some("iroh" | "iroh_relay" | "iroh_dns" | "noq" | "noq_proto")
            )
        {
            return;
        }
        let term_level = env::term_log_level();
        let file_level = self.file_level(term_level);
        let will_log_file = record.level() <= file_level;
        let will_log_term = record.level() <= term_level;

        if !will_log_file && !will_log_term {
            return;
        }

        // Redact once for all outputs (Aho-Corasick makes this efficient)
        let args = record.args().to_string();
        // Credentials embedded in a URL are never registered as secrets, so
        // `DEBUG GET https://user:token@host` and `DEBUG ARGS:` would print them,
        // in the userinfo or in a query parameter such as `?private_token=`.
        // Not Config::redact: the global redactor is seeded with inherited
        // secrets, so records logged before Config loads are redacted too.
        let args = mise_util::redactions::redact_output(&args);

        if will_log_file && let Some(log_file) = &self.log_file {
            let mut log_file = log_file.lock().unwrap();
            let out = self.render(record, file_level, &args);
            if !out.is_empty() {
                let _ = writeln!(log_file, "{}", console::strip_ansi_codes(&out));
            }
        }
        if will_log_term {
            let out = self.render(record, term_level, &args);
            if !out.is_empty() {
                // Not a bare clx pause/resume: that would restart progress over a
                // sudo or confirmation prompt that had paused it.
                print_above_progress(|| safe_eprintln!("{out}"));
            }
        }
    }

    fn flush(&self) {}
}

impl Logger {
    fn init(file_level: Option<LevelFilter>) -> Self {
        let mut logger = Logger {
            file_level,
            log_file: None,
        };

        if !Settings::is_package_query()
            && let Some(log_file) = &*env::MISE_LOG_FILE
        {
            if let Ok(log_file) = init_log_file(log_file) {
                logger.log_file = Some(Mutex::new(log_file));
            } else {
                safe_eprintln!("mise: could not open log file: {log_file:?}");
            }
        }

        logger
    }

    /// The level the log file records, which is `Off` when no file is open.
    fn file_level(&self, term_level: LevelFilter) -> LevelFilter {
        match self.log_file {
            Some(_) => self.file_level.unwrap_or(term_level),
            None => LevelFilter::Off,
        }
    }

    /// The most verbose level any output wants.
    fn max_level(&self, term_level: LevelFilter) -> LevelFilter {
        std::cmp::max(term_level, self.file_level(term_level))
    }

    /// Puts a terminal level in force. The `log` macros drop records above the global maximum
    /// before the logger sees them, so that has to cover the log file as well.
    fn set_term_level(&self, term_level: LevelFilter) {
        env::set_term_log_level(term_level);
        log::set_max_level(self.max_level(term_level));
    }

    fn render(&self, record: &Record, level: LevelFilter, args: &str) -> String {
        match level {
            LevelFilter::Off => "".to_string(),
            LevelFilter::Trace => {
                let level = record.level();
                let file = record.file().unwrap_or("<unknown>");
                if level == LevelFilter::Trace && file.contains("/expr-lang") {
                    return "".to_string();
                };
                let meta = ui::style::edim(format!(
                    "{thread_id:>2} [{file}:{line}]",
                    thread_id = thread_id(),
                    line = record.line().unwrap_or(0),
                ));
                format!("{level} {meta} {args}", level = self.styled_level(level),)
            }
            LevelFilter::Debug => {
                format!("{level} {args}", level = self.styled_level(record.level()),)
            }
            _ => {
                let mise = match record.level() {
                    Level::Error => ui::style::ered("mise"),
                    Level::Warn => ui::style::eyellow("mise"),
                    _ => ui::style::edim("mise"),
                };
                match record.level() {
                    Level::Info => format!("{mise} {args}"),
                    _ => format!(
                        "{mise} {level} {args}",
                        level = self.styled_level(record.level()),
                    ),
                }
            }
        }
    }

    fn styled_level(&self, level: Level) -> String {
        let level = match level {
            Level::Error => ui::style::ered("ERROR").to_string(),
            Level::Warn => ui::style::eyellow("WARN").to_string(),
            Level::Info => ui::style::ecyan("INFO").to_string(),
            Level::Debug => ui::style::emagenta("DEBUG").to_string(),
            Level::Trace => ui::style::edim("TRACE").to_string(),
        };
        console::pad_str(&level, 5, console::Alignment::Left, None).to_string()
    }
}

pub(crate) fn thread_id() -> String {
    let id = format!("{:?}", thread::current().id());
    let id = id.replace("ThreadId(", "");
    id.replace(")", "")
}

pub fn init() {
    static LOGGER: OnceLock<Logger> = OnceLock::new();
    let settings = Settings::try_get();
    if let Some(logger) = LOGGER.get() {
        // Re-init. A settings build that failed says nothing about the level, so the default is the
        // wrong answer here: `quiet` resolves to `log_level = "error"` inside `try_get`, and
        // resetting to `info` would *raise* the bar and let the warnings flushed below through.
        //
        // The parsed CLI flags are the exception. Once they are part of the build it can keep
        // failing — `--cd` naming a directory that `validate_cd_path` accepts but the `chdir`
        // refuses is the case `Cli::run` propagates — and then no later build succeeds either, so
        // waiting for one would mean `--quiet` never applying to this run at all. `cli_log_level`
        // reads the flags without a build, and answers `None` when they say nothing about
        // verbosity — then the level in force came from a build that could see the config files,
        // and is still the better answer.
        let term_level = match &settings {
            Ok(settings) => Some(settings.log_level()),
            Err(_) => Settings::cli_log_level(),
        };
        if let Some(term_level) = term_level {
            logger.set_term_level(term_level);
        }
    } else {
        // First init: nothing is in force yet, so the default is all there is. A logger at `info`
        // beats no logger at all — a warning printed too loudly still beats one that vanishes.
        let term_level = match settings {
            Ok(settings) => settings.log_level(),
            Err(_) => Settings::cli_log_level().unwrap_or(LevelFilter::Info),
        };
        let logger = LOGGER.get_or_init(|| Logger::init(*env::MISE_LOG_FILE_LEVEL));
        if let Err(err) = log::set_logger(logger) {
            safe_eprintln!("mise: could not initialize logger: {err}");
        }
        logger.set_term_level(term_level);
    }
    Settings::flush_pending_warnings();
}

fn init_log_file(log_file: &Path) -> Result<File> {
    if let Some(log_dir) = log_file.parent() {
        create_dir_all(log_dir)?;
    }
    Ok(OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_file)?)
}

#[cfg(test)]
mod tests {
    use crate::config::Config;

    use super::*;

    #[tokio::test]
    async fn test_init() {
        let _config = Config::get().await.unwrap();
        init();
    }
}
