//! The flake development shell an environment includes without `--flake`:
//! `[flake]` in a project's mise.toml, or `MISE_FLAKE`.
//!
//! Selecting one only reads config. Commands evaluate and build the shell, and
//! `mise activate` applies what they left (see `backend::nix_flake`).
use crate::config::{Config, ConfigMap, Settings, SettingsExt, is_global_config};
use crate::env::PRISTINE_ENV;
use crate::file::{canonicalize_or_self, display_path, replace_path};
use crate::toolset::FlakeEnv;
use jdx_err::Result;
use mise_config::flake::FlakeShell;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Selects a flake shell for this process tree, as `--flake` does for a
/// command. `mise shell --flake` sets it. `false` selects none, not even the
/// one `[flake]` does.
pub const FLAKE_ENV: &str = "MISE_FLAKE";

/// Set for what runs inside an explicitly selected shell, to the project whose
/// `[flake]` a mise in there ignores: it would put the project's default over
/// the shell the user asked for.
pub const EXPLICIT_ENV: &str = "__MISE_FLAKE_PROJECT";

/// A selected flake development shell.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Selection {
    /// A flake directory with an optional `#name`, as `--flake` takes it.
    pub reference: String,
    /// The project whose `[flake]` this is. `MISE_FLAKE` has none: like
    /// `--flake` it is above every tool and every `[env]`.
    pub project: Option<PathBuf>,
}

/// Whether `MISE_FLAKE` selects no shell, not even the one `[flake]` does.
pub fn turned_off() -> bool {
    let value = PRISTINE_ENV.get(FLAKE_ENV).map(|value| value.trim());
    matches!(value, Some("false" | "0"))
}

/// The shell this process's environment includes when no flag says otherwise.
pub fn selection(config: &Config) -> Option<Selection> {
    selection_in(&config.config_files)
}

/// [selection] for the config hierarchy `files`, such as a monorepo task's.
pub fn selection_in(files: &ConfigMap) -> Option<Selection> {
    if Settings::safe_mode() || turned_off() {
        return None;
    }
    match PRISTINE_ENV.get(FLAKE_ENV).map(|value| value.trim()) {
        None | Some("") => {}
        Some(reference) => {
            return Some(Selection {
                reference: reference.to_string(),
                project: None,
            });
        }
    }
    let settings = Settings::get();
    if !cfg!(nix_store)
        || !settings.experimental_enabled(&mise_config::experimental::NIX)
        || Settings::no_env()
        || settings.no_env.unwrap_or(false)
    {
        return None;
    }
    let (root, shell) = declared(files)?;
    let inside = PRISTINE_ENV.get(EXPLICIT_ENV).is_some_and(|explicit| {
        let (explicit, root) = (Path::new(explicit), canonicalize_or_self(&root));
        root.starts_with(explicit) || explicit.starts_with(&root)
    });
    if inside {
        return None;
    }
    Some(Selection {
        reference: reference(&root, &shell)?,
        project: Some(root),
    })
}

/// Whether `config` or `MISE_FLAKE` asks for a flake's shell.
#[cfg_attr(not(nix_store), allow(dead_code))]
pub fn wanted(config: &Config) -> bool {
    let named = PRISTINE_ENV
        .get(FLAKE_ENV)
        .is_some_and(|value| !value.trim().is_empty());
    !turned_off()
        && (named
            || declared(&config.config_files).is_some_and(|(_, shell)| shell != FlakeShell::Off))
}

/// Why mise ignores the `[flake]` that `config` has, for a command that would
/// prepare its shell.
pub fn ignored(config: &Config) -> Option<String> {
    let (root, shell) = declared(&config.config_files)?;
    if shell == FlakeShell::Off || Settings::safe_mode() {
        return None;
    }
    let why = if !cfg!(nix_store) {
        "this mise has no Nix backend, which needs Linux or macOS"
    } else if !Settings::get().experimental_enabled(&mise_config::experimental::NIX) {
        "it is experimental. Enable it with `mise settings experimental=true`"
    } else {
        return None;
    };
    Some(format!(
        "ignoring [flake] in {}: {why}",
        display_path(&root)
    ))
}

