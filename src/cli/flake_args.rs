//! `--flake`, `--no-flake` and `--hook`: select a flake development shell as
//! the top layer of a command's environment. Without them, `MISE_FLAKE` or the
//! project's `[flake]` selects one. See [crate::toolset::FlakeEnv].
use crate::config::Config;
pub(crate) use crate::flake::FlakeLayer;
#[cfg(nix_store)]
use crate::flake::prepare_and_record;
use crate::flake::{Selection, layer_env as env, selected_layer};
use jdx_err::Result;
use std::sync::Arc;

#[derive(Debug, Default, Clone, usage_rs::Args)]
pub(crate) struct FlakeArgs {
    /// [experimental] Add a local flake's development shell to the environment
    ///
    /// FLAKE is a local directory with an optional #name, as for `mise nix
    /// dev`. Without a value, the nearest flake's default shell. Its
    /// stdenv setup runs once in a sandbox, and what it exports becomes the
    /// top layer of the environment: its variables win over every tool,
    /// [env] and task variable, and its PATH entries come first. The shell
    /// hook does not run unless `mise x` is given --hook. To use a shell in
    /// a whole project, set `[flake] shell = "default"` in its mise.toml.
    #[usage(
        long,
        value_name = "FLAKE",
        num_args = 0..=1,
        require_equals = true,
        default_missing = ".",
        verbatim_doc_comment
    )]
    pub flake: Option<String>,

    /// Run without a flake development shell
    ///
    /// Also without the one that `[flake]` in mise.toml or MISE_FLAKE selects.
    #[usage(long, conflicts = "flake", verbatim_doc_comment)]
    pub no_flake: bool,

    /// [experimental] Run the flake shell's hook on the host before the command
    ///
    /// Only `mise x` runs the hook. For tasks, use
    /// `mise x --flake --hook -- mise run TASK`, which runs them
    /// inside the shell, below the project's tools and [env]. The hook is
    /// project code. It runs with your permissions, files and network, in
    /// bash, and what it exports reaches the command. Trusting the project
    /// is enough to run it, also after it changes, and `mise x` trusts the
    /// project's mise config by itself. In paranoid mode's config category
    /// mise asks you to approve its exact text first.
    #[usage(long, requires = ["flake"], verbatim_doc_comment)]
    pub hook: bool,
}

impl FlakeArgs {
    /// The flake shell the user selected for this command: with `--flake`, or
    /// for the whole shell with `MISE_FLAKE`.
    pub(crate) fn explicit(&self, config: &Config) -> bool {
        self.selection(config)
            .is_some_and(|selection| selection.project.is_none())
    }

    /// The flake shell of this command, if any.
    fn selection(&self, config: &Config) -> Option<Selection> {
        if self.no_flake {
            return None;
        }
        match &self.flake {
            Some(reference) => Some(Selection {
                reference: reference.clone(),
                project: None,
            }),
            None => crate::flake::selection(config),
        }
    }

    /// Refuse a flake reference in the word after a bare `--flake`. The flag
    /// takes its value only after `=`, so the word would be taken for a tool
    /// or a task and the nearest flake's default shell used instead.
    pub(crate) fn check_next_word(&self) -> Result<()> {
        self.check_words(&crate::env::ARGS.read().unwrap())
    }

    /// Reads the words as typed: a parsed tool has lost what followed an `@`,
    /// and a parsed `--flake` equals an explicit `--flake=.`.
    fn check_words(&self, words: &[String]) -> Result<()> {
        let mut words = words.iter().take_while(|word| *word != "--");
        // The first one is mise's: flags after a task name belong to the task.
        let flag = words.find(|word| *word == "--flake" || word.starts_with("--flake="));
        if self.flake.is_none() || flag.is_none_or(|flag| flag != "--flake") {
            return Ok(());
        }
        let Some(word) = words.next() else {
            return Ok(());
        };
        let (path, named) = match word.split_once('#') {
            Some((path, _)) => (path, true),
            None => (word.as_str(), false),
        };
        let dir = path.strip_prefix("path:").unwrap_or(path);
        let is_path = named
            || dir != path
            || path.starts_with('.')
            || std::path::Path::new(path).is_absolute();
        let flake = std::path::Path::new(if dir.is_empty() { "." } else { dir }).join("flake.nix");
        jdx_err::ensure!(
            !is_path || !flake.exists(),
            "to use the flake {word}, write --flake={} with an equals sign",
            shell_words::quote(word)
        );
        Ok(())
    }

