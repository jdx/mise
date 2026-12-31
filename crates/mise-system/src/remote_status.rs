//! What `mise bootstrap remote status` reports for one host, and how it is
//! shown. The SSH side lives in [`crate::remote::status`].

use indexmap::IndexMap;
use jdx_err::{Result, bail};
use jiff::Timestamp;
use serde::Serialize;

use crate::last_applied::LastApplied;

#[derive(Clone, Debug, Default, Serialize)]
pub struct HostStatus {
    pub name: String,
    pub destination: String,
    /// Whether an SSH session could be opened and a staging directory made.
    pub reachable: bool,
    /// Why the host could not be checked, when it could not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The mise on the host's login PATH (or its `install_mise` path).
    pub mise_version: Option<String>,
    pub local_mise_version: String,
    pub last_applied: Option<LastApplied>,
    /// Why the record could not be read, for example from an older mise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_applied_error: Option<String>,
    pub drift: Option<Drift>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Drift {
    pub state: DriftState,
    /// Counts by resource kind, from `mise bootstrap plan` on the host.
    pub steps: IndexMap<String, StepDrift>,
    /// Why the plan could not be taken, when it could not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DriftState {
    /// Every planned resource matches the config.
    Clean,
    /// At least one resource would change.
    Drifted,
    /// Nothing would change as far as mise can tell, but some resources could
    /// not be inspected, or the plan failed.
    #[default]
    Unknown,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct StepDrift {
    /// Resources a bootstrap would create, update, or remove, and `on_change`
    /// commands it would run.
    pub pending: usize,
    pub unchanged: usize,
    /// Resources whose state could not be determined.
    pub unknown: usize,
    /// The part of `unknown` that only root can inspect.
    pub needs_sudo: usize,
}

impl Drift {
    /// Parse the JSON of `mise bootstrap plan --json`.
    pub fn from_plan_json(json: &str) -> Result<Self> {
        let plan: serde_json::Value = serde_json::from_str(json.trim())?;
        let Some(resources) = plan.get("resources").and_then(|value| value.as_array()) else {
            bail!("bootstrap plan output has no resources");
        };
        let mut steps: IndexMap<String, StepDrift> = IndexMap::new();
        for resource in resources {
            let kind = resource
                .pointer("/id/kind")
                .and_then(|value| value.as_str())
                .unwrap_or("unknown");
            let action = resource
                .get("action")
                .and_then(|value| value.as_str())
                .unwrap_or("unknown");
            if action == "run" && kind != mise_bootstrap::ON_CHANGE_KIND {
                // hooks run on every bootstrap; they are not drift
                continue;
            }
            let step = steps.entry(kind.to_string()).or_default();
            match action {
                "create" | "update" | "remove" | "run" => step.pending += 1,
                "noop" => step.unchanged += 1,
                _ => {
                    step.unknown += 1;
                    if resource
                        .get("current")
                        .and_then(|value| value.as_str())
                        .is_some_and(|current| current.contains("needs sudo"))
                    {
                        step.needs_sudo += 1;
                    }
                }
            }
        }
        let state = if steps.values().any(|step| step.pending > 0) {
            DriftState::Drifted
        } else if steps.values().any(|step| step.unknown > 0) {
            DriftState::Unknown
        } else {
            DriftState::Clean
        };
        Ok(Self {
            state,
            steps,
            error: None,
        })
    }

    pub fn failed(error: String) -> Self {
        Self {
            state: DriftState::Unknown,
            steps: IndexMap::new(),
            error: Some(error),
        }
    }

    pub fn pending(&self) -> usize {
        self.steps.values().map(|step| step.pending).sum()
    }

    /// `clean`, `3 pending (package 2, file 1)`, with any unknown kinds after.
    pub fn describe(&self) -> String {
        if let Some(error) = &self.error {
            return format!("unknown ({})", first_line(error));
        }
        let pending = self
            .steps
            .iter()
            .filter(|(_, step)| step.pending > 0)
            .map(|(kind, step)| format!("{kind} {}", step.pending))
            .collect::<Vec<_>>();
        let unknown = self
            .steps
            .iter()
            .filter(|(_, step)| step.unknown > 0)
            .map(|(kind, step)| {
                if step.needs_sudo == step.unknown {
                    format!("{kind} {} (needs sudo)", step.unknown)
                } else {
                    format!("{kind} {}", step.unknown)
                }
            })
            .collect::<Vec<_>>();
        let mut text = if pending.is_empty() {
            "clean".to_string()
        } else {
            format!("{} pending ({})", self.pending(), pending.join(", "))
        };
        if !unknown.is_empty() {
            text.push_str(&format!("; unknown: {}", unknown.join(", ")));
        }
        text
    }
}

impl HostStatus {
    /// Whether `remote status` should exit non-zero for this host: it could
    /// not be reached or checked, or a bootstrap would change something.
    pub fn is_failure(&self) -> bool {
        !self.reachable
            || self.error.is_some()
            || self
                .drift
                .as_ref()
                .is_none_or(|drift| drift.error.is_some() || drift.state == DriftState::Drifted)
    }

    /// The table row: Host, SSH, mise, Last applied, Drift.
    pub fn row(&self, now: Timestamp) -> Vec<String> {
        let ssh = if self.reachable { "ok" } else { "unreachable" };
        let mise = match &self.mise_version {
            Some(version) if *version == self.local_mise_version => version.clone(),
            Some(version) => format!("{version} (local {})", self.local_mise_version),
            None if self.reachable => "none".to_string(),
            None => "-".to_string(),
        };
        let last_applied = match &self.last_applied {
            Some(record) => {
                let mut parts = vec![];
                if let Some(commit) = record.short_commit() {
                    parts.push(commit);
                }
                if let Some(time) = record.applied_at() {
                    parts.push(format!("{} ago", crate::last_applied::age(time, now)));
                }
                parts.push(format!("by {}", record.applied_by()));
                parts.join(" ")
            }
            None if self.last_applied_error.is_some() => "unavailable".to_string(),
            None if self.reachable => "never".to_string(),
            None => "-".to_string(),
        };
        let drift = match (&self.drift, &self.error) {
            (Some(drift), _) => drift.describe(),
            (None, Some(error)) => first_line(error).to_string(),
            (None, None) => "-".to_string(),
        };
        vec![
            self.name.clone(),
            ssh.to_string(),
            mise,
            last_applied,
            drift,
        ]
    }
}

fn first_line(text: &str) -> &str {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or(text)
}

/// The version word of `mise --version` output (`2026.11.5 macos-arm64 (...)`).
pub fn parse_mise_version(output: &str) -> Option<String> {
    output
        .lines()
        .flat_map(str::split_whitespace)
        .find(|word| word.chars().next().is_some_and(|c| c.is_ascii_digit()))
        // a debug build says `2026.11.5-DEBUG` but reports itself as `2026.11.5`
        .map(|word| word.trim_end_matches("-DEBUG").to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAN: &str = r#"{
      "resources": [
        {"id": {"kind": "package", "name": "brew:jq"}, "current": "absent", "desired": "present", "action": "create"},
        {"id": {"kind": "package", "name": "brew:gh"}, "current": "2.0", "desired": "present", "action": "noop"},
        {"id": {"kind": "file", "name": "/etc/x"}, "current": "unknown (needs sudo)", "desired": "file", "action": "unknown"},
        {"id": {"kind": "service", "name": "runner"}, "current": "stopped", "desired": "running", "action": "update"},
        {"id": {"kind": "hook", "name": "pre"}, "current": "", "desired": "", "action": "run"}
      ],
      "summary": {}
    }"#;

    fn at(time: &str) -> Timestamp {
        time.parse().unwrap()
    }

    #[test]
    fn counts_pending_changes_per_kind() -> Result<()> {
        let drift = Drift::from_plan_json(PLAN)?;
        assert_eq!(drift.state, DriftState::Drifted);
        assert_eq!(drift.pending(), 2);
        assert!(!drift.steps.contains_key("hook"));
        assert_eq!(
            drift.steps["file"],
            StepDrift {
                pending: 0,
                unchanged: 0,
                unknown: 1,
                needs_sudo: 1
            }
        );
        assert_eq!(
            drift.describe(),
            "2 pending (package 1, service 1); unknown: file 1 (needs sudo)"
        );
        Ok(())
    }

    #[test]
    fn a_due_on_change_command_is_drift() -> Result<()> {
        let drift = Drift::from_plan_json(
            r#"{"resources": [
              {"id": {"kind": "file", "name": "/etc/x"}, "current": "file", "action": "noop"},
              {"id": {"kind": "on-change", "name": "post-packages:1"}, "current": "failed or not run earlier", "action": "run"}
            ]}"#,
        )?;
        assert_eq!(drift.state, DriftState::Drifted);
        assert_eq!(drift.describe(), "1 pending (on-change 1)");
        Ok(())
    }