/// The closest project config's `[flake]`, and that config's root. Global
/// config has no flake of its own and applies in every project.
fn declared(files: &ConfigMap) -> Option<(PathBuf, FlakeShell)> {
    files.values().find_map(|cf| {
        let flake = cf.flake_config()?;
        let path = cf.get_path();
        if is_global_config(path) {
            warn_once!(
                "ignoring [flake] in {}: it belongs in a project's mise.toml",
                display_path(path)
            );
            return None;
        }
        Some((cf.config_root(), flake.shell))
    })
}

/// What `--flake` would take for `shell` in the config of `root`.
fn reference(root: &Path, shell: &FlakeShell) -> Option<String> {
    let (dir, name) = match shell {
        FlakeShell::Off => return None,
        FlakeShell::Named(name) => (root.to_path_buf(), Some(name)),
        FlakeShell::Dir(dir, name) => {
            let (scheme, path) = match dir.strip_prefix("path:") {
                Some(path) => ("path:", path),
                None => ("", dir.as_str()),
            };
            let path = root.join(replace_path(path));
            (
                PathBuf::from(format!("{scheme}{}", path.display())),
                name.as_ref(),
            )
        }
    };
    let dir = dir.display();
    // The flake's default shell has one spelling, so one saved evaluation.
    Some(match name.filter(|name| *name != "default") {
        Some(name) => format!("{dir}#{name}"),
        None => dir.to_string(),
    })
}

/// What the user should know about a shell: a sentence, which an activated
/// terminal says once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub text: String,
    /// Tells the terminal's session that it was shown.
    pub(crate) mark: String,
}

impl From<String> for Notice {
    fn from(text: String) -> Self {
        let mark = crate::hash::hash_to_str(&text);
        Self { text, mark }
    }
}

impl Notice {
    /// A notice that is new wherever `mark` is.
    #[cfg_attr(not(nix_store), allow(dead_code))]
    pub(crate) fn marked(text: String, mark: String) -> Self {
        Self { text, mark }
    }
}

/// What `mise activate` found out about the selected shell.
#[derive(Debug, Default)]
pub struct Activation {
    /// The shell's environment, if it was prepared.
    pub env: Option<Arc<FlakeEnv>>,
    /// What the user should know.
    pub notices: Vec<Notice>,
    /// Whether `env` may only be used where one of the `notices` shows.
    pub needs_warning: bool,
    pub watch: Option<Watch>,
}

/// What decides whether [activation] would find the same again, checked at
/// every prompt.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Watch {
    /// The record of the prepared shell, which names the files evaluation read.
    record: Option<PathBuf>,
    paths: Vec<PathBuf>,
    fingerprint: String,
    /// Digests of the notices the shell has seen.
    notices: Vec<String>,
    /// The shell was left out because its warnings were hidden.
    #[serde(default)]
    left_out: bool,
    /// The directories of the shell's library paths, with every link resolved.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    libraries: Vec<PathBuf>,
}

impl Watch {
    #[cfg_attr(not(nix_store), allow(dead_code))]
    pub(crate) fn new(record: Option<PathBuf>, paths: Vec<PathBuf>) -> Self {
        let mut watch = Self {
            record,
            paths,
            ..Default::default()
        };
        watch.fingerprint = watch.current();
        watch
    }

    /// For a shell that is left out because its warnings are hidden.
    #[cfg_attr(not(nix_store), allow(dead_code))]
    pub(crate) fn without_shell(mut self) -> Self {
        self.left_out = true;
        self
    }

    /// For a shell that applies library paths with these `libraries`.
    #[cfg_attr(not(nix_store), allow(dead_code))]
    pub(crate) fn with_libraries(mut self, libraries: Vec<PathBuf>) -> Self {
        self.libraries = libraries;
        self
    }

    /// Whether the shell was left out because its warnings were hidden. The
    /// files do not tell whether they still are.
    pub(crate) fn left_out(&self) -> bool {
        self.left_out
    }

    fn current(&self) -> String {
        #[cfg(nix_store)]
        let read = self
            .record
            .as_deref()
            .map(crate::backend::nix_flake::watched_by)
            .unwrap_or_default();
        #[cfg(not(nix_store))]
        let read: Vec<PathBuf> = vec![];
        crate::deps::stamp_fingerprint(self.record.iter().chain(&self.paths).chain(&read))
    }