    /// Evaluate the selected shell, realize its inputs and capture its
    /// environment. An untrusted flake prompts on a terminal, if a flag names
    /// it. A shell is taken from its last preparation if nothing changed since,
    /// unless its hook is to run. One that `MISE_FLAKE` or `[flake]` selects is
    /// only prepared again with `may_prepare`: without it a command does not
    /// install what it lacks.
    pub(crate) async fn prepare(
        &self,
        config: &Arc<Config>,
        may_prepare: bool,
    ) -> Result<Option<FlakeLayer>> {
        let Some(selection) = self.selection(config) else {
            return Ok(None);
        };
        if self.flake.is_none() {
            return selected_layer(config, &selection, may_prepare).await;
        }
        #[cfg(nix_store)]
        {
            use crate::backend::nix_flake;
            if !self.hook
                && let Some(last) = nix_flake::last_command_layer(config, &selection)
            {
                last.notices.iter().for_each(crate::flake::show);
                return Ok(Some(last.layer));
            }
            let request = crate::flake::request(&selection, true);
            let prepare = nix_flake::Prepare {
                hook: self.hook,
                selection,
                record: match self.hook {
                    true => nix_flake::Record::No,
                    false => nix_flake::Record::Command,
                },
                reuse: true,
                rebuild: false,
                repeat: true,
            };
            let layer = nix_flake::prepare_layer(config.clone(), request, prepare).await?;
            if self.hook
                && let Some(hook) = layer.hook.as_deref()
            {
                nix_flake::approve_hook(
                    &layer.dir,
                    &layer.attribute,
                    hook,
                    &layer.functions,
                    &nix_flake::code_bearing(&layer.env.variables),
                )?;
            }
            Ok(Some(layer))
        }
        #[cfg(not(nix_store))]
        crate::flake::no_backend("--flake")
    }

    /// Prepare the shell this command names, or the project's, and leave a
    /// record of it for `mise activate`. Returns it as an absolute reference
    /// that `MISE_FLAKE` can hold.
    pub(crate) async fn prepare_for_shell(&self, config: &Arc<Config>) -> Result<String> {
        let reference = self.flake.clone().unwrap_or_else(|| ".".into());
        #[cfg(nix_store)]
        {
            let selection = Selection {
                reference,
                project: None,
            };
            let layer = prepare_and_record(config, &selection, true, None).await?;
            let scheme = if selection.reference.starts_with("path:") {
                "path:"
            } else {
                ""
            };
            let name = match selection.reference.split_once('#') {
                Some((_, name)) if !name.is_empty() => format!("#{name}"),
                _ => String::new(),
            };
            let dir: std::path::PathBuf = layer.dir.components().collect();
            Ok(format!("{scheme}{}{name}", dir.display()))
        }
        #[cfg(not(nix_store))]
        {
            let _ = (config, reference);
            crate::flake::no_backend("--flake")
        }
    }
}

/// Have the next `--flake` in this project check all files of its shell. For `mise install`,
/// before anything in it can fail.
pub(crate) fn forget_commands() {
    #[cfg(nix_store)]
    if let Ok(dir) = std::env::current_dir() {
        crate::backend::nix_flake::forget_command_layers(&dir);
    }
}

/// [forget_commands] for the flake that `config` selects, if that is in another project.
pub(crate) fn forget_commands_of_selected(config: &Config) {
    #[cfg(nix_store)]
    if let Some(selection) = crate::flake::selection(config) {
        crate::backend::nix_flake::forget_selected_command_layers(&selection);
    }
    #[cfg(not(nix_store))]
    let _ = config;
}

/// Prepare the selected shell for `mise install`, checking everything it
/// depends on again. Returns whether a `dry_run` left something to do.
/// With `force`, its packages that no cache has are built again.
pub(crate) async fn install(config: &Arc<Config>, dry_run: bool, force: bool) -> Result<bool> {
    if let Some(ignored) = crate::flake::ignored(config) {
        warn!("{ignored}");
    }
    let Some(selection) = crate::flake::selection(config) else {
        return Ok(false);
    };
    #[cfg(nix_store)]
    {
        use crate::backend::nix_flake;
        use jdx_err::WrapErr;
        let prepared = matches!(
            nix_flake::last_layer(config, &selection),
            Ok(Ok(last)) if last.unchanged
        );
        if dry_run {
            if !prepared || force {
                info!(
                    "[dry-run] Would prepare flake shell {}",
                    selection.reference
                );
            }
            return Ok(!prepared || force);
        }
        // Everything is checked here, so a prepared shell is not used as it is.
        let install = crate::flake::Install { force };
        prepare_and_record(config, &selection, false, Some(install))
            .await
            .wrap_err_with(|| format!("preparing the flake shell {}", selection.reference))?;
        if !prepared {
            info!("prepared flake shell {}", selection.reference);
        }
        crate::backend::nix_flake::update_certificates();
        Ok(false)
    }
    #[cfg(not(nix_store))]
    {
        let _ = (dry_run, force, selection);
        Ok(false)
    }
}

