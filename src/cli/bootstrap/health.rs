//! Machine health is independent of whether the configured resources are in sync.

use std::process::Stdio;
use std::time::Duration;

use jdx_err::{Result, bail};
use mise_config::bootstrap::BootstrapHealth;
use serde::Serialize;
use tokio::process::Command;
use tokio::time::timeout;

use crate::config::{Config, Settings, SettingsExt, config_file};

/// Run the machine checks declared in `[bootstrap.health]`
///
/// Checks run only on request. Each has 15 seconds. Custom programs run
/// without a shell and their output is discarded. Exit 0 means healthy,
/// 1 means warning and 2 means failure. Other exits count as failures.
/// The command exits with the highest severity after printing every result.
#[derive(Debug, usage_rs::Args)]
#[usage(example("mise bootstrap health --json", help = "Report each check as JSON"))]
pub(super) struct Health {
    /// Print a JSON array with name, state and text for each check
    #[usage(short = 'J', long)]
    json: bool,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
enum State {
    Ok,
    Warn,
    Fail,
}

#[derive(Serialize)]
struct Check {
    name: String,
    state: State,
    text: String,
}

impl Health {
    pub(super) async fn run(self) -> Result<()> {
        let config = Config::get().await?;
        let mut health = BootstrapHealth::default();
        for file in config.config_files.values().rev() {
            let Some(bootstrap) = file.bootstrap_config() else {
                continue;
            };
            let next = bootstrap.health;
            if !next.checks.is_empty() {
                if Settings::safe_mode() {
                    bail!("custom health checks cannot run in safe mode");
                }
                if !config_file::is_path_trusted(file.get_path()) {
                    bail!("{} is not trusted", file.get_path().display());
                }
            }
            health.os_updates = next.os_updates.or(health.os_updates);
            health.checks.extend(next.checks);
        }
        for name in health.checks.keys() {
            if name.trim().is_empty() || name.contains(char::is_control) {
                bail!("health check names must be nonempty and contain no control characters");
            }
        }

        mise_util::output::ignore_closed_if(true);
        let mut checks = Vec::new();
        if health.os_updates == Some(true) {
            checks.push(check("os_updates".into(), updates()).await);
        }
        for (name, command) in health.checks {
            checks.push(check(name, custom(&command.run)).await);
        }
        if self.json {
            miseprintln!("{}", serde_json::to_string_pretty(&checks)?);
        } else if checks.is_empty() {
            miseprintln!("No health checks configured");
        } else {
            for row in &checks {
                let state = match row.state {
                    State::Ok => "ok",
                    State::Warn => "warn",
                    State::Fail => "fail",
                };
                miseprintln!("{state:<4}  {}: {}", row.name, row.text);
            }
        }
        let code = checks.iter().map(|row| row.state as i32).max().unwrap_or(0);
        if code != 0 {
            return Err(crate::request_exit(code));
        }
        Ok(())
    }
}

type Outcome = (State, String);

async fn check(name: String, probe: impl Future<Output = Outcome>) -> Check {
    let (state, text) = timeout(Duration::from_secs(15), probe)
        .await
        .unwrap_or_else(|_| (State::Warn, "timed out after 15 seconds".into()));
    Check { name, state, text }
}

async fn custom(run: &str) -> Outcome {
    let Ok(words) = shell_words::split(run) else {
        return (State::Fail, "invalid command quoting".into());
    };
    let Some((program, args)) = words.split_first() else {
        return (State::Fail, "empty command".into());
    };
    let status = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .status()
        .await;
    match status {
        Ok(status) => match status.code() {
            Some(0) => (State::Ok, "passed".into()),
            Some(1) => (State::Warn, "exited with status 1".into()),
            _ => (State::Fail, status.to_string()),
        },
        Err(err) => (State::Fail, format!("could not run check: {}", err.kind())),
    }
}

async fn updates() -> Outcome {
    let (program, args): (&str, &[&str]) = match std::env::consts::OS {
        "linux" => (
            "/usr/bin/apt-get",
            &["--simulate", "--with-new-pkgs", "upgrade"],
        ),
        "macos" => (
            "/usr/sbin/softwareupdate",
            &["--list", "--no-scan", "--product-types", "macOS"],
        ),
        _ => return (State::Warn, "OS updates require macOS or APT".into()),
    };
    let output = Command::new(program)
        .args(args)
        .env("LC_ALL", "C")
        .env("LANGUAGE", "C")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await;
    let Ok(output) = output else {
        return (State::Warn, format!("could not start {program}"));
    };
    if !output.status.success() {
        return (State::Warn, format!("{program} failed ({})", output.status));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let count = if cfg!(target_os = "macos") {
        mac(&text, &String::from_utf8_lossy(&output.stderr))
    } else {
        apt(&text)
    };
    match count {
        Some(0) => (State::Ok, "no updates listed".into()),
        Some(1) => (State::Warn, "1 update available".into()),
        Some(n) => (State::Warn, format!("{n} updates available")),
        None => (
            State::Warn,
            format!("could not read the update list from {program}"),
        ),
    }
}

fn apt(text: &str) -> Option<usize> {
    text.lines()
        .find_map(|line| line.split_once(" upgraded, ")?.0.parse().ok())
}

fn mac(text: &str, errors: &str) -> Option<usize> {
    let n = text
        .lines()
        .map(str::trim_start)
        .filter(|line| line.starts_with("* Label: ") || line.starts_with("- Label: "))
        .count();
    if n > 0
        || text
            .lines()
            .chain(errors.lines())
            .any(|line| line.trim() == "No new software available.")
    {
        Some(n)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_lists_must_give_a_known_answer() {
        assert_eq!(
            apt("Reading lists...\n3 upgraded, 0 newly installed, 0 to remove and 1 not upgraded."),
            Some(3)
        );
        assert_eq!(
            apt("0 upgraded, 0 newly installed, 0 to remove and 0 not upgraded."),
            Some(0)
        );
        assert_eq!(apt("Reading lists..."), None);
        assert_eq!(mac("* Label: one\n  - Label: two", ""), Some(2));
        assert_eq!(mac("", "No new software available.\n"), Some(0));
        assert_eq!(mac("Software Update Tool", "scan failed"), None);
    }
}
