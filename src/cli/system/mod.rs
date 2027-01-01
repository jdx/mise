#[cfg(unix)]
pub(super) mod brew;
pub(super) mod export;
pub(super) mod import;
pub(super) mod install;
pub(super) mod outdated;
pub(super) mod prune;
pub(super) mod status;
pub(super) mod upgrade;
#[path = "use.rs"]
pub(super) mod r#use;
pub(super) mod r#where;

/// `text` on one line. A package manager's error can span several, which would
/// break up a table.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Complete the `manager:package` arguments of `upgrade` and `apply` from `[bootstrap.packages]`.
///
/// Completion runs before any config is loaded, so another mise lists the packages.
fn complete_configured_packages(
    ctx: &usage_rs::complete::CompleteCtx<'_>,
    manager: Option<&[u8]>,
) -> Vec<usage_rs::complete::Candidate<'static>> {
    let Some((_, mut child)) = super::completion::mise_for_line(ctx) else {
        return vec![];
    };
    let output = child
        .args(["bootstrap", "packages", "status", "--complete"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output();
    match output {
        Ok(output) if output.status.success() => String::from_utf8_lossy(&output.stdout)
            .lines()
            // `--manager` on the line leaves the other managers' packages out of the run
            .filter(|package| {
                manager.is_none_or(|only| {
                    package
                        .split_once(':')
                        .is_some_and(|(name, _)| name.as_bytes() == only)
                })
            })
            .map(|package| usage_rs::complete::Candidate::new(package.to_string()))
            .collect(),
        _ => vec![],
    }
}