/// Put the layer's environment into `ts`, above everything else in it.
pub(crate) fn apply(layer: &FlakeLayer, ts: &mut crate::toolset::Toolset) {
    ts.flake = Some(env(layer));
}

/// Directories to skip when looking up a bare command on `PATH` after the hook.
///
/// Mirrors the non-hook lookup in `exec_program`: mise's shim directories are
/// never searched (avoiding recursive re-entry through a shim), and the command
/// wrapper directory is skipped when `skip_wrapper_dirs` is set (either the
/// wrapper is already running or this config does not wrap the command).
#[cfg(nix_store)]
fn hook_exclude_dirs(skip_wrapper_dirs: bool) -> Vec<std::path::PathBuf> {
    let mut dirs = Vec::with_capacity(if skip_wrapper_dirs { 3 } else { 2 });
    dirs.push(crate::dirs::shims());
    dirs.push(crate::dirs::system_shims());
    if skip_wrapper_dirs {
        dirs.push(crate::dirs::COMMAND_WRAPPERS.clone());
    }
    dirs.retain(|dir| !dir.as_os_str().is_empty());
    dirs
}

#[cfg(nix_store)]
fn build_hook_command(
    hook: &str,
    functions: &str,
    function_names: &[String],
    argv: &[std::ffi::OsString],
    mut env: std::collections::BTreeMap<std::ffi::OsString, std::ffi::OsString>,
    exclude_dirs: &[std::path::PathBuf],
    runtime: &std::path::Path,
) -> Result<(std::process::Command, std::path::PathBuf)> {
    use jdix_nix_build::{DevShellLaunch, DevShellProgram};
    let cwd = crate::dirs::CWD.clone().unwrap_or_default();
    // The shell's own bash comes first on its PATH.
    let bash = which::which_in("bash", env.get(std::ffi::OsStr::new("PATH")), &cwd)
        .unwrap_or_else(|_| "/bin/bash".into());
    let mut above = std::collections::BTreeMap::new();
    let marker = std::ffi::OsStr::new(crate::secrets::DENIED_MARKER);
    if env.get(marker).is_none_or(|value| value.is_empty()) {
        env.insert(
            marker.into(),
            crate::secrets::SecretsDenied::FlakeHook.marker().into(),
        );
        // Empty is unmarked: set again after the hook, for the command.
        above.insert(marker.into(), std::ffi::OsString::new());
    }
    // The hook can't change what the user keeps private.
    let user_go = std::ffi::OsStr::new(mise_util::user_go::HANDED_ON);
    if let Some(value) = env.get(user_go) {
        above.insert(user_go.into(), value.clone());
    }
    let launch = DevShellLaunch {
        env: &env,
        bash: &bash,
        hook: Some(hook),
        functions,
        function_names,
        above: &above,
        record: false,
        runtime,
    };
    let command = launch.command(DevShellProgram::CommandExcluding { argv, exclude_dirs })?;
    Ok((command, bash))
}

/// Run the shell hook in bash on the host, with stdenv's functions defined,
/// then replace bash with `argv`, in the complete environment `env`. The
/// shell is the top layer, so only the user's Go settings are set again
/// after its hook. As for mise's own hooks, a `mise run` the hook starts refuses task secrets;
/// the command after it keeps its own, unless a launcher outside mise
/// already refused them. mise
/// waits for the command and exits with its status. The command inherits
/// the inputs' lock too, so they stay in place should mise exit first.
#[cfg(nix_store)]
pub(crate) async fn run_with_hook(
    layer: &FlakeLayer,
    hook: &str,
    argv: Vec<std::ffi::OsString>,
    env: std::collections::BTreeMap<std::ffi::OsString, std::ffi::OsString>,
    skip_wrapper_dirs: bool,
) -> Result<()> {
    let runtime = layer.launcher_dir()?;
    let exclude_dirs = hook_exclude_dirs(skip_wrapper_dirs);
    let (mut command, bash) = build_hook_command(
        hook,
        &layer.functions,
        &layer.function_names,
        &argv,
        env,
        &exclude_dirs,
        runtime.path(),
    )?;
    debug!(
        "running the {} hook in {} before {:?}",
        layer.attribute,
        bash.display(),
        argv
    );
    layer.share_with_children()?;
    // mise outlives the command, so the inputs stay in place until it exits.
    let status =
        tokio::task::spawn_blocking(move || super::nix::supervise(&mut command)).await???;
    drop(runtime);
    super::nix::exit_status(status)
}

#[cfg(test)]
mod next_word_tests {
    use super::*;

    fn check(flake: Option<&str>, words: &[&str]) -> Result<()> {
        let args = FlakeArgs {
            flake: flake.map(str::to_string),
            ..Default::default()
        };
        let words: Vec<_> = words.iter().map(|word| word.to_string()).collect();
        args.check_words(&words)
    }

