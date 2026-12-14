//! Completions for the commands of active tools that no packslip release describes, whatever
//! backend installed them: those `[completions]` declares, and the registry's defaults for
//! the tools it lists. Activation registers the lazy loader a packslip completion gets
//! ([`crate::packslip::completions`]), and the command runs when the shell asks for the
//! script, never at a prompt.
//!
//! For one command and shell, `[completions]` wins, then what the tool's packslip release
//! ships, then the registry.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use eyre::{Result, WrapErr, bail};
use indexmap::IndexMap;
use mise_config::completions::CompletionDecl;

use crate::backend::Backend;
use crate::config::{Config, Settings};
use crate::file::{self, display_path};
use crate::registry::RegistryCompletion;
use crate::toolset::{ToolVersion, Toolset};

/// What a config file says about completing one command.
pub(crate) struct Declared {
    pub(crate) decl: CompletionDecl,
    /// The config file that says it.
    pub(crate) source: PathBuf,
}

/// What `[completions]` says about each command. The nearest config file wins per command,
/// so a project can replace or turn off what global config declares.
pub(crate) fn declared(config: &Config) -> IndexMap<String, Declared> {
    let mut found = IndexMap::new();
    // from global to local, so that a nearer file replaces a parent's entry
    for config_file in config.config_files.values().rev() {
        for (command, decl) in config_file.completions() {
            let source = config_file.get_path().to_path_buf();
            found.insert(command, Declared { decl, source });
        }
    }
    if !found.is_empty()
        && !Settings::get().experimental_enabled(&mise_config::experimental::COMPLETIONS)
    {
        warn_once!(
            "[completions] is experimental, so mise ignores it. Enable it with `mise settings experimental=true`"
        );
        return IndexMap::new();
    }
    found
}

/// What the registry says about completing `command` in `shell`, for a tool installed by its
/// registry shorthand. Part of the experimental `[completions]`, so nothing without it.
fn registry_default(
    tv: &ToolVersion,
    command: &str,
    shell: &str,
) -> Option<&'static RegistryCompletion> {
    registry_defaults(tv)
        .iter()
        .find(|completion| completion.command == command && completion.covers(shell))
}

/// The registry's completions for the tool of `tv`.
fn registry_defaults(tv: &ToolVersion) -> &'static [RegistryCompletion] {
    if !Settings::get().experimental_enabled(&mise_config::experimental::COMPLETIONS) {
        return &[];
    }
    tv.ba()
        .registry_tool()
        .map(|tool| tool.completions)
        .unwrap_or_default()
}

/// Applies `[completions]` and the registry to `commands`, the commands activation
/// registers a completion loader for in `shell`, which arrives holding those a packslip
/// release ships a completion for. Adds each command an active, installed tool provides
/// that the config declares or, failing that and a packslip completion, the registry
/// lists; removes each one the config turns off. Nothing is run to find out.
pub(crate) async fn select_commands(
    config: &Arc<Config>,
    ts: &Toolset,
    shell: &str,
    commands: &mut BTreeSet<String>,
) {
    // The directories active tools put on PATH. This runs at every prompt that changes
    // the environment, so they are listed once, and only when a command has to be looked
    // for in them.
    let mut dirs: Option<Vec<PathBuf>> = None;
    let declared = declared(config);
    for (command, declared) in &declared {
        if !declared.decl.covers(shell) {
            continue;
        }
        if declared.decl.run().is_none() {
            commands.remove(command);
            continue;
        }
        if commands.contains(command) {
            continue;
        }
        if dirs.is_none() {
            dirs = Some(ts.list_paths(config).await);
        }
        if provides(dirs.as_deref().unwrap_or_default(), command) {
            commands.insert(command.clone());
        }
    }
    for (_, tv) in ts.list_current_installed_versions(config) {
        for completion in registry_defaults(&tv) {
            let command = completion.command;
            if !completion.covers(shell)
                || commands.contains(command)
                // the config has the last word, also where it turned the command off
                || declared.get(command).is_some_and(|d| d.decl.covers(shell))
            {
                continue;
            }
            if dirs.is_none() {
                dirs = Some(ts.list_paths(config).await);
            }
            if provides(dirs.as_deref().unwrap_or_default(), command) {
                commands.insert(command.to_string());
            }
        }
    }
}

