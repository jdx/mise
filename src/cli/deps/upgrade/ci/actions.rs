//! jactionlint owns release selection and editing. Keep its work in a
//! scratch repo until every workflow and the optional lockfile agree.
use std::path::Path;
use std::process::{Command, Stdio};

use eyre::{Result, WrapErr, bail};
use regex::Regex;
use serde::Deserialize;
use std::sync::LazyLock;

use super::{Change, DepsUpgrade, Plan, cutoff, files, workflow};
use crate::config::Config;
use crate::toolset::ToolsetBuilder;

const LOCK: &str = ".github/workflows/actions.lock";

#[derive(Deserialize)]
struct Finding {
    kind: String,
    message: String,
}

fn changed(path: &Path, old: &str, new: &str) -> Result<Change> {
    static USE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r##"^([ \t]*(?:- )?uses:[ \t]*['"]?)([\w./-]+)@([^\s'"#]+)['"]?[ \t]*(?:#[ \t]*v?([0-9]+)\b)?"##
    ).unwrap()
    });
    let (Some(before), Some(after)) = (USE.captures(old), USE.captures(new)) else {
        bail!("unexpected jactionlint edit in {}", path.display());
    };
    if before[1] != after[1] || before[2] != after[2] {
        bail!("jactionlint changed an action name in {}", path.display());
    }
    let major = |m: &regex::Captures<'_>| {
        m.get(4).map(|c| c.as_str().to_owned()).or_else(|| {
            let tag = &m[3];
            if tag.len() == 40 {
                return None;
            }
            let part = tag.trim_start_matches('v').split('.').next()?;
            part.parse::<u64>().ok().map(|v| v.to_string())
        })
    };
    let breaking = major(&before)
        .zip(major(&after))
        .is_some_and(|(a, b)| a != b);
    Ok(Change {
        path: path.to_owned(),
        name: before[2].to_owned(),
        from: before[3].to_owned(),
        to: after[3].to_owned(),
        breaking,
        deferred: false,
    })
}

