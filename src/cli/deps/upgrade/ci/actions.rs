//! arbitre owns release selection and editing. Keep its work in a
//! scratch repo until every workflow and the optional lockfile agree.
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use eyre::{Result, WrapErr, bail};
use regex::Regex;
use serde::Deserialize;
use std::sync::LazyLock;

use super::{Change, DepsUpgrade, Plan, cutoff, files, workflow};
use crate::config::Config;
use crate::toolset::ToolsetBuilder;

const LOCK: &str = ".github/workflows/actions.lock";

/// The repository config files arbitre reads its update policy from, in
/// its order: the jactionlint and actionlint names apply only when no
/// arbitre file exists. mise passes the first one with --config-file, so
/// jactionlint also honors an arbitre file and relative `extends` entries
/// resolve against the project rather than the scratch repo.
const CONFIGS: [&str; 6] = [
    "arbitre.yaml",
    "arbitre.yml",
    "jactionlint.yaml",
    "jactionlint.yml",
    "actionlint.yaml",
    "actionlint.yml",
];

/// arbitre stops following `extends` after this many levels.
const MAX_EXTENDS: usize = 10;

/// Picks the policy file the way arbitre does, from fixed paths so an
/// ignore rule cannot hide one, and returns it with the contents of it and
/// every local file it extends. The pins are only as current as those files.
struct Policy {
    path: PathBuf,
    /// Each file the policy is made of, canonical, with its contents.
    inputs: Vec<(PathBuf, String)>,
}

fn policy(root: &Path) -> Result<Option<Policy>> {
    let mut chosen = None;
    for name in CONFIGS {
        let path = root.join(".github").join(name);
        let Ok(meta) = path.symlink_metadata() else {
            continue;
        };
        if meta.file_type().is_symlink() {
            bail!("refusing to follow symlink .github/{name}");
        }
        if meta.is_file() && chosen.is_none() {
            chosen = Some(path);
        }
    }
    let Some(path) = chosen else {
        return Ok(None);
    };
    let mut inputs = Vec::new();
    inherited(&path, 0, &mut inputs)?;
    Ok(Some(Policy { path, inputs }))
}

fn inherited(path: &Path, depth: usize, inputs: &mut Vec<(PathBuf, String)>) -> Result<()> {
    #[derive(Deserialize)]
    struct Extends {
        #[serde(default)]
        extends: Vec<String>,
    }
    let key = dunce::canonicalize(path)?;
    if depth > MAX_EXTENDS || inputs.iter().any(|(seen, _)| *seen == key) {
        return Ok(());
    }
    let text = std::fs::read_to_string(&key)?;
    // A policy the updater cannot parse fails the run there.
    let extends = mise_util::yaml::from_str::<Extends>(&text)
        .map(|p| p.extends)
        .unwrap_or_default();
    inputs.push((key, text));
    // arbitre resolves a relative entry from the directory of the listing file.
    let dir = path.parent().expect("policy file has a directory");
    for entry in extends {
        let next = dir.join(entry);
        if next.is_file() {
            inherited(&next, depth + 1, inputs)?;
        }
    }
    Ok(())
}

#[derive(Deserialize)]
struct Finding {
    kind: String,
    message: String,
}