    #[test]
    fn a_flake_after_a_bare_flag_needs_an_equals_sign() {
        let tmp = tempfile::tempdir().unwrap();
        // A tool name would end at the `@`.
        let project = tmp.path().join("app@main");
        std::fs::create_dir(&project).unwrap();
        std::fs::write(project.join("flake.nix"), "{ }").unwrap();
        let dir = project.to_str().unwrap();
        for word in [
            dir.to_string(),
            format!("{dir}#ci"),
            format!("path:{dir}"),
            format!("path:{dir}#ci"),
        ] {
            let error = check(Some("."), &["--flake", &word])
                .unwrap_err()
                .to_string();
            assert!(error.contains("--flake="), "{error}");
            // The flag has its value, is absent, or belongs to the command.
            check(Some("."), &["--flake=.", &word]).unwrap();
            check(None, &["--flake", &word]).unwrap();
            check(Some("."), &["--flake=.", "--", "--flake", &word]).unwrap();
            check(Some("."), &["--flake=.", "test", "--flake", &word]).unwrap();
            check(Some("."), &["--flake", "test", "--flake", &word]).unwrap();
        }
        // Tools, tasks and scripts keep their meaning.
        for word in ["node@24", "test", "//app:build", "./script.sh", "npm:a#b"] {
            check(Some("."), &["--flake", word]).unwrap();
        }
        check(Some("."), &["--flake"]).unwrap();
        check(Some("."), &["--flake", "--", dir]).unwrap();
    }
}

#[cfg(all(test, nix_store))]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::os::unix::fs::PermissionsExt;

    fn write_executable(dir: &std::path::Path, name: &str, body: &str) {
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn hook_exclude_dirs_includes_shims_and_optional_wrappers() {
        let without_wrappers = hook_exclude_dirs(false);
        assert!(without_wrappers.contains(&crate::dirs::shims()));
        assert!(without_wrappers.contains(&crate::dirs::system_shims()));
        assert!(!without_wrappers.contains(&*crate::dirs::COMMAND_WRAPPERS));

        let with_wrappers = hook_exclude_dirs(true);
        assert!(with_wrappers.contains(&crate::dirs::shims()));
        assert!(with_wrappers.contains(&crate::dirs::system_shims()));
        assert!(with_wrappers.contains(&*crate::dirs::COMMAND_WRAPPERS));
    }

    #[test]
    fn build_hook_command_skips_excluded_wrapper_dir_after_hook() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let wrapper_dir = root.join("command-wrappers");
        let real_dir = root.join("real-bin");
        let runtime = root.join("runtime");
        std::fs::create_dir(&wrapper_dir).unwrap();
        std::fs::create_dir(&real_dir).unwrap();
        std::fs::create_dir(&runtime).unwrap();
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();

        write_executable(
            &wrapper_dir,
            "demo-tool",
            "#!/bin/sh\necho wrapper:$HOOK_MARKER:$PATH\n",
        );
        write_executable(
            &real_dir,
            "demo-tool",
            "#!/bin/sh\necho real:$HOOK_MARKER:$PATH\n",
        );

        let path = std::env::join_paths([
            wrapper_dir.as_path(),
            real_dir.as_path(),
            std::path::Path::new("/usr/bin"),
            std::path::Path::new("/bin"),
        ])
        .unwrap();
        let mut env = BTreeMap::new();
        env.insert(OsString::from("PATH"), path);
        let argv = vec![OsString::from("demo-tool")];

        // Even if the hook re-prepends the wrapper dir, CommandExcluding skips it
        // while keeping PATH intact for the child.
        let hook = format!(
            "export HOOK_MARKER=ran PATH=\"{}:$PATH\"",
            wrapper_dir.display()
        );
        let (mut cmd, _) = build_hook_command(
            &hook,
            "",
            &[],
            &argv,
            env.clone(),
            std::slice::from_ref(&wrapper_dir),
            &runtime,
        )
        .unwrap();
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.starts_with("real:ran:"),
            "unexpected stdout: {stdout}"
        );
        assert!(
            stdout.contains(&wrapper_dir.to_string_lossy().into_owned()),
            "child PATH should retain wrapper dir: {stdout}"
        );

        // When wrapper dir is not excluded, the wrapper wins.
        let runtime2 = root.join("runtime2");
        std::fs::create_dir(&runtime2).unwrap();
        std::fs::set_permissions(&runtime2, std::fs::Permissions::from_mode(0o700)).unwrap();
        let (mut cmd, _) = build_hook_command(&hook, "", &[], &argv, env, &[], &runtime2).unwrap();
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.starts_with("wrapper:ran:"),
            "unexpected stdout: {stdout}"
        );
    }
}
