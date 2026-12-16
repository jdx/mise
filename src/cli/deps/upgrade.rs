mod inputs;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use eyre::{Result, WrapErr, bail};

use crate::config::{Config, Settings, SettingsExt};
use crate::deps::{DepsCommand, DepsEngine};
use crate::toolset::ToolsetBuilder;

/// Refresh existing Cargo, aube, npm and uv lockfiles within the project's version ranges
///
/// Looks for each manifest and lockfile together in the current directory.
/// Runs Cargo and uv in the mise environment. Existing aube and npm lockfiles
/// use mise's embedded aube, so no external JavaScript package manager is
/// required. This does not run install providers or update mise tools.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example("mise deps upgrade", help = "Update all supported lockfiles here"),
    example(
        "mise deps upgrade npm",
        help = "Update the npm lockfile with embedded aube"
    ),
    example("mise deps upgrade uv", help = "Update only uv.lock")
)]
pub(super) struct DepsUpgrade {
    /// Update only this package manager's lockfile
    #[usage(choices("cargo", "aube", "npm", "uv"))]
    provider: Option<String>,

    /// List the commands without running them
    #[usage(long, short = 'n')]
    pub(super) dry_run: bool,
}

impl DepsUpgrade {
    pub(super) async fn run(self) -> Result<()> {
        let locks = discover(self.provider.as_deref())?;
        update(&locks, self.dry_run).await
    }
}

#[derive(Debug)]
pub(in crate::cli) struct ProjectLock {
    provider: &'static str,
    manifest: PathBuf,
    pub lockfile: PathBuf,
    command: DepsCommand,
}

impl ProjectLock {
    // A workspace member may still have a standalone lockfile. Running the
    // manager there would update a different file, outside the PR snapshot.
    fn check_workspace(
        &self,
        env: &BTreeMap<String, String>,
        remove: &BTreeSet<String>,
    ) -> Result<()> {
        let root = self.manifest.parent().expect("absolute manifest path");
        let cmd = &self.command;
        let query = |args: &[&str]| -> Result<PathBuf> {
            let mut probe = Command::new(&cmd.program);
            for key in remove {
                probe.env_remove(key);
            }
            let output = probe
                .current_dir(root)
                .envs(env)
                .envs(&cmd.env)
                .args(args)
                .output()
                .wrap_err_with(|| format!("running {} {}", cmd.program, args.join(" ")))?;
            if !output.status.success() {
                bail!(
                    "{} {} failed: {}",
                    cmd.program,
                    args.join(" "),
                    String::from_utf8_lossy(&output.stderr).trim()
                );
            }
            let path = String::from_utf8(output.stdout)?;
            Ok(PathBuf::from(path.trim_end_matches(['\r', '\n'])))
        };
        let owner = match self.provider {
            "cargo" => {
                let mut manifest =
                    query(&["locate-project", "--workspace", "--message-format", "plain"])?;
                manifest.pop();
                manifest
            }
            "uv" => query(&["workspace", "dir"])?,
            "aube" | "npm" => {
                // An ancestor workspace only owns projects selected by its
                // member globs. A nonmember has its own independent lockfile.
                let Some(workspace) = root
                    .ancestors()
                    .find(|dir| aube::embed::is_workspace_project_root(dir))
                else {
                    return Ok(());
                };
                if workspace == root || !aube_members(workspace)?.contains(&root.canonicalize()?) {
                    return Ok(());
                }
                workspace.to_owned()
            }
            _ => unreachable!("only built-in package managers are discovered"),
        };
        if dunce::canonicalize(&owner)? != dunce::canonicalize(root)? {
            bail!(
                "{} would update a different lockfile; run `mise deps upgrade` at the workspace root {}",
                self.provider,
                owner.display()
            );
        }
        Ok(())
    }

    // An earlier command (including a tool install) can replace either file
    // between discovery and execution. Never follow a replacement symlink.
    fn check_files(&self) -> Result<()> {
        for path in [&self.manifest, &self.lockfile] {
            if !std::fs::symlink_metadata(path)
                .wrap_err_with(|| format!("checking {}", path.display()))?
                .is_file()
            {
                bail!(
                    "{} must be a regular file, not a symlink or directory",
                    path.display()
                );
            }
        }
        Ok(())
    }
}

