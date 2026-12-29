use indexmap::IndexMap;
use jdx_err::{Result, bail};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::schema::refs;

// The doc comments on these types are their descriptions in schema/mise.json, which editors show
// to users. Notes for Rust readers go in plain comments.

// mise-system rejects `keep_alive` together with `keep_alive_on_failure`, `keep_alive_crashed` or a
// non-empty `keep_alive_path_state` when it builds the agent: `KeepAlive = true` leaves no room for
// conditions.
/// macOS LaunchAgent written to ~/Library/LaunchAgents/dev.mise.<name>.plist and loaded for the current user
#[derive(Debug, Default, Clone, Deserialize, JsonSchema)]
#[schemars(extend("not" = {
    "anyOf": [
        {
            "required": ["keep_alive", "keep_alive_on_failure"],
            "properties": {"keep_alive": {"const": true}, "keep_alive_on_failure": {"const": true}}
        },
        {
            "required": ["keep_alive", "keep_alive_crashed"],
            "properties": {"keep_alive": {"const": true}, "keep_alive_crashed": {"const": true}}
        },
        {
            "required": ["keep_alive", "keep_alive_path_state"],
            "properties": {"keep_alive": {"const": true}, "keep_alive_path_state": {"type": "object", "minProperties": 1}}
        }
    ]
}))]
#[schemars(extend("anyOf" = [
    {"required": ["program"]},
    {"required": ["skip"], "properties": {"skip": {"const": true}}}
]))]
pub struct LaunchdTomlConfig {
    /// leave this entry out, even if a lower config declares it: mise does nothing to what it names
    #[serde(default)]
    pub skip: bool,
    /// program path for ProgramArguments[0]
    // Required by the schema unless the entry sets `skip`.
    #[serde(default)]
    #[schemars(length(min = 1), regex(pattern = r".*\S.*"))]
    pub program: Option<String>,
    /// additional ProgramArguments entries
    #[serde(default)]
    pub args: Vec<String>,
    /// write RunAtLoad
    #[serde(default)]
    pub run_at_load: bool,
    /// write KeepAlive
    #[serde(default)]
    pub keep_alive: bool,
    /// write KeepAlive = { SuccessfulExit = false }, so launchd relaunches the job only after a failure; cannot be combined with keep_alive
    #[serde(default)]
    pub keep_alive_on_failure: bool,
    /// write KeepAlive = { Crashed = true }, so launchd relaunches the job only after a crash signal such as SIGSEGV or SIGABRT, not after an exit with an error; cannot be combined with keep_alive
    #[serde(default)]
    pub keep_alive_crashed: bool,
    /// write KeepAlive = { PathState = { ... } }, keyed by absolute path (`~` and `~/` are expanded): `true` keeps the job running while the path exists, `false` while it does not; cannot be combined with keep_alive
    // Keys are paths and table keys are not rendered as templates, so the pattern has no
    // template alternative, unlike `queue_directories`.
    #[serde(default)]
    #[schemars(extend(
        "propertyNames" = {"minLength": 1, "pattern": "^(?:/|~$|~/)"},
        "additionalProperties" = {"type": "boolean", "description": "true to keep the job running while this path exists, false while it does not"}
    ))]
    pub keep_alive_path_state: IndexMap<String, bool>,
    /// write StartInterval in seconds
    #[serde(default)]
    pub start_interval: Option<u64>,
    /// write ThrottleInterval in seconds
    #[serde(default)]
    pub throttle_interval: Option<u64>,
    /// write Nice, the niceness of the process, from -20 to 20
    #[serde(default)]
    #[schemars(range(min = -20, max = 20))]
    pub nice: Option<i8>,
    /// write ProcessType, the scheduling band launchd runs the job in
    #[serde(default)]
    #[schemars(extend("enum" = ["Background", "Standard", "Adaptive", "Interactive"]))]
    pub process_type: Option<String>,
    /// write LowPriorityIO, so the job's disk I/O is throttled like background work without lowering its CPU priority
    #[serde(default)]
    pub low_priority_io: bool,
    /// write AbandonProcessGroup, so processes the job started in the background keep running after it exits instead of being killed with its process group
    #[serde(default)]
    pub abandon_process_group: bool,
    /// write one or more StartCalendarInterval schedules
    #[serde(default)]
    pub start_calendar_interval: Option<LaunchdCalendarIntervals>,
    /// write StartOnMount, so launchd starts the job every time a filesystem is mounted
    #[serde(default)]
    pub start_on_mount: bool,
    /// write QueueDirectories (absolute paths; `~` and `~/` are expanded)
    #[serde(default)]
    #[schemars(inner(length(min = 1), regex(pattern = r"^(?:/|~$|~/|\{[{%])")))]
    pub queue_directories: Vec<String>,
    /// write LaunchEvents, keyed by event stream, then event name, with launchd's case-sensitive property names
    #[serde(default)]
    #[schemars(schema_with = "launch_events")]
    pub launch_events: IndexMap<String, IndexMap<String, toml::Table>>,
    /// environment variables for EnvironmentVariables
    #[serde(default)]
    #[schemars(extend("additionalProperties" = {"type": "string", "description": "value of the environment variable"}))]
    pub environment: IndexMap<String, String>,
    /// write WorkingDirectory
    #[serde(default)]
    pub working_directory: Option<String>,
    /// write StandardOutPath
    #[serde(default)]
    pub stdout_path: Option<String>,
    /// write StandardErrorPath
    #[serde(default)]
    pub stderr_path: Option<String>,
    /// write SoftResourceLimits, the resource limits the program starts with and may raise up to the hard limits
    #[serde(default)]
    #[schemars(schema_with = "refs::launchd_resource_limits")]
    pub soft_resource_limits: Option<LaunchdResourceLimits>,
    /// write HardResourceLimits, the ceilings the program cannot raise its soft limits above
    #[serde(default)]
    #[schemars(schema_with = "refs::launchd_resource_limits")]
    pub hard_resource_limits: Option<LaunchdResourceLimits>,
    /// run `launchctl kickstart` after loading the job
    #[serde(default)]
    pub kickstart: bool,
    /// hold a reload of the loaded job until a check passes
    #[serde(default)]
    pub restart_when: Option<crate::restart_when::RestartWhenTomlConfig>,
}