    #[test]
    fn clean_and_unknown_plans() -> Result<()> {
        let clean = Drift::from_plan_json(
            r#"{"resources": [{"id": {"kind": "package", "name": "a"}, "current": "", "action": "noop"}]}"#,
        )?;
        assert_eq!(clean.state, DriftState::Clean);
        assert_eq!(clean.describe(), "clean");
        let unknown = Drift::from_plan_json(
            r#"{"resources": [{"id": {"kind": "firewall", "name": "linux"}, "current": "unavailable: needs sudo", "action": "unknown"}]}"#,
        )?;
        assert_eq!(unknown.state, DriftState::Unknown);
        assert_eq!(
            unknown.describe(),
            "clean; unknown: firewall 1 (needs sudo)"
        );
        assert!(Drift::from_plan_json("[]").is_err());
        Ok(())
    }

    #[test]
    fn rows_for_each_kind_of_host() -> Result<()> {
        let now = at("2026-11-28T12:00:00Z");
        let mut record = LastApplied::new(
            "2026.11.4",
            at("2026-11-28T10:00:00Z"),
            vec![],
            String::new(),
        );
        record.user = "admin".to_string();
        record.source = Some(crate::last_applied::Source {
            commit: Some("bfb7b1f0123".to_string()),
            dirty: Some(false),
            controller: Some("jdx@laptop".to_string()),
        });
        let drifted = HostStatus {
            name: "jdx-mini-m6".to_string(),
            destination: "admin@jdx-mini-m6".to_string(),
            reachable: true,
            mise_version: Some("2026.11.4".to_string()),
            local_mise_version: "2026.11.5".to_string(),
            last_applied: Some(record),
            drift: Some(Drift::from_plan_json(PLAN)?),
            ..Default::default()
        };
        assert_eq!(
            drifted.row(now),
            vec![
                "jdx-mini-m6",
                "ok",
                "2026.11.4 (local 2026.11.5)",
                "bfb7b1f 2h ago by jdx@laptop",
                "2 pending (package 1, service 1); unknown: file 1 (needs sudo)",
            ]
        );
        assert!(drifted.is_failure());

        let clean = HostStatus {
            name: "jdx-mini-m4".to_string(),
            reachable: true,
            mise_version: Some("2026.11.5".to_string()),
            local_mise_version: "2026.11.5".to_string(),
            drift: Some(Drift::from_plan_json(r#"{"resources": []}"#)?),
            ..Default::default()
        };
        assert_eq!(
            clean.row(now),
            vec!["jdx-mini-m4", "ok", "2026.11.5", "never", "clean"]
        );
        assert!(!clean.is_failure());
        let unreadable = HostStatus {
            last_applied_error: Some("unknown flag --last-applied".to_string()),
            ..clean.clone()
        };
        assert_eq!(unreadable.row(now)[3], "unavailable");

        let unreachable = HostStatus {
            name: "gone".to_string(),
            local_mise_version: "2026.11.5".to_string(),
            error: Some("ssh: connect to host gone port 22: Operation timed out\n".to_string()),
            ..Default::default()
        };
        assert_eq!(
            unreachable.row(now),
            vec![
                "gone",
                "unreachable",
                "-",
                "-",
                "ssh: connect to host gone port 22: Operation timed out"
            ]
        );
        assert!(unreachable.is_failure());
        Ok(())
    }

    #[test]
    fn parses_mise_version_output() {
        assert_eq!(
            parse_mise_version("2026.11.5 macos-arm64 (2026-11-20)\n").as_deref(),
            Some("2026.11.5")
        );
        assert_eq!(
            parse_mise_version("2026.11.5-DEBUG macos-arm64 (2026-11-20)").as_deref(),
            Some("2026.11.5")
        );
        assert_eq!(parse_mise_version(""), None);
    }
}