fn aube_members(root: &Path) -> Result<Vec<PathBuf>> {
    // Match aube's CLI, including parent-relative workspace patterns.
    // Its default discovery returns lexical paths, even for symlinked members.
    aube::embed::discover_workspace_packages(root, Default::default())
        .map_err(|err| eyre::eyre!("discovering aube workspace members: {err}"))?
        .into_iter()
        .map(|path| Ok(path.canonicalize()?))
        .collect()
}

/// Discover once, before the tool upgrade, so the PR's file list and the
/// commands we run agree even if a tool install creates more files.
pub(in crate::cli) fn discover(only: Option<&str>) -> Result<Vec<ProjectLock>> {
    Settings::get().ensure_experimental("project dependency upgrades")?;
    Settings::ensure_not_safe("project dependency upgrades")?;
    let cwd = std::env::current_dir()?;
    let mut locks = Vec::new();
    let npm_lock = if cwd.join("npm-shrinkwrap.json").exists() {
        "npm-shrinkwrap.json"
    } else {
        "package-lock.json"
    };
    let aube_args = &[
        "update",
        "--lockfile-only",
        "--no-save",
        "--no-frozen-lockfile",
        "--ignore-scripts",
        "--ignore-pnpmfile",
    ][..];
    for (provider, args, manifest, lockfile) in [
        ("cargo", &["update"][..], "Cargo.toml", "Cargo.lock"),
        ("aube", aube_args, "package.json", "aube-lock.yaml"),
        ("npm", aube_args, "package.json", npm_lock),
        ("uv", &["lock", "--upgrade"], "pyproject.toml", "uv.lock"),
    ] {
        if only.is_some_and(|name| name != provider) {
            continue;
        }
        // Follow aube's precedence for mixed trees. The explicit npm
        // selector can still refresh an npm lockfile during a migration.
        if provider == "npm"
            && only.is_none()
            && [
                "aube-lock.yaml",
                "pnpm-lock.yaml",
                "bun.lock",
                "bun.lockb",
                "yarn.lock",
            ]
            .iter()
            .any(|name| cwd.join(name).exists())
        {
            continue;
        }
        let lock_name = lockfile;
        let manifest = cwd.join(manifest);
        let lockfile = cwd.join(lockfile);
        if !manifest.is_file() || !lockfile.is_file() {
            if only.is_some() {
                bail!(
                    "{provider} needs {} and {}",
                    manifest.display(),
                    lockfile.display()
                );
            }
            continue;
        }
        // Keep uv on the selected project even if the calling shell or CI
        // points elsewhere. Older uv releases lack --no-frozen/--no-locked.
        let mut env = BTreeMap::new();
        if provider == "uv" {
            for (key, value) in [
                ("UV_PROJECT", "."),
                ("UV_WORKING_DIR", "."),
                ("UV_FROZEN", "false"),
                ("UV_LOCKED", "false"),
            ] {
                env.insert(key.to_string(), value.to_string());
            }
        }
        let mut args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let (program, description) = if matches!(provider, "aube" | "npm") {
            // The CLI trampoline runs the linked aube update implementation
            // with the same child environment and PR token filtering as Cargo
            // and uv. Pin its output to the file the PR will snapshot.
            env.insert("AUBE_DEFAULT_LOCKFILE".into(), lock_name.into());
            env.insert("AUBE_LOCKFILE_DIR".into(), ".".into());
            env.insert("AUBE_GIT_BRANCH_LOCKFILE".into(), "false".into());
            let description = format!("aube {} (embedded, {lock_name})", args.join(" "));
            args.insert(0, aube::embed::CLI_TRAMPOLINE_ARG.to_string());
            let exe = std::env::current_exe()?
                .into_os_string()
                .into_string()
                .map_err(|_| eyre::eyre!("mise executable path is not UTF-8"))?;
            (exe, description)
        } else {
            (
                provider.to_owned(),
                format!("{provider} {}", args.join(" ")),
            )
        };
        let lock = ProjectLock {
            provider,
            manifest,
            lockfile,
            command: DepsCommand {
                program,
                args,
                description,
                cwd: Some(cwd.clone()),
                inline: false,
                env,
            },
        };
        lock.check_files()?;
        locks.push(lock);
    }
    Ok(locks)
}