/// macOS LaunchDaemon written to /Library/LaunchDaemons/dev.mise.<name>.plist (root:wheel, 0644) and loaded into the system domain; it runs at boot without a login
// The job keys are the agent's, flattened in. `Templated` cannot see unknown keys through
// `flatten`, so mise-system reports them itself; see `daemon_ignored_fields`.
#[derive(Debug, Default, Clone, Deserialize, JsonSchema)]
#[schemars(transform = daemon_paths_are_absolute)]
pub struct LaunchdDaemonTomlConfig {
    /// write UserName, the account the daemon runs as; root when unset
    #[serde(default)]
    #[schemars(length(min = 1))]
    pub user: Option<String>,
    /// write GroupName, the group the daemon runs as; the user's primary group when unset
    #[serde(default)]
    #[schemars(length(min = 1))]
    pub group: Option<String>,
    /// absolute paths that must all exist before mise installs and loads the daemon; until then it is reported as waiting and left alone, so a daemon whose program is not installed yet does not crash-loop
    #[serde(default)]
    // A template is allowed here, as in `queue_directories`; mise checks the
    // rendered path is absolute.
    #[schemars(inner(length(min = 1), regex(pattern = r"^(?:/|\{[{%])")))]
    pub requires_paths: Vec<String>,
    #[serde(flatten)]
    pub job: LaunchdTomlConfig,
}

