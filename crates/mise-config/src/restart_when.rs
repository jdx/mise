use schemars::JsonSchema;
use serde::Deserialize;

// The doc comments on these types are their descriptions in schema/mise.json, which editors show
// to users. Notes for Rust readers go in plain comments.

// mise-system parses `timeout` and `interval` with `mise_util::duration::parse_duration` when it
// builds the request, so a bad duration names the entry it is in.
/// a check that must pass before mise restarts or stops the running service, such as one that it has no work in progress; mise runs `run` until it exits 0, then restarts the service
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RestartWhenTomlConfig {
    /// shell command that exits 0 when the service may be restarted; run with `sh -c` (`cmd /C` on Windows) as the user who runs mise
    #[schemars(length(min = 1))]
    pub run: String,
    /// how long to keep running the check before giving up, such as "15m"
    #[serde(default)]
    #[schemars(extend("default" = "15m"))]
    pub timeout: Option<String>,
    /// how long to wait between checks, such as "10s"
    #[serde(default)]
    #[schemars(extend("default" = "10s"))]
    pub interval: Option<String>,
    /// what happens when the check has not passed within timeout: fail stops with an error, skip leaves the service as it is, running its old definition, and reports it as pending
    #[serde(default)]
    pub on_timeout: RestartWhenTimeout,
}

/// what happens when a restart_when check has not passed within its timeout
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RestartWhenTimeout {
    // The apply fails, after the other entries are applied.
    #[default]
    Fail,
    // The entry is left unchanged and reported; the next apply tries again.
    Skip,
}

impl RestartWhenTimeout {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fail => "fail",
            Self::Skip => "skip",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_check_with_defaults() {
        let check: RestartWhenTomlConfig = toml::from_str("run = \"true\"").unwrap();
        assert_eq!(check.run, "true");
        assert_eq!(check.timeout, None);
        assert_eq!(check.interval, None);
        assert_eq!(check.on_timeout, RestartWhenTimeout::Fail);
    }

    #[test]
    fn rejects_unknown_keys() {
        let err = toml::from_str::<RestartWhenTomlConfig>("run = \"true\"\ntimout = \"1m\"")
            .unwrap_err()
            .to_string();
        assert!(err.contains("timout"), "{err}");
    }
}