/// Whether one of `dirs` holds an executable called `command`.
fn provides(dirs: &[PathBuf], command: &str) -> bool {
    let names = file::executable_names(command);
    dirs.iter().any(|dir| {
        names.iter().any(|name| {
            let candidate = dir.join(name);
            // is_file() first: a directory has the executable bit set too
            candidate.is_file() && file::is_executable(&candidate)
        })
    })
}

/// The `shell` completion script `[completions]` declares for `command`, printed by the
/// version of the tool that is active, or `None` where it declares nothing for that shell.
pub(crate) async fn script(
    config: &Arc<Config>,
    backend: &Arc<dyn Backend>,
    tv: &ToolVersion,
    command: &str,
    shell: &str,
) -> Result<Option<String>> {
    let Some(declared) = declared(config).swap_remove(command) else {
        return Ok(None);
    };
    if !declared.decl.covers(shell) {
        return Ok(None);
    }
    let source = display_path(&declared.source);
    let Some(run) = declared.decl.run() else {
        bail!("[completions] in {source} turns off completions for {command}");
    };
    generate(config, backend, tv, command, shell, run, &source)
        .await
        .map(Some)
}

/// The `shell` completion script of `command` as the registry says the tool prints it, or
/// `None` where the registry says nothing for that tool, command and shell.
pub(crate) async fn registry_script(
    config: &Arc<Config>,
    backend: &Arc<dyn Backend>,
    tv: &ToolVersion,
    command: &str,
    shell: &str,
) -> Result<Option<String>> {
    let Some(completion) = registry_default(tv, command, shell) else {
        return Ok(None);
    };
    generate(
        config,
        backend,
        tv,
        command,
        shell,
        completion.run,
        "mise's registry",
    )
    .await
    .map(Some)
}

/// Runs `run`, which `source` gives as the completion of `command`, and returns the script
/// it prints for `shell`.
///
/// This happens when a shell completes `command`, which is when the user was about to run
/// the tool anyway. The output is cached with the tool version, so the tool runs once per
/// version, shell and command line rather than at every tab.
async fn generate(
    config: &Arc<Config>,
    backend: &Arc<dyn Backend>,
    tv: &ToolVersion,
    command: &str,
    shell: &str,
    run: &str,
    source: &str,
) -> Result<String> {
    let argv = argv(run, shell)
        .wrap_err_with(|| format!("the completion of {command} in {source} is not a command"))?;
    let path = executable(config, backend, tv, command, &argv, source).await?;
    let cache = cache_path(tv, command, shell, &argv, &path);
    let _generating = crate::packslip::lock_generation(&cache).await;
    // An empty entry is what an interrupted generation leaves behind, not a completion.
    if let Ok(cached) = file::read_to_string(&cache)
        && !cached.trim().is_empty()
    {
        return Ok(cached);
    }
    let script = print(tv, &path, &argv, &tools_on_path(config).await)
        .await
        .wrap_err_with(|| {
            format!(
                "`{}`, the completion of {command} in {source}, printed no script",
                argv.join(" ")
            )
        })?;
    if let Some(dir) = cache.parent()
        && file::create_dir_all(dir).is_ok()
    {
        let _ = file::write_atomic(&cache, &script);
    }
    Ok(script)
}

