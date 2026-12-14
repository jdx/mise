#[cfg(unix)]
pub(super) mod brew;
pub(super) mod export;
pub(super) mod import;
pub(super) mod install;
pub(super) mod prune;
pub(super) mod status;
pub(super) mod upgrade;
#[path = "use.rs"]
pub(super) mod r#use;
pub(super) mod r#where;

/// Complete the `manager:package` arguments of `upgrade` and `apply` from `[bootstrap.packages]`.
///
/// Completion runs before any config is loaded, so another mise lists the packages. It gets the
/// line's `-C`, `-E`, `-P`, `--no-config` and `--no-env` as arguments, and so selects config as the command itself would.
fn complete_configured_packages(
    ctx: &usage_rs::complete::CompleteCtx<'_>,
    manager: Option<&[u8]>,
) -> Vec<usage_rs::complete::Candidate<'static>> {
    let typed = ctx
        .words
        .iter()
        .take(ctx.cword)
        .map(std::ffi::OsStr::new)
        .collect::<Vec<_>>();
    let Ok(cli) = crate::cli::Cli::parse_from_argv(&typed) else {
        return vec![];
    };
    let mut child = std::process::Command::new(&*crate::env::MISE_BIN);
    if let Some(dir) = cli.cd {
        // the words are as typed, so the shell has not expanded a `~` yet
        child.arg("-C").arg(crate::file::replace_path(dir));
    }
    for env in cli.env.into_iter().flatten() {
        child.arg("-E").arg(env);
    }
    for profile in cli.profile.into_iter().flatten() {
        child.arg("-P").arg(profile);
    }
    if cli.no_config {
        child.arg("--no-config");
    }
    if cli.no_env {
        child.arg("--no-env");
    }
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
