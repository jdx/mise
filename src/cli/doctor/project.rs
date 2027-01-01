use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use futures_util::{StreamExt, stream};
use jdx_err::{Result, WrapErr, bail};
use serde::Serialize;
use tokio::sync::watch;

use crate::cmd::{CmdLineRunner, IsolatedCapture};
use crate::config::config_file::ConfigFile;
use crate::config::doctor::DoctorCheck;
use crate::config::{Config, Settings, SettingsExt};
use crate::env_diff::EnvMap;
use crate::toolset::{ResolveOptions, ToolsetBuilder};
use crate::ui::style;
use mise_util::redactions::{redact_output, redact_output_by_line, redact_unfinished_output};

/// Run the project's diagnostic checks
///
/// Checks are declared in `[doctor.checks.<name>]` tables in mise.toml. Each command
/// runs with the project's installed tools and environment. Checks should inspect
/// state; mise does not sandbox them or run their suggested remedies. The report
/// shows the output of a failed check only if the check sets `show_output = true`.
/// Exits with status 1 when a check fails. See
/// https://mise.jdx.dev/configuration/project-diagnostics.html.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example(
        "mise doctor project",
        help = "Run every check and report pass or fail"
    ),
    example("mise doctor project --json", help = "Print the report as JSON")
)]
pub(crate) struct Project {
    /// Output the complete report as JSON
    #[usage(long, short = 'J')]
    json: bool,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Status {
    Pass,
    Fail,
    Error,
    Skipped,
    Blocked,
}

#[derive(Debug, Serialize)]
struct CheckResult {
    name: String,
    description: Option<String>,
    source: Option<PathBuf>,
    status: Status,
    message: Option<String>,
    /// Only for a failed check with `show_output` that wrote something.
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    output: Option<ShownOutput>,
    hint: Option<String>,
}

/// What a failed check wrote: stdout, then stderr.
#[derive(Debug, Serialize, PartialEq, Eq)]
struct ShownOutput {
    output: String,
    /// Whether `output` is only the end of it.
    output_truncated: bool,
}

/// How much of a failed check's output the report shows, in bytes.
const SHOWN_OUTPUT: usize = 8 * 1024;

#[derive(Debug, Default, Serialize)]
struct Report {
    errors: Vec<String>,
    checks: Vec<CheckResult>,
}

impl Project {
    pub(crate) async fn run(self, parent_json: bool) -> Result<()> {
        mise_util::output::ignore_closed();
        // SIGINT already cancels the command future in Cli::run. Handle the
        // other normal supervisor shutdown signals here as well, so dropping
        // the bounded runner closes its owned group even under a nested task.
        // Signals the parent chose to ignore (for example SIGHUP under nohup)
        // stay ignored: registering a handler would otherwise replace SIG_IGN.
        #[cfg(unix)]
        let result = {
            let mut terminate = shutdown_signal(nix::libc::SIGTERM)?;
            let mut hangup = shutdown_signal(nix::libc::SIGHUP)?;
            tokio::select! {
                result = self.check() => result,
                _ = recv_or_pending(&mut terminate) => return Err(crate::request_exit(143)),
                _ = recv_or_pending(&mut hangup) => return Err(crate::request_exit(129)),
            }
        };
        #[cfg(not(unix))]
        let result = self.check().await;
        let report = match result {
            Ok(report) => report,
            Err(err) => Report {
                checks: vec![],
                errors: vec![format!("{err:#}")],
            },
        };
        // Check names, descriptions and messages come from config and command
        // output; both forms are printed outside the logger.
        if self.json || parent_json {
            let report = mise_util::redactions::redact_json(serde_json::to_value(&report)?);
            miseprintln!("{}", serde_json::to_string_pretty(&report)?);
        } else if report.checks.is_empty() && report.errors.is_empty() {
            miseprintln!("No project checks configured. Add [doctor.checks.<name>] to mise.toml.");
        } else {
            let print = |line: String| -> Result<()> {
                miseprintln!("{}", redact_output(&line));
                Ok(())
            };
            for error in &report.errors {
                print(format!("{} {error}", style::nred("ERROR").bold()))?;
            }
            for check in &report.checks {
                let status = match check.status {
                    Status::Pass => style::nstyle("PASS").green().bold(),
                    Status::Fail => style::nred("FAIL").bold(),
                    Status::Error => style::nred("ERROR").bold(),
                    Status::Skipped => style::ndim("SKIP"),
                    Status::Blocked => style::nyellow("BLOCKED").bold(),
                };
                print(format!(
                    "{status} {}: {}",
                    style::nbold(&check.name),
                    check.description.as_deref().unwrap_or(&check.name)
                ))?;
                if let Some(message) = &check.message {
                    print(format!("  {}", style::ndim(message)))?;
                }
                if let Some(shown) = &check.output {
                    let label = if shown.output_truncated {
                        "output (only the end):"
                    } else {
                        "output:"
                    };
                    print(format!("  {}", style::nyellow(label)))?;
                    for line in shown.output.lines() {
                        print(format!("    {line}"))?;
                    }
                }
                if matches!(check.status, Status::Fail | Status::Error)
                    && let Some(hint) = &check.hint
                {
                    print(format!("  {} {hint}", style::nyellow("hint:")))?;
                }
            }
            // Setup errors leave no checks to count; their ERROR lines are the report.
            if !report.checks.is_empty() {
                let failed = report
                    .checks
                    .iter()
                    .filter(|c| matches!(c.status, Status::Fail | Status::Error))
                    .count();
                let passed = report
                    .checks
                    .iter()
                    .filter(|c| matches!(c.status, Status::Pass))
                    .count();
                let skipped = report.checks.len() - passed - failed;
                let mut summary = format!("{passed} passed, {failed} failed");
                if skipped > 0 {
                    summary.push_str(&format!(", {skipped} skipped"));
                }
                miseprintln!();
                if failed > 0 || !report.errors.is_empty() {
                    miseprintln!("{}", style::nred(summary).bold());
                } else {
                    miseprintln!("{}", style::nstyle(summary).green());
                }
            }
        }
        if !report.errors.is_empty()
            || report
                .checks
                .iter()
                .any(|check| matches!(check.status, Status::Fail | Status::Error))
        {
            return Err(crate::request_exit(1));
        }
        Ok(())
    }