    /// Whether a file changed that evaluation read, the shell was prepared
    /// again or removed, or a library path leads somewhere else now.
    pub(crate) fn changed(&self) -> bool {
        let leads_there = |dir: &PathBuf| dir.canonicalize().is_ok_and(|real| real == *dir);
        self.current() != self.fingerprint || !self.libraries.iter().all(leads_there)
    }

    /// Record `notices` as seen. Returns those that `previous` had not seen.
    pub fn show<'a>(&mut self, notices: &'a [Notice], previous: Option<&Self>) -> Vec<&'a str> {
        self.notices = notices.iter().map(|notice| notice.mark.clone()).collect();
        notices
            .iter()
            .zip(&self.notices)
            .filter(|(_, seen)| previous.is_none_or(|previous| !previous.notices.contains(seen)))
            .map(|(notice, _)| notice.text.as_str())
            .collect()
    }
}

/// The selected shell as it was last prepared. It never evaluates, downloads,
/// builds or runs anything, and what goes wrong is a notice: this runs at the
/// prompt.
///
/// `can_warn` says whether the caller prints the notices. A shell that needs a
/// warning is left out without it.
pub fn activation(config: &Config, can_warn: bool) -> Activation {
    let Some(selection) = selection(config) else {
        return Activation::default();
    };
    #[cfg(nix_store)]
    return crate::backend::nix_flake::activate(config, &selection, can_warn);
    #[cfg(not(nix_store))]
    let _ = can_warn;
    #[cfg(not(nix_store))]
    Activation {
        notices: vec![needs_backend(&selection)],
        // Which the terminal's session needs to tell what it has shown.
        watch: Some(Watch::new(None, vec![])),
        ..Default::default()
    }
}

/// Whether the last prompt left the shell out because warnings were hidden, and
/// this one shows them. `can_warn` is as for [activation].
pub fn can_load_now(can_warn: bool) -> bool {
    #[cfg(nix_store)]
    let can_warn = can_warn && crate::backend::nix_flake::can_warn();
    let last = crate::hook_env::PREV_SESSION.flake.as_ref();
    can_warn && last.is_some_and(Watch::left_out)
}

/// That this mise cannot use the shell. Only `MISE_FLAKE` selects one there.
#[cfg(not(nix_store))]
fn needs_backend(selection: &Selection) -> Notice {
    Notice::from(format!(
        "{FLAKE_ENV}={} needs mise's Nix backend, on Linux or macOS",
        selection.reference
    ))
}

/// Whether the activated shell that started this process already printed
/// `notice`, or a shim that did, so a command in it need not repeat it.
pub(crate) fn already_shown(notice: &Notice) -> bool {
    crate::hook_env::PREV_SESSION
        .flake
        .as_ref()
        .is_some_and(|watch| watch.notices.contains(&notice.mark))
        || std::env::var(SHOWN_ENV)
            .is_ok_and(|shown| shown.split(',').any(|mark| mark == notice.mark))
}

/// The marks of the notices that the shims around a command printed. A build
/// can start a compiler's shim a thousand times.
pub const SHOWN_ENV: &str = "__MISE_FLAKE_SHOWN";

/// Print `notice` unless it was [already_shown].
pub fn show(notice: &Notice) {
    if already_shown(notice) {
        return;
    }
    warn_once!("{}", notice.text);
    if *crate::env::IS_RUNNING_AS_SHIM {
        let shown = match std::env::var(SHOWN_ENV) {
            Ok(shown) => format!("{shown},{}", notice.mark),
            Err(_) => notice.mark.clone(),
        };
        crate::env::set_var(SHOWN_ENV, shown);
    }
}

