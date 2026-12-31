use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};

use jdx_err::{Result, WrapErr};

use crate::system::history::OperationScope;
use crate::system::history::local;
use crate::system::history::scope::CaptureAlive;
use crate::system::history::store::{OperationKind, Summary};

/// Run a command and save tracked files before and after it
///
/// Runs the command with your terminal and environment and saves a checkpoint
/// before and after it, even when the command fails or changes nothing, so
/// `mise dot undo` can reverse what it did to your tracked files. Edits you
/// make while it runs are part of the same operation. Packages, services, and
/// other system changes are not recorded and cannot be undone. If saving
/// fails, mise warns and still exits with the command's status.
///
/// Files tracked with `mode = "track-local"` are recorded as an operation of
/// their own in the local-only history: `mise dot --local history diff
/// --operation` shows what the command changed in them. To reverse that, pass
/// the operation's checkpoint to `mise dot --local undo`: with no reference,
/// undo reverses the newest operation that changed a file, which is an earlier
/// one when the command changed no local-only file.
#[derive(Debug, usage_rs::Args)]
#[usage(
    example(
        "mise dot capture -- brew upgrade",
        help = "Record what an upgrade changes"
    ),
    example(
        "mise dot capture --label \"theme switch\" -- ./switch-theme.sh",
        help = "Label the operation in history"
    )
)]
pub(crate) struct DotfilesCapture {
    /// Describe this operation in history
    #[usage(long, value_name = "LABEL")]
    label: Option<String>,

    /// Command and arguments to run, after --
    #[usage(double_dash = "required", required = true)]
    command: Vec<String>,
}

impl DotfilesCapture {
    pub(crate) async fn run(self) -> Result<()> {
        // Let the child observe terminal signals and preserve its exit status
        // while the outcome checkpoint finishes, like `mise run` does.
        crate::ui::ctrlc::exit_on_ctrl_c(false);
        if local::holding() {
            return self.hold().await;
        }
        let (program, args) = self
            .command
            .split_first()
            .ok_or_else(|| jdx_err::err!("provide a command after --"))?;
        let scope = self.begin().await;
        let alive = alive(scope.as_ref()).await;
        let local_capture = LocalCapture::begin(self.label.as_deref(), &self.command).await;
        let mut command = Command::new(program);
        command.args(args);
        // under `mise dot --local`, the command runs with the state
        // directory it was given, never the local-only store's
        local::restore_env(&mut command);
        if let Some(operation) = local_capture
            .as_ref()
            .and_then(|capture| capture.operation.as_deref())
        {
            // a mise the command runs must join the local operation, not
            // wait for the lock this capture holds on that history
            command.env(local::OPERATION_ENV, operation);
        }
        let result = command
            .status()
            .wrap_err_with(|| format!("could not run {program}"));
        let error = match &result {
            Ok(status) if status.success() => None,
            Ok(status) => Some(format!("command exited with {status}")),
            Err(err) => Some(format!("{err:#}")),
        };
        // The last snapshot is next. A mise that a process the command left
        // behind runs from here on saves for itself, after this capture.
        drop(alive);
        self.finish(scope, error.clone()).await;
        if let Some(local_capture) = local_capture {
            local_capture.finish(error.as_deref());
        }
        let status = result?;
        if status.success() {
            Ok(())
        } else {
            Err(crate::request_exit(exit_code(status)))
        }
    }

    /// Opens the operation and takes its protective checkpoint. Never in the
    /// way of the command: a failure only warns.
    async fn begin(&self) -> Option<OperationScope> {
        let scope = match OperationScope::begin_kind(
            OperationKind::Capture,
            "bootstrap dotfiles capture",
            false,
        )
        .await
        {
            Ok(scope) => scope,
            Err(err) => {
                warn!("history: cannot capture this command: {err:#}");
                return None;
            }
        };
        scope.prepare_capture(self.label.as_deref());
        if scope.before().is_none() {
            warn!("history: no protective checkpoint is available for this command");
        }
        Some(scope)
    }

    /// Saves the outcome checkpoint and closes the operation.
    async fn finish(&self, scope: Option<OperationScope>, error: Option<String>) {
        let Some(scope) = scope else {
            return;
        };
        scope.refresh_tracked().await;
        scope.prepare_capture(self.label.as_deref());
        scope.finish(
            error,
            Some(Summary {
                message: self.label.clone(),
            }),
        );
    }

