//! What a package manager says about newer versions of installed packages, for
//! `mise bootstrap packages outdated`.

use std::ffi::OsStr;
use std::io::{Read, Seek};
use std::process::{Output, Stdio};

use jdx_err::{Result, WrapErr, bail};

use crate::PackageStatus;

/// Whether `mise bootstrap packages upgrade` would find something newer for an
/// installed package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateState {
    /// The manager offers nothing newer.
    Current,
    /// The manager offers a newer version or a newer build.
    Outdated,
    /// `upgrade` leaves the package alone, and why.
    Held(String),
    /// Nobody can say, and why.
    Unknown(String),
    /// Asking failed, and how.
    Failed(String),
}

/// The answer for one installed package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageUpdate {
    pub state: UpdateState,
    /// The version the manager offers, where it says.
    pub available: Option<String>,
    /// For a pinned package, every version its repositories have, in no order.
    pub versions: Vec<String>,
}

impl PackageUpdate {
    pub fn new(state: UpdateState, available: impl Into<String>) -> Self {
        Self {
            state,
            available: Some(available.into()).filter(|version| !version.is_empty()),
            versions: vec![],
        }
    }

    /// Add the versions a pin can choose from.
    pub fn with_versions<'a>(mut self, versions: impl IntoIterator<Item = &'a str>) -> Self {
        self.versions = versions.into_iter().map(str::to_string).collect();
        self
    }

    pub fn current(status: &PackageStatus) -> Self {
        Self::new(
            UpdateState::Current,
            status.state.installed_version().unwrap_or_default(),
        )
    }

    pub fn held(reason: impl Into<String>, available: impl Into<String>) -> Self {
        Self::new(UpdateState::Held(reason.into()), available)
    }

    pub fn outdated(available: impl Into<String>) -> Self {
        Self::new(UpdateState::Outdated, available)
    }

    pub fn unknown(reason: impl Into<String>) -> Self {
        Self::new(UpdateState::Unknown(reason.into()), "")
    }

    pub fn failed(reason: impl Into<String>) -> Self {
        Self::new(UpdateState::Failed(reason.into()), "")
    }
}

/// Run a read-only query with untranslated output. The child is killed when
/// the caller gives up on it, so a slow manager does not outlive mise.
pub(crate) async fn query(program: &str, args: &[&str]) -> Result<Output> {
    debug!("$ {program} {}", args.join(" "));
    tokio::process::Command::new(program)
        .args(args)
        .env("LC_ALL", "C")
        .env("LANGUAGE", "C")
        // snap ignores LC_ALL for its translations
        .env("LC_MESSAGES", "C")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .wrap_err_with(|| format!("could not run {program}"))
}

/// Whether `version` is newer than `than` by rpm's rules.
pub(crate) async fn rpm_version_is_newer(version: &str, than: &str) -> Result<bool> {
    // they go into Lua code
    let plain = |c: char| c.is_ascii_alphanumeric() || "._+~^:-".contains(c);
    if !version.chars().chain(than.chars()).all(plain) {
        bail!("cannot compare the rpm versions {version} and {than}");
    }
    let compare = format!(r#"%{{lua:print(rpm.vercmp("{version}","{than}"))}}"#);
    let order = query_stdout("rpm", &["--eval", &compare]).await?;
    match order.trim().parse::<i32>() {
        Ok(order) => Ok(order > 0),
        Err(_) => bail!("rpm could not compare {version} with {than}"),
    }
}

/// Run a shell script that runs other programs, for its exit status and its
/// standard error. Killing only the shell would leave those programs behind, so
/// giving up asks the whole process group to stop, which also lets the script
/// clean up after itself.
pub(crate) async fn query_script(program: &str, env: &[(&str, &OsStr)]) -> Result<Output> {
    debug!("$ {program}");
    // Not a pipe: that closes when the caller gives up, and the shell would die
    // of writing to it before it has cleaned up.
    let mut stderr = tempfile::tempfile()?;
    let mut command = tokio::process::Command::new(program);
    command
        .envs(env.iter().copied())
        .env("LC_ALL", "C")
        .env("LANGUAGE", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr.try_clone()?);
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command
        .spawn()
        .wrap_err_with(|| format!("could not run {program}"))?;
    #[cfg(unix)]
    let mut group = ProcessGroup(child.id());
    let status = child.wait().await;
    #[cfg(unix)]
    {
        group.0 = None;
    }
    let mut output = Output {
        status: status.wrap_err_with(|| format!("could not run {program}"))?,
        stdout: vec![],
        stderr: vec![],
    };
    stderr.rewind()?;
    stderr.read_to_end(&mut output.stderr)?;
    Ok(output)
}

/// The process group of a running child, stopped when this is dropped.
#[cfg(unix)]
struct ProcessGroup(Option<u32>);

#[cfg(unix)]
impl Drop for ProcessGroup {
    fn drop(&mut self) {
        use nix::sys::signal::{Signal, killpg};
        if let Some(id) = self.0.and_then(|id| i32::try_from(id).ok()) {
            let _ = killpg(nix::unistd::Pid::from_raw(id), Signal::SIGTERM);
        }
    }
}

/// The standard output of a [`query`] that has to succeed.
pub(crate) async fn query_stdout(program: &str, args: &[&str]) -> Result<String> {
    let output = query(program, args).await?;
    if !output.status.success() {
        return Err(query_error(program, args, &output));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// A failed [`query`], with each line of its standard error once: zypper
/// repeats its message for every repository.
pub(crate) fn query_error(program: &str, args: &[&str], output: &Output) -> jdx_err::Report {
    let command = args.iter().find(|arg| !arg.starts_with('-'));
    let command = command.map_or_else(|| program.to_string(), |arg| format!("{program} {arg}"));
    let stderr = String::from_utf8_lossy(&output.stderr);
    let mut lines: Vec<&str> = vec![];
    for line in stderr.lines().map(str::trim) {
        if !line.is_empty() && !lines.contains(&line) {
            lines.push(line);
        }
    }
    jdx_err::err!("{command} failed ({}): {}", output.status, lines.join("\n"))
}

#[cfg(test)]
pub(crate) mod testing {
    use crate::{PackageDesiredState, PackageRequest, PackageState, PackageStatus};

    /// An installed package that the config asks for without a version.
    pub(crate) fn installed(name: &str, version: &str) -> PackageStatus {
        PackageStatus {
            request: PackageRequest {
                name: name.to_string(),
                version: None,
                tap_url: None,
                desired: PackageDesiredState::Present,
            },
            state: PackageState::Installed {
                version: version.to_string(),
            },
            display_name: None,
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::time::Duration;

    #[tokio::test]
    async fn giving_up_on_a_script_stops_what_it_runs() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("script");
        // The trap runs once `sleep` has ended, so the marker shows that both
        // did. The child says itself that it runs: a signal is lost on one that
        // the shell is just starting.
        let body = "#!/bin/sh\ntrap 'touch \"$MARKER\"; exit' TERM\nsh -c 'touch \"$MARKER.started\"; exec sleep 30'\n";
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let marker = dir.path().join("marker");
        let appears = async |path: &std::path::Path| {
            for _ in 0..80 {
                if path.exists() {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            false
        };
        let started = dir.path().join("marker.started");
        let env = [("MARKER", marker.as_os_str())];
        tokio::select! {
            output = super::query_script(script.to_str().unwrap(), &env) => panic!("{output:?}"),
            started = appears(&started) => assert!(started),
        }
        assert!(appears(&marker).await);
    }
}