/// The project's flake shell, or the one of `MISE_FLAKE`, for the command that
/// the shim `name` runs. It is the shell as last prepared, as at the prompt: a
/// shim evaluates, downloads and builds nothing. What is wrong with it is a
/// message, and the command runs without it.
pub async fn shim_layer(config: &Arc<Config>, name: &str, sandboxed: bool) -> Option<FlakeLayer> {
    let selection = selection(config)?;
    #[cfg(not(nix_store))]
    {
        let _ = (name, sandboxed);
        show(&needs_backend(&selection));
        None
    }
    #[cfg(nix_store)]
    last_layer_or_notice(config, &selection, name, sandboxed).await
}

#[cfg(nix_store)]
async fn last_layer_or_notice(
    config: &Arc<Config>,
    selection: &Selection,
    name: &str,
    sandboxed: bool,
) -> Option<FlakeLayer> {
    if sandboxed {
        left_out_of_sandbox(name, selection);
        return None;
    }
    let usable = |layer: &FlakeLayer| -> Result<()> {
        layer_env(layer).apply(&mut Default::default(), &mut Default::default())?;
        layer.share_with_children()
    };
    let layer = selected_layer(config, selection, false).await;
    match layer.and_then(|layer| {
        layer
            .map(|layer| usable(&layer).map(|()| layer))
            .transpose()
    }) {
        Ok(layer) => layer,
        Err(err) => {
            let (reference, why) = (&selection.reference, format!("{err:#}"));
            show(&Notice::marked(
                format!("{name} runs without the flake shell {reference}: {why}"),
                crate::hash::hash_to_str(&(reference, &why)),
            ));
            None
        }
    }
}

#[cfg(nix_store)]
pub use crate::backend::nix_flake::FlakeLayer;
#[cfg(nix_store)]
pub use crate::backend::nix_flake::Inputs;

/// No flake layer is available without the Nix backend.
#[cfg(not(nix_store))]
pub enum FlakeLayer {}

#[cfg(not(nix_store))]
impl FlakeLayer {
    pub fn share_with_children(&self) -> Result<()> {
        match *self {}
    }

    #[cfg(unix)]
    pub fn inputs(&self) -> Inputs {
        match *self {}
    }
}

/// The inputs of a [FlakeLayer].
#[cfg(all(unix, not(nix_store)))]
#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub enum Inputs {}

#[cfg(all(unix, not(nix_store)))]
impl Inputs {
    pub fn share_with_children(&self) -> Option<()> {
        match *self {}
    }
}

#[cfg(not(nix_store))]
pub fn no_backend<T>(what: &str) -> Result<T> {
    jdx_err::bail!(
        "{what} requires mise's Nix backend (Linux or macOS, built with the `nix` feature)"
    )
}

#[cfg(nix_store)]
pub fn request(selection: &Selection, prompt_trust: bool) -> crate::backend::nix_flake::Request {
    use crate::backend::nix_flake;
    nix_flake::Request {
        reference: selection.reference.clone(),
        large_eval: false,
        build_import: Vec::new(),
        downloads: nix_flake::local_builds_enabled(false),
        prompt_trust,
    }
}

/// What `mise install` was asked for.
#[cfg(nix_store)]
pub struct Install {
    /// Build the shell's own packages again.
    pub force: bool,
}

#[cfg(nix_store)]
pub async fn prepare_and_record(
    config: &Arc<Config>,
    selection: &Selection,
    prompt_trust: bool,
    install: Option<Install>,
) -> Result<FlakeLayer> {
    use crate::backend::nix_flake;
    let prepare = nix_flake::Prepare {
        hook: false,
        selection: selection.clone(),
        record: nix_flake::Record::Project,
        reuse: install.is_none(),
        rebuild: install.as_ref().is_some_and(|install| install.force),
        repeat: install.is_some(),
    };
    nix_flake::prepare_layer(config.clone(), request(selection, prompt_trust), prepare).await
}