    /// The local-only side of a capture another mise runs (see
    /// [`LocalCapture`]): opens the operation, reports it, and finishes it
    /// once that mise closes this process's stdin, having written how the
    /// command ended (see [`report`]).
    async fn hold(self) -> Result<()> {
        let scope = self.begin().await;
        let alive = alive(scope.as_ref()).await;
        let operation = scope
            .as_ref()
            .and_then(OperationScope::operation_id)
            .unwrap_or_default();
        {
            let mut stdout = mise_util::output::stdout();
            writeln!(stdout, "{READY} {operation}")?;
            stdout.flush()?;
        }
        let mut reported = String::new();
        if std::io::stdin()
            .lock()
            .read_to_string(&mut reported)
            .is_err()
        {
            // a stdin that fails reads as closed with nothing reported
            reported.clear();
        }
        // as in `run`: nothing is left to this capture once it snapshots
        drop(alive);
        self.finish(scope, recorded_error(&reported)).await;
        Ok(())
    }
}

/// Marks the capture that owns `scope`'s operation as running, for a mise
/// its command runs (see [`CaptureAlive`]). Never in the way of the command:
/// a failure only warns, and such a mise then waits for the operation lock.
async fn alive(scope: Option<&OperationScope>) -> Option<CaptureAlive> {
    let operation = scope?.operation_id()?;
    match crate::system::history::scope::hold_capture(&operation, &declared().await) {
        Ok(alive) => Some(alive),
        Err(err) => {
            warn!("history: a save this command runs will wait for the capture: {err:#}");
            None
        }
    }
}

/// The first word of the line a holding capture prints once its operation is
/// open; the operation's id follows when it recorded one.
const READY: &str = "ready";

/// The line a capture writes when the command succeeded.
const SUCCEEDED: &str = "succeeded";

/// What starts the line a capture writes when the command failed; how it
/// failed follows.
const FAILED: &str = "failed ";

/// Recorded when the capture was gone before it wrote either.
const INTERRUPTED: &str = "the capture was interrupted before the command's result was known; changes the command made afterwards are not part of this operation";

/// What a capture writes to the one holding its local-only operation once
/// the command is over: one whole line. A pipe that closes without it means
/// the capture died, which must never read as a command that succeeded.
fn report(error: Option<&str>) -> String {
    match error {
        None => format!("{SUCCEEDED}\n"),
        Some(error) => format!("{FAILED}{}\n", error.replace(['\r', '\n'], " ")),
    }
}

/// The error to record for what was read where a [`report`] was expected:
/// none for a command that succeeded.
fn recorded_error(reported: &str) -> Option<String> {
    let line = reported.strip_suffix('\n');
    if line == Some(SUCCEEDED) {
        return None;
    }
    let error = line
        .and_then(|line| line.strip_prefix(FAILED))
        .unwrap_or(INTERRUPTED);
    Some(error.to_string())
}

/// The local-only history's record of a captured command: a `mise dot
/// capture` in the local scope that holds the operation open there while this
/// process runs the command, so the command stays this process's own child.
struct LocalCapture {
    child: Child,
    stdin: Option<ChildStdin>,
    /// The operation it opened, which a mise the command runs attaches to.
    operation: Option<String>,
}

impl LocalCapture {
    /// Starts recording when this machine's local-only history tracks
    /// anything. Never in the way of the command: a failure only warns.
    async fn begin(label: Option<&str>, command: &[String]) -> Option<Self> {
        if local::active() || !crate::config::Settings::get().history.enabled {
            return None;
        }
        // Inside a capture that holds an operation there, this command is
        // part of that one, as it is of the enclosing shared operation. A
        // save of its own would only wait for the lock that capture holds.
        // A capture that is gone, killed while its command ran on, records
        // nothing more: this one then holds an operation of its own.
        let outlived = match std::env::var(local::OPERATION_ENV) {
            Ok(parent) => {
                // a capture that cannot be asked about counts as running
                if crate::system::history::scope::local_capture_alive(&parent).unwrap_or(true) {
                    return None;
                }
                true
            }
            Err(std::env::VarError::NotPresent) => false,
            // no capture has an id like that
            Err(std::env::VarError::NotUnicode(_)) => true,
        };
        if !declares_local().await {
            return None;
        }
        match Self::spawn(label, command, outlived) {
            Ok(capture) => capture,
            Err(err) => {
                warn!("history: local-only history does not record this command: {err:#}");
                None
            }
        }
    }