pub(in crate::cli) async fn update(locks: &[ProjectLock], dry_run: bool) -> Result<()> {
    if locks.is_empty() {
        info!("no Cargo, aube, npm or uv manifest and lockfile pairs in the current directory");
        return Ok(());
    }
    if dry_run {
        for lock in locks {
            miseprintln!("{}", lock.command.description);
        }
        return Ok(());
    }
    run_updates(locks, None).await
}

// Package resolution and verification can run code from newly resolved
// dependencies. Keep the PR token out of those child environments.
const GITHUB_TOKEN_VARS: &[&str] = &[
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "GITHUB_API_TOKEN",
    "MISE_GITHUB_TOKEN",
    "MISE_GITHUB_ENTERPRISE_TOKEN",
    "GH_ENTERPRISE_TOKEN",
    "GITHUB_ENTERPRISE_TOKEN",
    // Activation can save a token's old value when project env replaces it.
    "__MISE_DIFF",
    "__MISE_SESSION",
];

pub(in crate::cli) fn github_token_vars() -> BTreeSet<String> {
    let mut keys: BTreeSet<_> = GITHUB_TOKEN_VARS.iter().map(|s| s.to_string()).collect();
    let settings = Settings::get();
    let export = settings.github.oauth_export_env.trim();
    if !export.is_empty() {
        keys.insert(export.to_owned());
    }
    // A shell activated before the export name changed can carry an older binding.
    if std::env::var_os(crate::github::oauth::EXPORT_MARKER_ENV).is_some() {
        for (name, value) in std::env::vars_os() {
            if let (Some(key), Some(token)) = (name.to_str(), value.to_str())
                && crate::github::oauth::exported_token_api_host(key, token).is_some()
            {
                keys.insert(key.to_owned());
            }
        }
    }
    keys
}

pub(in crate::cli) async fn run_updates(
    locks: &[ProjectLock],
    pr: Option<(&Path, &BTreeSet<PathBuf>)>,
) -> Result<()> {
    // A combined upgrade may just have changed the package managers themselves.
    let config = Config::reset().await?;
    let ts = ToolsetBuilder::new().build(&config).await?;
    let (mut env, mut remove) = ts.env_with_path_and_removals(&config).await?;
    // Exclude both the inherited values and overrides from the mise environment.
    if let Some((repo, tracked)) = pr {
        for key in github_token_vars() {
            env.remove(&key);
            remove.insert(key);
        }
        // Match the effective child environment, including project [env].
        let child_var = |name: &str| {
            env.get(name)
                .map(std::ffi::OsString::from)
                .or_else(|| std::env::var_os(name).filter(|_| !remove.contains(name)))
                .filter(|s| !s.is_empty())
        };
        if locks.iter().any(|l| l.provider == "uv") && child_var("UV_CONFIG_FILE").is_some() {
            bail!("unset UV_CONFIG_FILE before updating uv.lock in a pull request");
        }
        if let Some(cargo) = locks.iter().find(|l| l.provider == "cargo") {
            let root = cargo.manifest.parent().expect("absolute manifest path");
            let home = if let Some(dir) = child_var("CARGO_HOME") {
                root.join(dir)
            } else {
                let name = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
                child_var(name)
                    .map(|dir| root.join(dir))
                    .unwrap_or_else(|| crate::dirs::HOME.to_path_buf())
                    .join(".cargo")
            };
            inputs::check_cargo_config(root, &dunce::canonicalize(repo)?, tracked, &home)?;
        }
    }
    for lock in locks {
        lock.check_files()?;
        lock.check_workspace(&env, &remove)?;
        let cmd = &lock.command;
        info!("running {}", cmd.description);
        DepsEngine::execute_command(cmd, &env, &remove, None, None, None).wrap_err_with(|| {
            format!(
                "updating {} with {}",
                lock.lockfile.display(),
                cmd.description
            )
        })?;
        lock.check_files()?;
    }
    Ok(())
}