/// The layer of a shell that `MISE_FLAKE` or `[flake]` selects. See
/// the `prepare` of the CLI's flake flags.
pub async fn selected_layer(
    config: &Arc<Config>,
    selection: &Selection,
    may_prepare: bool,
) -> Result<Option<FlakeLayer>> {
    #[cfg(nix_store)]
    {
        use crate::backend::nix_flake;
        use jdx_err::WrapErr;
        let last = match nix_flake::last_layer(config, selection) {
            Ok(last) => last,
            // A command that prepares nothing works without the shell too.
            Err(err) if !may_prepare => Err(format!("{err:#}")),
            Err(err) => return Err(err).wrap_err_with(|| unusable(selection)),
        };
        let (layer, notices) = match last {
            Ok(last) if last.exact || !may_prepare => (Some(last.layer), last.notices),
            _ if may_prepare => {
                return prepare_and_record(config, selection, false, None)
                    .await
                    .map(Some)
                    .wrap_err_with(|| unusable(selection));
            }
            Ok(_) => unreachable!("one of the two applies"),
            Err(missing) => (None, vec![missing.into()]),
        };
        notices.iter().for_each(show);
        Ok(layer)
    }
    #[cfg(not(nix_store))]
    {
        let _ = (config, may_prepare);
        no_backend(&format!("{}={}", FLAKE_ENV, selection.reference))
    }
}

/// Which selection failed, and how to do without it.
#[cfg(nix_store)]
fn unusable(selection: &Selection) -> String {
    let by = match &selection.project {
        Some(project) => format!("[flake] in {}", crate::file::display_path(project)),
        None => FLAKE_ENV.to_string(),
    };
    format!(
        "cannot prepare the flake shell {} that {by} selects. Use --no-flake to run without it",
        selection.reference
    )
}

/// Whether a command may prepare the flake shell it lacks, as it may install
/// the tools it lacks. `auto_install` is the command's own setting. A shim runs
/// a tool of the user's, which must not start a build.
pub fn may_prepare(auto_install: bool) -> bool {
    auto_install
        && Settings::get().auto_install
        && !*crate::env::IS_RUNNING_AS_SHIM
        && crate::env::MISE_SHIM_PATH.read().unwrap().is_none()
}

/// Say that a sandboxed command goes without the project's flake shell, whose
/// inputs the sandbox does not grant yet. One the user selected for the command
/// is an error instead.
pub fn left_out_of_sandbox(what: &str, selection: &Selection) {
    show(&Notice::marked(
        format!(
            "{what} runs without the project's flake shell: [flake] cannot be combined with sandbox restrictions yet"
        ),
        crate::hash::hash_to_str(&("sandbox", &selection.reference)),
    ));
}

/// The layer's environment, for a toolset's [crate::toolset::Toolset::flake].
pub fn layer_env(layer: &FlakeLayer) -> Arc<FlakeEnv> {
    #[cfg(nix_store)]
    {
        layer.env.clone()
    }
    #[cfg(not(nix_store))]
    match *layer {}
}

/// A config hierarchy: its directory, `None` being the current one, and the
/// `mise_env` a task loads it with, which can add config files.
pub type Hierarchy = (Option<PathBuf>, Option<String>);

/// The shells that the `[flake]`s of a task run select. Each is prepared when
/// the first task that uses it starts, and its inputs are held until the run
/// ends.
pub struct ProjectShells {
    may_prepare: bool,
    on_host: bool,
    selections: tokio::sync::Mutex<HashMap<Hierarchy, Option<Selection>>>,
    layers: tokio::sync::Mutex<HashMap<Selection, Option<FlakeLayer>>>,
}

impl ProjectShells {
    /// None if no project's `[flake]` applies to this process.
    pub fn new(may_prepare: bool) -> Option<Self> {
        let enabled = cfg!(nix_store)
            && !Settings::safe_mode()
            && Settings::get().experimental_enabled(&mise_config::experimental::NIX);
        enabled.then(|| Self {
            may_prepare,
            on_host: false,
            selections: Default::default(),
            layers: Default::default(),
        })
    }

    /// The selections of tasks that another machine runs, which prepares the
    /// shells. Its settings decide whether it does, so these are what the
    /// projects declare.
    pub fn on_host() -> Self {
        Self {
            may_prepare: false,
            on_host: true,
            selections: Default::default(),
            layers: Default::default(),
        }
    }