/// A daemon does not run as the user who applies it, so mise-system refuses the `~` an agent's
/// paths may start with. The flattened agent keys describe and allow `~`; this restates the
/// path keys for a daemon.
fn daemon_paths_are_absolute(schema: &mut schemars::Schema) {
    let Some(properties) = schema.get_mut("properties").and_then(|p| p.as_object_mut()) else {
        return;
    };
    if let Some(queue) = properties.get_mut("queue_directories") {
        queue["description"] =
            "write QueueDirectories (absolute paths; `~` is not expanded for a daemon)".into();
        queue["items"]["pattern"] = r"^(?:/|\{[{%])".into();
    }
    if let Some(path_state) = properties.get_mut("keep_alive_path_state") {
        path_state["description"] = "write KeepAlive = { PathState = { ... } }, keyed by absolute path (`~` is not expanded for a daemon): `true` keeps the job running while the path exists, `false` while it does not; cannot be combined with keep_alive".into();
        path_state["propertyNames"]["pattern"] = "^/".into();
    }
}

impl LaunchdDaemonTomlConfig {
    /// The keys this type adds to the agent's, which [`LaunchdTomlConfig`] does not know.
    const DAEMON_KEYS: [&'static str; 3] = ["user", "group", "requires_paths"];

    /// Field paths in the raw entry that no field claimed, like
    /// [`crate::templating::Templated::ignored_fields`], which reports none
    /// for this type because `flatten` hides them from it.
    pub fn ignored_fields(raw: &toml::Value) -> Vec<String> {
        let mut job = raw.clone();
        if let toml::Value::Table(table) = &mut job {
            for key in Self::DAEMON_KEYS {
                table.remove(key);
            }
        }
        let mut ignored = vec![];
        // An entry that does not parse was reported when the config loaded.
        let _ = serde_ignored::deserialize::<_, _, LaunchdTomlConfig>(job, |path| {
            ignored.push(path.to_string())
        });
        ignored
    }
}

/// resource limits for launchd SoftResourceLimits and HardResourceLimits
// Each field is one key of the plist dictionary, named after it in snake case. The values are
// plain counts and byte sizes, as launchd.plist(5) documents them; launchd has no spelling for
// "unlimited" in a plist, so neither does this.
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[schemars(extend("minProperties" = 1))]
pub struct LaunchdResourceLimits {
    /// write Core, the largest core file in bytes
    #[serde(default)]
    pub core: Option<u64>,
    /// write CPU, the CPU time in seconds
    #[serde(default)]
    pub cpu: Option<u64>,
    /// write Data, the data segment size in bytes
    #[serde(default)]
    pub data: Option<u64>,
    /// write FileSize, the largest file the program may create in bytes
    #[serde(default)]
    pub file_size: Option<u64>,
    /// write MemoryLock, the memory the program may lock in bytes
    #[serde(default)]
    pub memory_lock: Option<u64>,
    /// write NumberOfFiles, the open file descriptors; launchd starts agents with a soft limit of 256
    #[serde(default)]
    pub number_of_files: Option<u64>,
    /// write NumberOfProcesses, the processes the user may run
    #[serde(default)]
    pub number_of_processes: Option<u64>,
    /// write ResidentSetSize, the resident memory in bytes
    #[serde(default)]
    pub resident_set_size: Option<u64>,
    /// write Stack, the stack size in bytes
    #[serde(default)]
    pub stack: Option<u64>,
}

impl LaunchdResourceLimits {
    /// The plist key and value of each limit that is set, in launchd's spelling.
    pub fn entries(&self) -> Vec<(&'static str, u64)> {
        [
            ("Core", self.core),
            ("CPU", self.cpu),
            ("Data", self.data),
            ("FileSize", self.file_size),
            ("MemoryLock", self.memory_lock),
            ("NumberOfFiles", self.number_of_files),
            ("NumberOfProcesses", self.number_of_processes),
            ("ResidentSetSize", self.resident_set_size),
            ("Stack", self.stack),
        ]
        .into_iter()
        .filter_map(|(key, value)| value.map(|value| (key, value)))
        .collect()
    }