    async fn check(&self) -> Result<Report> {
        let config = Config::get().await?;
        let mut checks = BTreeMap::new();
        // Config files are ordered from highest to lowest precedence. Replace
        // whole named checks so a local command cannot inherit a stale remedy.
        for (path, cf) in config.config_files.iter().rev() {
            let declared = cf.doctor_config().checks;
            if declared.is_empty() {
                continue;
            }
            // Match task conventions: project configuration (including a
            // mise.toml directly in $HOME) anchors at its config root, while
            // global and system configuration use the invocation directory.
            let root = if cf.provenance().scope().is_project() {
                cf.config_root()
            } else {
                std::env::current_dir()?
            };
            for (name, check) in declared {
                // A bad template only fails its own check, and only where it applies.
                let rendered = if crate::config::doctor::applies(&check) {
                    cf.render_doctor_check(&check).map_err(|e| format!("{e:#}"))
                } else {
                    Ok(check.clone())
                };
                checks.insert(
                    name,
                    CheckEntry {
                        source: path.clone(),
                        root: root.clone(),
                        config_file: cf.clone(),
                        check,
                        rendered,
                    },
                );
            }
        }
        let mut report = Report::default();
        if checks.is_empty() {
            return Ok(report);
        }
        // No tool installation, task dependencies, or task hooks are run here.
        // Preserve every declared check even if building the toolset fails.
        let environment = async {
            if !checks
                .values()
                .any(|entry| crate::config::doctor::applies(&entry.check))
            {
                return Ok(EnvMap::default());
            }
            Settings::ensure_not_safe("Running project diagnostic commands")?;
            let toolset = ToolsetBuilder::new()
                .with_resolve_options(ResolveOptions {
                    offline: true,
                    ..Default::default()
                })
                .build(&config)
                .await?;
            toolset.full_env(&config).await
        }
        .await;
        let order = dependency_order(&checks)?;
        // Each check publishes its status. Every check is admitted at once
        // and waits for its dependencies without holding anything; only running a
        // command takes one of the `jobs` permits, so a waiting check never keeps a
        // ready one from starting.
        let permits = tokio::sync::Semaphore::new(crate::jobs::normalize(Settings::get().jobs));
        // Declared before the stream of checks, so it is dropped after them.
        let renderer = Renderer::new();
        let total = order.len();
        let outcomes: BTreeMap<String, watch::Sender<Option<Status>>> = order
            .iter()
            .map(|name| (name.clone(), watch::channel(None).0))
            .collect();
        let ordered = order
            .into_iter()
            .map(|name| {
                let entry = checks.remove(&name).expect("ordered from checks");
                (name, entry)
            })
            .collect::<Vec<_>>();
        report.checks = stream::iter(ordered)
            .map(|(name, entry)| {
                let environment = &environment;
                let config = &config;
                let outcomes = &outcomes;
                let permits = &permits;
                let renderer = &renderer;
                async move {
                    let CheckEntry {
                        source,
                        root,
                        config_file,
                        check,
                        rendered,
                    } = entry;
                    let (check, render_error) = match rendered {
                        Ok(check) => (check, None),
                        Err(err) => (check, Some(err)),
                    };
                    let mut result = CheckResult {
                        name,
                        description: check.description.clone(),
                        source: Some(source),
                        status: Status::Pass,
                        message: None,
                        output: None,
                        hint: check.hint.clone(),
                    };
                    // A check excluded by `os` is skipped without waiting on anything.
                    let applies = crate::config::doctor::applies(&check);
                    // A dependency that did not pass outranks a skipped one, wherever each
                    // is listed, so keep looking after a skipped one.
                    let mut unmet = None;
                    for dep in check.depends.iter().filter(|_| applies) {
                        let mut rx = outcomes[dep].subscribe();
                        let status = rx.wait_for(|v| v.is_some()).await.ok().and_then(|v| *v);
                        match status {
                            Some(Status::Pass) => {}
                            Some(Status::Skipped) => {
                                unmet.get_or_insert((
                                    Status::Skipped,
                                    format!("Skipped: dependency {dep} was skipped"),
                                ));
                            }
                            _ => {
                                unmet = Some((
                                    Status::Blocked,
                                    format!("Blocked: dependency {dep} did not pass"),
                                ));
                                break;
                            }
                        }
                    }
                    if let Some((status, message)) = unmet {
                        result.status = status;
                        result.message = Some(message);
                    } else if let Some(err) = render_error {
                        result.status = Status::Error;
                        result.message = Some(err);
                    } else if !applies {
                        result.status = Status::Skipped;
                        result.message =
                            Some("Check does not apply to this operating system".into());
                    } else {
                        match environment {
                            Ok(environment) => match async {
                                let _permit = permits.acquire().await?;
                                run_check(&check, &config_file, renderer, &root, environment).await
                            }
                            .await
                            {
                                Ok((status, message, output)) => {
                                    result.status = status;
                                    result.message = message;
                                    result.output = output;
                                }
                                Err(err) => {
                                    result.status = Status::Error;
                                    result.message = Some(format!("{err:#}"));
                                }
                            },
                            Err(err) => {
                                result.status = Status::Error;
                                result.message =
                                    Some(format!("Unable to prepare project environment: {err:#}"));
                            }
                        }
                    }
                    outcomes[&result.name].send_replace(Some(result.status));
                    result.message = result.message.map(|message| config.redact(&message));
                    result.hint = result.hint.map(|hint| config.redact(&hint));
                    result.description = result
                        .description
                        .map(|description| config.redact(&description));
                    result
                }
            })
            // Unordered so a slow probe does not hold back the others; the report
            // is sorted by name afterwards.
            .buffer_unordered(total)
            .collect()
            .await;
        report.checks.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(report)
    }
}

struct CheckEntry {
    source: PathBuf,
    root: PathBuf,
    /// The declaring file, whose context the check's commands are rendered with.
    config_file: Arc<dyn ConfigFile>,
    check: DoctorCheck,
    /// `check` with its description and hint rendered.
    rendered: Result<DoctorCheck, String>,
}

/// Check names with every check after the checks it depends on. Rejects unknown
/// dependencies and cycles, since either would leave a check waiting forever.
fn dependency_order(checks: &BTreeMap<String, CheckEntry>) -> Result<Vec<String>> {
    for (name, entry) in checks {
        for dep in &entry.check.depends {
            if !checks.contains_key(dep) {
                bail!("Check {name} depends on unknown check {dep}");
            }
        }
    }
    let mut order = Vec::with_capacity(checks.len());
    let mut done = std::collections::BTreeSet::new();
    while order.len() < checks.len() {
        let ready = checks
            .iter()
            .filter(|(name, entry)| {
                !done.contains(*name) && entry.check.depends.iter().all(|dep| done.contains(dep))
            })
            .map(|(name, _)| name.clone())
            .collect::<Vec<_>>();
        if ready.is_empty() {
            let cyclic = checks
                .keys()
                .filter(|name| !done.contains(*name))
                .cloned()
                .collect::<Vec<_>>();
            bail!(
                "Checks have a dependency cycle involving: {}",
                cyclic.join(", ")
            );
        }
        done.extend(ready.iter().cloned());
        order.extend(ready);
    }
    Ok(order)
}

/// Run the check's `skip_if`, if it has one, then its `run` unless that says to skip.
///
/// Each command is rendered only when it is due: a template can run commands of its own, and
/// the `run` of a skipped check may use a value that is missing where the check does not apply.
///
/// The output is there only when `run` failed and the check has `show_output`.
async fn run_check(
    check: &DoctorCheck,
    config_file: &Arc<dyn ConfigFile>,
    renderer: &Renderer,
    root: &Path,
    environment: &EnvMap,
) -> Result<(Status, Option<String>, Option<ShownOutput>)> {
    if let Some(skip_if) = &check.skip_if {
        let skip_if = renderer.render(config_file, skip_if).await?;
        if skip_if.trim().is_empty() {
            bail!("Check skip_if must not be empty");
        }
        let status = run_command(check, &skip_if, root, environment)
            .await
            .and_then(|capture| capture.status)
            .wrap_err("skip_if failed")?;
        if status.success() {
            let message = "skip_if condition met".into();
            return Ok((Status::Skipped, Some(message), None));
        }
        // Like a task's `skip_if`: any exit status is an answer, but a command ended by a
        // signal gave none.
        if status.code().is_none() {
            bail!("skip_if failed: command ended with {status}");
        }
    }
    let run = renderer.render(config_file, &check.run).await?;
    if run.trim().is_empty() {
        bail!("Check command must not be empty");
    }
    let capture = run_command(check, &run, root, environment).await?;
    let (status, message) = match &capture.status {
        Ok(status) if status.success() => return Ok((Status::Pass, None, None)),
        Ok(status) => (Status::Fail, format!("Command exited with {status}")),
        // The command started, but mise had to stop it.
        Err(err) => (Status::Error, format!("{err:#}")),
    };
    let output = check.show_output.then(|| shown_output(&capture)).flatten();
    Ok((status, Some(message), output))
}

/// The output of a failed check as the report shows it, or None when it wrote no text.
fn shown_output(capture: &IsolatedCapture) -> Option<ShownOutput> {
    // A command that was stopped can have been in the middle of a secret.
    let finished = matches!(&capture.status, Ok(status) if status.code().is_some());
    // Each on its own, so that a secret at the end of stdout is not hidden by stderr.
    let text = [&capture.stdout, &capture.stderr]
        .map(|stream| printable_output(stream, finished))
        .into_iter()
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if text.is_empty() {
        return None;
    }
    // Cut only once it is redacted, so that no part of a secret is left.
    let (output, output_truncated) = last_lines(&text, SHOWN_OUTPUT);
    Some(ShownOutput {
        output: output.to_string(),
        output_truncated,
    })
}

/// The text of one stream without secrets and without anything that controls a terminal.
/// Every line break is a `\n`, and there are no blank lines around it.
fn printable_output(stream: &[u8], finished: bool) -> String {
    let text = String::from_utf8_lossy(stream);
    let (text, redact): (&str, fn(&str) -> String) = if finished {
        (&text, redact_output_by_line)
    } else {
        // A character that was cut in half would hide the start of a secret before it.
        let text = text.trim_end_matches(char::REPLACEMENT_CHARACTER);
        (text, redact_unfinished_output)
    };
    // As written, since a secret can have characters that are removed here, and again after,
    // since removing them can join the parts of one.
    let text = redact(text);
    let text = console::strip_ansi_codes(&text)
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace(|c: char| c.is_control() && !matches!(c, '\n' | '\t'), "");
    let text = redact(&text);
    let text = text.trim_end();
    // Keep the indentation of the first line.
    let blank = text.len() - text.trim_start().len();
    let start = text[..blank].rfind('\n').map_or(0, |i| i + 1);
    text[start..].to_string()
}

/// The last lines of `text` that fit into `max` bytes, or the end of the last line if not even
/// that one does, and whether something is missing.
fn last_lines(text: &str, max: usize) -> (&str, bool) {
    let Some(cut) = text.len().checked_sub(max).filter(|&cut| cut > 0) else {
        return (text, false);
    };
    let cut = text.ceil_char_boundary(cut);
    let end = &text[cut..];
    if text[..cut].ends_with('\n') {
        return (end, true);
    }
    (end.split_once('\n').map_or(end, |(_, whole)| whole), true)
}

/// Renders checks' commands off the async thread, since a template's `exec` blocks and would
/// hold up the checks running alongside.
///
/// Dropping it waits for the renders still going: nothing else would stop the command `exec`
/// started, and it must not outlive mise. One value serves the whole run and outlives the
/// checks, so a shutdown signal stops all of them before anything waits.
struct Renderer {
    /// Cloned into each render. `None` only while dropping.
    rendering: Option<mpsc::Sender<()>>,
    /// Disconnects once every clone of `rendering` is gone.
    finished: Mutex<mpsc::Receiver<()>>,
}

impl Renderer {
    fn new() -> Self {
        let (rendering, finished) = mpsc::channel();
        Self {
            rendering: Some(rendering),
            finished: Mutex::new(finished),
        }
    }