/// The executable `argv` starts with. Only one of the tool that provides the command, by
/// name: a declaration says how a tool prints its completions, not what else to run when a
/// shell completes it.
async fn executable(
    config: &Arc<Config>,
    backend: &Arc<dyn Backend>,
    tv: &ToolVersion,
    command: &str,
    argv: &[String],
    source: &str,
) -> Result<PathBuf> {
    let program = &argv[0];
    // By name only: a path would be joined onto the tool's directories and could leave
    // them, and an absolute one replaces them.
    if Path::new(program).file_name() != Some(OsStr::new(program)) || program.contains(['/', '\\'])
    {
        bail!(
            "the completion of {command} in {source} runs {program}: name one of the executables of {}, not a path",
            tv.style()
        );
    }
    // The spawnable lookup, so that on Windows a launcher (`tool.cmd`) is found past the
    // interpreter script of the same name.
    match backend.which_spawnable(config, tv, program).await? {
        Some(path) => Ok(path),
        None => bail!(
            "the completion of {command} in {source} runs {program}, which is not an executable of {}",
            tv.style()
        ),
    }
}

/// The command to complete when a completion is asked for by the tool (`ripgrep`,
/// `aqua:BurntSushi/ripgrep`) rather than by a command (`rg`): the one command of the
/// tool that `[completions]` or the registry has an entry for in `shell`. `None` when
/// neither has one, and an error when they have several, since only the caller knows which
/// is meant.
pub(crate) async fn command_of(
    config: &Arc<Config>,
    backend: &Arc<dyn Backend>,
    tv: &ToolVersion,
    shell: &str,
) -> Result<Option<String>> {
    let mut names: Vec<String> = declared(config)
        .into_iter()
        .filter(|(_, declared)| declared.decl.covers(shell))
        .map(|(command, _)| command)
        .collect();
    for completion in registry_defaults(tv) {
        if completion.covers(shell) && !names.iter().any(|name| name == completion.command) {
            names.push(completion.command.to_string());
        }
    }
    let mut commands = vec![];
    for name in names {
        if backend.which_spawnable(config, tv, &name).await?.is_some() {
            commands.push(name);
        }
    }
    if commands.len() > 1 {
        bail!(
            "{} has completions for several commands ({}); name the command to complete",
            tv.style(),
            commands.join(", ")
        );
    }
    Ok(commands.pop())
}

/// What a generator's environment adds to mise's own: the directories active tools put on
/// PATH come first. In an activated shell they are there already; where the shell is not
/// activated, this is how a tool that needs another one (a script and its interpreter)
/// finds it.
async fn tools_on_path(config: &Arc<Config>) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    let Ok(ts) = config.get_toolset().await else {
        return env;
    };
    let mut dirs = ts.list_paths(config).await;
    if let Some(path) = std::env::var_os(&*crate::env::PATH_KEY) {
        dirs.extend(std::env::split_paths(&path));
    }
    if let Ok(path) = std::env::join_paths(dirs)
        && let Some(path) = path.to_str()
    {
        env.insert(crate::env::PATH_KEY.to_string(), path.to_string());
    }
    env
}

/// Runs the executable at `path` with the arguments of `argv` and returns what it printed:
/// in a temporary directory, without input, and under the limits of a packslip release's
/// generator command.
async fn print(
    tv: &ToolVersion,
    path: &Path,
    argv: &[String],
    env: &BTreeMap<String, String>,
) -> Result<String> {
    crate::packslip::run_resource_command(
        path,
        &argv[1..],
        env,
        &tv.install_path(),
        Duration::from_secs(5),
    )
    .await
}

