//! Machine health is independent of whether the configured resources are in sync.

use std::time::Duration;

use jdx_err::{Result, bail};
use mise_config::bootstrap::BootstrapHealth;
use mise_util::cmd::CmdLineRunner;
use serde::Serialize;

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
        for files in config.bootstrap_config_maps() {
            let mut root = BootstrapHealth::default();
            for file in files.values().rev() {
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
                root.os_updates = next.os_updates.or(root.os_updates);
                root.checks.extend(next.checks);
            }
            // Each root overlays its own files. Independent roots must agree.
            if let Some(enabled) = root.os_updates
                && health
                    .os_updates
                    .replace(enabled)
                    .is_some_and(|other| other != enabled)
            {
                bail!("conflicting bootstrap health declarations for os_updates");
            }
            for (name, command) in root.checks {
                if let Some(other) = health.checks.get(&name) {
                    if other.run != command.run {
                        bail!("conflicting bootstrap health declarations for {name:?}");
                    }
                } else {
                    health.checks.insert(name, command);
                }
            }
        }
        for name in health.checks.keys() {
            if name.trim().is_empty() || name.contains(char::is_control) {
                bail!("health check names must be nonempty and contain no control characters");
            }
        }

        mise_util::output::ignore_closed_if(true);
        let mut checks = Vec::new();
        if health.os_updates == Some(true) {
            checks.push(check("os_updates".into(), updates().await));
        }
        for (name, command) in health.checks {
            checks.push(check(name, custom(&command.run).await));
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

const DEADLINE: Duration = Duration::from_secs(15);
const MAX_OUTPUT: usize = 4 * 1024 * 1024;

fn check(name: String, (state, text): Outcome) -> Check {
    Check { name, state, text }
}

async fn custom(run: &str) -> Outcome {
    let Ok(words) = shell_words::split(run) else {
        return (State::Fail, "invalid command quoting".into());
    };
    let Some((program, args)) = words.split_first() else {
        return (State::Fail, "empty command".into());
    };
    let Ok(output) = CmdLineRunner::new(program)
        .args(args)
        .with_timeout(DEADLINE)
        .capture_isolated(MAX_OUTPUT)
        .await
    else {
        return (State::Fail, "could not start check".into());
    };
    let Ok(status) = output.status else {
        return (
            State::Warn,
            "check timed out or could not finish within the output limit".into(),
        );
    };
    match status.code() {
        Some(0) => (State::Ok, "passed".into()),
        Some(1) => (State::Warn, "exited with status 1".into()),
        _ => (State::Fail, status.to_string()),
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
    let output = CmdLineRunner::new(program)
        .args(args)
        .env("LC_ALL", "C")
        .env("LANGUAGE", "C")
        .with_timeout(DEADLINE)
        .output_isolated(MAX_OUTPUT)
        .await;
    let Ok(output) = output else {
        return (
            State::Warn,
            format!("could not query {program} within the check limits"),
        );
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
    text.lines().find_map(|line| {
        let (upgraded, rest) = line.split_once(" upgraded, ")?;
        let kept = rest
            .split_once(" not upgraded")?
            .0
            .split_whitespace()
            .last()?;
        upgraded
            .parse::<usize>()
            .ok()?
            .checked_add(kept.parse().ok()?)
    })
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
            Some(4)
        );
        assert_eq!(
            apt("0 upgraded, 0 newly installed, 0 to remove and 0 not upgraded."),
            Some(0)
        );
        assert_eq!(
            apt("0 upgraded, 0 newly installed, 0 to remove and 1 not upgraded."),
            Some(1)
        );
        assert_eq!(apt("0 upgraded, incomplete summary"), None);
        assert_eq!(apt("Reading lists..."), None);
        assert_eq!(mac("* Label: one\n  - Label: two", ""), Some(2));
        assert_eq!(mac("", "No new software available.\n"), Some(0));
        assert_eq!(mac("Software Update Tool", "scan failed"), None);
    }
}