fn changed(tool: &str, path: &Path, old: &str, new: &str) -> Result<Change> {
    static USE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r##"^([ \t]*(?:- )?uses:[ \t]*['"]?)([\w./-]+)@([^\s'"#]+)['"]?[ \t]*(?:#[ \t]*v?([0-9]+)\b)?"##
    ).unwrap()
    });
    let (Some(before), Some(after)) = (USE.captures(old), USE.captures(new)) else {
        bail!("unexpected {tool} edit in {}", path.display());
    };
    if before[1] != after[1] || before[2] != after[2] {
        bail!("{tool} changed an action name in {}", path.display());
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
    let command = |name: &str| {
        let program = crate::file::which_spawnable_in(name, &paths).unwrap_or_else(|| name.into());
        let mut cmd = Command::new(program);
        for key in &removed {
            cmd.env_remove(key);
        }
        cmd.envs(&env).current_dir(work).stderr(Stdio::inherit());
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
    let policy = policy(root)?;
    for path in files(root, true) {
        let path = path?;
        if !workflow(&path)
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
        inputs.push((path, text));
    }
    if inputs.is_empty() {
        return Ok(Plan::default());
    }
    inputs.sort();
    // Exclude actions.lock until the final selection. Otherwise arbitre
    // would relock every candidate through the gh extension before filtering.
    if !command("git").args(["init", "-q"]).status()?.success() {
        bail!("could not initialize a temporary Git repository");
    }
    // jactionlint v2 takes the same update options and prints the same
    // findings, so a project that has not switched yet keeps working.
    let tool = if crate::file::which_spawnable_in("arbitre", &paths).is_none()
        && crate::file::which_spawnable_in("jactionlint", &paths).is_some()
    {
        deprecated_at!(
            "2026.12.11",
            "2027.12.11",
            "deps-upgrade-jactionlint",
            "jactionlint was renamed to arbitre. Run `mise use arbitre` so `mise deps upgrade github-actions` uses it."
        );
        "jactionlint"
    } else {
        "arbitre"
    };
    let mut update = command(tool);
    update.args(["update", "--apply", "--freeze", "--format=json"]);
    if let Some(policy) = &policy {
        let mut arg = std::ffi::OsString::from("--config-file=");
        arg.push(&policy.path);
        update.arg(arg);
    }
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
    let output = update.output().wrap_err_with(|| {
        format!("running {tool} update (install arbitre with mise use arbitre)")
    })?;
    if !output.status.success() {
        bail!("{tool} update failed with {}", output.status);
    }
    for finding in
        serde_json::from_slice::<Option<Vec<Finding>>>(&output.stdout)?.unwrap_or_default()
    {
        if finding.kind == "update-unverified" {
            bail!("{}", finding.message);
        }
    }
    let mut plan = Plan::default();
    // The policy chose these pins: stop if it changes before they are written.
    for (path, text) in policy.into_iter().flat_map(|p| p.inputs) {
        plan.edit(root, &path, text.clone(), text);
    }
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
                bail!("{tool} removed workflow lines")
            };
            if old != new {
                let change = changed(tool, &path, old, new)?;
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
            bail!("{tool} added workflow lines")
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_follows_arbitre_order_and_extends() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        std::fs::create_dir(root.join(".github")).unwrap();
        assert!(policy(&root).unwrap().is_none());
        std::fs::write(root.join(".github/jactionlint.yml"), "").unwrap();
        let policy_path = policy(&root).unwrap().unwrap().path;
        assert_eq!(policy_path, root.join(".github/jactionlint.yml"));
        std::fs::write(
            root.join(".github/arbitre.yaml"),
            "extends:\n  - ../shared.yaml\n  - missing.yaml\n",
        )
        .unwrap();
        // shared.yaml extends itself through more.yaml: a cycle is listed once.
        std::fs::write(root.join("shared.yaml"), "extends: [more.yaml]\n").unwrap();
        std::fs::write(root.join("more.yaml"), "extends: [shared.yaml]\n").unwrap();
        let Policy { path, inputs } = policy(&root).unwrap().unwrap();
        assert_eq!(path, root.join(".github/arbitre.yaml"));
        let inputs: Vec<_> = inputs.into_iter().map(|(path, _)| path).collect();
        assert_eq!(
            inputs,
            [
                root.join(".github/arbitre.yaml"),
                root.join("shared.yaml"),
                root.join("more.yaml"),
            ]
        );
    }

    #[test]
    fn changed_names_the_tool_in_errors() {
        let path = Path::new(".github/workflows/ci.yaml");
        let Err(err) = changed(
            "arbitre",
            path,
            "      - uses: a/b@v1\n",
            "      - uses: a/c@v1\n",
        ) else {
            panic!("a renamed action must be refused");
        };
        assert!(err.to_string().starts_with("arbitre changed"), "{err}");
        let change = changed(
            "arbitre",
            path,
            "      - uses: a/b@v1.2\n",
            "      - uses: a/b@bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb # v2.0.0\n",
        )
        .unwrap();
        assert_eq!(change.name, "a/b");
        assert!(change.breaking);
    }
}
