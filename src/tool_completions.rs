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
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use indexmap::IndexMap;
use jdx_err::{Result, WrapErr, bail};
use mise_config::completions::CompletionDecl;

use crate::backend::Backend;
use crate::config::config_file::config_root::config_root;
use crate::config::{Config, Settings};
use crate::file::{self, display_path};
use crate::registry::{CompletionSource, RegistryCompletion};
use crate::task::task_source_checker::sources_fingerprint;
use crate::toolset::{ToolVersion, Toolset};

/// Set by the loaders that [`crate::packslip::stub`] writes when they ask for a script. They
/// run what mise prints at once, so mise can have the shell load a file by its path. Without
/// it `mise completion --tool` prints the script itself, which someone may be saving.
///
/// An environment variable rather than a flag, because a loader may reach a mise that does
/// not know it, which then prints the script.
pub const LOADER_ENV: &str = "__MISE_COMPLETION_LOADER";

/// A completion script, and the file it is where a declaration or the registry names one.
pub struct Script {
    pub text: String,
    file: Option<PathBuf>,
}

impl From<String> for Script {
    fn from(text: String) -> Self {
        Self { text, file: None }
    }
}

impl Script {
    /// The script as the file at `path`. Its directory is resolved, so that no `..` is left
    /// for a shell to read differently than mise did (PowerShell drops the component before
    /// it, also where that is a link). The file itself is not: a script that is a link has its
    /// neighbors beside the link, not beside its target.
    fn at(mut self, path: &Path) -> Self {
        self.file = path
            .parent()
            .and_then(|dir| dunce::canonicalize(dir).ok())
            .zip(path.file_name())
            .map(|(dir, name)| dir.join(name));
        self
    }

    /// What a loader evaluates. For a file that is a line that loads it from where it is, so
    /// that a script which reads files next to itself can ask the shell for its own location
    /// (`funcsourcetrace`, `BASH_SOURCE`, `status filename`, `$PSScriptRoot`).
    pub fn for_loader(self, shell: &str) -> String {
        self.file
            .as_deref()
            .and_then(Path::to_str)
            .and_then(|path| load_line(path, shell))
            .unwrap_or(self.text)
    }
}

/// The line that has `shell` load the completion script at `path`.
fn load_line(path: &str, shell: &str) -> Option<String> {
    let posix = || crate::windows_posix::executable_for_shell(path);
    match shell {
        "bash" | "zsh" => Some(format!(
            "builtin source {}",
            shell_escape::unix::escape(posix())
        )),
        "fish" => Some(format!(
            "builtin source {}",
            crate::shell::fish_escape(posix())
        )),
        // Dot-sourcing the path would subject the file to the execution policy and need a
        // `.ps1` name. Parsing its text under its own name needs neither, and sets
        // $PSScriptRoot all the same.
        "powershell" => {
            let path = crate::shell::pwsh_escape_sq(path);
            Some(format!(
                "$__mise_tokens = $__mise_errors = $null; . ([System.Management.Automation.Language.Parser]::ParseInput([System.IO.File]::ReadAllText('{path}'), '{path}', [ref]$__mise_tokens, [ref]$__mise_errors).GetScriptBlock())"
            ))
        }
        _ => None,
    }
}

/// What a config file says about completing one command.
pub(crate) struct Declared {
    pub(crate) decl: CompletionDecl,
    /// The config file that says it.
    pub(crate) source: PathBuf,
}

impl Declared {
    // Only the file that won the per-command merge can authorize a script
    // outside a tool installation. Never resolve it against the project.
    fn global_file(&self, shell: &str) -> Option<PathBuf> {
        let file = self.decl.file(shell)?;
        // Recognize only this leading component. Rendering a template here
        // would let project variables or commands choose shell code.
        if let Some(suffix) = file.strip_prefix("{{ system_brew_prefix }}/") {
            if !crate::config::is_global_config(&self.source)
                || suffix.is_empty()
                || suffix.contains("{{")
                || !Path::new(suffix)
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_)))
            {
                return None;
            }
            let prefix = crate::env::pristine_system_brew_prefix()?;
            return Some(prefix.join(suffix.replace("{shell}", shell)));
        }
        (Path::new(file).is_absolute() && crate::config::is_global_config(&self.source))
            .then(|| PathBuf::from(file.replace("{shell}", shell)))
    }
}

