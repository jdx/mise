//! What a package manager says about newer versions of installed packages, for
//! `mise bootstrap packages outdated`.

use std::process::{Output, Stdio};

use jdx_err::{Result, WrapErr};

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
}

impl PackageUpdate {
    pub fn new(state: UpdateState, available: impl Into<String>) -> Self {
        Self {
            state,
            available: Some(available.into()).filter(|version| !version.is_empty()),
        }
    }

    pub fn current(status: &PackageStatus) -> Self {
        Self::new(
            UpdateState::Current,
            status.state.installed_version().unwrap_or_default(),
        )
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