/// Runs every completion command the registry lists for the tool of `tv`, for each shell it
/// covers, and returns the command lines it ran. Fails on one that does not print a
/// completion script for its shell, so that `mise test-tool` keeps the registry's entries
/// true. `env` is the environment the tool's test command runs in.
pub async fn check_registry(
    config: &Arc<Config>,
    backend: &Arc<dyn Backend>,
    tv: &ToolVersion,
    env: &BTreeMap<String, String>,
) -> Result<Vec<String>> {
    let completions = tv
        .ba()
        .registry_tool()
        .map(|tool| tool.completions)
        .unwrap_or_default();
    let mut ran = vec![];
    for completion in completions {
        let command = completion.command;
        let shells = mise_config::completions::SHELLS
            .iter()
            .filter(|shell| completion.covers(shell));
        for shell in shells {
            let argv = argv(completion.run, shell)
                .wrap_err_with(|| format!("completions.{command} is not a command"))?;
            let path = executable(config, backend, tv, command, &argv, "the registry").await?;
            let line = argv.join(" ");
            let script = print(tv, &path, &argv, env)
                .await
                .wrap_err_with(|| format!("completions.{command}: `{line}` printed no script"))?;
            if !looks_like_script(shell, &script) {
                bail!(
                    "completions.{command}: `{line}` did not print a {shell} completion script; list the shells the command supports in `shells`"
                );
            }
            ran.push(line);
        }
    }
    Ok(ran)
}

/// Whether `script` registers a completion the way `shell` has it done, which tells a
/// completion script from the usage text a tool prints for a shell it does not know.
fn looks_like_script(shell: &str, script: &str) -> bool {
    match shell {
        "bash" | "fish" => script.contains("complete -"),
        "zsh" => script.contains("compdef"),
        "powershell" => script.contains("Register-ArgumentCompleter"),
        _ => false,
    }
}

/// The words of `run`, split as a shell splits them but never given to one, with `{shell}`
/// replaced in each.
fn argv(run: &str, shell: &str) -> Result<Vec<String>> {
    let words = shell_words::split(run)?;
    if words.is_empty() {
        bail!("it is empty");
    }
    Ok(words
        .into_iter()
        .map(|word| word.replace("{shell}", shell))
        .collect())
}

/// Where the script `argv` printed is kept: in the cache of the tool version, which an
/// install of that version clears. The name carries the command line and the executable's
/// size and modification time, so a changed declaration, or a tool that was rebuilt or
/// updated itself in place, is asked again.
fn cache_path(
    tv: &ToolVersion,
    command: &str,
    shell: &str,
    argv: &[String],
    executable: &Path,
) -> PathBuf {
    let stamp = executable
        .metadata()
        .ok()
        .map(|meta| (meta.len(), meta.modified().ok()));
    let key = crate::hash::hash_to_str(&(argv, executable, stamp));
    tv.cache_path()
        .join("completions")
        .join(format!("{command}.{shell}.{key}.completion"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_is_split_into_words_without_a_shell() {
        assert_eq!(
            argv("kubectl completion {shell}", "zsh").unwrap(),
            ["kubectl", "completion", "zsh"]
        );
        assert_eq!(
            argv("scw autocomplete script shell={shell}", "bash").unwrap(),
            ["scw", "autocomplete", "script", "shell=bash"]
        );
        // quotes group words, and nothing a shell would expand is expanded
        assert_eq!(
            argv("tool 'two words' $HOME | cat", "fish").unwrap(),
            ["tool", "two words", "$HOME", "|", "cat"]
        );
        assert!(argv("  ", "zsh").is_err());
        assert!(argv("tool 'unclosed", "zsh").is_err());
    }

    #[test]
    fn usage_text_is_not_a_completion_script() {
        for (shell, script) in [
            ("bash", "complete -F __start_kubectl kubectl"),
            ("zsh", "#compdef kubectl\ncompdef _kubectl kubectl"),
            ("fish", "complete -c kubectl -f"),
            (
                "powershell",
                "Register-ArgumentCompleter -CommandName 'kubectl' -ScriptBlock {}",
            ),
        ] {
            assert!(looks_like_script(shell, script), "{shell}");
            assert!(
                !looks_like_script(
                    shell,
                    "Usage: tool completion [bash|zsh]\nGenerate the autocompletion script"
                ),
                "{shell}"
            );
        }
    }
}