pub(crate) fn global_script(config: &Config, command: &str, shell: &str) -> Option<Result<Script>> {
    let path = declared(config).get(command)?.global_file(shell)?;
    Some(read_global_script(&path, command, shell))
}

fn read_global_script(path: &Path, command: &str, shell: &str) -> Result<Script> {
    let missing = || {
        NoScript(format!(
            "no usable {shell} completion for {command} at {}",
            path.display()
        ))
    };
    if crate::config::config_is_on_share(path) {
        return Err(missing().into());
    }
    match path.metadata() {
        // A generator may still be writing this file. Its presence won't
        // change when it finishes, so let the loader retry on the next Tab.
        Ok(meta) if meta.is_file() => read_script_file(path, command, missing).map_err(|err| {
            if is_no_script(&err) {
                jdx_err::err!("{err}")
            } else {
                err
            }
        }),
        Ok(_) => Err(missing().into()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Err(missing().into()),
        Err(err) => Err(err.into()),
    }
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

/// A config that declares a completion for `shell`, leaving out the ones that are turned off.
pub fn declared_in(config: &Config, shell: &str) -> Option<PathBuf> {
    declared(config)
        .into_values()
        .find(|d| d.decl.covers(shell) && !matches!(d.decl, CompletionDecl::Off(_)))
        .map(|d| d.source)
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

/// An exact declaration, including an opt-out or a shell restriction,
/// prevents a tool alias from selecting an unrelated command.
pub(crate) fn has_declaration(config: &Config, tv: &ToolVersion, name: &str) -> bool {
    declared(config).contains_key(name)
        || tv
            .ba()
            .registry_tool()
            .is_some_and(|tool| tool.completions.iter().any(|entry| entry.command == name))
}

/// Fails where the registry says how to complete `command`, or the tool that `command`
/// names, and only `experimental` being off keeps mise from using it. Asked once nothing
/// else has a script to give, so that the message says what to change.
pub(crate) async fn ensure_registry_not_gated(
    config: &Arc<Config>,
    backend: &Arc<dyn Backend>,
    tv: &ToolVersion,
    command: &str,
    shell: &str,
    alias: bool,
) -> Result<()> {
    if Settings::get().experimental_enabled(&mise_config::experimental::COMPLETIONS) {
        return Ok(());
    }
    let listed = tv
        .ba()
        .registry_tool()
        .map(|tool| tool.completions)
        .unwrap_or_default();
    let mut found = listed
        .iter()
        .find(|completion| completion.command == command && completion.covers(shell));
    // `command` may name the tool rather than one of its executables
    if found.is_none() && alias {
        for completion in listed.iter().filter(|completion| completion.covers(shell)) {
            if backend
                .which(config, tv, completion.command)
                .await?
                .is_some()
            {
                found = Some(completion);
                break;
            }
        }
    }
    if let Some(completion) = found {
        bail!(
            "completions for {} from mise's registry are experimental. Enable them with `mise settings experimental=true`",
            completion.command
        );
    }
    Ok(())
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
    session: &mut crate::hook_env::HookEnvSession,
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
        if matches!(declared.decl, CompletionDecl::Off(_)) {
            commands.remove(command);
            continue;
        }
        if let Some(path) = declared.global_file(shell) {
            if session.watch_completion(path) {
                commands.insert(command.clone());
            } else {
                commands.remove(command);
            }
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
            // Only where this tool is the one the command resolves to. The script is
            // generated by whichever tool the toolset finds the command in, from that
            // tool's registry entry, so a loader for a command another tool shadows
            // could not print one and would only take the place of the completion the
            // command had.
            if ts
                .which(config, command)
                .await
                .is_some_and(|(_, provider)| provider == tv)
            {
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

/// Whether a lookup may run the tool that a completion script comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Lookup {
    /// Return the script, running the tool where that is what prints it.
    Script,
    /// Only find out whether there is a script to ask for. Nothing is run, and the
    /// script is empty where the tool would have to print it.
    Check,
}

/// The `shell` completion script `[completions]` declares for `command`, printed by the
/// version of the tool that is active, or `None` where it declares nothing for that shell.
pub(crate) async fn script(
    config: &Arc<Config>,
    backend: &Arc<dyn Backend>,
    tv: &ToolVersion,
    command: &str,
    shell: &str,
    lookup: Lookup,
) -> Result<Option<Script>> {
    let Some(declared) = declared(config).swap_remove(command) else {
        return Ok(None);
    };
    if !declared.decl.covers(shell) {
        return Ok(None);
    }
    ensure_not_off(config, command, shell)?;
    if let Some(path) = declared.global_file(shell) {
        return read_global_script(&path, command, shell).map(Some);
    }
    if let Some(file) = declared.decl.file(shell) {
        return read_script(config, backend, tv, command, shell, file)
            .await
            .map(Some);
    }
    let source = display_path(&declared.source);
    let Some(run) = declared.decl.run() else {
        return Ok(None);
    };
    let line = CommandLine {
        run,
        env: resolve_env(declared.decl.env().into_iter().flatten(), shell),
        source: &source,
        registry: false,
        inputs: Inputs::new(&declared),
    };
    generate(config, backend, tv, command, shell, &line, lookup)
        .await
        .map(|script| Some(script.into()))
}

/// Fails where `[completions]` turns the completions of `command` off in `shell`.
pub(crate) fn ensure_not_off(config: &Arc<Config>, command: &str, shell: &str) -> Result<()> {
    if let Some(declared) = declared(config).get(command)
        && declared.decl.covers(shell)
        && matches!(declared.decl, CompletionDecl::Off(_))
    {
        bail!(
            "[completions] in {} turns off completions for {command}",
            display_path(&declared.source)
        );
    }
    Ok(())
}

/// The `shell` completion script of `command` as the registry says the tool prints it, or
/// `None` where the registry says nothing for that tool, command and shell.
pub(crate) async fn registry_script(
    config: &Arc<Config>,
    backend: &Arc<dyn Backend>,
    tv: &ToolVersion,
    command: &str,
    shell: &str,
    lookup: Lookup,
) -> Result<Option<Script>> {
    let Some(completion) = registry_default(tv, command, shell) else {
        return Ok(None);
    };
    let run = match completion.source {
        CompletionSource::Run(run) => run,
        CompletionSource::File(file) => {
            let script = read_script(config, backend, tv, command, shell, file).await?;
            if !looks_like_script(shell, &script.text) {
                return Err(NoScript(format!(
                    "{file} does not contain a {shell} completion for {command}"
                ))
                .into());
            }
            return Ok(Some(script));
        }
    };
    let line = CommandLine {
        run,
        env: resolve_env(completion.env.iter().copied(), shell),
        source: "mise's registry",
        registry: true,
        inputs: None,
    };
    generate(config, backend, tv, command, shell, &line, lookup)
        .await
        .map(|script| Some(script.into()))
}

/// Resolve both symlinks (the executable and the script) against the same
/// active installation. A missing script lets the shell restore its completion.
async fn read_script(
    config: &Arc<Config>,
    backend: &Arc<dyn Backend>,
    tv: &ToolVersion,
    command: &str,
    shell: &str,
    file: &str,
) -> Result<Script> {
    let name = file.replace("{shell}", shell);
    let missing = || {
        NoScript(format!(
            "{} has no usable {shell} completion for {command} at {name}",
            tv.style()
        ))
    };
    let executable = backend
        .which(config, tv, command)
        .await?
        .ok_or_else(|| jdx_err::err!("cannot locate {command} in {}", tv.style()))?;
    // Only absence should retire the loader. Other I/O errors may clear
    // before the next Tab, so preserve the ordinary error status for them.
    let read_error = |err: std::io::Error| -> jdx_err::Report {
        if err.kind() == std::io::ErrorKind::NotFound {
            missing().into()
        } else {
            jdx_err::Report::new(err).wrap_err(format!(
                "cannot read {shell} completion for {command} at {name}"
            ))
        }
    };
    let root = tv.install_path().canonicalize()?;
    let executable = executable.canonicalize()?;
    let relative = Path::new(&name);
    if !executable.starts_with(&root)
        || relative.has_root()
        || matches!(
            relative.components().next(),
            Some(std::path::Component::Prefix(_))
        )
    {
        return Err(missing().into());
    }
    let declared = executable.parent().ok_or_else(missing)?.join(relative);
    let path = declared.canonicalize().map_err(read_error)?;
    if !path.starts_with(root) || !path.metadata()?.is_file() {
        return Err(missing().into());
    }
    Ok(read_script_file(&path, command, missing)?.at(&declared))
}

fn read_script_file(
    path: &Path,
    command: &str,
    missing: impl FnOnce() -> NoScript,
) -> Result<Script> {
    // The file may grow after the metadata check. Never hand a truncated
    // script to the shell, even if its prefix looks like a valid completion.
    let limit = crate::packslip::MAX_RESOURCE_BYTES;
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(NoScript(format!("completion for {command} exceeds {limit} bytes")).into());
    }
    let text = String::from_utf8(bytes)?;
    if text.trim().is_empty() {
        return Err(missing().into());
    }
    Ok(Script { text, file: None }.at(path))
}

/// mise has no completion script to give for the active version of a tool, and asking
/// again gives the same: the tool ran and printed none, with no `sources` that could change, or the command line that is to
/// print one is not one mise runs. A timeout or a config that does not load is not this.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct NoScript(pub(crate) String);

/// The status `mise completion --tool` exits with for [`NoScript`]. It tells a loader
/// that asking again will not help, so the completion the command had before takes over
/// until mise next registers. After any other failure that completion answers too, but
/// the loader stays to ask again.
pub const NO_SCRIPT_STATUS: i32 = 3;

/// Whether `err` says the tool has no completion script ([`NoScript`]).
pub fn is_no_script(err: &jdx_err::Report) -> bool {
    err.chain().any(|cause| cause.is::<NoScript>())
}

/// A command line that prints a completion script, and where it is written.
struct CommandLine<'a> {
    /// The command line, in which `{shell}` stands for the shell.
    run: &'a str,
    /// The environment variables set for it alone, with `{shell}` already replaced.
    env: BTreeMap<String, String>,
    /// Where it is written, for messages.
    source: &'a str,
    /// Whether it is the registry's, which has to print what `mise test-tool` holds it
    /// to; a config's may print anything a shell can read.
    registry: bool,
    /// The files the script depends on besides the executable, where the config lists any.
    inputs: Option<Inputs>,
}

/// The `sources` of a completion: the files its script depends on besides the executable.
#[derive(Hash)]
struct Inputs {
    /// The directory the patterns are relative to, the root of the config that lists them.
    root: PathBuf,
    patterns: Vec<String>,
}

impl Inputs {
    fn new(declared: &Declared) -> Option<Self> {
        let patterns = declared.decl.sources();
        (!patterns.is_empty()).then(|| Self {
            root: config_root(&declared.source),
            patterns: patterns.to_vec(),
        })
    }

    /// Changes when one of the files is edited, added or removed.
    fn fingerprint(&self) -> Result<String> {
        let fingerprint = sources_fingerprint(&self.root, &self.patterns)?;
        Ok(fingerprint.unwrap_or_else(|| {
            warn!(
                "the completion's sources match no files in {}: {}",
                display_path(&self.root),
                self.patterns.join(", ")
            );
            "none".to_string()
        }))
    }
}

/// Runs `line`, the completion of `command`, and returns the script it prints for `shell`.
///
/// This happens when a shell completes `command`, which is when the user was about to run
/// the tool anyway. The output is cached with the tool version, so the tool runs once per
/// version, shell and command line rather than at every tab, and again only when a file in
/// the declaration's `sources` changes.
async fn generate(
    config: &Arc<Config>,
    backend: &Arc<dyn Backend>,
    tv: &ToolVersion,
    command: &str,
    shell: &str,
    line: &CommandLine<'_>,
    lookup: Lookup,
) -> Result<String> {
    let CommandLine {
        run,
        env: declared_env,
        source,
        registry,
        inputs,
    } = line;
    let argv = argv(run, shell)
        .wrap_err_with(|| format!("the completion of {command} in {source} is not a command"))?;
    let path = executable(config, backend, tv, command, &argv, source).await?;
    if lookup == Lookup::Check {
        return Ok(String::new());
    }
    let cache = cache_path(
        tv,
        command,
        shell,
        &argv,
        declared_env,
        &path,
        inputs.as_ref(),
    );
    let _generating = crate::packslip::lock_generation(&cache).await;
    // Taken before the tool runs: a file edited while it does makes the script stale.
    let fingerprint = inputs
        .as_ref()
        .map(Inputs::fingerprint)
        .transpose()
        .wrap_err_with(|| format!("cannot read the sources of {command} in {source}"))?;
    // An empty entry is what an interrupted generation leaves behind, not a completion.
    // Nor is one a config's command line cached that the registry would not have taken:
    // the two share the entry when they are the same command line.
    if let Ok(cached) = file::read_to_string(&cache)
        && let Some(cached) = cached_script(&cached, fingerprint.as_deref())
        && !cached.trim().is_empty()
        && (!*registry || looks_like_script(shell, cached))
    {
        return Ok(cached.to_string());
    }
    // Config refuses a declared PATH, so these add to what mise sets and replace nothing
    // of it.
    let mut env = tools_on_path(config).await;
    env.extend(declared_env.clone());
    let script = print(tv, &path, &argv, &env)
        .await
        .map_err(|err| {
            // Asking again can help here: the next edit of a source may fix the command, so
            // the shell's loader has to stay ([`NO_SCRIPT_STATUS`]).
            if inputs.is_some() && is_no_script(&err) {
                jdx_err::err!("{err:#}")
            } else {
                err
            }
        })
        .wrap_err_with(|| {
            format!(
                "`{}`, the completion of {command} in {source}, printed no script",
                argv.join(" ")
            )
        })?;
    // The registry's command line is the one the latest release takes. An older version
    // may not know it, and some print something else and exit 0, which must not be
    // cached or read by the shell as a completion script.
    if *registry && !looks_like_script(shell, &script) {
        return Err(NoScript(format!(
            "`{}`, the completion of {command} in {source}, did not print a {shell} completion script: {} may be a version without it",
            argv.join(" "),
            tv.style()
        ))
        .into());
    }
    if let Some(dir) = cache.parent()
        && file::create_dir_all(dir).is_ok()
    {
        let _ = match &fingerprint {
            Some(fingerprint) => file::write_atomic(&cache, format!("{fingerprint}\n{script}")),
            None => file::write_atomic(&cache, &script),
        };
    }
    Ok(script)
}

/// The script in the cache entry `cached`. With `sources` the first line of the entry is the
/// fingerprint of the files the script was generated from, so that an edit replaces the
/// entry instead of leaving one behind each time; `None` when it is not `fingerprint`.
fn cached_script<'a>(cached: &'a str, fingerprint: Option<&str>) -> Option<&'a str> {
    match fingerprint {
        Some(fingerprint) => cached.strip_prefix(fingerprint)?.strip_prefix('\n'),
        None => Some(cached),
    }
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
        return Err(NoScript(format!(
            "the completion of {command} in {source} runs {program}: name one of the executables of {}, not a path",
            tv.style()
        ))
        .into());
    }
    // The spawnable lookup, so that on Windows a launcher (`tool.cmd`) is found past the
    // interpreter script of the same name.
    match backend.which_spawnable(config, tv, program).await? {
        Some(path) => Ok(path),
        None => Err(NoScript(format!(
            "the completion of {command} in {source} runs {program}, which is not an executable of {}",
            tv.style()
        ))
        .into()),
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
    let declared = declared(config);
    // A command the config turns off has no completion to ask for, and none from the
    // registry either.
    let mut names: Vec<String> = declared
        .iter()
        .filter(|(_, declared)| {
            declared.decl.covers(shell) && !matches!(declared.decl, CompletionDecl::Off(_))
        })
        .map(|(command, _)| command.clone())
        .collect();
    for completion in registry_defaults(tv) {
        if completion.covers(shell)
            && !declared
                .get(completion.command)
                .is_some_and(|declared| declared.decl.covers(shell))
        {
            names.push(completion.command.to_string());
        }
    }
    let mut commands = vec![];
    for name in names {
        if backend.which(config, tv, &name).await?.is_some() {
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
/// generator command. [`NoScript`] when it ran and printed nothing or failed.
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
            let run = match completion.source {
                CompletionSource::Run(run) => run,
                CompletionSource::File(file) => {
                    let script = read_script(config, backend, tv, command, shell, file).await?;
                    if !looks_like_script(shell, &script.text) {
                        bail!("completions.{command}: {file} is not a {shell} completion script");
                    }
                    ran.push(file.replace("{shell}", shell));
                    continue;
                }
            };
            let argv = argv(run, shell)
                .wrap_err_with(|| format!("completions.{command} is not a command"))?;
            let path = executable(config, backend, tv, command, &argv, "the registry").await?;
            let line = argv.join(" ");
            let mut env = env.clone();
            env.extend(resolve_env(completion.env.iter().copied(), shell));
            let script = print(tv, &path, &argv, &env)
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

/// The environment variables declared for a command line, by `[completions]` or the
/// registry, with `{shell}` replaced in each value.
fn resolve_env<K: AsRef<str>, V: AsRef<str>>(
    env: impl IntoIterator<Item = (K, V)>,
    shell: &str,
) -> BTreeMap<String, String> {
    env.into_iter()
        .map(|(key, value)| {
            (
                key.as_ref().to_string(),
                value.as_ref().replace("{shell}", shell),
            )
        })
        .collect()
}

/// Where the script `argv` printed is kept: in the cache of the tool version, which an
/// install of that version clears. The name carries the command line, the environment it
/// declares, and the executable's size and modification time, so a changed declaration, or
/// a tool that was rebuilt or updated itself in place, is asked again. It carries the
/// patterns of `inputs` too, but not the state of the files, which is in the entry
/// ([`cached_script`]).
fn cache_path(
    tv: &ToolVersion,
    command: &str,
    shell: &str,
    argv: &[String],
    env: &BTreeMap<String, String>,
    executable: &Path,
    inputs: Option<&Inputs>,
) -> PathBuf {
    let stamp = executable
        .metadata()
        .ok()
        .map(|meta| (meta.len(), meta.modified().ok()));
    // Without declared variables or sources the key is the one mise used before they
    // existed, so the scripts it cached are still found.
    let key = if let Some(inputs) = inputs {
        crate::hash::hash_to_str(&(argv, env, executable, stamp, inputs))
    } else if env.is_empty() {
        crate::hash::hash_to_str(&(argv, executable, stamp))
    } else {
        crate::hash::hash_to_str(&(argv, env, executable, stamp))
    };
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
    fn a_cached_script_is_read_only_for_the_sources_it_was_generated_from() {
        assert_eq!(
            cached_script("abc\nscript\n", Some("abc")),
            Some("script\n")
        );
        assert_eq!(cached_script("abc\nscript\n", Some("ab")), None);
        assert_eq!(cached_script("abc\nscript\n", Some("def")), None);
        assert_eq!(cached_script("", Some("abc")), None);
        assert_eq!(cached_script("script\n", None), Some("script\n"));
    }

    #[test]
    fn shell_is_replaced_in_declared_environment_values() {
        let env = BTreeMap::from([("_APM_COMPLETE".to_string(), "{shell}_source".to_string())]);
        assert_eq!(
            resolve_env(&env, "zsh"),
            BTreeMap::from([("_APM_COMPLETE".to_string(), "zsh_source".to_string())])
        );
        assert_eq!(
            resolve_env([("SHELL", "{shell}")], "fish"),
            BTreeMap::from([("SHELL".to_string(), "fish".to_string())])
        );
    }

    #[test]
    #[cfg(unix)]
    fn a_script_is_loaded_from_its_resolved_directory_by_its_own_name() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("deep/dir")).unwrap();
        std::fs::create_dir(root.join("bin")).unwrap();
        std::fs::write(root.join("target"), "").unwrap();
        symlink("../target", root.join("deep/script")).unwrap();
        symlink("../deep/dir", root.join("bin/jump")).unwrap();
        let script = Script::from(String::new()).at(&root.join("bin/jump/../script"));
        assert_eq!(script.file, Some(root.join("deep/script")));
    }

    #[test]
    #[cfg(unix)]
    fn a_loader_gets_a_line_that_loads_the_file() {
        let script = |file: Option<&str>| Script {
            text: "the script".to_string(),
            file: file.map(PathBuf::from),
        };
        let path = Some("/it's a dir/_git");
        for shell in ["bash", "zsh"] {
            assert_eq!(
                script(path).for_loader(shell),
                r"builtin source '/it'\''s a dir/_git'"
            );
        }
        assert!(
            script(path)
                .for_loader("fish")
                .starts_with("builtin source ")
        );
        assert!(
            script(path)
                .for_loader("powershell")
                .contains("ReadAllText('/it''s a dir/_git')")
        );
        // what a tool prints is no file
        assert_eq!(script(None).for_loader("zsh"), "the script");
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