    /// `outlived`: this process is the command of a capture that is gone,
    /// whose operation the holder must not take itself to be part of.
    fn spawn(label: Option<&str>, command: &[String], outlived: bool) -> Result<Option<Self>> {
        let mut args = vec!["dot", "capture"];
        if let Some(label) = label {
            args.extend(["--label", label]);
        }
        // only for the process list: a holding capture runs no command
        args.push("--");
        args.extend(command.iter().map(String::as_str));
        let mut holder = local::command(args)?;
        if outlived {
            holder.env_remove(crate::system::history::scope::ENV_VAR);
        }
        let mut child = holder
            .env(local::HOLD_ENV, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .wrap_err("running the local-only history")?;
        let stdin = child.stdin.take();
        let Some(stdout) = child.stdout.take() else {
            jdx_err::bail!("the local-only history's output is not readable");
        };
        let mut stdout = BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            if stdout.read_line(&mut line)? == 0 {
                // it ended before opening anything, and has said why
                drop(stdin);
                let _ = child.wait();
                return Ok(None);
            }
            let mut words = line.split_whitespace();
            if words.next() == Some(READY) {
                let operation = words.next().map(str::to_owned);
                // It prints nothing more, but must never block on a full
                // pipe; nor may this process wait for the pipe to close,
                // which a process it left behind could keep open.
                std::thread::spawn(move || std::io::copy(&mut stdout, &mut std::io::sink()));
                return Ok(Some(Self {
                    child,
                    stdin,
                    operation,
                }));
            }
        }
    }

    /// Has the operation finished, as failed when `error` is set, and waits
    /// for it.
    fn finish(mut self, error: Option<&str>) {
        if let Some(mut stdin) = self.stdin.take() {
            let _ = stdin.write_all(report(error).as_bytes());
            // dropped here: the closed pipe is what ends the hold
        }
        match self.child.wait() {
            Ok(status) if status.success() => {}
            Ok(status) => warn!("history: local-only history: capture ended with {status}"),
            Err(err) => warn!("history: local-only history: {err:#}"),
        }
    }
}

/// Whether this machine's config declares any local-only entry.
/// The entries this process's configuration declares: the ones a capture
/// saves in its outcome even when they are not saved automatically. An
/// entry enrolled under a profile this process does not use is not one.
async fn declared() -> Vec<std::path::PathBuf> {
    let tracked = match crate::config::Config::get().await {
        Ok(config) => crate::system::history::tracked::TrackedSet::from_config(&config),
        Err(err) => Err(err),
    };
    match tracked {
        Ok(tracked) => tracked
            .entries
            .into_iter()
            .map(|entry| entry.path)
            .collect(),
        Err(err) => {
            debug!("history: a save this command runs will wait for the capture: {err:#}");
            Vec::new()
        }
    }
}

async fn declares_local() -> bool {
    match crate::config::Config::get().await {
        Ok(config) => crate::system::history::tracked::TrackedSet::from_config(&config)
            .is_ok_and(|set| !set.local.is_empty()),
        Err(_) => false,
    }
}

fn exit_code(status: ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return 128 + signal;
        }
    }
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_whole_report_is_a_result() {
        assert_eq!(recorded_error(&report(None)), None);
        assert_eq!(
            recorded_error(&report(Some("command exited with exit status: 3"))),
            Some("command exited with exit status: 3".to_string())
        );
        assert_eq!(
            recorded_error(&report(Some("could not run x:\nnot found"))),
            Some("could not run x: not found".to_string())
        );
        // the capture died: nothing written, or a line cut short
        for cut in ["", "succeeded", "succ", "failed command exited", "\n"] {
            assert_eq!(
                recorded_error(cut),
                Some(INTERRUPTED.to_string()),
                "{cut:?}"
            );
        }
    }
}