    /// What is selected in `hierarchy`, which `files` loads. Prepares nothing.
    pub async fn selection<F>(
        &self,
        hierarchy: Hierarchy,
        files: impl FnOnce() -> F,
    ) -> Result<Option<Selection>>
    where
        F: Future<Output = Result<ConfigMap>>,
    {
        let mut selections = self.selections.lock().await;
        if let Some(selection) = selections.get(&hierarchy) {
            return Ok(selection.clone());
        }
        let files = files().await?;
        let selection = if self.on_host {
            declared(&files).and_then(|(root, shell)| {
                Some(Selection {
                    reference: reference(&root, &shell)?,
                    project: Some(root),
                })
            })
        } else {
            selection_in(&files)
        };
        selections.insert(hierarchy, selection.clone());
        Ok(selection)
    }

    /// The shell of a [Self::selection].
    pub async fn get(
        &self,
        config: &Arc<Config>,
        selection: Selection,
    ) -> Result<Option<Arc<FlakeEnv>>> {
        // Held while preparing: the other tasks need the same shell.
        let mut layers = self.layers.lock().await;
        if !layers.contains_key(&selection) {
            let layer = Box::pin(selected_layer(config, &selection, self.may_prepare)).await?;
            if let Some(layer) = &layer {
                // A task that outlives mise keeps the inputs in place.
                layer.share_with_children()?;
            }
            layers.insert(selection.clone(), layer);
        }
        Ok(layers[&selection].as_ref().map(layer_env))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_reference_is_what_the_flag_takes() {
        let root = Path::new("/p");
        let named = |name: &str| FlakeShell::Named(name.into());
        let dir = |dir: &str, name: Option<&str>| FlakeShell::Dir(dir.into(), name.map(Into::into));
        for (shell, expected) in [
            (named("default"), "/p"),
            (named("ci"), "/p#ci"),
            (dir("nix", Some("ci")), "/p/nix#ci"),
            (dir("nix", Some("default")), "/p/nix"),
            (dir("path:nix", Some("ci")), "path:/p/nix#ci"),
            (dir("/abs", None), "/abs"),
        ] {
            assert_eq!(reference(root, &shell).as_deref(), Some(expected));
        }
        assert_eq!(reference(root, &FlakeShell::Off), None);
    }

    #[cfg(not(nix_store))]
    #[test]
    fn a_shell_without_the_backend_is_reported_once() {
        let selection = Selection {
            reference: "/reported/once".into(),
            project: None,
        };
        show(&needs_backend(&selection));
        show(&needs_backend(&selection));
        let stderr = crate::output::tests::STDERR.lock().unwrap();
        let text = "MISE_FLAKE=/reported/once needs mise's Nix backend";
        assert_eq!(stderr.join("\n").matches(text).count(), 1);
    }

    #[test]
    fn a_notice_shows_once_until_it_is_resolved() {
        let stale = [Notice::from("out of date".to_string())];
        let both = [stale[0].clone(), "sets PAGER".to_string().into()];
        let watch = || Watch::new(None, vec![]);
        let (mut first, mut second, mut third) = (watch(), watch(), watch());
        assert_eq!(first.show(&stale, None), ["out of date"]);
        assert_eq!(second.show(&both, Some(&first)), ["sets PAGER"]);
        assert!(third.show(&[], Some(&second)).is_empty());
        assert_eq!(first.show(&stale, Some(&third)), ["out of date"]);
        // The same text about something else.
        let marked = |mark: &str| [Notice::marked("a pin".into(), mark.into())];
        assert_eq!(second.show(&marked("a"), Some(&first)), ["a pin"]);
        assert!(third.show(&marked("a"), Some(&second)).is_empty());
        assert_eq!(first.show(&marked("b"), Some(&third)), ["a pin"]);
    }

    #[test]
    fn a_watch_notices_an_edited_and_a_new_file() {
        let tmp = tempfile::tempdir().unwrap();
        let (flake, lock) = (tmp.path().join("flake.nix"), tmp.path().join("flake.lock"));
        std::fs::write(&flake, "{ }").unwrap();
        let watch = Watch::new(None, vec![flake.clone(), lock.clone()]);
        assert!(!watch.changed());
        std::fs::write(&lock, "{}").unwrap();
        assert!(watch.changed());
        let watch = Watch::new(None, vec![flake.clone(), lock]);
        std::fs::write(&flake, "{ x = 1; }").unwrap();
        assert!(watch.changed());
    }
}
