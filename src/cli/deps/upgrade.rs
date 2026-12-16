use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use eyre::{Result, WrapErr, bail};

use crate::config::{Config, Settings, SettingsExt};
use crate::deps::{DepsCommand, DepsEngine};
use crate::toolset::ToolsetBuilder;

/// Refresh existing Cargo, npm and uv lockfiles within the project's version ranges
///
/// Looks for each manifest and lockfile together in the current directory.
/// Cargo and uv run in the mise environment. The npm provider uses embedded
/// aube for npm, pnpm, Bun, Yarn and aube lockfiles. No external JavaScript
/// package manager is required. This does not install packages or upgrade tools.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example("mise deps upgrade", help = "Update all supported lockfiles here"),
    example(
        "mise deps upgrade npm",
        help = "Update the JavaScript lockfile with embedded aube"
    ),
    example("mise deps upgrade uv", help = "Update only uv.lock")
)]
pub(super) struct DepsUpgrade {
    /// Update only this provider's lockfile
    #[usage(choices("cargo", "npm", "uv"))]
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
            "npm" => {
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
    // Match aube's lockfile precedence. Select one file for package.json
    // and pin the embedded update to it, even in a mixed checkout.
    let npm_locks = [
        "aube-lock.yaml",
        "pnpm-lock.yaml",
        "bun.lock",
        "yarn.lock",
        "npm-shrinkwrap.json",
        "package-lock.json",
    ];
    let npm_lock = npm_locks.into_iter().find(|name| cwd.join(name).exists());
    if only == Some("npm") && npm_lock.is_none() {
        bail!(
            "npm needs package.json and one of: {}",
            npm_locks.join(", ")
        );
    }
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
        (
            "npm",
            aube_args,
            "package.json",
            npm_lock.unwrap_or("package-lock.json"),
        ),
        ("uv", &["lock", "--upgrade"], "pyproject.toml", "uv.lock"),
    ] {
        if only.is_some_and(|name| name != provider) {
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
        let (program, description) = if provider == "npm" {
            // Run aube in the current mise binary with the same child
            // environment as the other providers.
            env.insert("AUBE_DEFAULT_LOCKFILE".into(), lock_name.into());
            env.insert("AUBE_LOCKFILE_DIR".into(), ".".into());
            env.insert("AUBE_GIT_BRANCH_LOCKFILE".into(), "false".into());
            if aube::embed::is_workspace_project_root(&cwd) {
                // Update members in the selected root lockfile only.
                env.insert("AUBE_SHARED_WORKSPACE_LOCKFILE".into(), "true".into());
                args.push("--recursive".into());
            }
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
        info!("no Cargo, npm or uv manifest and lockfile pairs in the current directory");
        return Ok(());
    }
    if dry_run {
        for lock in locks {
            miseprintln!("{}", lock.command.description);
        }
        return Ok(());
    }
    let config = Config::reset().await?;
    let ts = ToolsetBuilder::new().build(&config).await?;
    let (env, remove) = ts.env_with_path_and_removals(&config).await?;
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