pub(super) async fn plan(root: &Path, opts: &DepsUpgrade) -> Result<Plan> {
    let lock = root.join(LOCK);
    if lock.is_symlink() || (lock.try_exists()? && dunce::canonicalize(&lock)? != lock) {
        bail!("expected a regular actions.lock without symlinks");
    }
    let config = Config::get().await?;
    let tools = ToolsetBuilder::new().build(&config).await?;
    let (env, removed, mut paths) = tools.env_with_path_removals_and_paths(&config).await?;
    // A shim would rediscover tools from the temporary repository. Resolve
    // the project's binaries first, then tools supplied by an outer mise x.
    paths.extend(crate::env::PATH_NON_PRISTINE.iter().cloned());
    paths.retain(|dir| {
        !crate::file::is_mise_shims_dir(dir) && !crate::file::is_command_wrapper_dir(dir)
    });
    let temp = super::super::private_tempdir()?;
    let work = temp.path();
    // A pull request run keeps the token that publishes it away from the
    // tools the project picks, as the lockfile providers do.
    let tokens = if opts.pr {
        super::super::github_token_vars()
    } else {
        Default::default()
    };
    let command = |name: &str| {
        let program = crate::file::which_spawnable_in(name, &paths).unwrap_or_else(|| name.into());
        let mut cmd = Command::new(program);
        for key in &removed {
            cmd.env_remove(key);
        }
        cmd.envs(&env).current_dir(work).stderr(Stdio::inherit());
        for key in &tokens {
            cmd.env_remove(key);
        }
        for key in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_COMMON_DIR",
            "GIT_OBJECT_DIRECTORY",
        ] {
            cmd.env_remove(key);
        }
        cmd
    };
    let mut inputs = Vec::new();
    for path in files(root, true) {
        let path = path?;
        let config = matches!(
            path.to_str(),
            Some(".github/jactionlint.yaml" | ".github/jactionlint.yml")
        );
        if !workflow(&path)
            && !config
            && !matches!(
                path.file_name().and_then(|s| s.to_str()),
                Some("action.yml" | "action.yaml")
            )
        {
            continue;
        }
        let text = std::fs::read_to_string(root.join(&path))?;
        let copy = work.join(&path);
        std::fs::create_dir_all(copy.parent().expect("project file"))?;
        std::fs::write(&copy, &text)?;
        if !config {
            inputs.push((path, text));
        }
    }
    if inputs.is_empty() {
        return Ok(Plan::default());
    }
    inputs.sort();
    // Exclude actions.lock until the final selection. Otherwise jactionlint
    // would relock every candidate through the gh extension before filtering.
    if !command("git").args(["init", "-q"]).status()?.success() {
        bail!("could not initialize a temporary Git repository");
    }
    let mut update = command("jactionlint");
    update.args(["update", "--apply", "--freeze", "--format=json"]);
    let now = crate::duration::process_now();
    if let Some(deadline) = cutoff(opts)? {
        let day = 86_400_000_000_000_i128;
        let age = (now.as_nanosecond() - deadline.as_nanosecond()).max(0);
        update.arg(format!("--min-age={}", (age + day - 1) / day));
    } else if opts.minimum_release_age.is_some() {
        update.arg("--min-age=0");
    }
    for name in &opts.package {
        update.arg(format!("--include-action=^{}$", regex::escape(name)));
    }
    for name in &opts.exclude_package {
        update.arg(format!("--exclude-action=^{}$", regex::escape(name)));
    }
    for name in &opts.age_exclude {
        update.arg(format!(
            "--action-rule=^{}[/@]=cooldown:0",
            regex::escape(name)
        ));
    }
    let output = update
        .output()
        .wrap_err("running jactionlint update (install jactionlint with mise use jactionlint)")?;
    if !output.status.success() {
        bail!("jactionlint update failed with {}", output.status);
    }
    for finding in
        serde_json::from_slice::<Option<Vec<Finding>>>(&output.stdout)?.unwrap_or_default()
    {
        if finding.kind == "update-unverified" {
            bail!("{}", finding.message);
        }
    }
    let mut plan = Plan::default();
    for (path, before) in inputs {
        let copy = work.join(&path);
        let updated = std::fs::read_to_string(&copy)?;
        if updated == before {
            plan.edit(root, &path, before, updated);
            continue;
        }
        let mut result = String::new();
        let mut lines = updated.split_inclusive('\n');
        for old in before.split_inclusive('\n') {
            let Some(new) = lines.next() else {
                bail!("jactionlint removed workflow lines")
            };
            if old != new {
                let change = changed(&path, old, new)?;
                if (opts.package.is_empty() || opts.package.contains(&change.name))
                    && !opts.exclude_package.contains(&change.name)
                    && (opts.bump || !change.breaking)
                {
                    plan.changes.push(change);
                    result.push_str(new);
                    continue;
                }
            }
            result.push_str(old);
        }
        if lines.next().is_some() {
            bail!("jactionlint added workflow lines")
        }
        std::fs::write(copy, &result)?;
        plan.edit(root, &path, before, result);
    }
    if !opts.dry_run && !plan.changes.is_empty() && root.join(LOCK).try_exists()? {
        let original = std::fs::read_to_string(root.join(LOCK))?;
        std::fs::write(work.join(LOCK), &original)?;
        for args in [
            &["--no-interactive", "--no-narrow"][..],
            &["--verify-local"],
        ] {
            let status = command("gh-actions-lock")
                .args(args)
                .stdout(Stdio::inherit())
                .status()
                .wrap_err("updating actions.lock (install gh-actions-lock)")?;
            if !status.success() {
                bail!("gh-actions-lock failed with {status}");
            }
        }
        plan.edit(
            root,
            Path::new(LOCK),
            original,
            std::fs::read_to_string(work.join(LOCK))?,
        );
    }
    Ok(plan)
}