    async fn render(&self, config_file: &Arc<dyn ConfigFile>, command: &str) -> Result<String> {
        let rendering = self.rendering.clone();
        let config_file = config_file.clone();
        let command = command.to_string();
        tokio::task::spawn_blocking(move || {
            let _rendering = rendering;
            config_file.render_doctor_command(&command)
        })
        .await?
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        self.rendering = None;
        if let Ok(finished) = self.finished.get_mut() {
            let _ = finished.recv();
        }
    }
}

/// Run one of the check's commands with its shell, directory and timeout.
async fn run_command(
    check: &DoctorCheck,
    command: &str,
    root: &Path,
    environment: &EnvMap,
) -> Result<IsolatedCapture> {
    let timeout = check
        .timeout
        .as_deref()
        .map(crate::duration::parse_duration)
        .transpose()?
        .unwrap_or(Duration::from_secs(10));
    if timeout.is_zero() {
        bail!("Check timeout must be greater than zero");
    }
    let mut shell = match &check.shell {
        Some(shell) => crate::path::split_shell_command(shell)?,
        None => Settings::get().default_inline_shell()?,
    };
    Settings::get().maybe_no_profile(&mut shell);
    let Some((program, args)) = shell
        .split_first()
        .filter(|(program, _)| !program.trim().is_empty())
    else {
        bail!("Check shell must not be empty");
    };
    CmdLineRunner::new(program)
        .cmd_body_args(args, command)
        .current_dir(
            check
                .dir
                .as_ref()
                .map(|dir| root.join(crate::file::replace_path(dir)))
                .unwrap_or_else(|| root.to_path_buf()),
        )
        .env_clear()
        .envs(environment)
        .with_timeout(timeout)
        .capture_isolated(64 * 1024)
        .await
}

/// Subscribe to a shutdown signal unless the process inherited it as ignored.
#[cfg(unix)]
fn shutdown_signal(signum: i32) -> Result<Option<tokio::signal::unix::Signal>> {
    use tokio::signal::unix::{SignalKind, signal};
    // SAFETY: a null new action only queries the current disposition; `old`
    // is a valid, zeroed sigaction that the kernel fills in.
    let ignored = unsafe {
        let mut old: nix::libc::sigaction = std::mem::zeroed();
        nix::libc::sigaction(signum, std::ptr::null(), &mut old) == 0
            && old.sa_sigaction == nix::libc::SIG_IGN
    };
    if ignored {
        return Ok(None);
    }
    Ok(Some(signal(SignalKind::from_raw(signum))?))
}

#[cfg(unix)]
async fn recv_or_pending(signal: &mut Option<tokio::signal::unix::Signal>) {
    match signal {
        Some(signal) => {
            signal.recv().await;
        }
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn printable_output_has_only_text() {
        let text = |stream: &[u8]| printable_output(stream, true);
        assert_eq!(text(b"\n  a\n\tb\n\n"), "  a\n\tb");
        assert_eq!(text(b"a\r\nb\rc"), "a\nb\nc");
        assert_eq!(text(b"\x1b[31mred\x1b[0m\x1b[2K\x07\x00!"), "red!");
        assert_eq!(text(b"\x1b]0;title\x07name"), "name");
        assert_eq!(text(b"caf\xe9 \xff"), "caf\u{fffd} \u{fffd}");
        assert_eq!(text(b" \n\0\n"), "");
        // Half a character at the end of a command that was stopped.
        assert_eq!(printable_output(b"caf\xc3", false), "caf");
    }

    #[test]
    fn last_lines_keeps_whole_lines_of_the_end() {
        assert_eq!(last_lines("one\ntwo", 7), ("one\ntwo", false));
        assert_eq!(last_lines("one\ntwo", 6), ("two", true));
        assert_eq!(last_lines("one\ntwo", 3), ("two", true));
        assert_eq!(last_lines("one\ntwo", 2), ("wo", true));
        assert_eq!(last_lines("ééé", 3), ("é", true));
        assert_eq!(last_lines("", 3), ("", false));
    }
}