    pub fn validate(&self, job: &str, field: &str) -> Result<()> {
        if self.entries().is_empty() {
            bail!("{job} `{field}` must set at least one limit");
        }
        Ok(())
    }
}

fn launch_events(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({
        "type": "object",
        "additionalProperties": {
            "type": "object",
            "additionalProperties": {
                "type": "object",
                "additionalProperties": refs::macos_defaults_value(generator)
            }
        },
        "default": {}
    })
}

/// calendar schedule fields for launchd StartCalendarInterval
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[schemars(extend("minProperties" = 1))]
pub struct LaunchdCalendarInterval {
    /// minute of the hour, 0-59; every minute when unset
    #[serde(default)]
    #[schemars(range(max = 59))]
    pub minute: Option<u8>,
    /// hour of the day, 0-23; every hour when unset
    #[serde(default)]
    #[schemars(range(max = 23))]
    pub hour: Option<u8>,
    /// day of the month, 1-31; every day when unset
    #[serde(default)]
    #[schemars(range(min = 1, max = 31))]
    pub day: Option<u8>,
    /// day of the week, 0-7, where 0 and 7 are Sunday; every day when unset
    #[serde(default)]
    #[schemars(range(max = 7))]
    pub weekday: Option<u8>,
    /// month of the year, 1-12; every month when unset
    #[serde(default)]
    #[schemars(range(min = 1, max = 12))]
    pub month: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(untagged)]
#[schemars(transform = crate::schema::one_of)]
pub enum LaunchdCalendarIntervals {
    Single(#[schemars(schema_with = "refs::launchd_calendar_interval")] LaunchdCalendarInterval),
    Multiple(#[schemars(schema_with = "calendar_intervals")] Vec<LaunchdCalendarInterval>),
}

fn calendar_intervals(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({
        "type": "array",
        "minItems": 1,
        "items": refs::launchd_calendar_interval(generator)
    })
}

impl LaunchdCalendarInterval {
    fn validate(&self, job: &str) -> Result<()> {
        if self.minute.is_none()
            && self.hour.is_none()
            && self.day.is_none()
            && self.weekday.is_none()
            && self.month.is_none()
        {
            bail!("{job} `start_calendar_interval` must set at least one field");
        }
        validate_range(job, "minute", self.minute, 0, 59)?;
        validate_range(job, "hour", self.hour, 0, 23)?;
        validate_range(job, "day", self.day, 1, 31)?;
        validate_range(job, "weekday", self.weekday, 0, 7)?;
        validate_range(job, "month", self.month, 1, 12)?;
        Ok(())
    }
}

impl LaunchdCalendarIntervals {
    pub fn validate(&self, job: &str) -> Result<()> {
        match self {
            Self::Single(interval) => interval.validate(job),
            Self::Multiple(intervals) => {
                if intervals.is_empty() {
                    bail!("{job} `start_calendar_interval` must not be empty");
                }
                for interval in intervals {
                    interval.validate(job)?;
                }
                Ok(())
            }
        }
    }
}

fn validate_range(job: &str, field: &str, value: Option<u8>, min: u8, max: u8) -> Result<()> {
    if let Some(value) = value
        && !(min..=max).contains(&value)
    {
        bail!("{job} `start_calendar_interval.{field}` must be between {min} and {max}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::templating::Templated;

    /// `flatten` hides unknown keys from `Templated`, so the daemon reports
    /// them itself, including those inside a nested table, in the same form
    /// `Templated` reports an agent's (`?` is the `Option`).
    #[test]
    fn daemon_reports_its_unknown_fields() {
        let entry: Templated<LaunchdDaemonTomlConfig> = toml::from_str(
            r#"
            user = "mise-ci"
            requires_paths = ["/x"]
            program = "/bin/x"
            usr = "typo"
            soft_resource_limits = { number_of_filez = 1 }
            "#,
        )
        .unwrap();
        assert_eq!(entry.parsed.user.as_deref(), Some("mise-ci"));
        assert_eq!(entry.parsed.job.program.as_deref(), Some("/bin/x"));
        assert_eq!(
            LaunchdDaemonTomlConfig::ignored_fields(&entry.raw),
            ["usr", "soft_resource_limits.?.number_of_filez"]
        );
    }
}
