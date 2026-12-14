//! Completions that `[completions]` declares for the commands of active tools, whatever
//! backend installed them. Activation registers the lazy loader a packslip completion gets
//! ([`crate::packslip::completions`]), and the declared command runs when the shell asks for
//! the script, never at a prompt.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use eyre::{Result, WrapErr, bail};
use indexmap::IndexMap;
use mise_config::completions::CompletionDecl;

use crate::backend::Backend;
use crate::config::{Config, Settings};
use crate::file::{self, display_path};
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

/// Applies `[completions]` to `commands`, the commands activation registers a completion
/// loader for in `shell`: adds each declared command that an active, installed tool
/// provides, and removes each one the config turns off. Nothing is run to find out.
pub(crate) async fn select_commands(
    config: &Arc<Config>,
    ts: &Toolset,
    shell: &str,
    commands: &mut BTreeSet<String>,
) {
    // The directories active tools put on PATH. This runs at every prompt that changes
    // the environment, so they are listed once, and only when a declared command has to
    // be looked for in them.
    let mut dirs: Option<Vec<PathBuf>> = None;
    for (command, declared) in declared(config) {
        if !declared.decl.covers(shell) {
            continue;
        }
        if declared.decl.run().is_none() {
            commands.remove(&command);
            continue;
        }
        if commands.contains(&command) {
            continue;
        }
        if dirs.is_none() {
            dirs = Some(ts.list_paths(config).await);
        }
        if provides(dirs.as_deref().unwrap_or_default(), &command) {
            commands.insert(command);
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
///
/// The declared command runs here, when a shell completes `command`, which is when the user
/// was about to run the tool anyway. Its output is cached with the tool version, so the tool
/// runs once per version, shell and command line rather than at every tab.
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
    let argv = argv(run, shell)
        .wrap_err_with(|| format!("the completion of {command} in {source} is not a command"))?;
    let (program, args) = argv.split_first().expect("argv is not empty");
    // Only an executable of the tool that provides the command, by name: a config says how
    // a tool prints its completions, not what else to run when a shell completes it.
    let Some(path) = backend.which(config, tv, program).await? else {
        bail!(
            "the completion of {command} in {source} runs {program}, which is not an executable of {}",
            tv.style()
        );
    };
    let cache = cache_path(tv, command, shell, &argv, &path);
    let _generating = crate::packslip::lock_generation(&cache).await;
    // An empty entry is what an interrupted generation leaves behind, not a completion.
    if let Ok(cached) = file::read_to_string(&cache)
        && !cached.trim().is_empty()
    {
        return Ok(Some(cached));
    }
    let script = crate::packslip::run_resource_command(
        &path,
        args,
        &BTreeMap::new(),
        &tv.install_path(),
        Duration::from_secs(5),
    )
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
    Ok(Some(script))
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
}
