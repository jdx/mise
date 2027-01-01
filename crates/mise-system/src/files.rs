//! `[dotfiles]` — declarative config files (dotfiles) applied by
//! `mise dot apply` or `mise bootstrap`, and removed by
//! `mise dot unapply`.
//!
//! Entries are keyed by target path and point at a source file or directory,
//! resolved relative to the config file that declares them:
//!
//! ```toml
//! [dotfiles]
//! "~/.config/mise/config.toml" = { source = "config.toml", mode = "symlink" }
//! "~/.zshrc" = { mode = "symlink" }                      # implied source
//! "~/.gitconfig" = "dotfiles/gitconfig"                  # explicit source
//! "~/.config/foo.toml" = { mode = "copy" }               # implied source
//! "~/.ssh/config" = { source = "ssh.tmpl", mode = "template" }
//! "~/.config/nvim" = "dotfiles/nvim"                     # symlink the dir itself
//! "~/.local/bin" = { source = "bin", mode = "symlink-each" }
//! ```
//!
//! Like `[bootstrap.packages]`, entries merge across the config hierarchy
//! (global -> local, local overrides by target key) and are only ever
//! applied by an explicit command, never implicitly.

use crate::host::ConfigFileView;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use indexmap::IndexMap;
use itertools::Itertools;
use jdx_err::{Result, WrapErr, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::history::journal::{self, Capture};
use crate::host::{Config, ConfigMap};
use crate::resources::ResourceOrigin;
use crate::secrets::SecretValues;
use mise_settings::Settings;
use mise_ui::prompt;
use mise_util::dirs;
use mise_util::file;
use mise_util::hash::{hash_sha256_to_str, hash_to_str};
use mise_util::path::PathExt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::EnumIter)]
pub enum FileMode {
    /// symlink the target to the source — a file or the directory itself
    Symlink,
    /// source is a directory: recreate its directory structure under the
    /// target and symlink each file individually, so the target directory
    /// can also hold files mise doesn't manage
    SymlinkEach,
    /// copy the source file (or directory, recursively)
    Copy,
    /// render the source through the mise template engine and write the
    /// result (permissions are taken from the source file unless the entry
    /// sets `permissions`)
    Template,
    /// write literal content declared directly in mise.toml
    Content,
    /// the live file stays where it is; history protects (and shares) it
    Track,
    /// remove the target: a regular file or symlink is deleted, a directory
    /// is refused and never removed recursively
    Absent,
    /// set the permissions of an existing target without managing its
    /// content: an entry with `permissions` and no source, content, or mode
    Permissions,
    /// write the file fnox stores for the target path (`fnox get --file`),
    /// so its content never sits in the dotfiles repository
    Fnox,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::EnumIter)]
pub enum FileManifest {
    Git,
}

impl FileManifest {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "git" => Some(Self::Git),
            _ => None,
        }
    }
}

/// The mode of a track entry saved only in this machine's own history.
pub const TRACK_LOCAL: &str = "track-local";

/// Whether a raw `[dotfiles]` value declares tracking, shared or local.
fn is_track_value(value: &toml::Value) -> bool {
    matches!(
        value.get("mode").and_then(toml::Value::as_str),
        Some("track" | TRACK_LOCAL)
    )
}

impl FileMode {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "symlink" => Some(Self::Symlink),
            "symlink-each" => Some(Self::SymlinkEach),
            "copy" => Some(Self::Copy),
            "template" => Some(Self::Template),
            "track" => Some(Self::Track),
            "absent" => Some(Self::Absent),
            "fnox" => Some(Self::Fnox),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Symlink => "symlink",
            Self::SymlinkEach => "symlink-each",
            Self::Copy => "copy",
            Self::Template => "template",
            Self::Content => "content",
            Self::Track => "track",
            Self::Permissions => "permissions",
            Self::Absent => "absent",
            Self::Fnox => "fnox",
        }
    }

    /// Whether requests in this mode read a source path. Inline content,
    /// permissions-only entries, and absent targets have none.
    pub fn has_source(self) -> bool {
        !matches!(
            self,
            Self::Content | Self::Permissions | Self::Absent | Self::Fnox
        )
    }
}

/// Parse a `permissions` value: an octal string such as `"0600"`, with the
/// same syntax `[bootstrap.files]` accepts for `mode`.
pub(crate) fn parse_permissions(value: &str) -> Result<u32> {
    crate::managed_files::parse_mode(Some(value), 0).map_err(|_| {
        jdx_err::err!(
            "permissions must be an octal string between \"0000\" and \"7777\", got {value:?}"
        )
    })
}

/// Why `permissions` cannot be combined with an entry's other keys, if it
/// cannot. `mode` is the declared mode, or `None` for a permissions-only entry.
fn permissions_conflict(
    mode: Option<FileMode>,
    exclude: bool,
    manifest: bool,
    encrypt: bool,
) -> Option<&'static str> {
    match mode {
        Some(FileMode::Track) => Some(
            "permissions is not supported with mode = \"track\"; history records a tracked file's mode itself",
        ),
        Some(FileMode::Symlink | FileMode::SymlinkEach) => Some(
            "permissions requires mode copy or template, or inline content; a symlink has no permissions of its own",
        ),
        Some(_) if manifest => Some("permissions is not supported with a manifest directory copy"),
        Some(_) => None,
        None if exclude || manifest || encrypt => {
            Some("a permissions-only entry takes no exclude, manifest, or encrypt")
        }
        None => None,
    }
}

/// Windows has no Unix permission bits; entries there ignore `permissions`.
#[cfg(not(unix))]
pub(crate) fn warn_permissions_ignored() {
    static WARNED: std::sync::Once = std::sync::Once::new();
    WARNED.call_once(|| warn!("[dotfiles]: permissions is ignored on this platform"));
}

/// How history treats a destination: whether edits are saved automatically,
/// whether the file's saved version is shared with other machines, and
/// whether it enters remote backups.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilePolicy {
    pub autosave: bool,
    pub encrypt: bool,
    #[serde(default)]
    pub allow_plaintext: bool,
    /// `mode = "track-local"`: saved in this machine's own history, which
    /// is never shared, instead of the history a setup repository shares.
    #[serde(default)]
    pub local: bool,
    /// `merge = "union"`: when this machine and another changed the same
    /// lines of a tracked file, sync keeps both sides' lines instead of
    /// pausing on a conflict.
    #[serde(default)]
    pub union: bool,
    /// Which fields the declaration wrote, so a later layer repeating it
    /// overrides only what it says and inherits the rest.
    pub explicit: ExplicitFields,
}

/// The fields a `[dotfiles]` declaration wrote explicitly.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExplicitFields {
    pub autosave: bool,
    pub encrypt: bool,
    #[serde(default)]
    pub allow_plaintext: bool,
    pub variants: bool,
    #[serde(default)]
    pub union: bool,
    pub enabled: bool,
    pub exclude: bool,
    pub include: bool,
    #[serde(default)]
    pub requires_tools: bool,
}

impl FilePolicy {
    /// Policy defaults do not enroll a deployment. Only explicit Track
    /// declarations observe files, regardless of how those files are deployed.
    pub fn for_mode(_mode: FileMode) -> Self {
        Self {
            autosave: true,
            encrypt: false,
            allow_plaintext: false,
            local: false,
            union: false,
            explicit: ExplicitFields::default(),
        }
    }
}

/// A `[dotfiles]` declaration history could not honour, reported instead
/// of silently ignored so failed enrollment is never mistaken for
/// protection.
#[derive(Debug, Clone, serde::Serialize)]
pub struct InvalidDeclaration {
    pub target: String,
    pub config: PathBuf,
    pub reason: String,
    /// Why the declaration is not in force.
    pub cause: Ignored,
    /// An unreadable local declaration must never expose its path to shared capture.
    #[serde(skip)]
    pub local: bool,
}

/// **Two reasons to ignore a declaration, and only one of them is a
/// problem with the declaration.**
///
/// A rewrite has to tell them apart: replacing something mise could not
/// read would discard configuration nobody can see, while replacing
/// nothing — a `mode = "track"` entry in project configuration, which is
/// ignored by policy and always was — loses nothing at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Ignored {
    /// mise could not read it: a pattern that is not a glob, a mode it
    /// does not know, an encryption declaration that cannot hold.
    Unreadable,
    /// It reads fine and does not apply here.
    ByPolicy,
}

static INVALID_DECLARATIONS: std::sync::Mutex<Vec<InvalidDeclaration>> =
    std::sync::Mutex::new(Vec::new());

fn record_invalid(target: &str, config: &Path, reason: impl Into<String>, local: bool) {
    record_ignored(target, config, reason, Ignored::Unreadable, local);
}

fn record_ignored(
    target: &str,
    config: &Path,
    reason: impl Into<String>,
    cause: Ignored,
    local: bool,
) {
    let reason = reason.into();
    warn!("[dotfiles].\"{target}\": {reason}, ignoring entry");
    let mut invalid = INVALID_DECLARATIONS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !invalid
        .iter()
        .any(|existing| existing.target == target && existing.config == config)
    {
        invalid.push(InvalidDeclaration {
            target: target.to_string(),
            config: config.to_path_buf(),
            reason,
            cause,
            local,
        });
    }
}

/// The declarations ignored while loading `[dotfiles]` in this process.
pub fn invalid_declarations() -> Vec<InvalidDeclaration> {
    INVALID_DECLARATIONS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// A configuration reload must not retain failures from a previous version.
pub fn clear_invalid_declarations() {
    INVALID_DECLARATIONS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clear();
}

/// Deployment variants reuse tracking selectors without changing history streams.
#[derive(Debug, Clone)]
pub(crate) struct FileVariant {
    target: Option<String>,
    selector: crate::history::select::Variant,
}

impl<'de> Deserialize<'de> for FileVariant {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Flattening Variant would bypass its deny_unknown_fields check. Remove
        // our one additional field, then use the original strict selector parser.
        let mut table = toml::Table::deserialize(deserializer)?;
        let target = table
            .remove("target")
            .map(toml::Value::try_into)
            .transpose()
            .map_err(serde::de::Error::custom)?;
        let selector = toml::Value::Table(table)
            .try_into()
            .map_err(serde::de::Error::custom)?;
        Ok(Self { target, selector })
    }
}

/// Whether an entry declares variants and none of them is for this machine.
pub(crate) fn variants_exclude_machine(value: &toml::Value) -> bool {
    use crate::history::select::{self, Selection};
    let Some(variants) = value
        .get("variants")
        .and_then(|v| v.clone().try_into::<Vec<FileVariant>>().ok())
    else {
        return false;
    };
    let selectors: Vec<_> = variants.into_iter().map(|v| v.selector).collect();
    matches!(
        select::select(&selectors, &select::active_environments()),
        Selection::NoMatch
    )
}

/// Validate selector combinations and destination syntax before selecting a variant.
/// Returns a `dotfiles.root`-relative implied source for a logical entry key.
/// A permissions-only entry has no source, so none is implied for it.
fn validate_file_variants(
    target: &str,
    source: Option<&str>,
    content: Option<&str>,
    mode: Option<&str>,
    permissions_only: bool,
    variants: &[FileVariant],
) -> Result<Option<PathBuf>> {
    let selectors: Vec<_> = variants.iter().map(|v| v.selector.clone()).collect();
    crate::history::select::validate(&selectors)?;
    if mode != Some("track") && selectors.iter().any(|selector| selector.machine) {
        bail!("machine variants are supported only with mode = \"track\"");
    }
    let has_target_override = variants.iter().any(|v| v.target.is_some());
    if has_target_override && mode == Some("track") {
        bail!("target overrides are not supported with mode = \"track\"");
    }
    if has_target_override && content.is_some() {
        bail!("destination variants with inline content are not supported");
    }
    // absent and fnox entries read no source: one removes its destination,
    // the other writes what fnox stores for it
    let implied_source = if has_target_override
        && source.is_none()
        && !permissions_only
        && !matches!(mode, Some("absent" | "fnox"))
    {
        if !variants.iter().all(|v| v.target.is_some()) {
            bail!(
                "destination variants require an explicit source when any variant uses the entry key as its target"
            );
        }
        Some(logical_source_path(target)?)
    } else {
        None
    };
    if variants.is_empty() && resolve_target_arg(target).is_relative() {
        bail!("target must be absolute or start with ~/");
    }
    for variant in variants {
        let destination = variant.target.as_deref().unwrap_or(target);
        // a template is checked once it is rendered, when a variant is selected;
        // its syntax can be checked now without evaluating it
        if variant.target.is_some() && mise_util::tera::contains_template_syntax(destination) {
            mise_util::tera::get_tera_without_exec(None)
                .validate_template_syntax("variant target", destination)
                .map_err(|err| {
                    jdx_err::err!(
                        "variant target {destination:?}: {}",
                        mise_util::tera::error_chain(&err)
                    )
                })?;
            continue;
        }
        if !variant_target_is_absolute(destination) {
            bail!("variant target must be absolute or start with ~/");
        }
    }
    Ok(implied_source)
}

fn logical_source_path(key: &str) -> Result<PathBuf> {
    let path = file::replace_path(key);
    if !path.is_relative() {
        bail!(
            "destination variants require an explicit source unless the entry key is a relative source path"
        );
    }
    let mut relative = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::Normal(component) => relative.push(component),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                bail!("an implied source entry key must not contain '..'");
            }
            std::path::Component::RootDir | std::path::Component::Prefix(_) => {
                bail!("an implied source entry key must be relative");
            }
        }
    }
    if relative.as_os_str().is_empty() {
        bail!("an implied source entry key must not be empty");
    }
    Ok(relative)
}

/// The text of a destination outside its `{{ }}` and `{# #}` blocks, which
/// must appear in the rendered path. A `{% %}` block can drop text, so a
/// template with one has nothing certain to check before it is rendered.
fn template_literal(target: &str) -> String {
    if target.contains("{%") {
        return String::new();
    }
    static BLOCKS: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r"(?s)\{\{.*?\}\}|\{#.*?#\}").unwrap());
    BLOCKS.replace_all(target, "").into_owned()
}

/// The `vars` a config file's `source` and `target` templates render with.
pub(crate) type PathVars = Option<tera::Value>;

/// The effective `vars` for the config file at `path`: those of the hierarchy
/// that declares it, so a more local config file overrides them.
pub(crate) fn path_vars(cf: &dyn ConfigFileView, path: &Path) -> PathVars {
    match cf.template_context() {
        Some(ctx) => ctx.get("vars").cloned(),
        None => crate::host::loaded_config()
            .and_then(|config| config.bootstrap_tera_ctx(path).get("vars").cloned()),
    }
}

/// A path template that did not render, and the dotfile group that owns it.
struct TemplateError {
    group: Option<String>,
    message: String,
    path: Option<UnrenderedPath>,
}

/// Why a path template did not render, with what it takes to try again.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}")]
struct UnrenderedPath {
    message: String,
    what: &'static str,
    template: String,
    origin: ResourceOrigin,
    vars: PathVars,
}

impl UnrenderedPath {
    /// Whether it failed because of a var that the dry run `config` is for left
    /// out: with a value for each of those it renders, or fails on something else.
    fn for_unresolved_var(&self, config: &Config) -> bool {
        let unresolved = config.bootstrap_dry_run_unresolved_vars(&self.origin.config);
        if unresolved.is_empty() {
            return false;
        }
        let mut vars = unresolved
            .iter()
            .map(|name| (name.clone(), tera::Value::from("unresolved")))
            .collect::<BTreeMap<_, _>>();
        if let Some(known) = self.vars.as_ref().and_then(|vars| vars.as_map()) {
            vars.extend(
                known
                    .iter()
                    .map(|(name, value)| (name.to_string(), value.clone())),
            );
        }
        let vars = Some(tera::Value::from_serializable(&vars));
        let retried = if self.what == SOURCE {
            render_source_template(&self.template, &self.origin, &vars)
        } else {
            render_target(self.what, &self.template, &self.origin, &vars)
        };
        // tera lists the fields there are, which the added values change
        static AVAILABLE: std::sync::LazyLock<Regex> =
            std::sync::LazyLock::new(|| Regex::new(r" Available fields: .*").unwrap());
        let cause = |message: &str| AVAILABLE.replace_all(message, "").into_owned();
        retried.map_or_else(
            |err| cause(&err.to_string()) != cause(&self.message),
            |_| true,
        )
    }
}

const SOURCE: &str = "source";

thread_local! {
    static TEMPLATE_ERRORS: std::cell::RefCell<Vec<TemplateError>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

pub(crate) fn reset_template_errors() {
    TEMPLATE_ERRORS.with_borrow_mut(Vec::clear);
}

fn template_error_count() -> usize {
    TEMPLATE_ERRORS.with_borrow(Vec::len)
}

/// Whether what a path `target` renders to is unknown, because it reads the
/// `vars` of a configuration that is not in effect yet.
pub(crate) fn unknown_until_in_effect(target: &str) -> bool {
    INCOMING.get() && mise_util::tera::template_may_read_vars(target)
}

/// Note that a path template of a `[dotfiles]` declaration, or of a group entry,
/// did not render, so the commands that deploy it fail.
fn record_entry_template_error(
    group: Option<&str>,
    target: &str,
    config: &Path,
    err: &jdx_err::Report,
) {
    let section = match group {
        Some(group) => format!("[dotfile_groups.{group}.entries]"),
        None => "[dotfiles]".to_string(),
    };
    record_template_error(
        group,
        format!("{section}.\"{target}\" in {}: {err}", config.display_user()),
        err,
    );
}

thread_local! {
    /// Set while loading a declaration that a more local one replaces: what it
    /// cannot render neither fails a command nor makes the configuration invalid.
    static REPLACED_DECLARATION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Set by a declaration that is left out because its destination is not
    /// known yet. It still replaces the broader declarations of its key.
    static UNKNOWN_DESTINATION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// A valid `enabled = false` entry that applies here matched no source file,
    /// so it yields no request yet still overrides an inherited one.
    static DISABLED_WITHOUT_MATCH: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Set while loading a configuration that is not in effect yet.
    static INCOMING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static KEEP_SOURCE_TEMPLATES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static KEEP_FAILED_SOURCES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static REFUSE_HOST_TEMPLATES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Load declarations without leaving out one whose `source` does not render,
/// for a caller that only needs to know which targets are claimed. Sources
/// that do render are used as usual.
pub(crate) fn keeping_failed_sources<T>(load: impl FnOnce() -> T) -> T {
    let before = KEEP_FAILED_SOURCES.replace(true);
    let loaded = load();
    KEEP_FAILED_SOURCES.set(before);
    loaded
}

/// Load declarations with templated sources, and targets that read `vars`,
/// treated as errors, for `mise oci build` without `--include-global`: these can
/// read the build host, and would choose what goes into a shareable image.
pub fn refusing_host_templates<T>(load: impl FnOnce() -> T) -> T {
    let before = REFUSE_HOST_TEMPLATES.replace(true);
    let loaded = load();
    REFUSE_HOST_TEMPLATES.set(before);
    loaded
}

/// What stands for a `source` template that is not rendered. It names no file,
/// and must not be expanded as a glob, which would drop the declaration.
fn unrendered_source(source: &str) -> String {
    if is_glob_pattern(Path::new(source)) {
        "{{ unrendered }}".to_string()
    } else {
        source.to_string()
    }
}

/// The requests of a configuration that is not in effect yet. Its `vars` are
/// unknown until it is, so a templated `source` stays as written (see
/// [`has_unrendered_source`]), still claiming its target, and an entry whose
/// `target` reads them is left out.
pub(crate) fn files_from_incoming_config_files(config_files: &ConfigMap) -> Vec<FileRequest> {
    INCOMING.set(true);
    KEEP_SOURCE_TEMPLATES.set(true);
    let requests = files_from_config_files(config_files);
    KEEP_SOURCE_TEMPLATES.set(false);
    INCOMING.set(false);
    requests
}

/// Whether the `source` of a request is still a template, naming no file.
pub(crate) fn has_unrendered_source(request: &FileRequest) -> bool {
    mise_util::tera::contains_template_syntax(&request.source.to_string_lossy())
}

/// [`files_from_config_files`] for a caller that must not leave out an entry
/// whose path template does not render.
pub fn files_from_config_files_strict(config_files: &ConfigMap) -> Result<Vec<FileRequest>> {
    reset_template_errors();
    let requests = files_from_config_files(config_files);
    let errors = TEMPLATE_ERRORS.take();
    if !errors.is_empty() {
        bail!(
            "{}",
            errors.into_iter().map(|error| error.message).join("\n")
        );
    }
    Ok(requests)
}

/// Note a `source` or `target` template that did not render. The entry is
/// skipped, which would let an inherited one deploy in its place, so
/// [`check_template_errors`] fails the commands that act on dotfiles.
pub(crate) fn record_template_error(group: Option<&str>, message: String, err: &jdx_err::Report) {
    TEMPLATE_ERRORS.with_borrow_mut(|errors| {
        if !errors
            .iter()
            .any(|error| error.message == message && error.group.as_deref() == group)
        {
            errors.push(TemplateError {
                group: group.map(str::to_string),
                message,
                path: err.downcast_ref::<UnrenderedPath>().cloned(),
            });
        }
    });
}

thread_local! {
    static SKIP_UNRESOLVED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Set when [`check_template_errors`] let an entry be skipped for that.
    static SKIPPED_UNRESOLVED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `read` on the configuration a dry run simulates, which leaves out the
/// vars that need a command. An entry whose path reads one is skipped with a
/// warning, where it would otherwise fail the preview of all the others. Not
/// for pruning (see [`skips_unresolved`]).
pub fn skipping_unresolved<T>(read: impl FnOnce() -> Result<T>) -> Result<T> {
    let outer = SKIP_UNRESOLVED.replace(true);
    let result = read();
    SKIP_UNRESOLVED.set(outer);
    result
}

/// Whether [`skipping_unresolved`] skips an entry of `config`. Pruning would
/// take the file of that entry for an orphan.
pub fn skips_unresolved(config: &Config) -> Result<bool> {
    SKIPPED_UNRESOLVED.set(false);
    skipping_unresolved(|| {
        files_from_config(config)?;
        crate::edits::edits_from_config(config)
    })?;
    Ok(SKIPPED_UNRESOLVED.get())
}

/// Fail on the path templates that did not render since
/// [`reset_template_errors`], except those of groups this machine leaves out.
pub(crate) fn check_template_errors(config: &Config) -> Result<()> {
    let errors = TEMPLATE_ERRORS.take();
    if errors.is_empty() {
        return Ok(());
    }
    let selection = crate::dotfile_groups::selection(&config.config_files());
    let messages = errors
        .into_iter()
        .filter(|error| {
            crate::dotfile_groups::group_selected(error.group.as_deref(), selection.as_deref())
        })
        .filter(|error| {
            let skip = SKIP_UNRESOLVED.get()
                && error
                    .path
                    .as_ref()
                    .is_some_and(|path| path.for_unresolved_var(config));
            if skip {
                SKIPPED_UNRESOLVED.set(true);
            }
            !skip
        })
        .map(|error| error.message)
        .collect_vec();
    if !messages.is_empty() {
        bail!("{}", messages.join("\n"));
    }
    Ok(())
}

/// Render a declared `source` with the config's `vars` and the built-ins a
/// variant `target` gets, without `exec()`. A source without template syntax
/// is returned as written.
pub(crate) fn render_source(
    source: &str,
    origin: &ResourceOrigin,
    vars: &PathVars,
) -> Result<String> {
    if !mise_util::tera::contains_template_syntax(source) {
        return Ok(source.to_string());
    }
    if KEEP_SOURCE_TEMPLATES.get() {
        return Ok(unrendered_source(source));
    }
    if REFUSE_HOST_TEMPLATES.get() {
        bail!(
            "source {source:?} is a template, which `mise oci build` renders only with --include-global"
        );
    }
    match render_source_template(source, origin, vars) {
        Err(_) if KEEP_FAILED_SOURCES.get() => Ok(unrendered_source(source)),
        rendered => rendered.map_err(|err| unrendered(SOURCE, source, origin, vars, &err)),
    }
}

fn render_source_template(
    source: &str,
    origin: &ResourceOrigin,
    vars: &PathVars,
) -> Result<String> {
    let rendered = render_path_template(SOURCE, source, origin, vars)?;
    if rendered.trim().is_empty() || rendered.chars().any(char::is_control) {
        bail!("source {source:?} is not a usable path (rendered {rendered:?})");
    }
    Ok(rendered)
}

fn unrendered(
    what: &'static str,
    template: &str,
    origin: &ResourceOrigin,
    vars: &PathVars,
    err: &jdx_err::Report,
) -> jdx_err::Report {
    UnrenderedPath {
        message: err.to_string(),
        what,
        template: template.to_string(),
        origin: origin.clone(),
        vars: vars.clone(),
    }
    .into()
}

/// Render a path template named `what` in messages.
fn render_path_template(
    what: &str,
    template: &str,
    origin: &ResourceOrigin,
    vars: &PathVars,
) -> Result<String> {
    let mut ctx = mise_util::tera::BASE_CONTEXT.clone();
    ctx.insert("config_root", &origin.config_root.to_string_lossy());
    let config_source =
        std::path::absolute(&origin.config).unwrap_or_else(|_| origin.config.clone());
    ctx.insert("config_source", &config_source.to_string_lossy());
    if let Some(vars) = vars {
        ctx.insert_value("vars", vars.clone());
    }
    let mut tera = mise_util::tera::get_tera_without_exec(origin.config.parent());
    crate::host::render_config_str(&mut tera, template, &ctx, &origin.config).map_err(|err| {
        jdx_err::err!(
            "{what} {template:?}: {}",
            mise_util::tera::error_chain(&err)
        )
    })
}

/// Render a selected variant `target` with the template context every config
/// file gets (`env`, `xdg_config_home`, `config_root`, ...) and its `vars`,
/// without `exec()` so a preview cannot run commands, then check the result is
/// a destination.
fn render_variant_target(target: &str, origin: &ResourceOrigin, vars: &PathVars) -> Result<String> {
    const WHAT: &str = "variant target";
    render_target(WHAT, target, origin, vars)
        .map_err(|err| unrendered(WHAT, target, origin, vars, &err))
}

/// Render a `[dotfile_groups]` table's `target` the way a variant's target
/// is rendered. A target without template syntax is returned as written.
pub(crate) fn render_group_target(
    target: &str,
    origin: &ResourceOrigin,
    vars: &PathVars,
) -> Result<String> {
    if !mise_util::tera::contains_template_syntax(target) {
        return Ok(target.to_string());
    }
    const WHAT: &str = "target";
    render_target(WHAT, target, origin, vars)
        .map_err(|err| unrendered(WHAT, target, origin, vars, &err))
}

/// Render a destination template named `what` in messages, and check the
/// result is absolute or starts with `~/`.
fn render_target(
    what: &str,
    target: &str,
    origin: &ResourceOrigin,
    vars: &PathVars,
) -> Result<String> {
    let rendered = if mise_util::tera::contains_template_syntax(target) {
        // rendering without them could silently pick a `default()` fallback
        if REFUSE_HOST_TEMPLATES.get() && mise_util::tera::template_may_read_vars(target) {
            bail!(
                "{what} {target:?} reads vars, which `mise oci build` allows only with --include-global"
            );
        }
        let rendered = render_path_template(what, target, origin, vars)?;
        if rendered.chars().any(char::is_control) {
            bail!("{what} {target:?} is not a usable path (rendered {rendered:?})");
        }
        rendered
    } else {
        target.to_string()
    };
    if !variant_target_is_absolute(&rendered) {
        bail!("{what} must be absolute or start with ~/ (rendered {rendered:?})");
    }
    Ok(rendered)
}

/// Inactive variants can contain another platform's absolute path syntax.
/// The selected destination is still checked with native path rules before use.
fn variant_target_is_absolute(target: &str) -> bool {
    let bytes = target.as_bytes();
    resolve_target_arg(target).is_absolute()
        || target.starts_with('/')
        || target.starts_with("\\\\")
        || (bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'/' | b'\\'))
}

/// One `[dotfiles]` whole-file entry as written in mise.toml.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub(crate) enum FileTomlEntry {
    /// `"~/.gitconfig" = "dotfiles/gitconfig"`
    Source(String),
    /// `"~/.gitconfig" = { source = "...", mode = "..." }` — every field is
    /// optional so `{}` can mean implied source/default mode. Mode stays a
    /// string here so configs using modes from newer mise versions still
    /// parse (they warn and are skipped, like unknown package managers)
    Table(Box<FileTomlTable>),
}

/// The table form of a [`FileTomlEntry`]. Its keys, with [`crate::edits::EditTomlTable`]'s, are
/// the keys `mise_config::dotfiles::DotfileTableDecl` declares for the schema.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct FileTomlTable {
    #[serde(default)]
    pub(crate) source: Option<String>,
    #[serde(default)]
    pub(crate) content: Option<String>,
    #[serde(default)]
    pub(crate) mode: Option<String>,
    #[serde(default)]
    pub(crate) exclude: Option<Vec<String>>,
    /// history: capture only these paths of a tracked directory
    #[serde(default)]
    pub(crate) include: Option<Vec<String>>,
    #[serde(default)]
    pub(crate) manifest: Option<String>,
    /// octal permissions for the target, e.g. `"0600"`; on its own it
    /// manages only the permissions of an existing target
    #[serde(default)]
    pub(crate) permissions: Option<String>,
    /// history: save edits automatically (default true)
    #[serde(default)]
    pub(crate) autosave: Option<bool>,
    #[serde(default)]
    pub(crate) encrypt: Option<bool>,
    /// Allow an explicitly tracked credential-named file in plaintext.
    #[serde(default)]
    pub(crate) allow_plaintext: Option<bool>,
    /// history: `"union"` merges a tracked file by keeping both sides' lines.
    /// `merge = true` and `"missing"` belong to the edit engine, which claims
    /// those tables before they reach this one.
    #[serde(default)]
    pub(crate) merge: Option<String>,
    /// Platform / profile selectors, with optional deployment destinations
    #[serde(default)]
    pub(crate) variants: Option<Vec<FileVariant>>,
    /// `false` disables an inherited declaration on this machine
    #[serde(default)]
    pub(crate) enabled: Option<bool>,
    /// template only: remove the target when the template renders empty
    #[serde(default)]
    pub(crate) remove_empty: Option<bool>,
    /// copy, template, and inline content only: write the target only when
    /// nothing exists there yet
    #[serde(default)]
    pub(crate) create_if_missing: Option<bool>,
    /// directory-walking modes only: deploy a source name like
    /// `dot-bashrc` as `.bashrc`
    #[serde(default)]
    pub(crate) dot_prefix: Option<bool>,
    /// symlink modes only: link with a relative target, overriding
    /// `dotfiles.relative_symlinks`
    #[serde(default)]
    pub(crate) relative: Option<bool>,
    /// symlink modes only: link a source inside a linked Git worktree at
    /// the same path in the repository's main checkout
    #[serde(default)]
    pub(crate) main_checkout: Option<bool>,
    /// the dotfile group this entry belongs to, selected with
    /// `[bootstrap] dotfile_groups`
    #[serde(default)]
    pub(crate) group: Option<String>,
    /// whole-file entries and dotfile groups this entry waits for: mise
    /// writes them before it renders or reads this entry
    #[serde(default)]
    pub(crate) depends: Option<Vec<String>>,
    /// `mise bootstrap` applies this entry after it installs `[tools]`
    #[serde(default)]
    pub(crate) requires_tools: Option<bool>,
}

impl FileRequest {
    /// Whether a target path is one this request acts on: any, unless the
    /// request was narrowed to some paths of its tree.
    pub(crate) fn selects(&self, target: &Path) -> bool {
        self.only.is_empty() || self.only.iter().any(|path| target.starts_with(path))
    }

    /// The request as declared, for the whole tree.
    fn whole(&self) -> Self {
        Self {
            only: vec![],
            ..self.clone()
        }
    }

    /// Takes from `later`, a repeat of this declaration from a later layer
    /// or file, only what it wrote explicitly (`enabled`, the policies, the
    /// variants); what it left unsaid stays inherited.
    fn override_from(&mut self, later: FileRequest) {
        let explicit = later.policy.explicit;
        if explicit.enabled {
            self.enabled = later.enabled;
        }
        if explicit.autosave {
            self.policy.autosave = later.policy.autosave;
        }
        if explicit.encrypt {
            self.policy.encrypt = later.policy.encrypt;
        }
        if explicit.allow_plaintext {
            self.policy.allow_plaintext = later.policy.allow_plaintext;
        }
        if explicit.variants {
            self.variants = later.variants;
        }
        if explicit.union {
            self.policy.union = later.policy.union;
        }
        // **Local stays local.** A layer that declares the path shared again
        // must say so by removing the local declaration, never by repeating
        // the entry: a file someone kept out of shared history is not
        // published because another layer mentions it.
        self.policy.local |= later.policy.local;
        if explicit.exclude {
            self.exclude = later.exclude;
        }
        if explicit.include {
            self.include = later.include;
        }
        if explicit.requires_tools {
            self.requires_tools = later.requires_tools;
        }
        // the later file is the effective declaration
        self.origin = later.origin;
        let mine = self.policy.explicit;
        self.policy.explicit = ExplicitFields {
            autosave: mine.autosave || explicit.autosave,
            encrypt: mine.encrypt || explicit.encrypt,
            allow_plaintext: mine.allow_plaintext || explicit.allow_plaintext,
            variants: mine.variants || explicit.variants,
            union: mine.union || explicit.union,
            enabled: mine.enabled || explicit.enabled,
            exclude: mine.exclude || explicit.exclude,
            include: mine.include || explicit.include,
            requires_tools: mine.requires_tools || explicit.requires_tools,
        };
    }
}

/// one file entry, resolved against the config file that declared it
#[derive(Debug, Clone)]
pub struct FileRequest {
    /// target path as written in config (display/merge key)
    pub target_raw: String,
    /// absolute, lexically normalized target path (`~` expanded)
    pub target: PathBuf,
    /// absolute source path (relative sources resolve against the config
    /// file's directory; omitted sources resolve under dotfiles.root)
    pub source: PathBuf,
    /// literal whole-file content; present only for inline content entries
    pub content: Option<String>,
    pub mode: FileMode,
    /// glob patterns, matched against source-relative paths, for files a
    /// directory-walking mode should skip (see [`is_excluded`])
    pub exclude: Vec<glob::Pattern>,
    /// history: the only paths of a tracked directory that are captured,
    /// relative to it and matched like `exclude` (see [`is_selected`]).
    ///
    /// `None` means no list was declared and the whole tree is captured.
    /// `Some` means one was, and only what it names is — including
    /// `Some([])`, which selects nothing. A declared list that happens to
    /// be empty must not be read as no list at all.
    pub include: Option<Vec<glob::Pattern>>,
    /// optional source manifest limiting which directory entries are managed
    pub manifest: Option<FileManifest>,
    /// permission bits the target must have, overriding what the mode would
    /// otherwise give it (Unix only)
    pub permissions: Option<u32>,
    /// directory of the declaring config file — base dir for template
    /// functions like `exec` and `read_file`
    pub base: PathBuf,
    pub origin: ResourceOrigin,
    /// how history treats the destination
    pub policy: FilePolicy,
    /// platform / profile streams of a tracked file
    pub variants: Vec<crate::history::select::Variant>,
    /// `false` when a later layer disabled the declaration
    pub enabled: bool,
    /// template only: an empty (whitespace-only) render removes the target
    /// instead of writing an empty file
    pub remove_empty: bool,
    /// copy, template, and inline content only: an existing target is left
    /// exactly as it is, content and permissions included, and the entry
    /// writes it only while nothing is there
    pub create_if_missing: bool,
    /// directory-walking modes only: each source path component named
    /// `dot-<name>` is deployed as `.<name>`, like GNU Stow's `--dotfiles`
    pub dot_prefix: bool,
    /// symlink modes only: links point at the source by a path relative to
    /// the link's directory (see [`relative_link_path`])
    pub relative: bool,
    /// the dotfile group the entry belongs to: declared with `group` on an
    /// ordinary entry, or generated from a `[dotfile_groups]` tree
    pub group: Option<String>,
    /// dotfile groups (by name) and whole-file entries (by target path) this
    /// entry waits for: a dependency is written before this entry is
    /// rendered or read, so the entry can use files the dependency creates
    pub depends: Vec<String>,
    /// `mise bootstrap` applies the entry after it installs `[tools]`, with
    /// every entry that depends on it (see [`split_by_tools`])
    pub requires_tools: bool,
    /// directory-walking modes only: the paths beneath `target` a command was
    /// narrowed to (see [`crate::target_filter`]). Empty means the whole tree;
    /// configuration never sets it
    pub only: Vec<PathBuf>,
}

const SYMLINK_EACH_STATE_VERSION: u8 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ManagedLink {
    source: PathBuf,
    target: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SymlinkEachState {
    version: u8,
    source: PathBuf,
    target: PathBuf,
    links: Vec<ManagedLink>,
    /// the dotfile group that deployed these links: a deselected group's
    /// links stay until pruned, so reconciliation leaves them alone
    #[serde(default, skip_serializing_if = "Option::is_none")]
    group: Option<String>,
    /// directory links an apply set out to replace with directories of links
    /// and did not finish: until one does, applying a path beneath one takes
    /// in all of it, as it would have while the link was there
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    replacing: Vec<PathBuf>,
}

#[derive(Debug)]
struct SymlinkEachReconciliation {
    stale_links: Vec<ManagedLink>,
    targets: Vec<PathBuf>,
}

enum LoadedSymlinkEachState {
    Missing,
    Invalid,
    Present(SymlinkEachState),
}

const TARGET_STATE_VERSION: u8 = 1;

/// What mise knows about a single-file target it wrote, keyed by the target
/// path and kept under `$MISE_STATE_DIR/dotfiles/targets/`. It is the
/// ownership evidence for removing a target mise no longer wants: a file is
/// only removed without `--force` when it still holds what mise last wrote.
/// New fields must default, so a record written by an older mise still
/// loads; bump the version only for an incompatible change.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct TargetState {
    version: u8,
    target: PathBuf,
    /// sha256 of the content mise last wrote to the target
    content_digest: Option<String>,
    /// directories mise created to hold the target. Only these are removed
    /// with the target, and only once they are empty; a record without them
    /// (or from an older mise) removes none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    created_dirs: Vec<PathBuf>,
}

/// What an empty template render means for the target currently on disk.
#[derive(Debug, PartialEq, Eq)]
enum EmptyRenderTarget {
    /// nothing there: already converged
    Absent,
    /// an empty file, or the content mise last wrote: safe to remove
    Owned,
    /// anything else needs `--force`; the reason is human-readable
    Conflict(&'static str),
}

#[derive(Debug, PartialEq, Eq)]
pub enum FileState {
    Applied,
    Missing,
    /// target exists but doesn't match — the reason is human-readable
    Differs(String),
    SourceMissing,
    /// a tracked file: nothing to apply, history protects it where it is
    Tracked,
}

/// How a deployed target compares with what mise last wrote there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LastWrite {
    Unchanged,
    /// it holds other content, which an apply would lose
    Edited,
    /// mise has no record of it, or no regular file it could read is there
    Unknown,
}

impl LastWrite {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unchanged => "unchanged",
            Self::Edited => "edited",
            Self::Unknown => "unknown",
        }
    }

    /// Compare the file at `target` with the `recorded` digest, if there is one.
    fn of(target: &Path, recorded: Option<&str>) -> Self {
        let Some(recorded) = recorded else {
            return Self::Unknown;
        };
        if target.is_symlink() || !target.is_file() {
            return Self::Unknown;
        }
        match mise_util::hash::file_hash_sha256(target, None) {
            Ok(current) if current == recorded => Self::Unchanged,
            Ok(_) => Self::Edited,
            Err(_) => Self::Unknown,
        }
    }
}

/// Aggregate whole-file `[dotfiles]` entries across all loaded config files.
/// Keys union global -> local; a more local config overrides an entry for the
/// same target. Malformed entries and unknown modes warn and are skipped.
pub fn files_from_config(config: &Config) -> Result<Vec<FileRequest>> {
    reset_template_errors();
    let requests = composed_files_from_config(config)?;
    check_template_errors(config)?;
    Ok(requests
        .into_iter()
        .filter(|request| request.enabled)
        .collect())
}

/// Keep disabled declarations so explicit tracking removal remains observable
/// when the prior enrollment exists in Git rather than local configuration.
pub fn composed_files_from_config(config: &Config) -> Result<Vec<FileRequest>> {
    let mut composed: IndexMap<PathBuf, Vec<FileRequest>> = IndexMap::new();
    let trusted_roots = global_composed_roots(config);
    crate::dotfile_groups::reset_unexpanded();
    let selection = crate::dotfile_groups::selection(&config.config_files());
    // a deselected group is kept, disabled, out of the conflict checks: only
    // the groups a machine applies have to agree with each other
    let mut deselected = vec![];
    let maps = config.bootstrap_config_maps();
    let mut layers = maps
        .iter()
        .map(|config_files| {
            files_from_config_files_with_tracking_roots(config_files, Some(&trusted_roots))
                .into_iter()
                .chain(crate::dotfile_groups::group_requests(config_files))
                .collect_vec()
        })
        .collect_vec();
    let declared = maps
        .iter()
        .flat_map(crate::dotfile_groups::declared_names)
        .collect::<HashSet<_>>();
    if let Some(selection) = &selection {
        let implicit = crate::dotfile_groups::implicit_group_requests(
            &config.config_files(),
            selection,
            &declared,
        );
        layers.push(implicit);
    }
    for layer in layers {
        for mut request in layer {
            if !crate::dotfile_groups::is_selected(&request, selection.as_deref()) {
                request.enabled = false;
                deselected.push(request);
                continue;
            }
            let siblings = composed.entry(request.target.clone()).or_default();
            if let Some(existing) = siblings
                .iter_mut()
                .find(|existing| file_requests_match(config, existing, &request))
            {
                // the same declaration from a later layer: what it says
                // about `enabled`, the policies, and the variants wins, so a
                // local `enabled = false` overrides what
                // it inherited instead of being dropped as a duplicate; what
                // it leaves unsaid stays inherited
                existing.override_from(request);
                continue;
            }
            if let Some(existing) = siblings.iter().find(|existing| {
                existing.mode != FileMode::Track
                    && request.mode != FileMode::Track
                    && (existing.mode != FileMode::SymlinkEach
                        || request.mode != FileMode::SymlinkEach)
                    // group trees share their target directory, such as
                    // `~`; the footprint check compares their files
                    && !(group_tree(existing) && group_tree(&request))
            }) {
                bail!(
                    "conflicting dotfile declarations for {}\n\n  first:\n    {}\n\n  second:\n    {}",
                    request.target.display(),
                    conflict_origin(existing),
                    conflict_origin(&request),
                );
            }
            siblings.push(request);
        }
    }
    let mut requests = composed.into_values().flatten().collect::<Vec<_>>();
    if let Some(selection) = &selection {
        let grouped = requests.iter().chain(&deselected).cloned().collect_vec();
        crate::dotfile_groups::warn_unknown_selection(selection, &grouped, &declared);
    }
    requests.extend(deselected);
    Ok(requests)
}

/// A grouped entry that deploys a directory tree file by file. A grouped
/// copy whose source does not exist yet counts too: a group names a tree,
/// so its missing source is a directory to come, not a file.
fn group_tree(req: &FileRequest) -> bool {
    req.group.is_some()
        && match req.mode {
            FileMode::SymlinkEach => true,
            FileMode::Copy => req.source.is_dir() || !req.source.exists(),
            _ => false,
        }
}

/// Whether a declaration comes from the system or global layers (or a root
/// they compose): the only layers history enrolls files from.
pub(crate) fn declaration_is_global(config: &Config, req: &FileRequest) -> bool {
    track_layer_allowed(&req.origin, &global_composed_roots(config))
}

/// Invalid project declarations must not block personal history either.
pub(crate) fn tracking_config_is_global(config: &Config, path: &Path) -> bool {
    crate::host::is_global_config(path)
        || global_composed_roots(config)
            .iter()
            .any(|root| path.starts_with(root))
}

/// Whether a track declaration comes from a layer allowed to enroll files.
fn track_layer_allowed(origin: &ResourceOrigin, trusted_roots: &[PathBuf]) -> bool {
    crate::host::is_global_config(&origin.config)
        || trusted_roots
            .iter()
            .any(|root| origin.config_root == *root || origin.config.starts_with(root))
}

/// The bootstrap config roots composed by system and global configuration.
fn global_composed_roots(config: &Config) -> Vec<PathBuf> {
    let mut roots = vec![];
    for (root, config_files) in config.selected_bootstrap_config_maps() {
        let declared_globally = config_files
            .keys()
            .any(|path| crate::host::is_global_config(path) && !path.starts_with(&root));
        if declared_globally {
            roots.push(root.to_path_buf());
        }
    }
    roots
}

/// Validate the complete paths claimed by composed `[dotfiles]` entries.
/// Directory copies and `symlink-each` entries may share directories, but no
/// two entries may own the same leaf or require a directory where another
/// entry places a leaf.
pub fn validate_composed_file_footprints(requests: &[FileRequest]) -> Result<()> {
    let mut leaves: IndexMap<PathBuf, &FileRequest> = IndexMap::new();
    let mut directories: IndexMap<PathBuf, &FileRequest> = IndexMap::new();
    let mut symlink_each_identities: HashMap<(&Path, &Path), &FileRequest> = HashMap::new();
    let mut permissions_only = vec![];

    for request in requests {
        // Tracking observes native files; it does not own an apply leaf.
        // A tracked parent may contain independently managed destinations.
        if request.mode == FileMode::Track {
            continue;
        }
        // A permissions-only entry creates nothing, so a directory it
        // chmods may hold other entries' files. It still must not fight
        // another entry over the permissions of a file that entry writes.
        if request.mode == FileMode::Permissions {
            permissions_only.push(request);
            continue;
        }
        if request.permissions.is_some() && request.source.is_dir() {
            bail!(
                "[dotfiles].\"{}\": permissions requires a file source, not a directory: {}",
                request.target_raw,
                request.source.display_user()
            );
        }
        if request.manifest.is_some() && request.source.exists() && !request.source.is_dir() {
            bail!(
                "[dotfiles].\"{}\": manifest requires the source to be a directory: {}",
                request.target_raw,
                request.source.display_user()
            );
        }
        if request.dot_prefix && request.source.exists() && !request.source.is_dir() {
            return Err(dot_prefix_file_source(request));
        }
        if request.mode == FileMode::SymlinkEach
            && let Some(existing) = symlink_each_identities.insert(
                (request.source.as_path(), request.target.as_path()),
                request,
            )
        {
            return Err(composed_file_footprint_conflict(
                &request.target,
                existing,
                request,
            ));
        }
        // A missing source has an unknown eventual shape, but it still claims
        // its target. Whole-resource modes reserve a leaf; symlink-each has a
        // known directory-shaped target even before its children are known.
        // An absent entry has no source and claims its target as a leaf, so
        // declaring the same path present elsewhere (or a file beneath it)
        // conflicts.
        let source_unavailable = source_unavailable(request);
        let directory_walker = !source_unavailable
            && matches!(request.mode, FileMode::Copy | FileMode::SymlinkEach)
            && request.source.is_dir();
        let unresolved_directory = unresolved_directory(request);
        let request_leaves = if unresolved_directory {
            vec![]
        } else if directory_walker {
            walk_source_files(request)?
                .into_iter()
                .map(|(_, target)| target)
                .collect::<Vec<_>>()
        } else {
            vec![request.target.clone()]
        };
        let mut request_directories = indexmap::IndexSet::new();
        for leaf in &request_leaves {
            request_directories.extend(leaf.ancestors().skip(1).map(Path::to_path_buf));
        }
        if directory_walker || unresolved_directory {
            request_directories.insert(request.target.clone());
            request_directories.extend(request.target.ancestors().skip(1).map(Path::to_path_buf));
        }

        for leaf in &request_leaves {
            if let Some(existing) = leaves.get(leaf).or_else(|| directories.get(leaf)) {
                return Err(composed_file_footprint_conflict(leaf, existing, request));
            }
        }
        for directory in &request_directories {
            if let Some(existing) = leaves.get(directory) {
                return Err(composed_file_footprint_conflict(
                    directory, existing, request,
                ));
            }
        }
        for leaf in request_leaves {
            leaves.insert(leaf, request);
        }
        for directory in request_directories {
            directories.entry(directory).or_insert(request);
        }
    }
    for request in permissions_only {
        if let Some(existing) = leaves.get(&request.target) {
            return Err(composed_file_footprint_conflict(
                &request.target,
                existing,
                request,
            ));
        }
    }
    Ok(())
}

/// Describe a footprint collision while preserving the established
/// `symlink-each` diagnostic for two contributors in that mode.
fn composed_file_footprint_conflict(
    path: &Path,
    first: &FileRequest,
    second: &FileRequest,
) -> jdx_err::Report {
    let kind = if first.mode == FileMode::SymlinkEach && second.mode == FileMode::SymlinkEach {
        "symlink-each"
    } else {
        "dotfile"
    };
    jdx_err::err!(
        "conflicting {kind} declarations for {}\n\n  first:\n    {}\n\n  second:\n    {}",
        path.display(),
        footprint_conflict_origin(first),
        footprint_conflict_origin(second),
    )
}

/// Whether a declaration's source cannot be read yet: missing, or not a
/// directory for `symlink-each`.
fn source_unavailable(req: &FileRequest) -> bool {
    req.mode.has_source()
        && (!req.source.exists() || req.mode == FileMode::SymlinkEach && !req.source.is_dir())
}

/// Whether a declaration with an unavailable source still has a known
/// directory shape, rather than reserving its target as a single leaf.
fn unresolved_directory(req: &FileRequest) -> bool {
    source_unavailable(req)
        && (req.mode == FileMode::SymlinkEach
            || req.mode == FileMode::Copy && (group_tree(req) || has_unrendered_source(req)))
}

/// A missing source reserves its target as one leaf, which collides with
/// any declaration nested under it. Nothing in the config shows that, so
/// the diagnostic names the cause.
fn footprint_conflict_origin(req: &FileRequest) -> String {
    let origin = conflict_origin(req);
    if source_unavailable(req) && !unresolved_directory(req) {
        format!(
            "{origin}\n    note: the source does not exist, so the whole target is reserved and nothing can be declared under it"
        )
    } else {
        origin
    }
}

/// Where a conflicting declaration came from, with its group if it has one.
fn conflict_origin(req: &FileRequest) -> String {
    match &req.group {
        Some(group) => format!("{}\n    group: {group}", req.origin.conflict_description()),
        None => req.origin.conflict_description(),
    }
}

/// Returns whether sibling declarations produce the same whole-file resource.
fn file_requests_match(config: &Config, first: &FileRequest, second: &FileRequest) -> bool {
    first.target == second.target
        // two groups deploying one tree are two declarations, not a repeat
        && first.group == second.group
        && first.depends == second.depends
        && first.source == second.source
        && first.content == second.content
        && first.mode == second.mode
        && first.manifest == second.manifest
        && first.remove_empty == second.remove_empty
        && first.create_if_missing == second.create_if_missing
        && first.dot_prefix == second.dot_prefix
        && first.relative == second.relative
        && first.permissions == second.permissions
        // a track entry's list is a policy a later layer may change, like
        // autosave; a deployment entry's list is part of what it deploys
        && (first.mode == FileMode::Track
            || first
                .exclude
                .iter()
                .map(glob::Pattern::as_str)
                .eq(second.exclude.iter().map(glob::Pattern::as_str)))
        && (first.mode != FileMode::Template
            || first.base == second.base
                && config.bootstrap_tera_ctx(&first.origin.config)
                    == config.bootstrap_tera_ctx(&second.origin.config))
}

/// Incoming configuration must fail preflight rather than silently dropping
/// malformed declarations and applying the rest of the setup.
pub(crate) fn validate_incoming_files(config_files: &ConfigMap) -> Result<()> {
    for (path, config) in config_files {
        let Some(dotfiles) = config.dotfiles_config() else {
            continue;
        };
        for (target, value) in dotfiles.0 {
            if value.as_table().is_some_and(|t| {
                t.contains_key("encrypt")
                    && t.get("encrypt").and_then(toml::Value::as_bool).is_none()
            }) {
                bail!("dotfile {target}: encrypt must be a boolean");
            }
            if value.as_table().is_some_and(|t| {
                t.contains_key("allow_plaintext")
                    && t.get("allow_plaintext")
                        .and_then(toml::Value::as_bool)
                        .is_none()
            }) {
                bail!("dotfile {target}: allow_plaintext must be a boolean");
            }
            if value.as_table().is_some_and(|t| {
                t.get("encrypt").and_then(toml::Value::as_bool) == Some(true)
                    && (["content", "block", "line", "template"]
                        .iter()
                        .any(|key| t.contains_key(*key))
                        || is_edit_merge(t))
            }) {
                bail!(
                    "encrypted dotfile {target} requires an external source, not inline content or edits"
                );
            }
            let Some(entry) = file_entry_from_toml(&target, value.clone()) else {
                // Managed line/block edits are handled by the edit engine,
                // not by this whole-file declaration parser.
                if let Some(table) = value.as_table().filter(|table| {
                    ["block", "line", "template", "comment", "position"]
                        .iter()
                        .any(|key| table.contains_key(*key))
                        || is_edit_merge(table)
                }) {
                    if table.contains_key("merge") && !is_edit_merge(table) {
                        bail!("dotfile {target}: merge = \"union\" takes no block or line keys");
                    }
                    // a merge is checked against its own, narrower list below
                    if !is_edit_merge(table) {
                        for key in crate::edits::WHOLE_FILE_KEYS {
                            if table.contains_key(key) {
                                bail!(
                                    "dotfile {target}: {key} applies to whole-file entries, not block or line edits"
                                );
                            }
                        }
                    }
                    if is_edit_merge(table) {
                        crate::edits::validate_incoming_merge(&target, &value, path)?;
                    }
                    continue;
                }
                bail!("invalid dotfile declaration {target} in {}", path.display());
            };
            if let Some(table) = value.as_table() {
                for key in table.keys() {
                    if !matches!(
                        key.as_str(),
                        "source"
                            | "content"
                            | "mode"
                            | "exclude"
                            | "include"
                            | "manifest"
                            | "permissions"
                            | "autosave"
                            | "encrypt"
                            | "allow_plaintext"
                            | "variants"
                            | "merge"
                            | "enabled"
                            | "remove_empty"
                            | "create_if_missing"
                            | "dot_prefix"
                            | "relative"
                            | "main_checkout"
                            | "group"
                            | "depends"
                            | "requires_tools"
                    ) {
                        bail!(
                            "unknown dotfile key {key:?} for {target} in {}",
                            path.display()
                        );
                    }
                }
            }
            if let FileTomlEntry::Source(_) = &entry {
                validate_file_variants(&target, None, None, None, false, &[])?;
            }
            if let FileTomlEntry::Table(table) = entry {
                let FileTomlTable {
                    source,
                    content,
                    mode,
                    manifest,
                    exclude,
                    encrypt,
                    allow_plaintext,
                    include,
                    permissions,
                    variants,
                    remove_empty,
                    create_if_missing,
                    dot_prefix,
                    relative,
                    main_checkout,
                    group,
                    depends,
                    requires_tools,
                    merge,
                    ..
                } = *table;
                if let Some(reason) =
                    union_problem(merge.as_deref(), mode.as_deref(), encrypt == Some(true))
                {
                    bail!("dotfile {target}: {reason}");
                }
                if depends.is_some() && matches!(mode.as_deref(), Some("track" | TRACK_LOCAL)) {
                    bail!("dotfile {target}: mode = \"track\" takes no depends");
                }
                if requires_tools == Some(true)
                    && matches!(mode.as_deref(), Some("track" | TRACK_LOCAL))
                {
                    bail!("dotfile {target}: mode = \"track\" takes no requires_tools");
                }
                if group.is_some() {
                    bail!("dotfile {target}: {GROUP_KEY_IN_DOTFILES}");
                }
                if mode.as_deref() == Some(TRACK_LOCAL) && (encrypt.is_some() || variants.is_some())
                {
                    bail!("dotfile {target}: mode = \"track-local\" takes no encrypt or variants");
                }
                let permissions_only = permissions.is_some()
                    && source.is_none()
                    && content.is_none()
                    && mode.is_none();
                let implied_variant_source = validate_file_variants(
                    &target,
                    source.as_deref(),
                    content.as_deref(),
                    mode.as_deref(),
                    permissions_only,
                    variants.as_deref().unwrap_or_default(),
                )?;
                if content.is_some() && (mode.is_some() || exclude.is_some() || manifest.is_some())
                {
                    bail!(
                        "dotfile {target}: inline content does not support mode, exclude, or manifest"
                    );
                }
                let mode = match mode.as_deref() {
                    Some(TRACK_LOCAL) => FileMode::Track,
                    Some(value) => FileMode::parse(value).ok_or_else(|| {
                        jdx_err::err!("unknown dotfile mode {value:?} for {target}")
                    })?,
                    None => default_mode(),
                };
                if mode == FileMode::Track
                    && (source.is_some() || content.is_some() || manifest.is_some())
                {
                    bail!("tracked file {target} cannot declare source, content, or manifest");
                }
                if allow_plaintext.is_some() && mode != FileMode::Track {
                    bail!("dotfile {target}: allow_plaintext requires mode = \"track\"");
                }
                if mode == FileMode::Absent
                    && (source.is_some()
                        || manifest.is_some()
                        || exclude.is_some()
                        || permissions.is_some()
                        || encrypt == Some(true))
                {
                    bail!(
                        "dotfile {target} with mode = \"absent\" cannot declare source, content, manifest, exclude, permissions, or encrypt"
                    );
                }
                // composition checks whichever destination a variant selects,
                // so every one of them must be a single path; a template's
                // literal text is checked now and its rendering when selected
                if matches!(mode, FileMode::Absent | FileMode::Fnox)
                    && std::iter::once(target.as_str())
                        .chain(
                            variants
                                .iter()
                                .flatten()
                                .filter_map(|variant| variant.target.as_deref()),
                        )
                        .any(|path| is_glob_pattern(&resolve_target_arg(&template_literal(path))))
                {
                    bail!(
                        "dotfile {target}: an {} target cannot use wildcards",
                        mode.name()
                    );
                }
                if mode == FileMode::Fnox
                    && (source.is_some()
                        || content.is_some()
                        || manifest.is_some()
                        || exclude.is_some()
                        || encrypt == Some(true))
                {
                    bail!(
                        "dotfile {target} with mode = \"fnox\" cannot declare source, content, manifest, exclude, or encrypt; fnox stores the file"
                    );
                }
                if source.is_some() && content.is_some() {
                    bail!("dotfile {target} cannot declare both source and content");
                }
                if let Some(permissions) = &permissions {
                    parse_permissions(permissions)
                        .map_err(|err| jdx_err::err!("dotfile {target}: {err}"))?;
                    let declared = if permissions_only {
                        None
                    } else if content.is_some() {
                        Some(FileMode::Content)
                    } else {
                        Some(mode)
                    };
                    if let Some(reason) = permissions_conflict(
                        declared,
                        exclude.is_some(),
                        manifest.is_some(),
                        encrypt.is_some(),
                    ) {
                        bail!("dotfile {target}: {reason}");
                    }
                    if permissions_only && is_glob_pattern(&resolve_target_arg(&target)) {
                        bail!("dotfile {target}: a permissions-only target cannot use wildcards");
                    }
                }
                if remove_empty == Some(true)
                    && (content.is_some() || permissions_only || mode != FileMode::Template)
                {
                    bail!("dotfile {target}: remove_empty requires mode = \"template\"");
                }
                if create_if_missing == Some(true)
                    && (permissions_only
                        || content.is_none()
                            && !matches!(mode, FileMode::Copy | FileMode::Template))
                {
                    bail!(
                        "dotfile {target}: create_if_missing requires mode copy or template, or inline content"
                    );
                }
                if dot_prefix == Some(true)
                    && (content.is_some()
                        || permissions_only
                        || !matches!(mode, FileMode::Copy | FileMode::SymlinkEach))
                {
                    bail!("dotfile {target}: dot_prefix requires mode copy or symlink-each");
                }
                if relative == Some(true)
                    && (content.is_some()
                        || permissions_only
                        || !matches!(mode, FileMode::Symlink | FileMode::SymlinkEach))
                {
                    bail!(
                        "dotfile {target}: relative requires mode = \"symlink\" or \"symlink-each\""
                    );
                }
                if main_checkout == Some(true)
                    && (content.is_some()
                        || permissions_only
                        || !matches!(mode, FileMode::Symlink | FileMode::SymlinkEach))
                {
                    bail!(
                        "dotfile {target}: main_checkout requires mode = \"symlink\" or \"symlink-each\""
                    );
                }
                if !matches!(mode, FileMode::Track | FileMode::Absent | FileMode::Fnox)
                    && !permissions_only
                    && source.is_none()
                    && content.is_none()
                    && implied_variant_source.is_none()
                {
                    implied_source(&resolve_target_arg(&target))?;
                }
                if let Some(manifest) = manifest
                    && (FileManifest::parse(&manifest).is_none()
                        || !matches!(mode, FileMode::Copy | FileMode::SymlinkEach))
                {
                    bail!("invalid manifest {manifest:?} for dotfile {target}");
                }
                // **Preflight has to reject what composition would
                // drop, not just what it cannot parse.** An `include` on
                // a deployment entry is refused when the configuration is
                // composed, so accepting it here let a pull report
                // success while quietly leaving that entry out. Two
                // readers of one declaration must not disagree about
                // whether it is usable.
                if include.is_some() && mode != FileMode::Track {
                    bail!("dotfile {target}: include applies only to mode = \"track\"");
                }
                if include.is_some()
                    && std::fs::symlink_metadata(resolve_target_arg(&target))
                        .is_ok_and(|meta| !meta.is_dir())
                {
                    bail!(
                        "dotfile {target}: include selects paths inside a tracked directory; remove it from this file or track its parent directory"
                    );
                }
                // Both selection lists, not just one: an incoming
                // `include` this mise cannot compile must fail preflight
                // rather than be dropped, or the entry silently selects
                // the whole tree on the machine that receives it.
                for pattern in exclude
                    .into_iter()
                    .flatten()
                    .chain(include.into_iter().flatten())
                {
                    glob::Pattern::new(&pattern)?;
                }
            }
        }
    }
    Ok(())
}

/// An edit on a path an `absent` entry removes would recreate the file on
/// every apply, so the two contradict each other.
pub(crate) fn validate_absent_edit_targets(
    files: &[FileRequest],
    edits: &[crate::edits::EditRequest],
) -> Result<()> {
    for edit in edits {
        // absent targets are lexically normalized; compare the edit's path
        // the same way so a `..` spelling cannot slip past
        let path = lexical_normalize(&edit.path);
        if let Some(file) = files
            .iter()
            .find(|file| file.mode == FileMode::Absent && file.target == path)
        {
            bail!(
                "conflicting dotfile declarations for {}: mode = \"absent\" removes the file that the edit {} changes\n\n  absent:\n    {}\n\n  edit:\n    {}",
                edit.path.display_user(),
                edit.describe_op(),
                file.origin.conflict_description(),
                edit.origin.conflict_description(),
            );
        }
    }
    Ok(())
}

/// Aggregate `[dotfiles]` across a specific set of config files. This is
/// used by OCI builds, which intentionally scope config to project files by
/// default instead of blindly inheriting global dotfiles.
pub fn files_from_config_files(config_files: &ConfigMap) -> Vec<FileRequest> {
    files_from_config_files_with_tracking_roots(config_files, None)
}

/// Resolve deployment overrides while limiting history enrollment to trusted roots.
fn files_from_config_files_with_tracking_roots(
    config_files: &ConfigMap,
    tracking_roots: Option<&[PathBuf]>,
) -> Vec<FileRequest> {
    // keyed by the *expanded* target so "~/.gitconfig" in one config and
    // its absolute spelling in another are one entry, not two
    let mut merged: IndexMap<(PathBuf, bool), FileRequest> = IndexMap::new();
    // A logical declaration must be overridden before selecting its destination:
    // otherwise a local override that changes the target would deploy both paths.
    let mut destination_declarations = IndexMap::new();
    let mut resolved_declarations = HashMap::new();
    // local first, so the first layer to declare a target overrides the rest
    let mut declared_targets = HashSet::new();
    for (path, cf) in config_files {
        let base = path.parent().unwrap_or(Path::new("."));
        let origin = ResourceOrigin {
            config: path.clone(),
            config_root: cf.config_root(),
            environment: crate::host::environments_for_config_path(path),
            source: None,
        };
        if let Some(dotfiles) = cf.dotfiles_config() {
            let vars = path_vars(cf.as_ref(), path);
            for (key, value) in dotfiles.0 {
                warn_unknown_entry_keys("[dotfiles]", &key, &value);
                if is_track_value(&value) {
                    continue;
                }
                let mut requests = IndexMap::new();
                if let Some(entry) = parse_dotfiles_entry(&key, value, path) {
                    let overrides_target = matches!(&entry,
                        FileTomlEntry::Table(table)
                            if table.variants.as_ref().is_some_and(|vs| vs.iter().any(|v| v.target.is_some())));
                    let errors = template_error_count();
                    let destination = resolve_target_arg(&key);
                    let replaced = declared_targets.contains(&destination);
                    REPLACED_DECLARATION.set(replaced);
                    DISABLED_WITHOUT_MATCH.set(false);
                    merge_file_entry(key.clone(), entry, base, &origin, &vars, &mut requests);
                    REPLACED_DECLARATION.set(false);
                    let disables = DISABLED_WITHOUT_MATCH.replace(false);
                    let unknown = UNKNOWN_DESTINATION.replace(false);
                    if !replaced
                        && (unknown
                            || disables
                            || !requests.is_empty()
                            || template_error_count() > errors)
                    {
                        declared_targets.insert(destination);
                    }
                    // An invalid or inactive declaration cannot suppress an
                    // inherited request. Cache resolution so sources are walked once.
                    // A disable that applies here does, even with no matches.
                    if unknown || disables || !requests.is_empty() {
                        let (_, has_override) = destination_declarations
                            .entry(resolve_target_arg(&key))
                            .or_insert((path, false));
                        *has_override |= overrides_target || disables;
                    }
                }
                resolved_declarations.insert((path, key), requests);
            }
        }
    }
    // config_files is ordered local -> global; reverse for global -> local
    for (path, cf) in config_files.iter().rev() {
        let base = path.parent().unwrap_or(Path::new(".")).to_path_buf();
        let origin = ResourceOrigin {
            config: path.clone(),
            config_root: cf.config_root(),
            environment: crate::host::environments_for_config_path(path),
            source: None,
        };
        let Some(dotfiles) = cf.dotfiles_config() else {
            continue;
        };
        let vars = path_vars(cf.as_ref(), path);
        for (target_raw, value) in dotfiles.0 {
            if !is_track_value(&value)
                && destination_declarations
                    .get(&resolve_target_arg(&target_raw))
                    .is_some_and(|(winner, has_override)| *has_override && *winner != path)
            {
                continue;
            }
            if tracking_roots.is_some_and(|roots| !track_layer_allowed(&origin, roots))
                && is_track_value(&value)
            {
                record_ignored(
                    &target_raw,
                    &origin.config,
                    "tracking is enrolled from the global configuration only (ignored: project config)",
                    Ignored::ByPolicy,
                    false,
                );
                continue;
            }
            if let Some(requests) = resolved_declarations.remove(&(path, target_raw.clone())) {
                merged.extend(requests);
            } else if let Some(entry) = parse_dotfiles_entry(&target_raw, value, path) {
                merge_file_entry(target_raw, entry, &base, &origin, &vars, &mut merged);
            }
        }
    }
    merged.into_values().collect()
}

fn is_track_local_value(value: &toml::Value) -> bool {
    value
        .as_table()
        .is_some_and(|table| table.get("mode").and_then(toml::Value::as_str) == Some(TRACK_LOCAL))
}

/// Parse a `[dotfiles]` whole-file declaration. A group's entries are
/// declared under `[dotfile_groups.<name>.entries]`, which sets their group;
/// `[dotfiles]` itself takes no `group`.
fn parse_dotfiles_entry(target: &str, value: toml::Value, config: &Path) -> Option<FileTomlEntry> {
    let local = is_track_local_value(&value);
    if value.as_table().is_some_and(|t| t.contains_key("group")) {
        record_invalid(target, config, GROUP_KEY_IN_DOTFILES, local);
        return None;
    }
    parse_file_entry(target, value, config)
}

/// Warn about the keys of a dotfile entry table that neither the whole-file
/// nor the edit parser reads. Each takes the keys it knows and drops the
/// rest, so a guessed key such as `env` would otherwise look like it works.
/// `section` names the table the entry is in, such as `[dotfiles]`.
pub(crate) fn warn_unknown_entry_keys(section: &str, target: &str, value: &toml::Value) {
    use mise_config::de::struct_fields;
    let Some(table) = value.as_table() else {
        return;
    };
    let known = || {
        struct_fields::<FileTomlTable>()
            .iter()
            .chain(struct_fields::<crate::edits::EditTomlTable>())
    };
    for key in table.keys() {
        if !known().any(|known| known == key) {
            warn_once!("{section}.\"{target}\": unknown key {key:?}, ignoring it");
        }
    }
}

const GROUP_KEY_IN_DOTFILES: &str =
    "[dotfiles] entries take no group; declare the entry under [dotfile_groups.<name>.entries]";

/// Parse a whole-file declaration and reject unsupported encryption combinations.
fn parse_file_entry(target: &str, value: toml::Value, config: &Path) -> Option<FileTomlEntry> {
    let local = is_track_local_value(&value);
    if value.as_table().is_some_and(|t| {
        t.get("encrypt").and_then(toml::Value::as_bool) == Some(true)
            && (["content", "block", "line", "template"]
                .iter()
                .any(|key| t.contains_key(*key))
                || is_edit_merge(t))
    }) {
        record_invalid(
            target,
            config,
            "encrypted dotfiles require an external source, not inline content or edits",
            local,
        );
        return None;
    }
    // Deserializing a whole-file entry drops the edit keys, so an edit that
    // also says `mode = "absent"` would silently become a removal of the
    // file it meant to edit.
    if value.as_table().is_some_and(|t| {
        t.get("mode").and_then(toml::Value::as_str) == Some("absent")
            && (["block", "line", "template", "comment", "position"]
                .iter()
                .any(|key| t.contains_key(*key))
                || is_edit_merge(t))
    }) {
        record_invalid(
            target,
            config,
            "mode = \"absent\" removes the whole file and cannot be combined with block or line edits",
            local,
        );
        return None;
    }
    // `format` only names the format of a merge; a whole-file entry would drop it
    // and replace the file the user meant to merge into
    if value
        .as_table()
        .is_some_and(|t| t.contains_key("format") && !is_edit_merge(t))
    {
        record_invalid(target, config, "format is only valid with merge", local);
        return None;
    }
    if value
        .as_table()
        .is_some_and(|t| t.contains_key("prune") && !is_edit_merge(t))
    {
        record_invalid(
            target,
            config,
            "prune is only valid with merge = true",
            local,
        );
        return None;
    }
    let encryption_declared = value
        .as_table()
        .is_some_and(|table| table.contains_key("encrypt"));
    let entry = file_entry_from_toml(target, value);
    if entry.is_none() && local {
        record_invalid(
            target,
            config,
            "invalid local-only whole-file declaration",
            true,
        );
    } else if entry.is_none() && encryption_declared {
        record_invalid(
            target,
            config,
            "invalid encryption declaration; encrypt must be a boolean on a whole-file entry",
            local,
        );
    }
    entry
}

/// Whether a table's `merge` key asks the edit engine to set keys in a
/// structured file. `merge = "union"` is the one value that does not: it is how
/// sync merges a tracked file.
pub(crate) fn is_edit_merge(table: &toml::Table) -> bool {
    table
        .get("merge")
        .is_some_and(|merge| merge.as_str() != Some(UNION))
}

/// The `merge` value of a tracked entry whose conflicting lines are all kept.
pub(crate) const UNION: &str = "union";

/// Why a whole-file entry cannot take the `merge` it declares, if it cannot.
fn union_problem(merge: Option<&str>, mode: Option<&str>, encrypt: bool) -> Option<&'static str> {
    merge?;
    if mode != Some("track") {
        // `track-local` is never merged with another machine
        Some("merge = \"union\" requires mode = \"track\"")
    } else if encrypt {
        // git merges the committed ciphertext, which union would corrupt
        Some("merge = \"union\" cannot be combined with encrypt")
    } else {
        None
    }
}

fn file_entry_from_toml(target_raw: &str, value: toml::Value) -> Option<FileTomlEntry> {
    match &value {
        toml::Value::String(_) => {}
        // a merge is an edit of a structured file, whatever else the table says;
        // the edit parser accepts it or says why not
        toml::Value::Table(table) if is_edit_merge(table) => return None,
        // a block or line edit is never a whole-file entry; the edit parser
        // refuses the whole-file keys it carries instead of this one claiming it
        toml::Value::Table(table)
            if crate::edits::EDIT_KEYS
                .iter()
                .any(|key| table.contains_key(*key)) =>
        {
            return None;
        }
        toml::Value::Table(table)
            if table.is_empty()
                || table.contains_key("mode")
                || table.contains_key("exclude")
                || table.contains_key("include")
                || table.contains_key("manifest")
                || table.contains_key("autosave")
                || table.contains_key("encrypt")
                || table.contains_key("allow_plaintext")
                || table.contains_key("variants")
                || table.contains_key("merge")
                || table.contains_key("enabled")
                || table.contains_key("remove_empty")
                || table.contains_key("create_if_missing")
                || ((table.contains_key("source")
                    || table.contains_key("content")
                    || table.contains_key("permissions")
                    || table.contains_key("relative")
                    || table.contains_key("main_checkout")
                    || table.contains_key("dot_prefix")
                    || table.contains_key("group")
                    || table.contains_key("depends")
                    || table.contains_key("requires_tools"))
                    && !table.contains_key("block")
                    && !table.contains_key("line")
                    && !table.contains_key("template")
                    && !table.contains_key("comment")) => {}
        toml::Value::Table(_) => return None,
        _ => {
            warn!("[dotfiles].\"{target_raw}\": expected string or table entry, ignoring entry");
            return None;
        }
    }
    match value.try_into() {
        Ok(entry) => Some(entry),
        Err(err) => {
            warn!("[dotfiles].\"{target_raw}\": invalid file entry: {err}");
            None
        }
    }
}

/// Resolve one entry generated from a `[dotfile_groups]` tree with the
/// same validation as a declared `[dotfiles]` entry.
pub(crate) fn merge_group_entry(
    target_raw: String,
    entry: FileTomlEntry,
    base: &Path,
    origin: &ResourceOrigin,
    merged: &mut IndexMap<(PathBuf, bool), FileRequest>,
) {
    // a group's tree declares no templates of its own here: its target is
    // rendered already, and its source is the root's path
    merge_file_entry(target_raw, entry, base, origin, &None, merged);
}

/// Resolve one `[dotfile_groups.<name>.entries]` declaration, completed
/// from its group, with the same parsing and validation as a `[dotfiles]`
/// entry.
pub(crate) fn merge_group_toml_entry(
    target_raw: String,
    value: toml::Value,
    group_target: &Path,
    base: &Path,
    origin: &ResourceOrigin,
    vars: &PathVars,
    merged: &mut IndexMap<(PathBuf, bool), FileRequest>,
) -> Result<()> {
    let Some(entry) = parse_file_entry(&target_raw, value, &origin.config) else {
        bail!("entries.{target_raw:?}: not a valid whole-file entry");
    };
    // a variant may deploy elsewhere, but never over the tree as a whole. The
    // target is compared as it deploys, so a template is rendered first; one
    // that does not render is reported when its variant is selected.
    if let FileTomlEntry::Table(table) = &entry {
        for variant_target in table
            .variants
            .iter()
            .flatten()
            .filter_map(|variant| variant.target.as_deref())
        {
            if let Ok(rendered) = render_variant_target(variant_target, origin, vars)
                && group_target.starts_with(resolve_target_arg(&rendered))
            {
                bail!(
                    "entries.{target_raw:?}: variant target {variant_target:?} must not be the group's target or a directory that contains it"
                );
            }
        }
    }
    merge_file_entry(target_raw, entry, base, origin, vars, merged);
    Ok(())
}

/// `main_checkout = true`: a source inside a linked Git worktree is linked at
/// the same path in the repository's main checkout, so the link still works
/// after the worktree is removed. None leaves any other source as it is.
fn main_checkout_source(target_raw: &str, source: &Path) -> Option<PathBuf> {
    // a path that does not resolve stays as written, to be reported missing
    let resolved = resolve_parent_dirs(source)?;
    if !mise_util::git::in_linked_worktree(&resolved) {
        return None;
    }
    let checkout = mise_util::git::checkout_of(&resolved);
    let (Some(main), Some(worktree)) = (checkout.repository, checkout.worktree) else {
        warn!(
            "[dotfiles].\"{target_raw}\": main_checkout: {} is in a worktree of a bare repository, which has no main checkout; linking it as written",
            resolved.display_user()
        );
        return None;
    };
    Some(main.join(resolved.strip_prefix(&worktree).ok()?))
}

/// `source` with every `..` resolved the way the filesystem resolves it, so
/// `../files/value` from a nested config maps by where it lands in the
/// worktree, not by the directory it climbs out of. The components after the
/// last `..` stay as written. None when the part up to the last `..` does
/// not exist: guessing where it leads could name a file the source does not.
fn resolve_parent_dirs(source: &Path) -> Option<PathBuf> {
    let components = source.components().collect_vec();
    let Some(last) = components
        .iter()
        .rposition(|c| matches!(c, std::path::Component::ParentDir))
    else {
        return Some(source.to_path_buf());
    };
    let prefix: PathBuf = components[..=last].iter().collect();
    let rest: PathBuf = components[last + 1..].iter().collect();
    Some(prefix.canonicalize().ok()?.join(rest))
}

/// Resolve one declaration, merging explicit tracking policies into earlier layers.
fn merge_file_entry(
    target_raw: String,
    entry: FileTomlEntry,
    base: &Path,
    origin: &ResourceOrigin,
    vars: &PathVars,
    merged: &mut IndexMap<(PathBuf, bool), FileRequest>,
) {
    let (
        source,
        content,
        mode,
        exclude,
        include,
        manifest,
        permissions,
        autosave,
        encrypt,
        allow_plaintext,
        variants,
        enabled,
        remove_empty,
        create_if_missing,
        dot_prefix,
        relative,
        main_checkout,
        group,
        depends,
        requires_tools,
        merge,
    ) = match entry {
        FileTomlEntry::Source(source) => (
            Some(source),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        ),
        FileTomlEntry::Table(table) => {
            let FileTomlTable {
                source,
                content,
                mode,
                exclude,
                include,
                manifest,
                permissions,
                autosave,
                encrypt,
                allow_plaintext,
                variants,
                enabled,
                remove_empty,
                create_if_missing,
                dot_prefix,
                relative,
                main_checkout,
                group,
                depends,
                requires_tools,
                merge,
            } = *table;
            (
                source,
                content,
                mode,
                exclude,
                include,
                manifest,
                permissions,
                autosave,
                encrypt,
                allow_plaintext,
                variants,
                enabled,
                remove_empty,
                create_if_missing,
                dot_prefix,
                relative,
                main_checkout,
                group,
                depends,
                requires_tools,
                merge,
            )
        }
    };
    // `mode = "track-local"` is `track` saved in this machine's own history.
    // It is a mode rather than a flag so that a mise that predates it skips
    // the entry as an unknown mode instead of tracking the file as shared.
    let local = mode.as_deref() == Some(TRACK_LOCAL);
    let mode = if local {
        Some("track".to_string())
    } else {
        mode
    };
    if local && (encrypt.is_some() || variants.is_some()) {
        record_ignored(
            &target_raw,
            &origin.config,
            "mode = \"track-local\" never leaves this machine and takes no encrypt or variants",
            Ignored::Unreadable,
            true,
        );
        return;
    }
    // `{ permissions = "0600" }` alone manages only an existing target's
    // permissions; it never implies a source under dotfiles.root
    let permissions_only =
        permissions.is_some() && source.is_none() && content.is_none() && mode.is_none();
    let permissions = match permissions.as_deref().map(parse_permissions).transpose() {
        Ok(permissions) => permissions,
        Err(err) => {
            record_invalid(&target_raw, &origin.config, err.to_string(), local);
            return;
        }
    };
    let remove_empty = remove_empty.unwrap_or(false);
    let create_if_missing = create_if_missing.unwrap_or(false);
    let depends = depends.unwrap_or_default();
    let dot_prefix = dot_prefix.unwrap_or(false);
    if let Some(group) = &group
        && let Err(err) = crate::dotfile_groups::validate_group_name(group)
    {
        record_invalid(&target_raw, &origin.config, err.to_string(), local);
        return;
    }
    if encrypt == Some(true) && content.is_some() {
        record_invalid(
            &target_raw,
            &origin.config,
            "encrypted dotfiles require an external source; inline content is shared in configuration",
            local,
        );
        return;
    }
    // `local` has already turned `track-local` into `track`
    let declared_mode = if local {
        Some(TRACK_LOCAL)
    } else {
        mode.as_deref()
    };
    if let Some(reason) = union_problem(merge.as_deref(), declared_mode, encrypt == Some(true)) {
        record_invalid(&target_raw, &origin.config, reason, local);
        return;
    }
    let explicit = ExplicitFields {
        autosave: autosave.is_some(),
        encrypt: encrypt.is_some(),
        allow_plaintext: allow_plaintext.is_some(),
        variants: variants.is_some(),
        union: merge.is_some(),
        enabled: enabled.is_some(),
        exclude: exclude.is_some(),
        include: include.is_some(),
        requires_tools: requires_tools.is_some(),
    };
    let requires_tools = requires_tools.unwrap_or(false);
    let enabled = enabled.unwrap_or(true);
    let variants = variants.unwrap_or_default();
    let implied_variant_source = match validate_file_variants(
        &target_raw,
        source.as_deref(),
        content.as_deref(),
        mode.as_deref(),
        permissions_only,
        &variants,
    ) {
        Ok(Some(relative)) => Some(dotfiles_root().join(relative)),
        Ok(None) => None,
        Err(err) => {
            record_invalid(&target_raw, &origin.config, err.to_string(), local);
            return;
        }
    };
    let selectors: Vec<_> = variants.iter().map(|v| v.selector.clone()).collect();
    let policy_for = |mode: FileMode| {
        let defaults = FilePolicy::for_mode(mode);
        FilePolicy {
            autosave: autosave.unwrap_or(defaults.autosave),
            encrypt: encrypt.unwrap_or(false),
            allow_plaintext: allow_plaintext.unwrap_or(false),
            local,
            union: merge.as_deref() == Some(UNION),
            explicit,
        }
    };
    if allow_plaintext.is_some() && mode.as_deref() != Some("track") {
        record_invalid(
            &target_raw,
            &origin.config,
            "allow_plaintext applies only to mode = \"track\"",
            local,
        );
        return;
    }
    if mode.as_deref() != Some("track") && include.is_some() {
        record_invalid(
            &target_raw,
            &origin.config,
            "include selects what a tracked directory saves and applies only to mode = \"track\"",
            local,
        );
        return;
    }
    if mode.as_deref() == Some("track") {
        if source.is_some()
            || content.is_some()
            || manifest.is_some()
            || remove_empty
            || create_if_missing
            || relative == Some(true)
            || main_checkout == Some(true)
            || dot_prefix
            || group.is_some()
            || !depends.is_empty()
            || requires_tools
        {
            record_invalid(
                &target_raw,
                &origin.config,
                "mode = \"track\" leaves the file where it is and takes no source, content, manifest, remove_empty, create_if_missing, relative, main_checkout, dot_prefix, group, depends, or requires_tools",
                local,
            );
            return;
        }
        if permissions.is_some()
            && let Some(reason) = permissions_conflict(Some(FileMode::Track), false, false, false)
        {
            record_invalid(&target_raw, &origin.config, reason, local);
            return;
        }
        let target = resolve_target_arg(&target_raw);
        if target.is_relative() {
            record_invalid(
                &target_raw,
                &origin.config,
                "target must be absolute or start with ~/",
                local,
            );
            return;
        }
        // **An `include` list selects paths inside a tracked directory,
        // so a list on an entry that is a file can never select
        // anything.** `"~/.aws/credentials" = { include = ["credentials"]
        // }` is the natural mistake next to the documented directory
        // example, and it would otherwise be a declaration that captures
        // nothing at all. Said at the point it is written, with the fix,
        // rather than left to be worked out from an omission line. A
        // target that does not exist yet is not judged: it is captured
        // once it appears, and what it will be is not knowable here.
        if include.is_some() && std::fs::symlink_metadata(&target).is_ok_and(|meta| !meta.is_dir())
        {
            record_invalid(
                &target_raw,
                &origin.config,
                "include selects paths inside a tracked directory and does nothing on a file: remove it, or track the parent directory and name this file in its include list",
                local,
            );
            return;
        }
        let compiled = (
            compile_patterns("exclude", exclude),
            compile_patterns("include", include),
        );
        let (exclude, include) = match compiled {
            (Ok(exclude), Ok(include)) => (exclude.unwrap_or_default(), include),
            // both lists are reported when both are wrong: naming one and
            // dropping the other sends the user back for a second round
            // over a mistake mise had already seen
            (exclude, include) => {
                let reasons = [exclude.err(), include.err()]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join("; ");
                record_invalid(&target_raw, &origin.config, &reasons, local);
                return;
            }
        };
        let request = FileRequest {
            target_raw,
            target: target.clone(),
            source: PathBuf::new(),
            content: None,
            mode: FileMode::Track,
            exclude,
            include,
            manifest: None,
            permissions: None,
            base: base.to_path_buf(),
            origin: origin.clone(),
            policy: policy_for(FileMode::Track),
            variants: selectors,
            enabled,
            remove_empty: false,
            create_if_missing: false,
            dot_prefix: false,
            relative: false,
            group: None,
            depends: vec![],
            requires_tools: false,
            only: vec![],
        };
        // a later file of the same directory (`config.local.toml` after
        // `config.toml`) repeating a track declaration overrides only what
        // it says
        match merged.get_mut(&(target.clone(), true)) {
            Some(existing) if existing.mode == FileMode::Track => existing.override_from(request),
            _ => {
                merged.insert((target, true), request);
            }
        }
        return;
    }
    use crate::history::select::{self, Selection};
    let target_raw = match select::select(&selectors, &select::active_environments()) {
        Selection::Single => target_raw,
        Selection::Variant(selected) => {
            let target = variants
                .iter()
                .find(|v| v.selector == selected)
                .and_then(|v| v.target.as_deref());
            // where this deploys depends on vars that are not in effect yet
            if target.is_some_and(unknown_until_in_effect) {
                UNKNOWN_DESTINATION.set(true);
                return;
            }
            match target
                .map(|target| {
                    render_variant_target(target, origin, vars).map_err(|err| (target, err))
                })
                .transpose()
            {
                Ok(Some(rendered)) => rendered,
                Ok(None) => target_raw,
                // a disabled entry still has to override an inherited one
                Err(_) if !enabled => target_raw,
                Err((_, err)) if REPLACED_DECLARATION.get() => {
                    warn!("[dotfiles].\"{target_raw}\": {err}, ignoring entry");
                    return;
                }
                Err((template, err)) => {
                    // a target that reads vars fails like a source does
                    if mise_util::tera::template_may_read_vars(template) {
                        record_entry_template_error(
                            group.as_deref(),
                            &target_raw,
                            &origin.config,
                            &err,
                        );
                    }
                    record_invalid(&target_raw, &origin.config, err.to_string(), local);
                    return;
                }
            }
        }
        Selection::NoMatch => return,
        Selection::Ambiguous(_) => {
            record_invalid(
                &target_raw,
                &origin.config,
                "ambiguous dotfile variants",
                local,
            );
            return;
        }
    };
    if source.is_some() && content.is_some() {
        warn!(
            "[dotfiles].\"{target_raw}\": source and content are mutually exclusive, ignoring entry"
        );
        return;
    }
    if content.is_some() && (mode.is_some() || exclude.is_some() || manifest.is_some()) {
        warn!(
            "[dotfiles].\"{target_raw}\": inline content does not support mode, exclude, or manifest, ignoring entry"
        );
        return;
    }
    if mode.as_deref() == Some("fnox")
        && (source.is_some() || exclude.is_some() || manifest.is_some() || encrypt == Some(true))
    {
        warn!(
            "[dotfiles].\"{target_raw}\": mode = \"fnox\" takes no source, exclude, manifest, or encrypt; fnox stores the file, ignoring entry"
        );
        return;
    }
    if mode.as_deref() == Some("absent") {
        if source.is_some()
            || exclude.is_some()
            || manifest.is_some()
            || permissions.is_some()
            || encrypt == Some(true)
        {
            warn!(
                "[dotfiles].\"{target_raw}\": mode = \"absent\" removes the target and takes no source, content, exclude, manifest, permissions, or encrypt, ignoring entry"
            );
            return;
        }
        if remove_empty
            || create_if_missing
            || relative == Some(true)
            || main_checkout == Some(true)
        {
            warn!(
                "[dotfiles].\"{target_raw}\": mode = \"absent\" takes no remove_empty, create_if_missing, relative, or main_checkout, ignoring entry"
            );
            return;
        }
        if dot_prefix {
            warn!(
                "[dotfiles].\"{target_raw}\": dot_prefix requires mode copy or symlink-each, ignoring entry"
            );
            return;
        }
        let target = resolve_target_arg(&target_raw);
        if target.is_relative() {
            warn!(
                "[dotfiles].\"{target_raw}\": target must be absolute or start with ~/, ignoring entry"
            );
            return;
        }
        // a pattern would be checked as a literal path and remove nothing
        if is_glob_pattern(&target) {
            warn!(
                "[dotfiles].\"{target_raw}\": an absent target cannot use wildcards, ignoring entry"
            );
            return;
        }
        merged.insert(
            (target.clone(), false),
            FileRequest {
                target_raw,
                target,
                source: PathBuf::new(),
                content: None,
                mode: FileMode::Absent,
                exclude: vec![],
                include: None,
                manifest: None,
                permissions: None,
                base: base.to_path_buf(),
                origin: origin.clone(),
                policy: policy_for(FileMode::Absent),
                variants: vec![],
                enabled,
                remove_empty: false,
                create_if_missing: false,
                dot_prefix: false,
                relative: false,
                group: group.clone(),
                depends: depends.clone(),
                requires_tools,
                only: vec![],
            },
        );
        return;
    }
    // compile once here so a typo is reported against the entry that wrote
    // it, not on every walk of the source.
    //
    // **A deployment entry keeps working with the rest of its list**, as
    // it always has: what an unreadable pattern costs here is a file
    // copied or linked that the user meant to leave behind, which they
    // can see. A tracked entry is refused instead (see the `track`
    // branch above), because what it costs there is a file captured into
    // history and pushed to a remote, which they cannot take back.
    let exclude = exclude
        .unwrap_or_default()
        .into_iter()
        .filter_map(|pattern| match glob::Pattern::new(&pattern) {
            Ok(pattern) => Some(pattern),
            Err(err) => {
                warn!("[dotfiles].\"{target_raw}\": invalid exclude pattern '{pattern}': {err}");
                None
            }
        })
        .collect::<Vec<_>>();
    let mode = match mode.as_deref() {
        None => default_mode(),
        Some(m) => match FileMode::parse(m) {
            Some(m) => m,
            None => {
                warn!("[dotfiles].\"{target_raw}\": unknown mode '{m}', ignoring entry");
                return;
            }
        },
    };
    let manifest = match manifest.as_deref() {
        None => None,
        Some(value) => match FileManifest::parse(value) {
            Some(manifest) => Some(manifest),
            None => {
                warn!("[dotfiles].\"{target_raw}\": unknown manifest '{value}', ignoring entry");
                return;
            }
        },
    };
    if manifest.is_some() && !matches!(mode, FileMode::Copy | FileMode::SymlinkEach) {
        warn!(
            "[dotfiles].\"{target_raw}\": manifest requires mode copy or symlink-each, ignoring entry"
        );
        return;
    }
    if permissions.is_some() {
        let declared = if permissions_only {
            None
        } else if content.is_some() {
            Some(FileMode::Content)
        } else {
            Some(mode)
        };
        if let Some(reason) = permissions_conflict(
            declared,
            !exclude.is_empty(),
            manifest.is_some(),
            encrypt.is_some(),
        ) {
            warn!("[dotfiles].\"{target_raw}\": {reason}, ignoring entry");
            return;
        }
    }
    #[cfg(not(unix))]
    let permissions = {
        if permissions.is_some() {
            warn_permissions_ignored();
            if permissions_only {
                return;
            }
        }
        None::<u32>
    };
    if remove_empty && (content.is_some() || permissions_only || mode != FileMode::Template) {
        warn!(
            "[dotfiles].\"{target_raw}\": remove_empty requires mode = \"template\", ignoring entry"
        );
        return;
    }
    if create_if_missing
        && (permissions_only
            || content.is_none() && !matches!(mode, FileMode::Copy | FileMode::Template))
    {
        warn!(
            "[dotfiles].\"{target_raw}\": create_if_missing requires mode copy or template, or inline content, ignoring entry"
        );
        return;
    }
    if dot_prefix
        && (content.is_some()
            || permissions_only
            || !matches!(mode, FileMode::Copy | FileMode::SymlinkEach))
    {
        warn!(
            "[dotfiles].\"{target_raw}\": dot_prefix requires mode copy or symlink-each, ignoring entry"
        );
        return;
    }
    if relative == Some(true)
        && (content.is_some()
            || permissions_only
            || !matches!(mode, FileMode::Symlink | FileMode::SymlinkEach))
    {
        warn!(
            "[dotfiles].\"{target_raw}\": relative requires mode = \"symlink\" or \"symlink-each\", ignoring entry"
        );
        return;
    }
    if main_checkout == Some(true)
        && (content.is_some()
            || permissions_only
            || !matches!(mode, FileMode::Symlink | FileMode::SymlinkEach))
    {
        warn!(
            "[dotfiles].\"{target_raw}\": main_checkout requires mode = \"symlink\" or \"symlink-each\", ignoring entry"
        );
        return;
    }
    let target = resolve_target_arg(&target_raw);
    if target.is_relative() {
        warn!(
            "[dotfiles].\"{target_raw}\": target must be absolute or start with ~/, ignoring entry"
        );
        return;
    }
    if permissions_only {
        if is_glob_pattern(&target) {
            warn!(
                "[dotfiles].\"{target_raw}\": a permissions-only target cannot use wildcards, ignoring entry"
            );
            return;
        }
        merged.insert(
            (target.clone(), false),
            FileRequest {
                target_raw,
                target,
                source: PathBuf::new(),
                content: None,
                mode: FileMode::Permissions,
                exclude: vec![],
                include: None,
                manifest: None,
                permissions,
                base: base.to_path_buf(),
                origin: origin.clone(),
                policy: policy_for(FileMode::Permissions),
                variants: vec![],
                enabled,
                remove_empty: false,
                create_if_missing: false,
                dot_prefix: false,
                relative: false,
                group: group.clone(),
                depends: depends.clone(),
                requires_tools,
                only: vec![],
            },
        );
        return;
    }
    if mode == FileMode::Fnox {
        // fnox keys the file by its exact path
        if is_glob_pattern(&target) {
            warn!(
                "[dotfiles].\"{target_raw}\": a fnox target cannot use wildcards, ignoring entry"
            );
            return;
        }
        merged.insert(
            (target.clone(), false),
            FileRequest {
                target_raw,
                target,
                source: PathBuf::new(),
                content: None,
                mode: FileMode::Fnox,
                exclude: vec![],
                include: None,
                manifest: None,
                permissions,
                base: base.to_path_buf(),
                origin: origin.clone(),
                policy: policy_for(FileMode::Fnox),
                variants: vec![],
                enabled,
                remove_empty: false,
                create_if_missing: false,
                dot_prefix: false,
                relative: false,
                group: group.clone(),
                depends: depends.clone(),
                requires_tools,
                only: vec![],
            },
        );
        return;
    }
    if let Some(content) = content {
        merged.insert(
            (target.clone(), false),
            FileRequest {
                target_raw,
                target,
                source: PathBuf::new(),
                content: Some(content),
                mode: FileMode::Content,
                exclude: vec![],
                include: None,
                manifest: None,
                permissions,
                base: base.to_path_buf(),
                origin: origin.clone(),
                policy: policy_for(FileMode::Content),
                variants: vec![],
                enabled,
                remove_empty: false,
                create_if_missing,
                dot_prefix: false,
                relative: false,
                group: group.clone(),
                depends: depends.clone(),
                requires_tools,
                only: vec![],
            },
        );
        return;
    }
    let source = match source {
        Some(source) => {
            // a group renders the sources it declares itself; those it derives
            // from its tree are file names, not templates
            let source = if group.is_some() {
                source
            } else {
                match render_source(&source, origin, vars) {
                    Ok(source) => source,
                    // a disabled entry still has to override an inherited one
                    Err(_) if !enabled => source,
                    Err(err) if REPLACED_DECLARATION.get() => {
                        warn!("[dotfiles].\"{target_raw}\": {err}, ignoring entry");
                        return;
                    }
                    Err(err) => {
                        record_entry_template_error(None, &target_raw, &origin.config, &err);
                        record_invalid(&target_raw, &origin.config, err.to_string(), local);
                        return;
                    }
                }
            };
            let source = file::replace_path(&source);
            if source.is_relative() {
                base.join(source)
            } else {
                source
            }
        }
        None => match implied_variant_source
            .map(Ok)
            .unwrap_or_else(|| implied_source(&target))
        {
            Ok(source) => source,
            Err(err) => {
                warn!("[dotfiles].\"{target_raw}\": {err}, ignoring entry");
                return;
            }
        },
    };
    let mut origin = origin.clone();
    origin.source = Some(source.clone());
    for req in expand_request(FileRequest {
        target_raw,
        target,
        source,
        content: None,
        mode,
        exclude: with_global_exclude(mode, exclude),
        // `include` applies only to `mode = "track"`, which returned above
        include: None,
        manifest,
        permissions,
        base: base.to_path_buf(),
        origin,
        policy: policy_for(mode),
        variants: vec![],
        enabled,
        remove_empty,
        create_if_missing,
        dot_prefix,
        relative: relative_symlinks(mode, relative),
        group,
        depends,
        requires_tools,
        only: vec![],
    }) {
        // after expansion, so each match maps on its own
        let mapped = if main_checkout == Some(true) {
            main_checkout_source(&req.target_raw, &req.source)
        } else {
            None
        };
        let req = match mapped {
            Some(source) => FileRequest {
                origin: ResourceOrigin {
                    source: Some(source.clone()),
                    ..req.origin
                },
                source,
                ..req
            },
            None => req,
        };
        merged.insert((req.target.clone(), false), req);
    }
}

/// Whether an entry in `mode` links by relative path: its own `relative` key
/// when set, else `dotfiles.relative_symlinks`. Only symlink modes link, and
/// never on Windows, where a directory link is a junction and has no
/// relative form.
pub fn relative_symlinks(mode: FileMode, declared: Option<bool>) -> bool {
    cfg!(unix)
        && matches!(mode, FileMode::Symlink | FileMode::SymlinkEach)
        && declared.unwrap_or_else(|| Settings::get().dotfiles.relative_symlinks)
}

/// Resolve the default deployment mode, warning and using symlinks for unsupported values.
pub fn default_mode() -> FileMode {
    let settings = Settings::get();
    let mode = settings.dotfiles.default_mode.as_str();
    match FileMode::parse(mode) {
        Some(
            mode
            @ (FileMode::Symlink | FileMode::SymlinkEach | FileMode::Copy | FileMode::Template),
        ) => mode,
        _ => {
            warn!("dotfiles.default_mode: unsupported mode '{mode}', using symlink");
            FileMode::Symlink
        }
    }
}

pub(crate) fn dotfiles_root() -> PathBuf {
    file::replace_path(&Settings::get().dotfiles.root)
}

pub fn implied_source(target: &Path) -> Result<PathBuf> {
    let home: &Path = &dirs::TILDE_HOME;
    let rel = mise_util::path::strip_prefix_fs(target, home).ok_or_else(|| {
        jdx_err::err!(
            "source is required for targets outside the home directory {}: {}",
            home.display(),
            target.display_user()
        )
    })?;
    if rel.as_os_str().is_empty() {
        bail!("source is required for the home directory itself");
    }
    Ok(dotfiles_root().join(rel))
}

pub fn source_is_implied(req: &FileRequest) -> bool {
    if !req.mode.has_source() {
        return false;
    }
    match implied_source(&req.target) {
        Ok(source) => source == req.source,
        Err(_) => false,
    }
}

pub fn resolve_target_arg(target: &str) -> PathBuf {
    lexical_normalize(&file::replace_path(target))
}

/// Spell a target path given on the command line the way a declaration
/// would: a relative path starts from the current directory, as in a shell,
/// and one under the home directory is written `~/…`. Absolute and
/// `~/`-rooted arguments are returned unchanged.
///
/// Only for arguments that name one path. A glob or exclude rule such as
/// `sessions/**` is relative on purpose and must not go through this.
///
/// `..` follows the real parent of a symlinked directory, as a shell does,
/// so `link/../file` names the file beside the link's destination; a final
/// symlink is kept, not resolved.
pub fn target_arg_from_cwd(target: &str) -> Result<String> {
    if target.is_empty() || resolve_target_arg(target).is_absolute() {
        return Ok(target.to_string());
    }
    let absolute = resolve_source_arg(Path::new(target))?;
    // the current directory is the resolved one, so a symlinked home is
    // matched by its destination too
    let home: &Path = &dirs::TILDE_HOME;
    let resolved_home = dunce::canonicalize(home).ok();
    let under_home = mise_util::path::strip_prefix_fs(&absolute, home).or_else(|| {
        resolved_home
            .as_deref()
            .and_then(|resolved| mise_util::path::strip_prefix_fs(&absolute, resolved))
    });
    Ok(match under_home {
        Some(rest) if !rest.as_os_str().is_empty() => {
            let rest = rest
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .join("/");
            format!("~/{rest}")
        }
        _ => absolute.to_string_lossy().into_owned(),
    })
}

/// Resolve a source path given on the command line: `~/` expands and a
/// relative path starts from the current directory, as in a shell.
pub fn resolve_source_arg(source: &Path) -> Result<PathBuf> {
    let source = file::replace_path(source);
    let source = if source.is_absolute() {
        source
    } else {
        let Some(cwd) = dirs::CWD.as_ref() else {
            bail!(
                "cannot resolve {}: the current directory is unavailable",
                source.display()
            );
        };
        cwd.join(source)
    };
    // `..` follows the real parent of a symlinked directory, so resolve that
    // link before dropping the component
    let mut resolved = PathBuf::new();
    for component in source.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !resolved.is_dir() {
                    bail!(
                        "cannot resolve {}: {} is not a directory",
                        source.display(),
                        resolved.display()
                    );
                }
                if resolved.is_symlink() {
                    resolved = dunce::canonicalize(&resolved)?;
                }
                resolved.pop();
            }
            component => resolved.push(component.as_os_str()),
        }
    }
    Ok(resolved)
}

pub fn lexical_normalize(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            component => normalized.push(component.as_os_str()),
        }
    }
    normalized
}

pub fn matches_target(req_target: &Path, req_raw: &str, filters: &[String]) -> bool {
    filters.is_empty()
        || filters.iter().any(|filter| {
            filter == req_raw || {
                let resolved = resolve_target_arg(filter);
                resolved == req_target
            }
        })
}

pub fn copy_path(source: &Path, target: &Path) -> Result<()> {
    if let Some(parent) = target.parent() {
        file::create_dir_all(parent)?;
    }
    if source.is_dir() {
        if target.exists() || target.is_symlink() {
            remove_existing(target)?;
        }
        file::create_dir_all(target)?;
        file::copy_dir_all_preserve_symlinks(source, target)?;
    } else {
        if target.is_symlink() {
            file::remove_file(target)?;
        }
        file::copy(source, target)?;
    }
    Ok(())
}

fn expand_request(req: FileRequest) -> Vec<FileRequest> {
    let FileRequest {
        target_raw,
        target,
        source,
        mode,
        exclude,
        include,
        manifest,
        permissions,
        base,
        origin,
        policy,
        enabled,
        remove_empty,
        create_if_missing,
        dot_prefix,
        relative,
        group,
        depends,
        requires_tools,
        ..
    } = req;
    if !is_glob_pattern(&source) {
        return vec![FileRequest {
            target_raw,
            target,
            source,
            content: None,
            mode,
            exclude,
            include,
            manifest,
            permissions,
            base,
            origin,
            policy,
            variants: vec![],
            enabled,
            remove_empty,
            create_if_missing,
            dot_prefix,
            relative,
            group,
            depends,
            requires_tools,
            only: vec![],
        }];
    }

    let source_pattern = source.to_string_lossy().to_string();
    let matches = match glob::glob(&source_pattern) {
        Ok(paths) => paths
            .filter_map(|path| match path {
                Ok(path) => Some(path),
                Err(err) => {
                    warn!(
                        "[dotfiles].\"{target_raw}\": error reading source pattern {source_pattern}: {err}"
                    );
                    None
                }
            })
            .sorted()
            .collect_vec(),
        Err(err) => {
            warn!("[dotfiles].\"{target_raw}\": invalid source pattern: {err}");
            return vec![];
        }
    };
    if matches.is_empty() {
        warn!("[dotfiles].\"{target_raw}\": source pattern matched no files, ignoring entry");
        if !enabled {
            DISABLED_WITHOUT_MATCH.set(true);
        }
        return vec![];
    }

    let target_pattern = target.to_string_lossy().to_string();
    if !is_glob_pattern(&target) {
        if matches.len() > 1 {
            warn!(
                "[dotfiles].\"{target_raw}\": source pattern matched multiple paths but target has no wildcard, ignoring entry"
            );
            return vec![];
        }
        return vec![FileRequest {
            target_raw,
            target,
            source: matches[0].clone(),
            content: None,
            mode,
            exclude,
            include,
            manifest,
            permissions,
            base,
            origin: ResourceOrigin {
                source: Some(matches[0].clone()),
                ..origin
            },
            policy,
            variants: vec![],
            enabled,
            remove_empty,
            create_if_missing,
            dot_prefix,
            relative,
            depends,
            requires_tools,
            only: vec![],
            group,
        }];
    }

    matches
        .into_iter()
        .filter_map(|matched_source| {
            let captures = match wildcard_captures(&source_pattern, &matched_source) {
                Ok(captures) => captures,
                Err(err) => {
                    warn!("[dotfiles].\"{target_raw}\": {err}");
                    return None;
                }
            };
            let Some(target_path) = expand_target_pattern(&target_pattern, &captures) else {
                warn!(
                    "[dotfiles].\"{target_raw}\": target wildcard count does not match source pattern, ignoring {}",
                    matched_source.display_user()
                );
                return None;
            };
            Some(FileRequest {
                target_raw: target_path.display_user().to_string(),
                target: target_path,
                source: matched_source.clone(),
                content: None,
                mode,
                exclude: exclude.clone(),
                include: None,
                manifest,
                permissions,
                base: base.clone(),
                origin: ResourceOrigin {
                    source: Some(matched_source.clone()),
                    ..origin.clone()
                },
                policy,
                variants: vec![],
                enabled,
                remove_empty,
                create_if_missing,
                dot_prefix,
                relative,
                group: group.clone(),
                depends: depends.clone(),
                requires_tools,
                only: vec![],
            })
        })
        .collect()
}

fn is_glob_pattern(path: &Path) -> bool {
    path.to_string_lossy()
        .chars()
        .any(|c| matches!(c, '*' | '?' | '['))
}

fn wildcard_captures(pattern: &str, path: &Path) -> Result<Vec<String>> {
    let path = normalize_path_separators(&path.to_string_lossy());
    let re = wildcard_regex(pattern)?;
    let Some(captures) = re.captures(&path) else {
        bail!("source pattern did not match {path}");
    };
    Ok((1..captures.len())
        .map(|i| {
            captures
                .get(i)
                .map(|m| m.as_str().to_string())
                .unwrap_or_default()
        })
        .collect())
}

fn wildcard_regex(pattern: &str) -> Result<Regex> {
    let mut re = String::from("^");
    let pattern = normalize_path_separators(pattern);
    let mut chars = pattern.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '*' if chars.peek() == Some(&'*') => {
                chars.next();
                if chars.peek() == Some(&'/') {
                    chars.next();
                    // Glob `**/` can match zero directories. Capture the
                    // directory body without the trailing slash so target
                    // expansion can omit the slash when the capture is empty.
                    re.push_str("(?:(.*)/)?");
                } else {
                    re.push_str("(.*)");
                }
            }
            '*' => re.push_str("([^/]*)"),
            '?' => re.push_str("([^/])"),
            '[' => {
                let Some(class) = read_glob_class(&mut chars) else {
                    re.push_str("\\[");
                    continue;
                };
                re.push('(');
                re.push_str(&class);
                re.push(')');
            }
            _ => re.push_str(&regex::escape(&ch.to_string())),
        }
    }
    re.push('$');
    Ok(Regex::new(&re)?)
}

fn expand_target_pattern(pattern: &str, captures: &[String]) -> Option<PathBuf> {
    let mut out = String::new();
    let pattern = normalize_path_separators(pattern);
    let mut chars = pattern.chars().peekable();
    let mut captures = captures.iter();
    while let Some(ch) = chars.next() {
        match ch {
            '*' if chars.peek() == Some(&'*') => {
                chars.next();
                let capture = normalize_path_separators(captures.next()?);
                if chars.peek() == Some(&'/') {
                    chars.next();
                    if !capture.is_empty() {
                        out.push_str(&capture);
                        out.push('/');
                    }
                } else {
                    out.push_str(&capture);
                }
            }
            '*' => out.push_str(&normalize_path_separators(captures.next()?)),
            '?' => out.push_str(&normalize_path_separators(captures.next()?)),
            '[' => {
                read_glob_class(&mut chars)?;
                out.push_str(&normalize_path_separators(captures.next()?));
            }
            _ => out.push(ch),
        }
    }
    if captures.next().is_some() {
        return None;
    }
    Some(PathBuf::from(native_path_separators(&out)))
}

fn normalize_path_separators(path: &str) -> String {
    // Only Windows separates with `\`. On unix it is an ordinary file-name
    // character: rewriting it would let a file named `..\x` expand to a
    // target outside the directory its pattern names.
    if cfg!(windows) {
        path.replace('\\', "/")
    } else {
        path.to_string()
    }
}

fn native_path_separators(path: &str) -> String {
    if std::path::MAIN_SEPARATOR == '/' {
        path.to_string()
    } else {
        path.replace('/', std::path::MAIN_SEPARATOR_STR)
    }
}

fn read_glob_class<I>(chars: &mut std::iter::Peekable<I>) -> Option<String>
where
    I: Iterator<Item = char>,
{
    let mut class = String::from("[");
    if chars.peek() == Some(&'!') {
        chars.next();
        class.push('^');
    }
    for ch in chars.by_ref() {
        class.push(ch);
        if ch == ']' {
            return Some(class);
        }
    }
    None
}

/// Current state of one entry on this machine.
///
/// Note: computing a template entry's state requires rendering it, so this
/// runs the template engine — including `exec()` — from
/// `mise dot status`. That's the same trust model as `[env]`
/// templates (which run on
/// every command in a trusted config); only `--dry-run` promises to execute
/// nothing and therefore skips template checks entirely.
pub fn check(config: &Config, req: &FileRequest, secrets: &SecretValues) -> Result<FileState> {
    check_keeping_render(config, req, secrets, &mut None)
}

/// [`check`], and [`last_write`] for the same render.
pub fn check_with_last_write(
    config: &Config,
    req: &FileRequest,
    secrets: &SecretValues,
) -> (Result<FileState>, Option<LastWrite>) {
    let mut rendered = None;
    let state = check_keeping_render(config, req, secrets, &mut rendered);
    (state, last_write(req, rendered.as_deref()))
}

/// [`check`], leaving what it rendered in `rendered`.
fn check_keeping_render(
    config: &Config,
    req: &FileRequest,
    secrets: &SecretValues,
    rendered: &mut Option<String>,
) -> Result<FileState> {
    if req.mode == FileMode::Track {
        return Ok(FileState::Tracked);
    }
    // apply refuses this entry as root, whatever lies behind the link
    if let Some(reason) = untrusted_parent(req)? {
        bail!("{reason}");
    }
    if req.mode.has_source() && !req.source.exists() && !keeps_existing(req) {
        return Ok(FileState::SourceMissing);
    }
    // render at most once per call — templates may use exec()
    if matches!(req.mode, FileMode::Template | FileMode::Fnox) && !keeps_existing(req) {
        *rendered = Some(computed_content(config, req, secrets)?);
    }
    check_rendered(req, rendered.as_deref())
}

/// Why root must not touch `req`'s target, when another user could have made a
/// link above it.
fn untrusted_parent(req: &FileRequest) -> Result<Option<String>> {
    if !crate::managed_files::checks_parents_as_root() {
        return Ok(None);
    }
    crate::managed_files::untrusted_parent_as_root(vetted_path(&req.target, &outgrown_links(req)?))
}

/// Whether `create_if_missing` leaves the target exactly as it is: anything
/// but a directory is already there, a link and a dangling one included. A
/// directory is still a conflict, and a directory source cannot be seeded.
/// What is only seen through a link apply replaces with a directory is not
/// there.
fn keeps_existing(req: &FileRequest) -> bool {
    req.create_if_missing
        && !(req.mode == FileMode::Copy && req.source.is_dir())
        && std::fs::symlink_metadata(&req.target).is_ok_and(|meta| !meta.is_dir())
        && !outgrown_links(req).is_ok_and(|links| is_beneath(&req.target, &links))
}

/// Whether an apply may record `req`'s target as deployed by its dotfile
/// group. A `create_if_missing` entry claims its target only in the apply
/// that wrote it: a file it left alone may hold what the user typed, or
/// never have been mise's, and a prune must not remove it without `--force`.
/// `seeded` holds the entries whose target `apply_one` actually wrote.
fn records_group_ownership(seeded: &[&FileRequest], req: &FileRequest) -> bool {
    !req.create_if_missing || seeded.iter().any(|written| std::ptr::eq(*written, req))
}

/// [`check`] with template output already rendered, so callers that go on to
/// write the file render only once (templates may use `exec()`, which must
/// not run more often than necessary)
fn check_rendered(req: &FileRequest, rendered: Option<&str>) -> Result<FileState> {
    if keeps_existing(req) {
        return Ok(FileState::Applied);
    }
    // what is seen through the link is not this entry's file
    if !(req.mode == FileMode::Copy && req.source.is_dir())
        && let Some(link) = outgrown_links(req)?.first()
    {
        return Ok(
            if req.mode == FileMode::Absent || removes_target(req, rendered) {
                FileState::Applied
            } else {
                FileState::Differs(outgrown_reason(link))
            },
        );
    }
    match req.mode {
        FileMode::Track => Ok(FileState::Tracked),
        FileMode::Absent => check_absent(&req.target),
        FileMode::Symlink => match check_symlink(&req.source, &req.target, req.relative)? {
            // the reason is the copy comparison's; say why there is a copy to compare
            FileState::Differs(reason) if symlink_fell_back_to_copy(req) => {
                Ok(FileState::Differs(format!("{reason}; {NOT_A_SYMLINK}")))
            }
            state => Ok(state),
        },
        FileMode::SymlinkEach => check_symlink_each(req),
        FileMode::Copy if req.source.is_dir() => {
            if req.permissions.is_some() {
                bail!("permissions requires a file source, not a directory");
            }
            if req.create_if_missing {
                bail!("create_if_missing requires a file source, not a directory");
            }
            check_copy_dir(req)
        }
        FileMode::Copy => {
            let expected = file::read(&req.source)?;
            check_permissions(req, check_content(&req.target, &expected))
        }
        FileMode::Content => check_permissions(
            req,
            check_content(
                &req.target,
                req.content.as_deref().expect("inline content").as_bytes(),
            ),
        ),
        FileMode::Template if removes_target(req, rendered) => {
            Ok(match empty_render_target(req)? {
                EmptyRenderTarget::Absent => FileState::Applied,
                EmptyRenderTarget::Owned => {
                    FileState::Differs("template renders empty, target will be removed".into())
                }
                EmptyRenderTarget::Conflict(reason) => FileState::Differs(format!(
                    "template renders empty, but {reason}; use --force to remove it"
                )),
            })
        }
        FileMode::Template => check_permissions(
            req,
            check_content(
                &req.target,
                rendered.expect("rendered template content").as_bytes(),
            ),
        ),
        FileMode::Fnox => check_permissions(
            req,
            check_content(
                &req.target,
                rendered.expect("content fnox stores").as_bytes(),
            ),
        ),
        FileMode::Permissions => check_permissions_only(req),
    }
}

/// The permission bits apply must leave on a written target, when the entry
/// promises any: an explicit `permissions`, or the source's mode for a copy or
/// a template. Inline content without `permissions` has no mode to match, so
/// it is not checked for permission drift.
#[cfg(unix)]
fn desired_permissions(req: &FileRequest) -> Result<Option<u32>> {
    if req.permissions.is_some() {
        return Ok(req.permissions);
    }
    if matches!(req.mode, FileMode::Copy | FileMode::Template) {
        return Ok(Some(permission_bits(&req.source.metadata()?)));
    }
    if req.mode == FileMode::Fnox {
        return Ok(Some(FNOX_PERMISSIONS));
    }
    Ok(None)
}

/// The permission bits of the copy at `target` and of its `source`, when they
/// differ. Only a regular file is a copy: a FIFO or a device in its place
/// keeps its own mode. Windows has no such bits, so nothing differs there.
#[cfg(unix)]
fn copy_mode_drift(source: &Path, target: &Path) -> Result<Option<(u32, u32)>> {
    let metadata = std::fs::symlink_metadata(target)?;
    if !metadata.is_file() {
        return Ok(None);
    }
    let current = permission_bits(&metadata);
    let desired = permission_bits(&source.metadata()?);
    Ok((current != desired).then_some((current, desired)))
}

#[cfg(not(unix))]
fn copy_mode_drift(_source: &Path, _target: &Path) -> Result<Option<(u32, u32)>> {
    Ok(None)
}

#[cfg(unix)]
fn permission_bits(metadata: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o7777
}

/// Combine a content check with the target's permissions: an otherwise
/// applied target whose permissions drifted (e.g. a later chmod) is
/// `Differs`, so apply repairs them too. The mode is read without opening the
/// file, so a declared mode that denies its owner read access (`0200`,
/// `0000`) is still compared; such a target is applied once its mode matches,
/// because its content cannot be read back.
fn check_permissions(req: &FileRequest, content: Result<FileState>) -> Result<FileState> {
    #[cfg(unix)]
    if let Some(desired) = desired_permissions(req)? {
        let mode_differs = match std::fs::symlink_metadata(&req.target) {
            Ok(metadata) if metadata.file_type().is_file() => permission_bits(&metadata) != desired,
            _ => false,
        };
        let permissions_differ = || FileState::Differs("permissions differ".into());
        return match content {
            Ok(FileState::Applied) if mode_differs => Ok(permissions_differ()),
            // an unreadable target either drifted to a mode that denies
            // its owner read access (apply rewrites it) or was declared so
            Err(err) if (mode_differs || desired & 0o400 == 0) && is_permission_denied(&err) => {
                Ok(if mode_differs {
                    permissions_differ()
                } else {
                    FileState::Applied
                })
            }
            other => other,
        };
    }
    #[cfg(not(unix))]
    let _ = req;
    content
}

fn is_permission_denied(err: &jdx_err::Report) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|err| err.kind() == std::io::ErrorKind::PermissionDenied)
    })
}

/// A permissions-only entry never creates or rewrites its target and never
/// follows a symlink there: it only compares the bits of what exists. A
/// target that does not exist has nothing to adjust, so it counts as
/// satisfied (see [`permissions_target_absent`]).
fn check_permissions_only(req: &FileRequest) -> Result<FileState> {
    let metadata = match std::fs::symlink_metadata(&req.target) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(FileState::Applied),
        Err(err) => return Err(err.into()),
    };
    if metadata.file_type().is_symlink() {
        return Ok(FileState::Differs(PERMISSIONS_THROUGH_LINK.into()));
    }
    #[cfg(unix)]
    if let Some(desired) = req.permissions
        && permission_bits(&metadata) != desired
    {
        return Ok(FileState::Differs("permissions differ".into()));
    }
    Ok(FileState::Applied)
}

/// Why an applied permissions-only entry changed nothing: its target does not
/// exist. Status shows this next to `applied`.
pub fn permissions_target_absent(req: &FileRequest) -> Option<&'static str> {
    (req.mode == FileMode::Permissions
        && std::fs::symlink_metadata(&req.target)
            .is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound))
    .then_some("target absent; permissions not applied")
}

/// What status says of a `symlink` entry whose target is a regular file. Only what is on disk:
/// the file may be the copy `link_path` falls back to, or one that was there before.
const NOT_A_SYMLINK: &str = "a regular file, not a symlink";

/// Whether a `symlink` entry's file target is a regular file where `link_path` would have
/// copied one when Windows refused a symlink (no Developer Mode or elevation,
/// `dotfiles.windows_symlinks` off).
fn symlink_fell_back_to_copy(req: &FileRequest) -> bool {
    cfg!(windows)
        && !windows_symlinks()
        && req.mode == FileMode::Symlink
        && req.source.is_file()
        && req.target.is_file()
        && !req.target.is_symlink()
}

/// Why an applied `symlink` entry does not follow its source: on Windows its target is a
/// regular file. Status shows this next to `applied`.
pub fn symlink_target_copied(req: &FileRequest) -> Option<&'static str> {
    symlink_fell_back_to_copy(req).then_some(NOT_A_SYMLINK)
}

const PERMISSIONS_THROUGH_LINK: &str =
    "exists but is a symlink; permissions are not set through links";

/// Why a permissions-only entry cannot act on its target right now, if it
/// cannot: the target is missing, or it is a symlink mise must not follow.
fn permissions_target_unavailable(req: &FileRequest) -> Result<Option<String>> {
    match std::fs::symlink_metadata(&req.target) {
        Ok(metadata) if metadata.file_type().is_symlink() => Ok(Some(format!(
            "{} is a symlink, which is never followed",
            req.target.display_user()
        ))),
        Ok(_) => Ok(None),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Some(format!(
            "{} does not exist",
            req.target.display_user()
        ))),
        Err(err) => Err(err.into()),
    }
}

/// An absent target is converged once nothing is there. A regular file or a
/// symlink (to anything, even a directory) is removed without comparing its
/// content: the declaration itself says it must not exist. A real directory
/// is an error rather than a `--force`-able conflict, because absent entries
/// never delete recursively.
fn check_absent(target: &Path) -> Result<FileState> {
    // links first: a Windows directory symlink or junction is a directory
    // carrying a reparse point, and is removed as a link, not refused
    if file::is_symlink_or_junction(target) {
        return Ok(FileState::Differs("present (symlink)".into()));
    }
    match std::fs::symlink_metadata(target) {
        // a parent that is a file means the target cannot exist either
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(FileState::Applied)
        }
        Err(err) => Err(err.into()),
        Ok(meta) if meta.is_dir() => bail!(
            "{} is a directory; mode = \"absent\" only removes files and symlinks",
            target.display_user()
        ),
        Ok(meta) if meta.is_file() => Ok(FileState::Differs("present".into())),
        // a FIFO, socket, or device node is not a configuration file
        Ok(_) => bail!(
            "{} is not a regular file or symlink; mode = \"absent\" only removes files and symlinks",
            target.display_user()
        ),
    }
}

/// With `relative`, a link that reaches the source by an absolute path is not
/// applied: it is re-pointed, so turning the option on converts links an
/// earlier apply made. Without it, any link reaching the source is accepted,
/// relative or not, as it always was.
fn check_symlink(source: &Path, target: &Path, relative: bool) -> Result<FileState> {
    // On Windows a file link is a real symlink when the privilege was available and a copy
    // otherwise (see `link_path`), so which one is on disk decides how to read it. Only fall
    // through to the copy comparison when it is not a symlink.
    if cfg!(windows) && source.is_file() && !target.is_symlink() {
        // with `dotfiles.windows_symlinks` on a copy is not the requested form: it differs, so
        // the regular file at the target is a conflict that needs `--force` before a link
        // replaces it, as on Unix
        if windows_symlinks() && target.exists() {
            return Ok(FileState::Differs("exists but is not a symlink".into()));
        }
        return check_copy(source, target);
    }
    if target.is_symlink() {
        let dest = std::fs::read_link(target)?;
        if !link_points_to(source, target) {
            Ok(FileState::Differs(format!(
                "symlink points to {}",
                dest.display_user()
            )))
        } else if relative && dest.is_absolute() {
            Ok(FileState::Differs(format!(
                "symlink points to {} by an absolute path; relative requested",
                dest.display_user()
            )))
        } else {
            Ok(FileState::Applied)
        }
    } else if target.exists() {
        Ok(FileState::Differs("exists but is not a symlink".into()))
    } else {
        Ok(FileState::Missing)
    }
}

fn points_at_same_file(target: &Path, source: &Path) -> bool {
    match (target.canonicalize(), source.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Directory links at or beneath the target of a symlink-each entry or a
/// directory copy that resolve into the entry's own source tree, outermost
/// first. GNU Stow leaves these when it folds a directory:
/// `~/.config/kitty -> <package>/.config/kitty`. So does an entry that was
/// `symlink` before. Each is paired with whether it reaches the source
/// directory at its own place in the tree, which apply replaces with a real
/// directory of links or copies (as Stow unfolds). Writing through one would
/// change the source: a link would replace the source file it reaches with a
/// link to itself.
pub(crate) fn folded_source_links(req: &FileRequest) -> Result<Vec<(PathBuf, bool)>> {
    let Ok(source_root) = dunce::canonicalize(&req.source) else {
        return Ok(vec![]);
    };
    if !source_root.is_dir() {
        return Ok(vec![]);
    }
    let mut seen = HashSet::new();
    let mut found: Vec<(PathBuf, bool)> = vec![];
    let mut check = |target_dir: &Path, source_dir: &Path| {
        if file::is_symlink_or_junction(target_dir)
            && let Ok(resolved) = dunce::canonicalize(target_dir)
            && resolved.starts_with(&source_root)
        {
            let at_its_place = dunce::canonicalize(source_dir).is_ok_and(|dir| dir == resolved);
            found.push((target_dir.to_path_buf(), at_its_place));
        }
    };
    // the target itself, also when the source has no file to deploy
    check(&req.target, &req.source);
    seen.insert(req.target.clone());
    for (source, target) in walk_source_files(req)? {
        // the source path has as many components as the target path beneath
        // the entry (dot_prefix renames, never adds or drops one)
        for (target_dir, source_dir) in target.ancestors().zip(source.ancestors()).skip(1) {
            if !target_dir.starts_with(&req.target) || !seen.insert(target_dir.to_path_buf()) {
                break;
            }
            check(target_dir, source_dir);
        }
    }
    // a link beneath another one is reached through it, and goes with it
    found.sort();
    let mut outermost: Vec<(PathBuf, bool)> = vec![];
    for (link, at_its_place) in found {
        if !outermost.iter().any(|(outer, _)| link.starts_with(outer)) {
            outermost.push((link, at_its_place));
        }
    }
    Ok(outermost)
}

/// Replaces each folded link to `req`'s source with an empty directory, each
/// journaled as a step of its own before the entry's: the step ends with the
/// directory still empty, so recovery can always put the link back, and the
/// links the entry then writes into it are journaled with the entry.
fn unfold_source_links(req: &FileRequest, written: &mut Vec<PathBuf>) -> Result<()> {
    let folded = folded_source_links(req)?;
    misplaced_source_link(req, &folded)?;
    // a link Windows refuses must fail the entry while the folded link
    // still shows the application its configuration
    if !folded.is_empty()
        && windows_symlinks()
        && let Some((source, _)) = walk_source_files(req)?
            .into_iter()
            .find(|(source, _)| source.is_file())
    {
        ensure_windows_link_possible(&source, &req.target)?;
    }
    unfold_links(folded.into_iter().map(|(link, _)| link), written)
}

/// Replace each of `links` with an empty directory, one journaled step each.
fn unfold_links(
    links: impl IntoIterator<Item = PathBuf>,
    written: &mut Vec<PathBuf>,
) -> Result<()> {
    for link in links {
        let item = link.display_user().to_string();
        let pending =
            journal::begin_changes_with(DOTFILES_PART, &item, vec![(link.clone(), Capture::Full)])?;
        file::remove_symlink_or_junction(&link)?;
        file::create_dir_all(&link)?;
        written.push(link);
        journal::commit_changes(pending);
    }
    Ok(())
}

/// A folded link that reaches the source somewhere other than its own place
/// would make apply rewrite source files, so it is never `--force`-able.
fn misplaced_source_link(req: &FileRequest, links: &[(PathBuf, bool)]) -> Result<()> {
    if let Some((link, _)) = links.iter().find(|(_, at_its_place)| !at_its_place) {
        let verb = if req.mode == FileMode::Copy {
            "copy"
        } else {
            "link"
        };
        bail!(
            "{} is a link into {}, but not to the directory that belongs there; remove it so mise can {verb} the files beneath it",
            link.display_user(),
            req.source.display_user()
        );
    }
    Ok(())
}

fn check_symlink_each(req: &FileRequest) -> Result<FileState> {
    if !req.source.is_dir() {
        // callers add the entry's context (status row / apply error list)
        bail!(
            "mode symlink-each requires the source to be a directory: {}",
            req.source.display_user()
        );
    }
    let folded = folded_source_links(req)?;
    misplaced_source_link(req, &folded)?;
    if let Some((link, _)) = folded.first() {
        return Ok(FileState::Differs(format!(
            "{} is a link to its source directory; apply replaces it with a directory of links",
            link.display_user()
        )));
    }
    // links already behind a user's directory link look applied, but apply must not leave them
    // there: it needs --force to replace the link with a directory of links
    if let Some(dir) = needed_dirs(req)?
        .into_iter()
        .find(|dir| blocking_dir_link(req, dir))
    {
        return Ok(FileState::Differs(format!(
            "{} is a link to a directory; apply replaces it with a directory of links",
            dir.display_user()
        )));
    }
    let stale = stale_links(req)?;
    let stale_reason = || format!("{} stale link(s)", stale.len());
    let files = walk_source_files(req)?;
    // with no files to link the desired state is just the target directory —
    // a blocking non-directory must still surface (and be --force-able)
    if files.is_empty() {
        return if req.target.is_dir() {
            if stale.is_empty() {
                Ok(FileState::Applied)
            } else {
                Ok(FileState::Differs(stale_reason()))
            }
        } else if req.target.exists() || req.target.is_symlink() {
            Ok(FileState::Differs("exists but is not a directory".into()))
        } else {
            Ok(FileState::Missing)
        };
    }
    let mut applied = 0;
    let mut missing = 0;
    let mut differs: Option<String> = None;
    for (source, target) in files {
        match check_symlink(&source, &target, req.relative)? {
            FileState::Applied => applied += 1,
            FileState::Missing => missing += 1,
            FileState::Differs(reason) => {
                differs.get_or_insert(format!("{}: {reason}", target.display_user()));
            }
            FileState::SourceMissing | FileState::Tracked => {
                unreachable!("walked from source")
            }
        }
    }
    if let Some(reason) = differs {
        Ok(FileState::Differs(reason))
    } else if missing > 0 && applied > 0 {
        Ok(FileState::Differs(format!(
            "{applied} file(s) linked, {missing} missing"
        )))
    } else if missing > 0 {
        Ok(FileState::Missing)
    } else if !stale.is_empty() {
        Ok(FileState::Differs(stale_reason()))
    } else {
        Ok(FileState::Applied)
    }
}

/// An error when a file the directory copy `req` places cannot be opened.
/// Asked before a link is replaced with a directory: the link shows the
/// application its files, which a copy that then fails would not.
fn ensure_sources_copyable(req: &FileRequest) -> Result<()> {
    for (source, target) in walk_source_files(req)? {
        if copy_kind(req, &source)? == CopyKind::Content {
            CopySource::open(&source, &target)?;
        }
    }
    Ok(())
}

fn check_copy(source: &Path, target: &Path) -> Result<FileState> {
    check_content(target, &file::read(source)?)
}

/// walks through [`walk_source_files`] rather than the source tree directly
/// so `exclude` applies to a directory copy the same way it does to
/// symlink-each
fn check_copy_dir(req: &FileRequest) -> Result<FileState> {
    if let Some(link) = outgrown_links(req)?.first() {
        ensure_sources_copyable(req)?;
        return Ok(FileState::Differs(outgrown_reason(link)));
    }
    if !req.target.exists() {
        return Ok(FileState::Missing);
    }
    if !req.target.is_dir() {
        return Ok(FileState::Differs("exists but is not a directory".into()));
    }
    for (source, target) in walk_source_files(req)? {
        let rel = target.strip_prefix(&req.target).unwrap_or(&target);
        if let CopyKind::Link(text) = copy_kind(req, &source)? {
            if link_in_place(&target, &text) {
                continue;
            }
            return Ok(FileState::Differs(format!("{} differs", rel.display())));
        }
        // an unreadable target differs; `print_diff` reports it by name
        match check_content(&target, &file::read(&source)?) {
            Ok(FileState::Applied) => {
                if copy_mode_drift(&source, &target)?.is_some() {
                    return Ok(FileState::Differs(format!(
                        "permissions of {} differ",
                        rel.display()
                    )));
                }
            }
            Ok(_) => return Ok(FileState::Differs(format!("{} differs", rel.display()))),
            Err(err) if is_permission_denied(&err) => {
                return Ok(FileState::Differs(format!(
                    "{} is not readable",
                    rel.display()
                )));
            }
            Err(err) => return Err(err),
        }
    }
    Ok(FileState::Applied)
}

fn check_content(target: &Path, expected: &[u8]) -> Result<FileState> {
    // copy/template targets must be real files; a symlink — dangling or
    // live — gets replaced (re-pointing/replacing symlinks needs no --force)
    if target.is_symlink() {
        return Ok(FileState::Differs("exists but is a symlink".into()));
    }
    if !target.exists() {
        return Ok(FileState::Missing);
    }
    if target.is_dir() {
        return Ok(FileState::Differs("exists but is a directory".into()));
    }
    if file::read(target)? == expected {
        Ok(FileState::Applied)
    } else {
        Ok(FileState::Differs("content differs".into()))
    }
}

pub(crate) fn render_template(
    config: &Config,
    req: &FileRequest,
    secrets: &SecretValues,
) -> Result<String> {
    let raw = file::read_to_string(&req.source)?;
    let rendered = secrets
        .render_dotfile(config, &raw, &req.base, &req.origin.config)
        .map_err(|err| {
            jdx_err::err!(
                "[dotfiles].\"{}\": failed to render template {}: {err:#}",
                req.target_raw,
                req.source.display_user()
            )
        })?;
    Ok(rendered)
}

pub fn render_template_for_oci(config: &Config, req: &FileRequest) -> Result<String> {
    let raw = file::read_to_string(&req.source)?;
    let rendered =
        SecretValues::render_dotfile_for_oci(config, &raw, &req.base, &req.origin.config).map_err(
            |err| {
                jdx_err::err!(
                    "[dotfiles].\"{}\": failed to render template {}: {err:#}",
                    req.target_raw,
                    req.source.display_user()
                )
            },
        )?;
    Ok(rendered)
}

/// The permission bits a `mode = "fnox"` target gets unless the entry sets
/// `permissions`: the file holds a secret.
#[cfg(unix)]
const FNOX_PERMISSIONS: u32 = 0o600;

/// Message text only: versions are never compared.
const FNOX_FILES_MIN_VERSION: &str = "1.44.0";

/// What apply writes for an entry whose content mise computes: a template's
/// render, or the file fnox stores for the target.
fn computed_content(config: &Config, req: &FileRequest, secrets: &SecretValues) -> Result<String> {
    match req.mode {
        FileMode::Fnox => read_fnox_file(req),
        _ => render_template(config, req, secrets),
    }
}

/// The file fnox stores for `req`'s target, from `fnox get --file`. fnox
/// keys the file by the same path, so the entry needs no source. Its prompts
/// and errors go straight to the terminal.
fn read_fnox_file(req: &FileRequest) -> Result<String> {
    let context = || format!("[dotfiles].\"{}\"", req.target_raw);
    let Some(mut fnox) = crate::tool_path::command("fnox") else {
        bail!(
            "{}: mode = \"fnox\" needs fnox {FNOX_FILES_MIN_VERSION} or newer on PATH; install it with `mise use -g fnox`",
            context()
        );
    };
    let output = fnox
        .args(["get", "--file"])
        .arg(&req.target)
        .stdin(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit())
        .output()
        .wrap_err_with(|| format!("{}: failed to run fnox", context()))?;
    if !output.status.success() {
        bail!(
            "{}: `fnox get --file {}` exited with {}; its error output is above. mode = \"fnox\" needs fnox {FNOX_FILES_MIN_VERSION} or newer, and the file stored with `fnox set --file {}`",
            context(),
            req.target_raw,
            output.status,
            req.target_raw
        );
    }
    String::from_utf8(output.stdout)
        .map_err(|_| jdx_err::err!("{}: fnox returned content that is not UTF-8", context()))
}

/// Write `content` to a new file at `path` that only its owner can read from
/// the moment it exists, so a secret is never briefly readable by others.
fn write_private(path: &Path, content: &str) -> Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write as _;
        let mut file = create_private(path)
            .wrap_err_with(|| format!("failed to create {}", path.display_user()))?;
        file.write_all(content.as_bytes())
            .wrap_err_with(|| format!("failed to write {}", path.display_user()))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        file::write(path, content)
    }
}

/// Create a new file at `path` that only its owner can open; the caller
/// gives it its final mode once its content is in place.
fn create_private(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(FNOX_PERMISSIONS);
    }
    options.open(path)
}

/// Render every configured dotfile template before a full bootstrap can
/// mutate anything. Secret values are cached, but templates are rendered again
/// when applied so hooks can update dynamic inputs such as files or commands.
pub fn preflight_templates(
    config: &Config,
    requests: &[FileRequest],
    secrets: &SecretValues,
) -> Result<()> {
    validate_composed_file_footprints(requests)?;
    let broken = requests
        .iter()
        // an entry that depends on others may read files they have not written yet
        .filter(|req| {
            req.mode == FileMode::Template && !keeps_existing(req) && req.depends.is_empty()
        })
        .filter_map(|req| render_template(config, req, secrets).err())
        .map(|err| format!("  {err}"))
        .collect::<Vec<_>>();
    if !broken.is_empty() {
        bail!("files: entries with errors:\n{}", broken.join("\n"));
    }
    Ok(())
}

/// directories a symlink-each entry needs: the target itself plus every
/// intermediate directory for nested source files
fn needed_dirs(req: &FileRequest) -> Result<Vec<PathBuf>> {
    let mut out = indexmap::IndexSet::new();
    out.insert(req.target.clone());
    for (_, target) in walk_source_files(req)? {
        let mut dir = target.parent();
        while let Some(d) = dir {
            if d == req.target {
                break;
            }
            out.insert(d.to_path_buf());
            dir = d.parent();
        }
    }
    Ok(out.into_iter().collect())
}

/// Whether `dir`, a directory a `symlink-each` entry needs, is a link the entry must not write
/// through. The target itself may link to the directory that holds the links, but not to
/// nothing, which no link can be written under.
fn blocking_dir_link(req: &FileRequest, dir: &Path) -> bool {
    file::is_symlink_or_junction(dir) && (dir != req.target || !dir.exists())
}

fn symlink_each_state_path(req: &FileRequest) -> PathBuf {
    let source = lexical_normalize(&req.source);
    let target = lexical_normalize(&req.target);
    let dir = dirs::STATE.join("dotfiles");
    let path = dir.join(format!(
        "{}.toml",
        hash_to_str(&(source.as_path(), target.as_path()))
    ));
    if cfg!(windows) && !path.exists() {
        // the name hashes this spelling of the paths; a record written under another casing of
        // them is this entry's on Windows, and is used rather than a second one beside it
        if let Some(other) = state_files(&dir).find(|other| {
            read_symlink_each_state(other).is_ok_and(|state| {
                same_path_any_case(&state.source, &source)
                    && same_path_any_case(&state.target, &target)
            })
        }) {
            return other;
        }
    }
    path
}

/// The state records directly in `dir`.
fn state_files(dir: &Path) -> impl Iterator<Item = PathBuf> {
    dir.read_dir()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "toml") && path.is_file())
}

/// Whether `a` and `b` name the same path, letter case aside on Windows where the directory
/// ignores it (one marked case-sensitive tells `foo` from `Foo`).
fn same_path_any_case(a: &Path, b: &Path) -> bool {
    file::same_location_ignoring_case(&lexical_normalize(a), &lexical_normalize(b))
}

/// `path` under `from` moved under `to`, the same directory spelled with other letter case.
fn respell(path: &Path, from: &Path, to: &Path) -> PathBuf {
    path.strip_prefix(from)
        .map_or_else(|_| path.to_path_buf(), |rest| to.join(rest))
}

/// A record found under another casing of `req`'s paths (see `symlink_each_state_path`),
/// spelled as `req` spells them now, so the links it holds compare equal to the desired ones.
fn respell_symlink_each_state(mut state: SymlinkEachState, req: &FileRequest) -> SymlinkEachState {
    let source = lexical_normalize(&req.source);
    let target = lexical_normalize(&req.target);
    if state.source == source && state.target == target
        || !same_path_any_case(&state.source, &source)
        || !same_path_any_case(&state.target, &target)
    {
        return state;
    }
    for link in &mut state.links {
        link.source = respell(&link.source, &state.source, &source);
        link.target = respell(&link.target, &state.target, &target);
    }
    for dir in &mut state.replacing {
        *dir = respell(dir, &state.target, &target);
    }
    state.source = source;
    state.target = target;
    state
}

fn desired_symlink_each_state(req: &FileRequest) -> Result<SymlinkEachState> {
    Ok(SymlinkEachState {
        version: SYMLINK_EACH_STATE_VERSION,
        source: lexical_normalize(&req.source),
        target: lexical_normalize(&req.target),
        links: walk_source_files(req)?
            .into_iter()
            .map(|(source, target)| ManagedLink {
                source: lexical_normalize(&source),
                target: lexical_normalize(&target),
            })
            .collect(),
        group: req.group.clone(),
        replacing: vec![],
    })
}

/// The record a successful apply of `req` leaves. A narrowed apply keeps what
/// was recorded for the paths it did not touch.
fn applied_symlink_each_state(req: &FileRequest) -> Result<SymlinkEachState> {
    let mut state = desired_symlink_each_state(req)?;
    if !req.only.is_empty() {
        let prior = prior_symlink_each_links(req)?;
        state
            .links
            .extend(prior.iter().filter(|l| !req.selects(&l.target)).cloned());
        state.replacing = unfinished_dirs(req);
        state.replacing.retain(|dir| !req.selects(dir));
        // the same links in another order are the same record
        if state.links.len() == prior.len() && prior.iter().all(|l| state.links.contains(l)) {
            state.links = prior;
        }
    }
    Ok(state)
}

/// The links `req`'s record names. Without a usable record, the caller is
/// about to write a partial one, which would end the search for links from
/// before records existed (see [`legacy_stale_links`]): those links are found
/// here instead. A group postdates the record, so it has none.
fn prior_symlink_each_links(req: &FileRequest) -> Result<Vec<ManagedLink>> {
    if let LoadedSymlinkEachState::Present(state) = load_symlink_each_state(req) {
        return Ok(state.links);
    }
    if req.group.is_some() {
        return Ok(vec![]);
    }
    let whole = req.whole();
    let mut links = desired_symlink_each_state(&whole)?.links;
    links.retain(|link| link_points_to(&link.source, &link.target));
    for target in legacy_stale_links(&whole)? {
        if let Ok(rel) = target.strip_prefix(&whole.target)
            && let Ok(dest) = std::fs::read_link(&target)
            && let Some(source_rel) = linked_source_rel(&whole, &target, rel, &dest)
        {
            links.push(ManagedLink {
                source: lexical_normalize(&whole.source.join(source_rel)),
                target,
            });
        }
    }
    Ok(links)
}

/// Directories `req`'s record says an apply did not finish making out of a
/// link (see [`SymlinkEachState::replacing`]).
pub(crate) fn unfinished_dirs(req: &FileRequest) -> Vec<PathBuf> {
    match load_symlink_each_state(req) {
        LoadedSymlinkEachState::Present(state) => state.replacing,
        LoadedSymlinkEachState::Missing | LoadedSymlinkEachState::Invalid => vec![],
    }
}

/// Record the directory links this apply of `req` is about to replace, before
/// the first one goes. The record a finished apply writes drops them. Without
/// it, a retry could not tell what a failed apply left out, so a record that
/// cannot be written is an error.
fn record_replaced_links(req: &FileRequest) -> Result<()> {
    if cfg!(windows) && !windows_symlinks() {
        return Ok(());
    }
    let mut replacing = folded_source_links(req)?
        .into_iter()
        .map(|(link, _)| link)
        .collect::<Vec<_>>();
    replacing.extend(
        needed_dirs(req)?
            .into_iter()
            .filter(|dir| blocking_dir_link(req, dir) && dir.is_dir()),
    );
    if replacing.is_empty() {
        return Ok(());
    }
    for dir in unfinished_dirs(req) {
        if !replacing.contains(&dir) {
            replacing.push(dir);
        }
    }
    let state = SymlinkEachState {
        version: SYMLINK_EACH_STATE_VERSION,
        source: lexical_normalize(&req.source),
        target: lexical_normalize(&req.target),
        links: prior_symlink_each_links(req)?,
        group: req.group.clone(),
        replacing,
    };
    let pending = journal::begin_changes(
        DOTFILES_PART,
        &req.target_raw,
        [symlink_each_state_path(req)],
    )?;
    let saved = write_symlink_each_state(req, &state);
    // a write that failed left the record as it was, which settles the change too
    journal::commit_changes(pending);
    if !saved {
        bail!(
            "{} stays a link: replacing it needs a record in {}, which cannot be written",
            state.replacing[0].display_user(),
            symlink_each_state_path(req).display_user()
        );
    }
    Ok(())
}

/// Whether applying `req` removes a link recorded for another source of the
/// same target, which no entry of `active` deploys now.
pub(crate) fn has_reconciled_links(req: &FileRequest, active: &[FileRequest]) -> Result<bool> {
    let plan = plan_symlink_each_reconciliation(active, std::slice::from_ref(req))?;
    Ok(!plan.stale_links.is_empty())
}

fn active_symlink_each_state(req: &FileRequest) -> Result<SymlinkEachState> {
    if req.source.is_dir() {
        desired_symlink_each_state(req)
    } else {
        Ok(SymlinkEachState {
            version: SYMLINK_EACH_STATE_VERSION,
            source: lexical_normalize(&req.source),
            target: lexical_normalize(&req.target),
            links: vec![],
            group: req.group.clone(),
            replacing: vec![],
        })
    }
}

fn load_symlink_each_state(req: &FileRequest) -> LoadedSymlinkEachState {
    let path = symlink_each_state_path(req);
    if !path.exists() {
        return LoadedSymlinkEachState::Missing;
    }
    let state = match read_symlink_each_state(&path) {
        Ok(state) => respell_symlink_each_state(state, req),
        Err(err) => {
            warn!(
                "files: failed to read dotfiles state {}: {err}",
                path.display_user()
            );
            return LoadedSymlinkEachState::Invalid;
        }
    };
    let valid = state.version == SYMLINK_EACH_STATE_VERSION
        && state.source == lexical_normalize(&req.source)
        && state.target == lexical_normalize(&req.target)
        && state
            .links
            .iter()
            .all(|link| link.target != req.target && link.target.starts_with(&req.target));
    if valid {
        LoadedSymlinkEachState::Present(state)
    } else {
        warn!(
            "files: ignoring invalid dotfiles state {}",
            path.display_user()
        );
        LoadedSymlinkEachState::Invalid
    }
}

fn read_symlink_each_state(path: &Path) -> Result<SymlinkEachState> {
    file::read_to_string(path)
        .and_then(|contents| toml::from_str::<SymlinkEachState>(&contents).map_err(Into::into))
        .map(normalize_symlink_each_state)
}

fn normalize_symlink_each_state(mut state: SymlinkEachState) -> SymlinkEachState {
    state.source = lexical_normalize(&state.source);
    state.target = lexical_normalize(&state.target);
    for link in &mut state.links {
        link.source = lexical_normalize(&link.source);
        link.target = lexical_normalize(&link.target);
    }
    state
}

fn valid_symlink_each_state(state: &SymlinkEachState) -> bool {
    state.version == SYMLINK_EACH_STATE_VERSION
        && state
            .links
            .iter()
            .all(|link| link.target != state.target && link.target.starts_with(&state.target))
}

fn plan_symlink_each_reconciliation(
    active_requests: &[FileRequest],
    selected_requests: &[FileRequest],
) -> Result<SymlinkEachReconciliation> {
    let selected_targets = selected_requests
        .iter()
        .map(|req| lexical_normalize(&req.target))
        .collect::<std::collections::HashSet<_>>();
    let active = active_requests
        .iter()
        .filter(|req| {
            req.mode == FileMode::SymlinkEach
                && selected_targets.contains(&lexical_normalize(&req.target))
        })
        .map(active_symlink_each_state)
        .collect::<Result<Vec<_>>>()?;
    // links of a group that is not active now are left for an explicit
    // prune (see `dotfile_groups`), not reconciled away
    let active_groups = active_requests
        .iter()
        .filter_map(|req| req.group.as_deref())
        .collect::<HashSet<_>>();
    let state_dir = dirs::STATE.join("dotfiles");
    let stored = if state_dir.is_dir() {
        state_dir
            .read_dir()?
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| read_symlink_each_state(&entry.path()).ok())
            .filter(|state| {
                state
                    .group
                    .as_deref()
                    .is_none_or(|group| active_groups.contains(group))
            })
            // a narrowed apply reconciles only the paths it was given
            .map(|mut state| {
                state.links.retain(|link| {
                    selected_requests.iter().any(|req| {
                        lexical_normalize(&req.target) == state.target && req.selects(&link.target)
                    })
                });
                state
            })
            .collect()
    } else {
        vec![]
    };
    Ok(reconcile_symlink_each_states(
        &active,
        &selected_targets,
        &stored,
    ))
}

fn reconcile_symlink_each_states(
    active: &[SymlinkEachState],
    selected_targets: &std::collections::HashSet<PathBuf>,
    stored: &[SymlinkEachState],
) -> SymlinkEachReconciliation {
    let active_keys = active
        .iter()
        .map(|state| (&state.source, &state.target))
        .collect::<std::collections::HashSet<_>>();
    let desired_links = active
        .iter()
        .flat_map(|state| state.links.iter())
        .map(|link| (&link.target, &link.source))
        .collect::<std::collections::HashMap<_, _>>();
    if selected_targets.is_empty() {
        return SymlinkEachReconciliation {
            stale_links: vec![],
            targets: vec![],
        };
    }
    let mut stale_links = IndexMap::<PathBuf, ManagedLink>::new();
    let mut targets = indexmap::IndexSet::new();
    for state in stored {
        if !valid_symlink_each_state(state)
            || !selected_targets.contains(&state.target)
            || active_keys.contains(&(&state.source, &state.target))
        {
            continue;
        }
        let stale_before = stale_links.len();
        for link in &state.links {
            if desired_links
                .get(&link.target)
                .is_none_or(|source| !same_source_location(source, &link.source))
                && link_points_to(&link.source, &link.target)
                && !beneath_dir_link(&link.target, &state.target)
            {
                stale_links.insert(link.target.clone(), link.clone());
            }
        }
        if stale_links.len() != stale_before {
            targets.insert(state.target.clone());
        }
    }
    SymlinkEachReconciliation {
        stale_links: stale_links.into_values().collect(),
        targets: targets.into_iter().collect(),
    }
}

/// An entry whose apply failed partway returned normally, so what it left on disk is known
/// and nothing about it needs recovering: the directories it created on the way to the target
/// are removed again while empty, links a `symlink-each` entry made are recorded as its own, and
/// the journal records each touched path as it now is. Left unfinished, the journal would make
/// the next apply stop for `mise dot recover`.
fn settle_failed_apply(
    req: &FileRequest,
    created: &[PathBuf],
    stale: &HashMap<PathBuf, PathBuf>,
    pending: Vec<journal::PendingChange>,
) {
    remove_empty_created_dirs(created);
    // a single-file target the failed write left keeps the directories it is in; they are
    // still mise's to remove with it, and a later apply finds them already there
    if records_created_dirs(req) && std::fs::symlink_metadata(&req.target).is_ok() {
        let kept = created
            .iter()
            .filter(|dir| **dir != req.target && dir.is_dir())
            .cloned()
            .collect::<Vec<_>>();
        record_created_dirs(req, &kept);
    }
    // links the entry cannot record as its own stay unfinished, for recovery to look at
    if req.mode == FileMode::SymlinkEach && !save_partial_symlink_each_state(req) {
        return;
    }
    // What the journal captured as there before may have been the user's file, which a
    // `--force` write removed before failing: left unfinished, recovery keeps its preimage and
    // asks. One that is unchanged settles that way too. Finished as the failure left them are
    // only paths captured as missing, links captured exactly as the stale link of its own the
    // entry found there, and mise's own records. The capture decides, not an earlier look at the path:
    // something may have replaced a stale link since.
    let records = [symlink_each_state_path(req), target_state_path(req)];
    let finished = pending
        .into_iter()
        .filter(|change| {
            change.prior_missing()
                || change
                    .prior_link()
                    .is_some_and(|dest| stale.get(change.path()).is_some_and(|d| d == dest))
                || records.iter().any(|r| r == change.path())
        })
        .collect();
    journal::commit_changes(finished);
}

/// Remove the directories in `created` that are still empty, deepest first, so a parent
/// emptied by removing its children goes too. `remove_dir` leaves one that holds anything.
/// Only a real directory: removing a link to one would not be undoing what an apply did.
fn remove_empty_created_dirs(created: &[PathBuf]) {
    let mut dirs = created.iter().unique().collect::<Vec<_>>();
    dirs.sort_by_key(|dir| std::cmp::Reverse(dir.components().count()));
    for dir in dirs {
        if file::is_symlink_or_junction(dir) || !dir.is_dir() {
            continue;
        }
        let _ = std::fs::remove_dir(dir);
    }
}

/// Record the links a failed `symlink-each` apply left: what the entry already owned, and each
/// desired link that is now in place. A link the apply never made is not claimed.
fn save_partial_symlink_each_state(req: &FileRequest) -> bool {
    if cfg!(windows) && !windows_symlinks() {
        return true;
    }
    let state = (|| -> Result<SymlinkEachState> {
        let mut state = desired_symlink_each_state(req)?;
        state
            .links
            .retain(|link| link_points_to(&link.source, &link.target));
        for link in prior_symlink_each_links(req)? {
            if !state.links.contains(&link) {
                state.links.push(link);
            }
        }
        state.replacing = unfinished_dirs(req);
        Ok(state)
    })();
    match state {
        Ok(state) if state.links.is_empty() && state.replacing.is_empty() => true,
        Ok(state) => write_symlink_each_state(req, &state),
        Err(err) => {
            warn!(
                "files: failed to record the links made for {}: {err}",
                req.target.display_user()
            );
            false
        }
    }
}

fn save_symlink_each_state(req: &FileRequest) {
    if cfg!(windows) && !windows_symlinks() {
        return;
    }
    match applied_symlink_each_state(req) {
        Ok(state) => {
            write_symlink_each_state(req, &state);
        }
        Err(err) => warn!(
            "files: failed to write dotfiles state {}: {err}",
            symlink_each_state_path(req).display_user()
        ),
    }
}

/// Whether the record was written; a failure warns.
fn write_symlink_each_state(req: &FileRequest, state: &SymlinkEachState) -> bool {
    let path = symlink_each_state_path(req);
    let result = (|| -> Result<()> {
        file::create_dir_all(path.parent().expect("dotfiles state parent"))?;
        // atomic: a failed write must not leave the record it replaces unreadable
        file::write_atomic(&path, toml::to_string_pretty(state)?)
    })();
    if let Err(err) = &result {
        warn!(
            "files: failed to write dotfiles state {}: {err}",
            path.display_user()
        );
    }
    result.is_ok()
}

fn remove_symlink_each_state(req: &FileRequest) -> Result<()> {
    let path = symlink_each_state_path(req);
    if path.exists() {
        file::remove_file(path)?;
    }
    Ok(())
}

/// Drop the `symlink-each` records of `group` whose links are all gone. A group's removal goes by
/// its own record rather than the planner that clears an entry's state, so the per-target
/// records would stay behind. A record that still names a link in place is kept: that link was
/// left on purpose, and the record is what lets a later apply or unapply find it.
pub(crate) fn forget_group_symlink_each_states(group: &str) {
    for path in state_files(&dirs::STATE.join("dotfiles")) {
        let Ok(state) = read_symlink_each_state(&path) else {
            continue;
        };
        if state.group.as_deref() != Some(group) || !state.links.iter().all(link_confirmed_gone) {
            continue;
        }
        if let Err(err) = file::remove_file(&path) {
            warn!(
                "files: failed to remove dotfiles state {}: {err}",
                path.display_user()
            );
        }
    }
}

/// Whether `link`'s target is confirmed not to be that link: absent, not a link, or a link
/// elsewhere. A path that cannot be inspected is not confirmed, so its record stays.
fn link_confirmed_gone(link: &ManagedLink) -> bool {
    match std::fs::symlink_metadata(&link.target) {
        Err(err) => err.kind() == std::io::ErrorKind::NotFound,
        Ok(_) if !file::is_symlink_or_junction(&link.target) => true,
        Ok(_) => {
            std::fs::read_link(&link.target).is_ok() && !link_points_to(&link.source, &link.target)
        }
    }
}

fn target_state_path(req: &FileRequest) -> PathBuf {
    let target = lexical_normalize(&req.target);
    let dir = dirs::STATE.join("dotfiles").join("targets");
    let path = dir.join(format!("{}.toml", hash_to_str(&target.as_path())));
    if cfg!(windows) && !path.exists() {
        // as for `symlink_each_state_path`: the record of another casing of the target is its
        if let Some(other) = state_files(&dir).find(|other| {
            read_target_state(other).is_ok_and(|state| same_path_any_case(&state.target, &target))
        }) {
            return other;
        }
    }
    path
}

fn read_target_state(path: &Path) -> Result<TargetState> {
    file::read_to_string(path)
        .and_then(|contents| toml::from_str::<TargetState>(&contents).map_err(Into::into))
}

/// The record for `req`'s target. A missing, unreadable, or foreign record
/// proves nothing, so it reads as no record at all.
fn load_target_state(req: &FileRequest) -> Option<TargetState> {
    let path = target_state_path(req);
    if !path.exists() {
        return None;
    }
    let state = match read_target_state(&path) {
        Ok(mut state) => {
            let target = lexical_normalize(&req.target);
            if state.target != target && same_path_any_case(&state.target, &target) {
                // found under another casing of the target: the directories it records are
                // the target's ancestors, spelled as the target now is
                for dir in &mut state.created_dirs {
                    if let Some(ancestor) = target
                        .ancestors()
                        .find(|ancestor| same_path_any_case(ancestor, dir))
                    {
                        *dir = ancestor.to_path_buf();
                    }
                }
                state.target = target;
            }
            state
        }
        Err(err) => {
            warn!(
                "files: failed to read dotfiles state {}: {err}",
                path.display_user()
            );
            return None;
        }
    };
    if state.version == TARGET_STATE_VERSION
        && lexical_normalize(&state.target) == lexical_normalize(&req.target)
    {
        Some(state)
    } else {
        warn!(
            "files: ignoring invalid dotfiles state {}",
            path.display_user()
        );
        None
    }
}

/// Record `content` as what mise last wrote to `req`'s target. A record that
/// cannot be written only costs a later `--force`, so it warns.
fn save_target_state(req: &FileRequest, content: &str) {
    save_target_digest(req, content_digest(content));
}

fn save_target_digest(req: &FileRequest, digest: String) {
    update_target_state(req, |state| state.content_digest = Some(digest));
}

/// Add `created` to the directories recorded as mise's for `req`'s target,
/// keeping those recorded by earlier applies. A record that cannot be written
/// only leaves the directories in place later, so it warns.
fn record_created_dirs(req: &FileRequest, created: &[PathBuf]) {
    if created.is_empty() {
        return;
    }
    update_target_state(req, |state| {
        for dir in created {
            if !state.created_dirs.contains(dir) {
                state.created_dirs.push(dir.clone());
            }
        }
    });
}

fn update_target_state(req: &FileRequest, update: impl FnOnce(&mut TargetState)) {
    let path = target_state_path(req);
    let mut state = load_target_state(req).unwrap_or_default();
    state.version = TARGET_STATE_VERSION;
    state.target = lexical_normalize(&req.target);
    update(&mut state);
    let result = (|| -> Result<()> {
        file::create_dir_all(path.parent().expect("dotfiles state parent"))?;
        file::write_atomic(&path, toml::to_string_pretty(&state)?)
    })();
    if let Err(err) = result {
        warn!(
            "files: failed to write dotfiles state {}: {err}",
            path.display_user()
        );
    }
}

fn remove_target_state(req: &FileRequest) -> Result<()> {
    let path = target_state_path(req);
    if path.exists() {
        file::remove_file(path)?;
    }
    Ok(())
}

/// Whether mise records the directories it creates for `req`: entries whose
/// target is a single file or link. Entries that walk a source directory
/// share their target with unmanaged files, permissions-only entries never
/// create or remove theirs, and absent entries create nothing (they prune
/// from a record an earlier entry for the same target left; see
/// [`removal_created_dirs`]).
fn records_created_dirs(req: &FileRequest) -> bool {
    match req.mode {
        FileMode::Symlink | FileMode::Template | FileMode::Content | FileMode::Fnox => true,
        FileMode::Copy => !req.source.is_dir(),
        FileMode::SymlinkEach | FileMode::Track | FileMode::Permissions | FileMode::Absent => false,
    }
}

/// The directories removing `target` may take with it: the `created` ones in
/// an unbroken run upward from its parent, deepest first. A directory that is
/// already gone (an earlier removal took it) holds nothing, so the run passes
/// over it. Only directories strictly inside `home` qualify: `home` itself,
/// everything above it, and everything outside it (such as `/opt/app` for a
/// target `/opt/app/file`) may be shared with other software, so they stay
/// even when mise created them. The user's own home directory stays too when
/// `MISE_TILDE_HOME` puts it inside `home`.
fn created_dirs_to_prune(target: &Path, created: &[PathBuf], home: &Path) -> Vec<PathBuf> {
    let mut chain = vec![];
    for dir in target.ancestors().skip(1) {
        if dir == home || dir == *dirs::HOME || !dir.starts_with(home) {
            break;
        }
        if created.iter().any(|c| c == dir) {
            chain.push(dir.to_path_buf());
        } else if dir.exists() || dir.is_symlink() {
            break;
        }
    }
    chain
}

/// Remove the empty directories of `chain` (deepest first), stopping at the
/// first one that holds anything, is not a directory, or is `claimed` by
/// another entry. One already gone, taken by an earlier walk, is passed
/// over. The chain is checked against `home` by path only, so a symlinked
/// ancestor (`~/.config -> /opt/config`) can put a directory physically
/// outside home: the walk stops there and gives the directory up, since
/// mise will never remove it. Returns what was removed or given up, which
/// the records drop.
fn remove_created_dirs(chain: &[PathBuf], claimed: &HashSet<PathBuf>, home: &Path) -> Vec<PathBuf> {
    use std::io::ErrorKind;
    // Best effort: the targets are already gone, so a directory that cannot
    // be removed only stays behind. It stays in the record too, so a later
    // removal retries it.
    let give_up = |dir: &Path, err: std::io::Error| {
        if matches!(
            err.kind(),
            ErrorKind::NotFound | ErrorKind::DirectoryNotEmpty
        ) {
            // something else removed it or wrote into it meanwhile
            debug!("files: keeping {}: {err}", dir.display_user());
        } else {
            warn!(
                "files: cannot remove empty directory {}: {err}",
                dir.display_user()
            );
        }
    };
    let physical_home = std::fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
    let mut settled = vec![];
    for dir in chain {
        match std::fs::symlink_metadata(dir) {
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => {
                give_up(dir, err);
                break;
            }
            Ok(metadata) if !metadata.is_dir() => break,
            Ok(_) => {}
        }
        let physical = match std::fs::canonicalize(dir) {
            Ok(physical) => physical,
            Err(err) => {
                give_up(dir, err);
                break;
            }
        };
        if physical == physical_home || !physical.starts_with(&physical_home) {
            debug!(
                "files: keeping {}: it is {}, outside the home directory",
                dir.display_user(),
                physical.display()
            );
            settled.push(dir.clone());
            break;
        }
        // Check and remove the resolved path that passed the home check, so
        // an ancestor swapped for a symlink afterwards cannot redirect them.
        // The journal and records keep the path as the user sees it.
        // `remove_dir` only removes an empty directory, so a remaining race
        // can at worst remove an empty directory that is inside home.
        if claimed.contains(dir) {
            break;
        }
        match physical.read_dir() {
            Ok(mut entries) => {
                if entries.next().is_some() {
                    break;
                }
            }
            Err(err) => {
                give_up(dir, err);
                break;
            }
        }
        debug!("files: removing empty directory {}", dir.display_user());
        if let Err(err) = std::fs::remove_dir(&physical) {
            give_up(dir, err);
            break;
        }
        settled.push(dir.clone());
    }
    settled
}

/// The directories recorded as created for `req`'s target, if its kind
/// records them.
fn recorded_created_dirs(req: &FileRequest) -> Vec<PathBuf> {
    if !records_created_dirs(req) {
        return vec![];
    }
    load_target_state(req)
        .map(|state| state.created_dirs)
        .unwrap_or_default()
}

/// The recorded directories an apply that removes `req`'s target may prune.
/// Records are keyed by target, so an absent entry finds the one a copy,
/// symlink, template, or content entry left for the same path.
fn removal_created_dirs(req: &FileRequest) -> Vec<PathBuf> {
    if req.mode == FileMode::Absent {
        load_target_state(req)
            .map(|state| state.created_dirs)
            .unwrap_or_default()
    } else {
        recorded_created_dirs(req)
    }
}

/// Whether the record for `req`'s already-removed target still lists a
/// directory mise created that is there to prune.
fn has_leftover_created_dirs(req: &FileRequest) -> bool {
    created_dirs_to_prune(&req.target, &removal_created_dirs(req), &dirs::TILDE_HOME)
        .iter()
        .any(|dir| dir.is_dir())
}

/// The pruning pass for a run: the targets it removed, and the converged
/// ones whose leftover directories it retries, each with its record.
fn prune_after_apply<'a>(removed: impl IntoIterator<Item = &'a FileRequest>, plan: &ApplyPlan<'a>) {
    let removals = removed
        .into_iter()
        .chain(plan.prune_leftovers.iter().copied())
        .map(|req| {
            if plan.prune_leftovers.iter().any(|r| std::ptr::eq(*r, req)) {
                debug!(
                    "files: retrying the directories created for {}",
                    req.target.display_user()
                );
            }
            (req, removal_created_dirs(req))
        })
        .collect::<Vec<_>>();
    prune_created_dirs(&removals, &plan.claimed_dirs, &dirs::TILDE_HOME, true);
}

/// Whether this apply of `req` removes its target.
fn apply_removes_target(req: &FileRequest, rendered: Option<&str>) -> bool {
    req.mode == FileMode::Absent || removes_target(req, rendered)
}

/// Remove the directories mise created for targets it has just removed,
/// each paired with its recorded directories. This runs once every target
/// of the batch is gone, and each walk counts the directories recorded by
/// any of them: only the first entry written into a new directory records
/// it, so a directory shared by sibling targets still goes, whatever order
/// they were removed in. Each walk is journaled on its own. With
/// `update_records`, the removed directories are dropped from the records
/// that held them, which stay for the ownership evidence they hold.
///
/// This never fails: the targets are already removed, and an error here
/// would skip the steps after it while the next apply saw the targets as
/// converged. A directory that cannot be removed is warned about and stays
/// in its record, so a later removal retries it.
fn prune_created_dirs(
    removals: &[(&FileRequest, Vec<PathBuf>)],
    claimed: &HashSet<PathBuf>,
    home: &Path,
    update_records: bool,
) {
    let created = removals
        .iter()
        .flat_map(|(_, dirs)| dirs.iter().cloned())
        .unique()
        .collect::<Vec<_>>();
    if created.is_empty() {
        return;
    }
    for (req, _) in removals
        .iter()
        .sorted_by_key(|(req, _)| std::cmp::Reverse(req.target.components().count()))
    {
        let chain = created_dirs_to_prune(&req.target, &created, home);
        if !chain.iter().any(|dir| dir.is_dir()) {
            continue;
        }
        let holders = removals
            .iter()
            .filter(|(_, dirs)| update_records && dirs.iter().any(|dir| chain.contains(dir)))
            .map(|(holder, _)| *holder)
            .collect::<Vec<_>>();
        // the directories and the records that list them change together
        let paths = chain
            .iter()
            .map(|dir| (dir.clone(), Capture::Shallow))
            .chain(
                holders
                    .iter()
                    .map(|holder| (target_state_path(holder), Capture::Full)),
            )
            .collect::<Vec<_>>();
        // nothing is removed without its write-ahead record
        let pending = match journal::begin_changes_with(DOTFILES_PART, &req.target_raw, paths) {
            Ok(pending) => pending,
            Err(err) => {
                warn!(
                    "files: keeping the directories created for {}: {err:#}",
                    req.target.display_user()
                );
                continue;
            }
        };
        let settled = remove_created_dirs(&chain, claimed, home);
        if !settled.is_empty() {
            for holder in &holders {
                update_target_state(holder, |state| {
                    state.created_dirs.retain(|dir| !settled.contains(dir));
                });
            }
        }
        journal::commit_changes(pending);
    }
}

/// The recorded directories a removal of `req`'s target may take with it,
/// deepest first, for dry runs.
fn prunable_created_dirs(req: &FileRequest) -> Vec<PathBuf> {
    created_dirs_to_prune(&req.target, &recorded_created_dirs(req), &dirs::TILDE_HOME)
}

/// Directories other entries need to stay: their targets, and for entries
/// that walk a source directory every directory their files go in. An absent
/// entry needs nothing.
fn claimed_dirs<'a>(
    requests: impl IntoIterator<Item = &'a FileRequest>,
) -> Result<HashSet<PathBuf>> {
    let mut out = HashSet::new();
    for req in requests {
        if req.mode == FileMode::Absent {
            continue;
        }
        if matches!(req.mode, FileMode::Copy | FileMode::SymlinkEach) && req.source.is_dir() {
            out.extend(needed_dirs(req)?);
        }
        out.insert(req.target.clone());
    }
    Ok(out)
}

fn content_digest(content: &str) -> String {
    hash_sha256_to_str(content)
}

/// Whether the target of a copy or template entry was edited since mise last
/// wrote it, by the check behind the marks and warnings of an apply; `None` for
/// the other modes. `rendered` is what a template writes now, when it was
/// rendered. A directory copy is edited when one of its files is, and unchanged
/// only when all that exist are.
fn last_write(req: &FileRequest, rendered: Option<&str>) -> Option<LastWrite> {
    if !matches!(req.mode, FileMode::Copy | FileMode::Template) {
        return None;
    }
    // as in `check`: nothing is read for root behind a link others control
    if !untrusted_parent(req).is_ok_and(|reason| reason.is_none()) {
        return Some(LastWrite::Unknown);
    }
    if req.mode == FileMode::Template {
        return Some(template_last_write(req, rendered));
    }
    let files = copy_last_writes(req);
    let any = |wanted| files.iter().any(|(_, _, found)| *found == wanted);
    Some(if any(LastWrite::Edited) {
        LastWrite::Edited
    } else if files.is_empty() || any(LastWrite::Unknown) {
        LastWrite::Unknown
    } else {
        LastWrite::Unchanged
    })
}

/// How a template's target compares with what mise last wrote there. One that
/// already holds what it renders now has no edit an apply would lose.
fn template_last_write(req: &FileRequest, rendered: Option<&str>) -> LastWrite {
    // what is seen through a link that apply replaces is not the target
    if outgrown_links(req).is_ok_and(|links| is_beneath(&req.target, &links)) {
        return LastWrite::Unknown;
    }
    let recorded = load_target_state(req).and_then(|state| state.content_digest);
    match LastWrite::of(&req.target, recorded.as_deref()) {
        LastWrite::Edited
            if rendered.is_some_and(|rendered| {
                LastWrite::of(&req.target, Some(&content_digest(rendered))) == LastWrite::Unchanged
            }) =>
        {
            LastWrite::Unchanged
        }
        last_write => last_write,
    }
}

/// Warn before an apply replaces a template target that differs from what mise
/// last wrote there, so the edit can be moved into the source first. Without a
/// record nothing is known about the file, so it stays quiet.
fn warn_if_template_target_edited(req: &FileRequest, rendered: &str) {
    if template_last_write(req, Some(rendered)) == LastWrite::Edited {
        warn!(
            "files: {} was edited since mise last wrote it; applying overwrites the edit. Move it into {} to keep it",
            req.target.display_user(),
            req.source.display_user()
        );
    }
}

/// Record the digest of the file a single-file copy just wrote, so a later
/// apply can tell an edit of the copy from what mise wrote. A record that
/// cannot be written only costs the warning, so it warns.
fn save_copy_state(req: &FileRequest) {
    // a grouped file is recorded by its group too, which takes precedence;
    // this record follows every apply, so it stays current if the copy later
    // joins a group that has no record of it
    let hash = |path: &Path| mise_util::hash::file_hash_sha256(path, None);
    // a mode such as `0200` keeps the copy from being read back
    if let Ok(digest) = hash(&req.target).or_else(|_| hash(&req.source)) {
        save_target_digest(req, digest);
    }
}

/// What a record says mise put at a path of a copy entry.
enum CopyRecord {
    Digest(String),
    /// a recreated symlink, by its text
    Link(PathBuf),
}

/// What mise last wrote to the files of a copy entry, by target: the entry's
/// own record for a single file, and for a directory or an entry of a dotfile
/// group what was deployed.
fn copy_records(req: &FileRequest) -> HashMap<PathBuf, CopyRecord> {
    let mut records = HashMap::new();
    let deployed = match &req.group {
        Some(group) => crate::dotfile_groups::load_record(group).map(|record| record.paths),
        None => crate::copied_dirs::recorded(req),
    };
    for path in deployed.unwrap_or_default() {
        if let Some(digest) = path.digest {
            records.insert(path.target, CopyRecord::Digest(digest));
        } else if let Some(text) = path.link_text {
            records.insert(path.target, CopyRecord::Link(text));
        }
    }
    // a single file's own record follows every apply, grouped or not, so it is
    // the latest write; a group's record can be older when the copy spent time
    // in another group, so it only covers what has no record of its own
    if !req.source.is_dir()
        && let Some(digest) = load_target_state(req).and_then(|state| state.content_digest)
    {
        records.insert(req.target.clone(), CopyRecord::Digest(digest));
    }
    records
}

/// How each file a copy entry has in place compares with what mise last wrote
/// there, as (source, target, result). Empty when mise has no record at all. A
/// file that already matches its source holds no edit an apply would lose.
fn copy_last_writes(req: &FileRequest) -> Vec<(PathBuf, PathBuf, LastWrite)> {
    let recorded = copy_records(req);
    if recorded.is_empty() {
        return vec![];
    }
    let pairs = if req.source.is_dir() {
        walk_source_files(req).unwrap_or_default()
    } else {
        vec![(req.source.clone(), req.target.clone())]
    };
    let hash = |path: &Path| mise_util::hash::file_hash_sha256(path, None).ok();
    let outgrown = outgrown_links(req).unwrap_or_default();
    pairs
        .into_iter()
        // what is seen through a link that apply replaces is not in place, and
        // a path that cannot be read may well be
        .filter(|(_, target)| {
            !is_beneath(target, &outgrown)
                && !target
                    .symlink_metadata()
                    .is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound)
        })
        .map(|(source, target)| {
            // root reads nothing behind a link another user could have made
            if !crate::managed_files::untrusted_parent_as_root(&target)
                .is_ok_and(|reason| reason.is_none())
            {
                return (source, target, LastWrite::Unknown);
            }
            // a link that is already as the source wants it loses nothing
            if req.source.is_dir()
                && let Ok(CopyKind::Link(text)) = copy_kind(req, &source)
                && link_holds(&target, &text)
            {
                return (source, target, LastWrite::Unchanged);
            }
            let record = recorded.get(&target).or_else(|| {
                // a record keeps the spelling of an earlier apply, and the file system may
                // ignore case
                recorded
                    .iter()
                    .find(|(path, _)| {
                        cfg!(windows) && same_path_any_case(path, &target)
                            || crate::dotfile_groups::is_respelled(path, &target)
                    })
                    .map(|(_, record)| record)
            });
            let last_write = match record {
                Some(CopyRecord::Link(text)) if link_holds(&target, text) => LastWrite::Unchanged,
                Some(CopyRecord::Digest(digest)) => LastWrite::of(&target, Some(digest)),
                _ => LastWrite::Unknown,
            };
            // a recorded file that already holds what the source now has loses
            // nothing, unless the copy puts a link in its place
            let last_write = if record.is_some()
                && last_write != LastWrite::Unchanged
                && (!req.source.is_dir()
                    || matches!(copy_kind(req, &source), Ok(CopyKind::Content)))
                && LastWrite::of(&target, hash(&source).as_deref()) == LastWrite::Unchanged
            {
                LastWrite::Unchanged
            } else {
                last_write
            };
            (source, target, last_write)
        })
        .collect()
}

/// The files of a copy entry that an apply would overwrite although they no
/// longer hold what mise last wrote there, as (source, target). A file mise
/// has no record of is not one of them, and neither is one that already
/// matches its source, which loses nothing.
fn edited_copy_targets(req: &FileRequest) -> Vec<(PathBuf, PathBuf)> {
    if req.mode != FileMode::Copy || !req.source.exists() {
        return vec![];
    }
    copy_last_writes(req)
        .into_iter()
        .filter(|(_, _, last_write)| *last_write == LastWrite::Edited)
        .map(|(source, target, _)| (source, target))
        .collect()
}

/// Warn before an apply replaces copies that were edited since mise wrote them.
fn warn_if_copy_targets_edited(req: &FileRequest) {
    for (source, target) in edited_copy_targets(req) {
        warn!(
            "files: {} was edited since mise last wrote it; applying overwrites the edit. Move it into {} to keep it",
            target.display_user(),
            source.display_user()
        );
    }
}

/// Whether the record already holds `rendered` as the target's content.
fn target_state_matches(req: &FileRequest, rendered: &str) -> bool {
    load_target_state(req)
        .and_then(|state| state.content_digest)
        .is_some_and(|digest| digest == content_digest(rendered))
}

/// Empty means nothing but whitespace, so a template that leaves a stray
/// newline between `{% if %}` blocks still counts.
fn renders_empty(rendered: &str) -> bool {
    rendered.trim().is_empty()
}

/// Whether applying `req` with this render removes its target instead of
/// writing it.
pub fn removes_target(req: &FileRequest, rendered: Option<&str>) -> bool {
    req.mode == FileMode::Template && req.remove_empty && rendered.is_some_and(renders_empty)
}

/// Classify the target of a template that rendered empty. Only an empty file
/// or one still holding exactly what mise last wrote is mise's to remove;
/// anything else may hold a user's edits.
fn empty_render_target(req: &FileRequest) -> Result<EmptyRenderTarget> {
    let target = &req.target;
    if is_beneath(target, &outgrown_links(req)?) {
        return Ok(EmptyRenderTarget::Absent);
    }
    if target.is_symlink() {
        return Ok(EmptyRenderTarget::Conflict("it is a symlink"));
    }
    if !target.exists() {
        return Ok(EmptyRenderTarget::Absent);
    }
    if target.is_dir() {
        return Ok(EmptyRenderTarget::Conflict("it is a directory"));
    }
    // ownership cannot be proven without reading the content (a template
    // written with `permissions = "0200"`, say), so only --force removes it
    let Ok(current) = file::read(target) else {
        return Ok(EmptyRenderTarget::Conflict(
            "it cannot be read to confirm mise wrote it",
        ));
    };
    let owned = match str::from_utf8(&current) {
        Ok(current) => renders_empty(current) || target_state_matches(req, current),
        // mise only writes rendered text, so non-UTF-8 content is not its own
        Err(_) => false,
    };
    Ok(if owned {
        EmptyRenderTarget::Owned
    } else {
        EmptyRenderTarget::Conflict("it changed since mise last wrote it")
    })
}

/// Whether `target` is a link to `source`, by whatever path its text gets there.
pub fn link_points_to(source: &Path, target: &Path) -> bool {
    if !target.is_symlink() {
        return false;
    }
    std::fs::read_link(target).is_ok_and(|dest| {
        dest == source
            || points_at_same_file(target, source)
            || if dest.is_absolute() {
                // a record found under another casing of the source is read in the current
                // one (see `respell_symlink_each_state`), while the link keeps the old one.
                // The link may also name a source that is gone by another path to it
                same_source_location(&dest, source)
            } else {
                // the kernel resolves a relative link from the directory the
                // link physically sits in, so its text is read from there too:
                // read from the configured spelling, a link in a symlinked
                // directory could seem to reach a source it does not
                resolve_relative_link(target, &dest)
                    .is_some_and(|resolved| same_path_any_case(&resolved, &physical_path(source)))
            }
    })
}

/// Whether two source paths name the same place, such as a checkout and a
/// directory link to it: which one a config is loaded through depends on
/// where mise runs.
fn same_source_location(a: &Path, b: &Path) -> bool {
    a == b || same_path_any_case(&physical_path(a), &physical_path(b))
}

/// Where a link at `target` holding the relative `dest` physically leads,
/// stepping through `dest` from the link's canonical directory as the
/// kernel does (see [`walk_physical`]).
fn resolve_relative_link(target: &Path, dest: &Path) -> Option<PathBuf> {
    walk_physical(target.parent()?.canonicalize().ok()?, dest)
}

/// Where `path` physically is, without requiring it to exist (so a deleted
/// file or a dangling link still has a location). Its own last component is
/// not followed: a source that is a symlink is the link, not what it names.
fn physical_path(path: &Path) -> PathBuf {
    walk_physical(PathBuf::new(), path).unwrap_or_else(|| lexical_normalize(path))
}

/// Append `path` to `base` a component at a time, resolving every directory
/// on the way before a later `..` steps out of it: `alias/../x` climbs out
/// of wherever `alias` really leads, so collapsing it lexically first could
/// name a different file. A component that does not exist cannot be a
/// symlink and is kept as written; a dangling one in the middle has no
/// location at all.
fn walk_physical(mut cur: PathBuf, path: &Path) -> Option<PathBuf> {
    use std::path::Component;
    let components = path.components().collect::<Vec<_>>();
    for (i, component) in components.iter().enumerate() {
        match component {
            Component::Prefix(_) | Component::RootDir => cur.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                cur.pop();
            }
            Component::Normal(name) => {
                cur.push(name);
                if i + 1 < components.len() {
                    match cur.canonicalize() {
                        Ok(canonical) => cur = canonical,
                        Err(_) if std::fs::symlink_metadata(&cur).is_err() => {}
                        Err(_) => return None,
                    }
                }
            }
        }
    }
    Some(cur)
}

fn tracked_stale_links(state: &SymlinkEachState, desired: &SymlinkEachState) -> Vec<PathBuf> {
    let desired = desired
        .links
        .iter()
        .map(|link| (&link.target, &link.source))
        .collect::<std::collections::HashMap<_, _>>();
    state
        .links
        .iter()
        .filter(|link| {
            desired
                .get(&link.target)
                .is_none_or(|source| **source != link.source)
                && link_points_to(&link.source, &link.target)
        })
        .map(|link| link.target.clone())
        .collect()
}

/// The source-relative path a symlink found at `rel` under an entry's target
/// would have been deployed from. Without `dot_prefix` the two are the same
/// path. With it, `.bashrc` could come from `dot-bashrc` or `.bashrc`, so the
/// link's own destination decides, and a link into neither is not the entry's.
fn linked_source_rel(req: &FileRequest, link: &Path, rel: &Path, dest: &Path) -> Option<PathBuf> {
    if !req.dot_prefix {
        return Some(rel.to_path_buf());
    }
    // a relative destination is read from where the link physically sits,
    // as the kernel reads it (see `link_points_to`)
    let (dest, source) = if dest.is_absolute() {
        (lexical_normalize(dest), lexical_normalize(&req.source))
    } else {
        // the source directory itself may be a symlink, which a link
        // resolved physically has already stepped through
        let source = req
            .source
            .canonicalize()
            .unwrap_or_else(|_| physical_path(&req.source));
        (resolve_relative_link(link, dest)?, source)
    };
    let source_rel = dest.strip_prefix(source).ok()?.to_path_buf();
    (target_rel(req, &source_rel) == rel).then_some(source_rel)
}

/// Whether a link's destination names `expected`, even when `expected` no
/// longer exists. Compared as paths, so the `.` in a source like
/// `/dotfiles/.` doesn't have to match character for character; a relative
/// destination (`relative` or `dotfiles.relative_symlinks`) is resolved from
/// where the link physically sits, like [`link_points_to`] does.
fn link_points_at(link: &Path, dest: &Path, expected: &Path) -> bool {
    dest == expected
        || if dest.is_absolute() {
            lexical_normalize(dest) == lexical_normalize(expected)
        } else {
            resolve_relative_link(link, dest)
                .is_some_and(|resolved| resolved == physical_path(expected))
        }
}

/// Legacy ownership discovery for installations that predate persistent
/// symlink-each state. A successful apply records the exact links it owns, so
/// this unbounded target walk happens at most once per target.
///
/// Group requests never use it: groups postdate the state file, so there is no
/// legacy deployment to discover. Their entries are carved out of the walk
/// with generated excludes, which would make an entry's own pre-existing link
/// (a stow migration) look stale, and every group targeting `~` would pay a
/// full walk of it.
///
/// Windows walks only with `dotfiles.windows_symlinks` on: without it
/// `symlink-each` copies every file and records no state, so a link in the
/// target is not one mise made. With it on, a lost state file must still find
/// the links whose sources are gone, or apply records an empty state and
/// unapply no longer knows about them.
fn legacy_stale_links(req: &FileRequest) -> Result<Vec<PathBuf>> {
    if (cfg!(windows) && !windows_symlinks())
        || req.group.is_some()
        || !req.target.is_dir()
        || req.target.is_symlink()
    {
        return Ok(vec![]);
    }
    let mut out = vec![];
    for entry in walkdir::WalkDir::new(&req.target).sort_by_file_name() {
        // a path we can't read shouldn't fail the whole entry — the links we
        // can see are still worth pruning
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                debug!("files: walking {}: {err}", req.target.display_user());
                continue;
            }
        };
        if !entry.file_type().is_symlink() {
            continue;
        }
        let dest = match std::fs::read_link(entry.path()) {
            Ok(dest) => dest,
            Err(err) => {
                debug!("files: reading {}: {err}", entry.path().display_user());
                continue;
            }
        };
        let Ok(rel) = entry.path().strip_prefix(&req.target) else {
            continue;
        };
        let Some(source_rel) = linked_source_rel(req, entry.path(), rel, &dest) else {
            continue;
        };
        let expected = req.source.join(&source_rel);
        if link_points_at(entry.path(), &dest, &expected)
            // a dangling link in the source is still a source entry the walk deploys
            && (std::fs::symlink_metadata(&expected).is_err()
                || is_excluded(&source_rel, &req.exclude))
        {
            out.push(entry.path().to_path_buf());
        }
    }
    Ok(out)
}

/// Links recorded for this target that are no longer desired. Persistent
/// ownership state keeps this proportional to the managed source tree instead
/// of recursively walking a shared target such as the user's home directory.
///
/// A link beneath a directory link of the user's is not one: removing it would reach into
/// wherever that link points.
pub(crate) fn stale_links(req: &FileRequest) -> Result<Vec<PathBuf>> {
    let stale = match load_symlink_each_state(req) {
        LoadedSymlinkEachState::Present(state) => {
            tracked_stale_links(&state, &desired_symlink_each_state(req)?)
        }
        LoadedSymlinkEachState::Missing | LoadedSymlinkEachState::Invalid => {
            legacy_stale_links(req)?
        }
    };
    Ok(stale
        .into_iter()
        .filter(|path| req.selects(path) && !beneath_dir_link(path, &req.target))
        .collect())
}

/// Whether a directory link lies between `root` and `path`, so that removing `path` would reach
/// into wherever the link points. A link at `root` itself, or above it, is not counted.
fn beneath_dir_link(path: &Path, root: &Path) -> bool {
    path.ancestors()
        .skip(1)
        .take_while(|dir| *dir != root && dir.starts_with(root))
        .any(file::is_symlink_or_junction)
}

fn symlink_each_state_needs_update(req: &FileRequest) -> Result<bool> {
    if cfg!(windows) && !windows_symlinks() {
        return Ok(false);
    }
    let desired = applied_symlink_each_state(req)?;
    Ok(!matches!(
        load_symlink_each_state(req),
        LoadedSymlinkEachState::Present(state) if state == desired
    ))
}

/// Compiled once here so a typo is reported against the entry that wrote
/// it, not on every walk of the source (or of a tracked directory).
/// Compiles a per-entry `exclude` or `include` list, or names the first
/// pattern that will not parse.
///
/// **A list that does not compile is an error, never a shorter list.**
/// Dropping a bad pattern fails open in both directions: a shorter
/// `exclude` captures files the user asked to leave out, and a shorter
/// `include` — or an empty one — captures the whole tree the user asked
/// to narrow. Neither is something to warn about and carry on from.
fn compile_patterns(
    key: &str,
    patterns: Option<Vec<String>>,
) -> std::result::Result<Option<Vec<glob::Pattern>>, String> {
    let Some(patterns) = patterns else {
        return Ok(None);
    };
    let mut compiled = vec![];
    for pattern in patterns {
        match glob::Pattern::new(&pattern) {
            Ok(pattern) => compiled.push(pattern),
            Err(err) => return Err(format!("invalid {key} pattern '{pattern}': {err}")),
        }
    }
    Ok(Some(compiled))
}

/// The body of a per-entry `include`/`exclude` pattern that starts at the
/// entry root, or `None` if it does not.
///
/// **A leading `/` anchors a pattern to the root, as in gitignore, and
/// the root is not part of the relative path it is matched against.**
/// `/rules/*.md` means `rules/*.md` and `/cache` means `cache` at the top
/// only. Left as written, the root can never match, so `exclude =
/// ["/cache"]` excludes nothing while the walk still descends into
/// `cache`. [`is_excluded`] and the walk's pruner both read patterns
/// through this, so the two cannot disagree about it; compilation keeps
/// the pattern as written, because it is recorded and shared that way.
///
/// On Windows a backslash separates too, as it does for the glob matcher.
pub(crate) fn rooted_pattern(pattern: &str) -> Option<&str> {
    let mut chars = pattern.chars();
    chars
        .next()
        .filter(|c| std::path::is_separator(*c))
        .map(|_| chars.as_str())
}

/// An entry's own `exclude` list plus the `dotfiles.exclude` setting, which
/// applies to every directory mise walks to deploy it. Both only skip paths,
/// so an entry adds to the setting and cannot undo it. Tracked directories do
/// not take it: `[history] exclude` is their global list.
pub fn with_global_exclude(mode: FileMode, mut exclude: Vec<glob::Pattern>) -> Vec<glob::Pattern> {
    if !matches!(mode, FileMode::SymlinkEach | FileMode::Copy) {
        return exclude;
    }
    for pattern in &Settings::get().dotfiles.exclude {
        match glob::Pattern::new(pattern) {
            Ok(pattern) if exclude.contains(&pattern) => {}
            Ok(pattern) => exclude.push(pattern),
            Err(err) => {
                warn_once!("dotfiles.exclude: invalid pattern '{pattern}', ignoring it: {err}");
            }
        }
    }
    exclude
}

/// The capture of a live directory into the source of the entry or group that
/// deploys it, which leaves out what applying would not bring back.
///
/// Every path is judged by the entry that deploys it. That is the request the
/// directory is captured for, or another entry of the same group whose target
/// lies in the directory: its own `exclude` list applies beneath that target.
/// An entry that deploys from a file the capture does not write keeps its live
/// one, which may hold an edit its source does not.
pub struct DirectoryCapture<'a> {
    request: &'a FileRequest,
    nested: Vec<&'a FileRequest>,
    /// the nested entries that walk a directory of the source, outermost first
    walking: Vec<&'a FileRequest>,
    /// the live path and the source of each nested entry whose source a capture
    /// writes, relative to `live` and `stored`, outermost first
    captured: Vec<(PathBuf, PathBuf)>,
    live: &'a Path,
    stored: &'a Path,
    /// see [`Self::respelled`]
    respelled: Vec<(PathBuf, PathBuf)>,
}

impl<'a> DirectoryCapture<'a> {
    /// `live` is captured as `stored`, the source of `request` or a directory
    /// in it. `managed` holds every active request.
    pub fn new(
        request: &'a FileRequest,
        managed: &'a [FileRequest],
        live: &'a Path,
        stored: &'a Path,
    ) -> Self {
        let nested: Vec<_> = managed
            .iter()
            .filter(|other| {
                other.group.is_some()
                    && other.group == request.group
                    && other.target != live
                    && other.target.starts_with(live)
            })
            .collect();
        let mut capture = Self {
            request,
            nested,
            walking: vec![],
            captured: vec![],
            live,
            stored,
            respelled: vec![],
        };
        let walking = capture
            .nested
            .iter()
            .copied()
            .filter(|entry| matches!(entry.mode, FileMode::SymlinkEach | FileMode::Copy))
            .sorted_by_key(|entry| entry.target.components().count())
            .collect_vec();
        for entry in walking {
            // this looks at the entries around it, which are in the list by now
            if capture.captures_source_of(entry) {
                capture.walking.push(entry);
            }
        }
        capture.captured = capture.captured_entries();
        capture.respelled = capture.plan_respelled();
        capture
    }

    /// The excluded paths an existing source holds, relative to it, which
    /// replacing it must not lose. An excluded directory stands for everything
    /// beneath it.
    pub fn excluded_in_source(&self) -> Result<Vec<PathBuf>> {
        Ok(self.split(self.stored, true)?.0)
    }

    /// The excluded paths the source holds right after a capture, which belong
    /// in the live directory. Their names are still the live ones.
    pub fn excluded_from_capture(&self) -> Result<Vec<PathBuf>> {
        Ok(self.split(self.stored, false)?.0)
    }

    /// Whether a capture of single files leaves `rel`, in the live directory,
    /// where it is. It would be stored as `stored`. See [`Self::split`].
    pub fn leaves_out(&self, rel: &Path, stored: &Path, is_dir: bool) -> Result<bool> {
        let live = self.live.join(rel);
        let entry_inside = |e: &&FileRequest| e.target != live && e.target.starts_with(&live);
        if is_dir && self.nested.iter().any(entry_inside) {
            return Ok(false);
        }
        Ok(self.excludes(rel, &live)? || self.excludes(stored, &live)?)
    }

    /// Where the source holds, or would hold, the path `rel` in the live
    /// directory: the opposite of [`Self::live_path`].
    pub fn stored_path(&self, rel: &Path) -> PathBuf {
        let mut live = PathBuf::new();
        let mut stored = PathBuf::new();
        for name in rel.components() {
            let dotted = self.dot_prefix_in(&self.live.join(&live));
            live.push(name);
            let depth = live.components().count();
            // an entry says how it is spelled, and so does one deeper in it
            let declared = self
                .captured
                .iter()
                .filter(|(entry, _)| *entry == live || dotted && entry.starts_with(&live))
                .map(|(_, source)| source.components().take(depth).collect::<PathBuf>())
                .find(|source| source.parent() == Some(&stored));
            stored = declared.unwrap_or_else(|| {
                stored.join(crate::dotfile_groups::source_rel_for(
                    &self.stored.join(&stored),
                    Path::new(name.as_os_str()),
                    dotted,
                ))
            });
        }
        stored
    }

    /// Whether the live directory holds excluded files and no others.
    pub fn holds_only_excluded(&self) -> Result<bool> {
        let (excluded, others) = self.split(self.live, false)?;
        Ok(!excluded.is_empty() && !others)
    }

    /// The other entries of the group that deploy something now in the live
    /// directory. Applying `request` alone does not write their targets again.
    pub fn deployed_entries(&self) -> Vec<FileRequest> {
        self.nested
            .iter()
            .filter(|entry| {
                self.captures_source_of(entry)
                    && matches!(
                        entry.mode,
                        FileMode::Symlink
                            | FileMode::SymlinkEach
                            | FileMode::Copy
                            | FileMode::Template
                            | FileMode::Content
                    )
                    && entry.target.symlink_metadata().is_ok()
            })
            .map(|entry| (*entry).clone())
            .collect()
    }

    /// The excluded paths in `dir`, which is `live` or `stored`, and whether it
    /// holds a file that is not excluded. The paths in it have the names of the
    /// source with `source_names`, and otherwise those of the live directory.
    fn split(&self, dir: &Path, source_names: bool) -> Result<(Vec<PathBuf>, bool)> {
        let mut excluded = vec![];
        let mut others = false;
        let mut walk = walkdir::WalkDir::new(dir).sort_by_file_name().into_iter();
        while let Some(entry) = walk.next() {
            let entry = entry?;
            let rel = entry.path().strip_prefix(dir)?;
            let is_dir = entry.file_type().is_dir();
            let live = if source_names {
                self.live_path(rel)
            } else {
                self.live.join(rel)
            };
            if !self.excludes(rel, &live)? {
                others |= !is_dir;
                continue;
            }
            let entry_inside = |e: &&FileRequest| e.target != live && e.target.starts_with(&live);
            let source_inside =
                |(_, source): &(PathBuf, PathBuf)| source != rel && source.starts_with(rel);
            if is_dir
                && (self.nested.iter().any(entry_inside)
                    || source_names && self.captured.iter().any(source_inside))
            {
                // another entry deploys something in here, so each path beneath
                // is judged on its own
                continue;
            }
            excluded.push(rel.to_path_buf());
            if is_dir {
                walk.skip_current_dir();
            }
        }
        Ok((excluded, others))
    }

    /// Where the path `rel` in the source deploys to. The entry that declares it
    /// as its source decides, before `dot_prefix` does.
    pub fn live_path(&self, rel: &Path) -> PathBuf {
        let mut live = self.live.to_path_buf();
        let mut source = PathBuf::new();
        for name in rel.components() {
            let name = Path::new(name.as_os_str());
            source.push(name);
            if self.dot_prefix_in(&live) {
                live.push(undotted(name));
            } else {
                live.push(name);
            }
            let mut targets = self
                .captured
                .iter()
                .filter(|(_, declared)| *declared == source)
                .map(|(target, _)| self.live.join(target))
                .peekable();
            if let Some(first) = targets.peek().cloned()
                && !targets.any(|target| target == live)
            {
                live = first;
            }
        }
        live
    }

    /// Whether what deploys to the live directory `dir` has `dot_prefix`: the
    /// innermost entry that walks it, or the request.
    fn dot_prefix_in(&self, dir: &Path) -> bool {
        self.walking
            .iter()
            .rfind(|entry| dir.starts_with(&entry.target))
            .map_or(self.request.dot_prefix, |entry| entry.dot_prefix)
    }

    /// Where an excluded path the source held as `rel` belongs once the source
    /// is replaced. A capture may have stored its directory `dot-name` as
    /// `.name`, and one directory must not be kept under both names.
    pub fn restored_path(&self, rel: &Path) -> Result<PathBuf> {
        let (Some(parent), Some(name)) = (rel.parent(), rel.file_name()) else {
            return Ok(rel.to_path_buf());
        };
        let mut dir = PathBuf::new();
        for component in parent.components() {
            let kept = dir.join(component);
            let other = component.as_os_str().to_str().and_then(|name| {
                name.strip_prefix("dot-")
                    .map(|rest| format!(".{rest}"))
                    .or_else(|| name.strip_prefix('.').map(|rest| format!("dot-{rest}")))
            });
            dir = match other.map(|name| dir.join(name)) {
                Some(other)
                    if self.live_path(&kept) == self.live_path(&other)
                        && !self.stored.join(&kept).is_dir()
                        && self.stored.join(&other).is_dir() =>
                {
                    other
                }
                _ => kept,
            };
        }
        let restored = dir.join(name);
        // a pattern may name the directory as it was spelled
        if self.excludes(&restored, &self.live_path(&restored))? {
            Ok(restored)
        } else {
            Ok(rel.to_path_buf())
        }
    }

    /// Whether `rel`, in the directory or its source, is left out of a capture.
    /// It deploys to `live`.
    fn excludes(&self, rel: &Path, live: &Path) -> Result<bool> {
        let owner = self
            .nested
            .iter()
            .filter(|entry| live.starts_with(&entry.target))
            .max_by_key(|entry| entry.target.components().count());
        if owner.is_some_and(|owner| !self.captures_source_of(owner)) {
            return Ok(true);
        }
        let (request, depth) = match owner {
            Some(owner) if !matches!(owner.mode, FileMode::SymlinkEach | FileMode::Copy) => {
                return Ok(false);
            }
            Some(owner) => (
                *owner,
                owner.target.strip_prefix(self.live)?.components().count(),
            ),
            None => (self.request, 0),
        };
        if rel.components().count() == depth {
            return Ok(false);
        }
        // names are matched as the source holds them: a capture stores them as
        // they are in the live directory, in a `dot_prefix` tree too, until it
        // is respelled
        let prefix = match owner {
            Some(_) => PathBuf::new(),
            None => self
                .stored
                .strip_prefix(&self.request.source)?
                .to_path_buf(),
        };
        let matches = |rel: &Path| {
            let rel = prefix.join(rel.components().skip(depth).collect::<PathBuf>());
            is_excluded(&rel, &request.exclude)
        };
        Ok(matches(rel) || matches(&self.respelled_path(rel)))
    }

    /// Whether capturing the live target of `entry` writes the source it
    /// deploys from. With `dot_prefix` that source may be `dot-name` for a live
    /// `.name` (see [`Self::respelled`]).
    fn captures_source_of(&self, entry: &FileRequest) -> bool {
        // a declared source may be spelled with `..`
        let source = lexical_normalize(&entry.source);
        let (Ok(live), Ok(stored)) = (
            entry.target.strip_prefix(self.live),
            source.strip_prefix(lexical_normalize(self.stored)),
        ) else {
            return false;
        };
        let mut dir = self.live.to_path_buf();
        let mut same_name = |live: &std::ffi::OsStr, stored: &std::ffi::OsStr| {
            let dotted = self.request.dot_prefix || self.dot_prefix_in(&dir);
            dir.push(live);
            live == stored
                || dotted
                    && live
                        .to_str()
                        .and_then(|name| name.strip_prefix('.'))
                        .zip(stored.to_str().and_then(|name| name.strip_prefix("dot-")))
                        .is_some_and(|(live, stored)| live == stored)
        };
        live.components().count() == stored.components().count()
            && live
                .components()
                .zip(stored.components())
                .all(|(live, stored)| same_name(live.as_os_str(), stored.as_os_str()))
    }

    /// A capture stores names as they are in the live directory. These are the
    /// paths in the source to rename, in order, for the entries that deploy
    /// from another spelling of one.
    pub fn respelled(&self) -> &[(PathBuf, PathBuf)] {
        &self.respelled
    }

    fn captured_entries(&self) -> Vec<(PathBuf, PathBuf)> {
        let stored = lexical_normalize(self.stored);
        self.nested
            .iter()
            .filter(|entry| self.captures_source_of(entry))
            .filter_map(|entry| {
                let source = lexical_normalize(&entry.source);
                Some((
                    entry.target.strip_prefix(self.live).ok()?.to_path_buf(),
                    source.strip_prefix(&stored).ok()?.to_path_buf(),
                ))
            })
            .sorted_by_key(|(live, _)| live.components().count())
            .collect()
    }

    /// A directory on the way to an entry's source is renamed as a whole, so
    /// that what else is in it is not left under the other name. When entries
    /// spell the directory they share differently, it is renamed whichever
    /// comes first, and an entry that keeps the other name moves alone.
    fn plan_respelled(&self) -> Vec<(PathBuf, PathBuf)> {
        let stored = lexical_normalize(self.stored);
        // the other name an entry in the directory `live` has for it, given
        // where its parent is
        let renamed = |live: &Path, parent: &Path| {
            let depth = live.components().count();
            self.captured
                .iter()
                .filter(|(entry, _)| entry.starts_with(live))
                .map(|(_, source)| {
                    stored.join(source.components().take(depth).collect::<PathBuf>())
                })
                .find(|dir| dir.parent() == Some(parent) && dir.file_name() != live.file_name())
        };
        let mut renames = vec![];
        // where the renames so far leave each live path
        let mut located = HashMap::from([(PathBuf::new(), stored.clone())]);
        for (entry, source) in &self.captured {
            let mut live = PathBuf::new();
            for name in entry.components() {
                let parent = located[&live].clone();
                let dotted = self.dot_prefix_in(&self.live.join(&live));
                live.push(name);
                let is_entry = live == *entry;
                if located.contains_key(&live) && !is_entry {
                    continue;
                }
                let from = located
                    .get(&live)
                    .cloned()
                    .unwrap_or_else(|| parent.join(name));
                let to = if is_entry {
                    stored.join(source)
                } else if dotted {
                    renamed(&live, &parent).unwrap_or_else(|| from.clone())
                } else {
                    // the rest of it would deploy under the new name
                    from.clone()
                };
                if from != to {
                    renames.push((from, to.clone()));
                }
                located.insert(live.clone(), to);
            }
        }
        renames
    }

    /// The path the captured `rel` has once the source is respelled.
    fn respelled_path(&self, rel: &Path) -> PathBuf {
        let stored = lexical_normalize(self.stored);
        let mut path = stored.join(rel);
        for (from, to) in &self.respelled {
            if let Ok(rest) = path.strip_prefix(from) {
                path = if rest.as_os_str().is_empty() {
                    to.clone()
                } else {
                    to.join(rest)
                };
            }
        }
        path.strip_prefix(&stored)
            .map_or_else(|_| rel.to_path_buf(), Path::to_path_buf)
    }
}

/// Whether a source-relative (or entry-relative) path is dropped by the
/// entry's `exclude` patterns. A pattern without `/` matches any single
/// path component, so `exclude = ["mise.toml"]` drops that file wherever
/// it sits in the tree and `["*.md"]` drops every markdown file; a pattern
/// containing `/` is anchored to the source root, and a leading `/` only
/// says so explicitly (see [`rooted_pattern`]). Either kind matching a
/// directory takes everything under it, which is why ancestors are tested
/// too. Track entries use the same rules relative to the tracked path.
///
/// In a pattern with `/`, `*` is meant to stop at a separator, as it does
/// for `include` lists (see [`is_selected`]). Exclusions used to let it
/// cross one, and **narrowing an exclusion captures files the user asked
/// to leave out**, so a path only that older reading drops is still
/// dropped, with a warning to write `**` instead. When this is removed,
/// bump `history::tracked::MATCHER_VERSION`: exclusions then match less.
pub fn is_excluded(rel: &Path, patterns: &[glob::Pattern]) -> bool {
    if is_selected(rel, patterns) {
        return true;
    }
    // a rooted pattern never matched before, so nothing relies on its `*`
    // crossing `/`, and it reads the way every exclusion will
    let Some(pattern) = patterns.iter().find(|pattern| {
        rooted_pattern(pattern.as_str()).is_none()
            && pattern.as_str().contains('/')
            && rel.ancestors().any(|a| pattern.matches_path(a))
    }) else {
        return false;
    };
    deprecated_at!(
        "2026.9.13",
        "2027.9.13",
        "dotfiles-exclude-star-crosses-separator",
        "[dotfiles] exclude pattern '{}' matches '{}' only because `*` crosses `/`; use `**` where a pattern should match across directories, as in include lists.",
        pattern.as_str(),
        rel.display()
    );
    true
}

/// Whether a source-relative (or entry-relative) path is named by a
/// tracked entry's `include` patterns, with the rules of [`is_excluded`]
/// except that **in a pattern with `/`, `*` stops at a separator and only
/// `**` crosses one**, as in gitignore and the global `[history] exclude`
/// list. The capture walk prunes directories an `include` list cannot
/// reach into by matching one component at a time
/// (`tracked::reaches_into`), which can only agree with this matcher if a
/// wildcard never spans two components here either — and a replay that
/// thinks a path was selected when the walk never looked would call it
/// absent and delete it.
pub(crate) fn is_selected(rel: &Path, patterns: &[glob::Pattern]) -> bool {
    const PATH_PATTERN: glob::MatchOptions = glob::MatchOptions {
        case_sensitive: true,
        require_literal_separator: true,
        require_literal_leading_dot: false,
    };
    patterns.iter().any(|pattern| {
        if rooted_pattern(pattern.as_str()).is_some() {
            // the path gets the same root the pattern starts with, and
            // the two cancel: matching `/rules/*.md` against
            // `/rules/one.md` is matching `rules/*.md` against
            // `rules/one.md`, without recompiling the glob per path. The
            // empty ancestor is the entry itself, which its own list
            // never names — and a bare `/` would otherwise match it. On
            // Windows a walked path keeps its `\`, which the glob matcher
            // already treats as the `/` in the pattern.
            rel.ancestors()
                .filter(|a| !a.as_os_str().is_empty())
                .filter_map(|a| a.to_str())
                .any(|a| pattern.matches_with(&format!("/{a}"), PATH_PATTERN))
        } else if pattern.as_str().contains('/') {
            rel.ancestors()
                .any(|a| pattern.matches_path_with(a, PATH_PATTERN))
        } else {
            rel.components()
                .any(|c| pattern.matches(&c.as_os_str().to_string_lossy()))
        }
    })
}

/// every (source file, target path) pair of a directory-walking entry —
/// `symlink-each`, and `copy` with a directory source
fn walk_source_files(req: &FileRequest) -> Result<Vec<(PathBuf, PathBuf)>> {
    let mut files = walk_source_files_unchecked(req)?;
    if req.dot_prefix {
        check_dot_prefix_collisions(req, &files)?;
    }
    files.retain(|(_, target)| req.selects(target));
    Ok(files)
}

/// Every (source file, target path) pair of a directory-walking entry, for
/// builds that skip apply's footprint validation: a `dot_prefix` source must
/// be a directory, and no two of its paths may deploy to the same place.
pub fn directory_source_files(req: &FileRequest) -> Result<Vec<(PathBuf, PathBuf)>> {
    if req.dot_prefix && !req.source.is_dir() {
        return Err(dot_prefix_file_source(req));
    }
    walk_source_files(req)
}

/// `dot_prefix` renames paths inside a directory; a single file keeps the
/// target its entry names, so the option would silently do nothing.
fn dot_prefix_file_source(req: &FileRequest) -> jdx_err::Report {
    jdx_err::err!(
        "[dotfiles].\"{}\": dot_prefix requires the source to be a directory: {}",
        req.target_raw,
        req.source.display_user()
    )
}

/// The path under an entry's target that a source-relative path deploys to.
pub(crate) fn target_rel(req: &FileRequest, rel: &Path) -> PathBuf {
    if req.dot_prefix {
        undotted(rel)
    } else {
        rel.to_path_buf()
    }
}

/// `rel` with every `dot-name` in it as `.name`.
fn undotted(rel: &Path) -> PathBuf {
    rel.components()
        .map(|component| match component {
            std::path::Component::Normal(name) => {
                match name.to_str().and_then(|name| name.strip_prefix("dot-")) {
                    // `dot-` and `dot-.` would name `.` and `..`
                    Some(rest) if !rest.is_empty() && rest != "." => {
                        std::ffi::OsString::from(format!(".{rest}"))
                    }
                    _ => name.to_os_string(),
                }
            }
            other => other.as_os_str().to_os_string(),
        })
        .collect()
}

/// With `dot_prefix`, `dot-bashrc` and `.bashrc` in one source both deploy
/// to `.bashrc`, and a `dot-config/` directory beside a `.config` file puts
/// a directory where a file goes. Neither has a right answer to pick.
fn check_dot_prefix_collisions(req: &FileRequest, files: &[(PathBuf, PathBuf)]) -> Result<()> {
    let by_target: HashMap<&Path, &Path> = files
        .iter()
        .map(|(source, target)| (target.as_path(), source.as_path()))
        .collect();
    for (source, target) in files {
        if let Some(other) = by_target.get(target.as_path())
            && *other != source.as_path()
        {
            bail!(
                "[dotfiles].\"{}\": {} and {} both deploy to {} with dot_prefix",
                req.target_raw,
                source.display_user(),
                other.display_user(),
                target.display_user()
            );
        }
        for ancestor in target.ancestors().skip(1) {
            if !ancestor.starts_with(&req.target) {
                break;
            }
            if let Some(other) = by_target.get(ancestor) {
                bail!(
                    "[dotfiles].\"{}\": {} deploys to {}, but {} needs it to be a directory with dot_prefix",
                    req.target_raw,
                    other.display_user(),
                    ancestor.display_user(),
                    source.display_user()
                );
            }
        }
    }
    Ok(())
}

fn walk_source_files_unchecked(req: &FileRequest) -> Result<Vec<(PathBuf, PathBuf)>> {
    if req.manifest == Some(FileManifest::Git) {
        return git_tracked_paths(&req.source)?.into_iter().try_fold(
            vec![],
            |mut out, entry| -> Result<_> {
                if entry.is_gitlink || is_excluded(&entry.path, &req.exclude) {
                    return Ok(out);
                }
                let source = req.source.join(&entry.path);
                match std::fs::symlink_metadata(&source) {
                    Ok(metadata) if !metadata.file_type().is_dir() => {
                        out.push((source, req.target.join(target_rel(req, &entry.path))));
                    }
                    Ok(_) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => return Err(err.into()),
                }
                Ok(out)
            },
        );
    }
    let mut out = vec![];
    let mut walk = walkdir::WalkDir::new(&req.source)
        .sort_by_file_name()
        .into_iter();
    while let Some(entry) = walk.next() {
        let entry = entry?;
        let rel = entry.path().strip_prefix(&req.source)?;
        if !rel.as_os_str().is_empty() && is_excluded(rel, &req.exclude) {
            // don't descend into an excluded directory — its children are
            // excluded by the same pattern, just more slowly
            if entry.file_type().is_dir() {
                walk.skip_current_dir();
            }
            continue;
        }
        if entry.file_type().is_dir() {
            continue;
        }
        out.push((
            entry.path().to_path_buf(),
            req.target.join(target_rel(req, rel)),
        ));
    }
    Ok(out)
}

/// What a directory `copy` puts at the target for one path of its source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CopyKind {
    /// a regular file with the source's content and mode
    Content,
    /// a symlink holding this text
    Link(PathBuf),
}

/// How the directory copy `req` deploys `source`, a path from its walk. A
/// symlink is recreated with the same text, as `cp -P` does, whether or not
/// it leads anywhere. A relative link that leaves the source directory for a
/// regular file, itself or through another link, is copied as that file,
/// because the same text leads somewhere else from the target.
pub fn copy_kind(req: &FileRequest, source: &Path) -> Result<CopyKind> {
    if !source.is_symlink() {
        return Ok(CopyKind::Content);
    }
    let text = std::fs::read_link(source)?;
    let leaves_source = leaves_source(req, source, &text);
    let is_file = source.is_file();
    if is_file && (leaves_source || leaves_through_link(req, source, &text)) {
        return Ok(CopyKind::Content);
    }
    // Windows refuses links by default, so they are opt-in there
    if cfg!(windows) && !windows_symlinks() {
        if !is_file {
            bail!(
                "{} is a symlink to {}, which is not a file mise can copy; set dotfiles.windows_symlinks = true to recreate the link, or exclude it",
                source.display_user(),
                text.display_user()
            );
        }
        return Ok(CopyKind::Content);
    }
    Ok(CopyKind::Link(if text.is_relative() && !leaves_source {
        deployed_link_text(req, source, &text)
    } else {
        text
    }))
}

/// `text`, the relative link at `source`, in the names `dot_prefix` deploys
/// the source's paths under. Beyond another link that is deployed leading out
/// of the entry, names are not deployed ones, so they stay as they are.
fn deployed_link_text(req: &FileRequest, source: &Path, text: &Path) -> PathBuf {
    if !req.dot_prefix {
        return text.to_path_buf();
    }
    let (Ok(root), Some(Ok(dir))) = (
        req.source.canonicalize(),
        source.parent().map(Path::canonicalize),
    ) else {
        return target_rel(req, text);
    };
    let mut at = Some(dir);
    let mut links = MAX_LINKS;
    let mut out = PathBuf::new();
    for component in text.components() {
        let name = Path::new(component.as_os_str());
        let Some(dir) = at else {
            out.push(name);
            continue;
        };
        out.push(target_rel(req, name));
        at = deployed_step(&root, &dir, name, &mut links).ok();
    }
    out
}

/// How many links [`deployed_step`] follows for one path, as many as Linux does.
const MAX_LINKS: usize = 40;

/// Why a deployed path does not lead to the deployed copy of a place.
#[derive(Debug, PartialEq, Eq)]
enum Astray {
    /// it steps out of the entry's source directory
    LeavesSource,
    /// it goes through an absolute link, or cannot be followed
    Elsewhere,
}

/// Where `name` leads from `dir`, a real directory of the source at `root`,
/// while the deployed path leads to the deployed copy of the same place. An
/// absolute link does not, even one back into the source: its text is deployed
/// as it is. `links` is how many more links may be followed.
fn deployed_step(
    root: &Path,
    dir: &Path,
    name: &Path,
    links: &mut usize,
) -> std::result::Result<PathBuf, Astray> {
    let path = lexical_normalize(&dir.join(name));
    if !path.starts_with(root) {
        return Err(Astray::LeavesSource);
    }
    if !path.is_symlink() {
        return Ok(path);
    }
    let text = std::fs::read_link(&path).map_err(|_| Astray::Elsewhere)?;
    *links = links.checked_sub(1).ok_or(Astray::Elsewhere)?;
    if !text.is_relative() {
        return Err(Astray::Elsewhere);
    }
    let parent = path.parent().ok_or(Astray::Elsewhere)?.to_path_buf();
    text.components().try_fold(parent, |at, component| {
        deployed_step(root, &at, Path::new(component.as_os_str()), links)
    })
}

/// Whether `text`, the relative link at `source`, goes through a directory link
/// that leaves the source directory. That link is recreated and leads somewhere
/// else from the target. What the last name is does not matter: a link there
/// is deployed as whatever [`copy_kind`] makes of it.
fn leaves_through_link(req: &FileRequest, source: &Path, text: &Path) -> bool {
    let (Some(through), Ok(root), Some(Ok(dir))) = (
        text.parent().filter(|_| text.is_relative()),
        req.source.canonicalize(),
        source.parent().map(Path::canonicalize),
    ) else {
        return false;
    };
    let mut links = MAX_LINKS;
    through.components().try_fold(dir, |at, component| {
        deployed_step(&root, &at, Path::new(component.as_os_str()), &mut links)
    }) == Err(Astray::LeavesSource)
}

/// Whether `text`, the relative link at `source`, steps out of the entry's
/// source directory, going by the text alone.
fn leaves_source(req: &FileRequest, source: &Path, text: &Path) -> bool {
    if !text.is_relative() {
        return false;
    }
    let mut depth = source
        .parent()
        .and_then(|dir| dir.strip_prefix(&req.source).ok())
        .map_or(0, |dir| dir.components().count());
    for component in text.components() {
        match component {
            std::path::Component::Normal(_) => depth += 1,
            std::path::Component::ParentDir => match depth.checked_sub(1) {
                Some(up) => depth = up,
                None => return true,
            },
            _ => {}
        }
    }
    false
}

/// Whether `target` is a symlink holding exactly `text`, the way a directory
/// copy recreates one.
pub fn link_holds(target: &Path, text: &Path) -> bool {
    std::fs::read_link(target).is_ok_and(|dest| dest == text)
}

/// [`link_holds`], and apply would leave the link alone. On Windows a link made
/// before the directory it leads to is a link to a file, which apply makes again
/// once the directory is there.
fn link_in_place(target: &Path, text: &Path) -> bool {
    link_holds(target, text) && !file::symlink_needs_retype(target)
}

/// The links apply replaces with a directory before it writes `req`: those of
/// [`recorded_outgrown_links`], and for a directory copy also the links that
/// lead to the source directory they stand in for (see
/// [`folded_source_links`]), such as the one the entry made as a `symlink`.
/// Through those, the target always matches and is never a copy. An error when
/// a link leads to another place in the source, which must not be written to.
pub(crate) fn outgrown_links(req: &FileRequest) -> Result<Vec<PathBuf>> {
    let mut links = recorded_outgrown_links(req)?;
    if req.mode != FileMode::Copy || !req.source.is_dir() {
        return Ok(links);
    }
    let mut folded = folded_source_links(req)?;
    folded.retain(|(link, _)| !is_beneath(link, &links));
    misplaced_source_link(req, &folded)?;
    // a link seen through one of these goes with it
    links.retain(|link| !folded.iter().any(|(outer, _)| link.starts_with(outer)));
    links.extend(folded.into_iter().map(|(link, _)| link));
    Ok(links)
}

/// Links an earlier apply recreated where `req` now needs a directory, for
/// `req` itself or for an entry or group whose place it took. A file placed
/// below one would be written through it, into wherever it points, so apply
/// puts a directory there first. Only a link that a group's record or
/// [`crate::copied_links`] names, and that still holds its text, is one of
/// them: any other directory link is the user's, and files go through it.
///
/// An `absent` entry needs no directory, but what is seen through the link is
/// not its to remove. A `symlink-each` entry handles links beneath its target
/// itself. `permissions` entries and edits still go through every link: unlike
/// the others, they may lie beneath one that is still deployed.
///
/// The links are spelled as `req` spells them: on Windows, a config may name a
/// directory in another case than it did when the link was recorded.
fn recorded_outgrown_links(req: &FileRequest) -> Result<Vec<PathBuf>> {
    let walks = req.mode == FileMode::Copy && req.source.is_dir();
    let links_each = req.mode == FileMode::SymlinkEach && req.source.is_dir();
    // most of these entries have no link above them, which is quick to see
    if !walks
        && !((records_created_dirs(req) || links_each || req.mode == FileMode::Absent)
            && req
                .target
                .ancestors()
                .skip(usize::from(!links_each))
                .any(file::is_symlink_or_junction))
    {
        return Ok(vec![]);
    }
    let links = crate::dotfile_groups::load_records()
        .into_iter()
        .flat_map(|record| record.paths)
        .chain(crate::copied_links::load()?)
        .filter(|path| path.link_text.is_some())
        .filter(|path| {
            mise_util::path::strip_prefix_fs(&path.target, &req.target).is_some()
                || mise_util::path::strip_prefix_fs(&req.target, &path.target).is_some()
        })
        .filter(|path| path.is_owned())
        .map(|path| path.target)
        .unique()
        .collect::<Vec<_>>();
    if links.is_empty() {
        return Ok(vec![]);
    }
    let files = if walks {
        walk_source_files(req)?
            .into_iter()
            .map(|(_, target)| target)
            .collect()
    } else {
        vec![req.target.clone()]
    };
    Ok(links
        .into_iter()
        .filter_map(|link| {
            files.iter().find_map(|target| {
                target
                    .ancestors()
                    .skip(usize::from(!links_each))
                    .find(|dir| file::same_location_ignoring_case(dir, &link))
            })
        })
        .map(Path::to_path_buf)
        .unique()
        .collect())
}

/// Whether `path` is one of the `outgrown` links, or is only seen through one.
fn is_beneath(path: &Path, outgrown: &[PathBuf]) -> bool {
    outgrown.iter().any(|link| path.starts_with(link))
}

fn outgrown_reason(link: &Path) -> String {
    format!(
        "{} is a symlink where a directory belongs",
        link.display_user()
    )
}

/// What a plan says of the links apply replaces with a directory before it
/// writes `req`.
fn outgrown_lines(outgrown: &[PathBuf]) -> Vec<String> {
    outgrown
        .iter()
        .map(|link| {
            format!(
                "replace symlink {} with a directory",
                printable(&link.display_user())
            )
        })
        .collect()
}

struct GitTrackedPath {
    path: PathBuf,
    is_gitlink: bool,
    is_symlink: bool,
}

fn git_tracked_paths(source: &Path) -> Result<Vec<GitTrackedPath>> {
    let mut root_command = Command::new("git");
    root_command
        .arg("-C")
        .arg(source)
        .args(["rev-parse", "--show-toplevel"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    mise_util::git::sanitize_git_command(&mut root_command);
    let root_output = root_command.output().wrap_err_with(|| {
        format!(
            "failed to locate Git repository for {}",
            source.display_user()
        )
    })?;
    if !root_output.status.success() {
        let stderr = String::from_utf8_lossy(&root_output.stderr)
            .trim()
            .to_string();
        bail!(
            "failed to locate Git repository for {}: {}",
            source.display_user(),
            if stderr.is_empty() {
                root_output.status.to_string()
            } else {
                stderr
            }
        );
    }
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(source)
        .arg("-c")
        .arg("core.autocrlf=false")
        .args(["ls-files", "-z", "--cached", "--stage", "--", "."])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    mise_util::git::sanitize_git_command(&mut command);
    let output = command.output().wrap_err_with(|| {
        format!(
            "failed to list Git-tracked files in {}",
            source.display_user()
        )
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        bail!(
            "failed to list Git-tracked files in {}: {}",
            source.display_user(),
            if stderr.is_empty() {
                output.status.to_string()
            } else {
                stderr
            }
        );
    }
    output
        .stdout
        .split(|byte| *byte == 0)
        .filter(|record| !record.is_empty())
        .map(|record| {
            let tab = record
                .iter()
                .position(|byte| *byte == b'\t')
                .ok_or_else(|| {
                    jdx_err::err!(
                        "unexpected git ls-files output for {}",
                        source.display_user()
                    )
                })?;
            let metadata = &record[..tab];
            let path = path_buf_from_git_bytes(&record[tab + 1..]);
            if !metadata.ends_with(b" 0") {
                bail!(
                    "unresolved Git index entry {} in {}",
                    path.display(),
                    source.display_user()
                );
            }
            Ok(GitTrackedPath {
                is_gitlink: metadata.starts_with(b"160000 "),
                is_symlink: metadata.starts_with(b"120000 "),
                path,
            })
        })
        .collect()
}

/// Capture only the files selected by a Git manifest, preserving the source
/// repository and any untracked files around them.
pub fn capture_git_manifest(req: &FileRequest) -> Result<()> {
    for entry in git_tracked_paths(&req.source)? {
        if entry.is_gitlink || entry.is_symlink || is_excluded(&entry.path, &req.exclude) {
            continue;
        }
        let from = req.target.join(target_rel(req, &entry.path));
        let to = req.source.join(entry.path);
        if from.exists() || from.is_symlink() {
            if !file::same_file(&from, &to) {
                copy_path(&from, &to)?;
            }
        } else if to.exists() || to.is_symlink() {
            remove_existing(&to)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn path_buf_from_git_bytes(path: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStringExt;
    std::ffi::OsString::from_vec(path.to_vec()).into()
}

#[cfg(not(unix))]
fn path_buf_from_git_bytes(path: &[u8]) -> PathBuf {
    String::from_utf8_lossy(path).into_owned().into()
}

pub struct ApplyOpts {
    pub dry_run: bool,
    pub verbose: bool,
    /// replace conflicting targets (existing real files where a symlink
    /// should go, or type mismatches) instead of erroring
    pub force: bool,
    pub force_hint: &'static str,
    pub yes: bool,
}

pub struct ApplyPlan<'a> {
    todo: Vec<(&'a FileRequest, Option<String>)>,
    record_symlink_each: Vec<&'a FileRequest>,
    /// converged templates and single-file copies whose record is missing or
    /// stale, with the digest to record
    record_digests: Vec<(&'a FileRequest, String)>,
    /// converged entries whose target is already gone but whose record
    /// still lists directories mise created that are there: an earlier
    /// prune could not remove them, so this run retries. Not a file change,
    /// so never shown as one.
    prune_leftovers: Vec<&'a FileRequest>,
    /// directories active entries need, which a removed target never takes
    /// along; only computed when a removal has directories it could prune
    claimed_dirs: HashSet<PathBuf>,
    reconciliation: SymlinkEachReconciliation,
    /// every planned request, so grouped ones can record what they deployed
    requests: &'a [FileRequest],
}

/// Apply all entries that aren't already in the desired state. Conflicting
/// targets (a real file where a symlink should go, a directory where a file
/// should go) are an error unless `force` is set — content updates for
/// copy/template entries are not conflicts, overwriting is their job. Returns
/// `false` when the user declines the confirmation prompt. The target paths
/// written or removed are appended to `written` as each entry is applied,
/// so a caller still sees what changed when a later entry fails; nothing is
/// appended on a dry run.
pub fn apply(
    config: &Config,
    requests: &[FileRequest],
    opts: &ApplyOpts,
    secrets: &SecretValues,
    written: &mut Vec<PathBuf>,
) -> Result<bool> {
    apply_layers(config, requests, &[], opts, secrets, written, |_| true)
}

/// [`apply`], showing each planned layer to `before`, which returns whether
/// to execute it: `false` skips a layer that has nothing to do, and refuses
/// one that does, which stops the apply. A config without `depends` is one
/// layer. `earlier` are the entries a previous step of the same run applied:
/// a dry run did not write them, so a source they create is not missing.
pub fn apply_layers(
    config: &Config,
    requests: &[FileRequest],
    earlier: &[FileRequest],
    opts: &ApplyOpts,
    secrets: &SecretValues,
    written: &mut Vec<PathBuf>,
    mut before: impl FnMut(&ApplyPlan<'_>) -> bool,
) -> Result<bool> {
    // what earlier rounds create, for a dry run that has not written it
    let mut pending: Vec<(PathBuf, bool)> = vec![];
    add_created(&mut pending, earlier);
    let layers = dependency_layers(config, requests)?;
    if layers.len() <= 1 {
        let active = files_from_config(config)?;
        let plan = plan_apply_after(config, requests, &active, opts, secrets, &pending)?;
        return if before(&plan) {
            execute_apply(config, plan, opts, written)
        } else {
            // a plan with nothing to do is skipped; any other is refused
            Ok(plan.is_noop())
        };
    }
    // each round is planned alone, so the claims of entries in different
    // rounds are checked against each other here
    validate_composed_file_footprints(requests)?;
    if !opts.dry_run {
        // before any round writes, so each shared target is told apart as it is now
        track_walking_targets(config, requests)?;
    }
    let mut worked = false;
    // a layer is planned only after the ones it depends on are written, so a
    // template or fnox entry reads the files its dependencies created
    for (i, layer) in layers.iter().enumerate() {
        let layer_requests = layer
            .iter()
            .map(|&index| requests[index].clone())
            .collect::<Vec<_>>();
        let applied = files_from_config(config)
            .and_then(|active| {
                plan_apply_after(config, &layer_requests, &active, opts, secrets, &pending)
            })
            .and_then(|plan| {
                if before(&plan) {
                    // "all files are applied" is the end of the command: only the
                    // last round says it, and only when no round had work
                    let announce = i + 1 == layers.len() && !worked;
                    worked |= !plan.is_noop();
                    execute_layer(config, plan, opts, written, announce)
                } else {
                    // a round with nothing to do is skipped; refusing any
                    // other stops the rounds after it
                    Ok(plan.is_noop())
                }
            });
        match applied {
            Ok(true) => {}
            Ok(false) => return Ok(false),
            Err(err) => {
                let skipped = layers[i + 1..]
                    .iter()
                    .flatten()
                    .map(|&index| requests[index].target_raw.as_str())
                    .collect::<Vec<_>>();
                if !skipped.is_empty() {
                    warn!(
                        "files: not applied because an entry they depend on failed: {}",
                        skipped.join(", ")
                    );
                }
                return Err(err);
            }
        }
        add_created(&mut pending, &layer_requests);
    }
    Ok(true)
}

/// Adds the targets `requests` create to `pending`, each with whether it is a
/// directory with files beneath it.
fn add_created(pending: &mut Vec<(PathBuf, bool)>, requests: &[FileRequest]) {
    for req in requests {
        if matches!(
            req.mode,
            FileMode::Absent | FileMode::Permissions | FileMode::Track
        ) || req.remove_empty
            // also a dangling link, which then stays dangling
            || keeps_existing(req)
        {
            continue;
        }
        // a directory an earlier round creates is not on disk yet in
        // a dry run, so copying or linking it still deploys a tree
        let walks = walks_directory(req)
            || matches!(req.mode, FileMode::Copy | FileMode::Symlink)
                && pending_directory(&req.source, pending);
        pending.push((req.target.clone(), walks));
    }
    // the requests may be listed before the ones that create their source
    loop {
        let found = requests
            .iter()
            .filter(|req| matches!(req.mode, FileMode::Copy | FileMode::Symlink))
            .filter(|req| pending_directory(&req.source, pending))
            .find_map(|req| {
                pending
                    .iter()
                    .position(|(target, walks)| !walks && *target == req.target)
            });
        let Some(index) = found else { break };
        pending[index].1 = true;
    }
}

/// Group `requests` into layers of indices: every request comes after the
/// ones it `depends` on, and requests in a layer keep their order. A config
/// without `depends` is one layer. A dependency names a dotfile group or the
/// target of an entry; one that is not part of `requests` because the apply
/// was narrowed to some targets is taken as already satisfied, but a name
/// that no entry of the config answers to is an error, like a cycle.
fn dependency_layers(config: &Config, requests: &[FileRequest]) -> Result<Vec<Vec<usize>>> {
    if requests.iter().all(|req| req.depends.is_empty()) {
        return Ok(vec![(0..requests.len()).collect()]);
    }
    // a group the machine does not select is still a name that exists
    layering(requests, &composed_files_from_config(config)?)
}

/// `selected` among `all`, plus everything they depend on, in `all`'s order:
/// a pass that applies only some entries still writes what they wait for.
pub fn with_dependencies(
    all: &[FileRequest],
    selected: impl Fn(&FileRequest) -> bool,
) -> Vec<FileRequest> {
    let mut keep = all.iter().map(selected).collect::<Vec<_>>();
    let mut pending = (0..all.len()).filter(|&i| keep[i]).collect::<Vec<_>>();
    while let Some(index) = pending.pop() {
        for dep in &all[index].depends {
            for found in dependency_matches(dep, all) {
                if !keep[found] {
                    keep[found] = true;
                    pending.push(found);
                }
            }
        }
    }
    all.iter()
        .zip(keep)
        .filter(|(_, keep)| *keep)
        .map(|(req, _)| req.clone())
        .collect()
}

/// The whole-file entries and edits of each side of [`split_by_tools`].
pub struct SplitByTools {
    pub early: (Vec<FileRequest>, Vec<crate::edits::EditRequest>),
    pub late: (Vec<FileRequest>, Vec<crate::edits::EditRequest>),
}

/// Splits what `mise bootstrap` applies before it installs `[tools]` from what
/// waits for them: the entries with `requires_tools`, what depends on one of
/// those, the permissions of what only they create, the edits of a file that
/// such an entry writes or of a group that depends on one, and all edits of a
/// file that has one that waits.
pub fn split_by_tools(
    files: Vec<FileRequest>,
    edits: Vec<crate::edits::EditRequest>,
) -> SplitByTools {
    let mut waits = files
        .iter()
        .map(|req| req.requires_tools)
        .collect::<Vec<_>>();
    let edges = files
        .iter()
        .map(|req| {
            req.depends
                .iter()
                .flat_map(|dep| dependency_matches(dep, &files))
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    // a permissions-only entry whose target is missing, and who creates it
    let creators = (0..files.len())
        .map(|i| {
            if !waits_for_creators(&files[i]) {
                return vec![];
            }
            (0..files.len())
                .filter(|&other| {
                    other != i
                        && creates_for_permissions(&files[other], &files[i])
                        && !waits_for(other, i, &edges)
                })
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    // until no dependent is added: each round can make another entry wait
    loop {
        let added = (0..files.len())
            .filter(|&i| !waits[i])
            .filter(|&i| {
                // an early creator is enough for the permissions to be set
                // early, unless they would lock out the later one
                let creators = &creators[i];
                let directory = creators
                    .iter()
                    .any(|&other| writes_beneath(&files[other], &files[i].target));
                let created_late = if makes_writable(&files[i], directory) {
                    !creators.is_empty() && creators.iter().all(|&other| waits[other])
                } else {
                    creators.iter().any(|&other| waits[other])
                };
                created_late || edges[i].iter().any(|&dep| waits[dep])
            })
            .collect::<Vec<_>>();
        if added.is_empty() {
            break;
        }
        for i in added {
            waits[i] = true;
        }
    }
    let writers = (!edits.is_empty() && waits.contains(&true)).then(|| Writers::new(&files));
    let mut edit_waits = edits
        .iter()
        .map(|edit| {
            edit.requires_tools
                || edit
                    .depends
                    .iter()
                    .flat_map(|dep| dependency_matches(dep, &files))
                    .any(|i| waits[i])
                || writers
                    .as_ref()
                    .is_some_and(|writers| writers.any_writes(|i| waits[i], &edit.path))
        })
        .collect::<Vec<_>>();
    // the edits of one file depend on each other: defaults are merged last, the
    // permissions of a merge are set after them all, and an edit may need the
    // file that another one creates
    let edited_late = edits
        .iter()
        .zip(&edit_waits)
        .filter(|(_, waits)| **waits)
        .map(|(edit, _)| edit.path.clone())
        .collect::<Vec<_>>();
    for (edit, waits) in edits.iter().zip(&mut edit_waits) {
        *waits = *waits
            || edited_late
                .iter()
                .any(|path| crate::edits::same_target(path, &edit.path));
    }
    let (late, early): (Vec<_>, Vec<_>) =
        files.into_iter().zip(waits).partition(|(_, waits)| *waits);
    let [early, late] = [early, late].map(|part| {
        part.into_iter()
            .map(|(req, _)| req)
            .collect::<Vec<FileRequest>>()
    });
    let (late_edits, early_edits): (Vec<_>, Vec<_>) = edits
        .into_iter()
        .zip(edit_waits)
        .partition(|(_, waits)| *waits);
    let [early_edits, late_edits] =
        [early_edits, late_edits].map(|part| part.into_iter().map(|(edit, _)| edit).collect());
    SplitByTools {
        early: (early, early_edits),
        late: (late, late_edits),
    }
}

/// Tells which entries write a path, however it is spelled.
struct Writers {
    written: Vec<Written>,
}

/// Something that applying `entry` writes.
struct Written {
    entry: usize,
    place: Place,
    /// anything beneath the path as well: what a missing source will hold is
    /// not known, and neither is what a linked directory shows
    tree: bool,
    /// the entries that `entry` gets it from, and itself
    chain: Vec<usize>,
}

impl Writers {
    /// Starts from what each entry deploys now. What lands in the source of a
    /// directory entry is then deployed by that one too. An entry does not get
    /// back what it wrote itself: one that deploys into its own source would do
    /// so without end.
    fn new(files: &[FileRequest]) -> Self {
        let mut written = vec![];
        let mut sources = vec![];
        for (entry, req) in files.iter().enumerate() {
            if matches!(req.mode, FileMode::Permissions | FileMode::Track) {
                continue;
            }
            let mut add = |path: PathBuf, tree| {
                written.push(Written {
                    entry,
                    place: Place::new(path),
                    tree,
                    chain: vec![entry],
                });
            };
            match walks_source_dir(req).then(|| walk_source_files(req)) {
                Some(Ok(walk)) => {
                    add(req.target.clone(), false);
                    for (_, target) in walk {
                        add(target, false);
                    }
                    sources.push((entry, Place::new(req.source.clone())));
                }
                _ => add(req.target.clone(), true),
            }
        }
        // the chains by which an entry already got a path
        let mut seen: HashMap<(usize, PathBuf, bool), Vec<Vec<usize>>> = HashMap::new();
        let mut next = 0;
        while next < written.len() {
            let mut added = vec![];
            let from = &written[next];
            for (entry, source) in &sources {
                let req = &files[*entry];
                if files[from.entry].mode == FileMode::Absent || from.chain.contains(entry) {
                    continue;
                }
                let mut paths = from
                    .place
                    .beneath(source)
                    .into_iter()
                    .map(|rel| match rel.as_os_str().is_empty() {
                        true => req.target.clone(),
                        false => req.target.join(target_rel(req, &rel)),
                    })
                    .collect::<Vec<_>>();
                if paths.is_empty() && from.tree && !source.beneath(&from.place).is_empty() {
                    paths.push(req.target.clone());
                }
                for path in paths {
                    let chains = seen.entry((*entry, path.clone(), from.tree)).or_default();
                    // a shorter chain leads everywhere that a longer one does
                    if chains
                        .iter()
                        .any(|chain| chain.iter().all(|entry| from.chain.contains(entry)))
                    {
                        continue;
                    }
                    chains.push(from.chain.clone());
                    added.push(Written {
                        entry: *entry,
                        place: Place::new(path),
                        tree: from.tree,
                        chain: from.chain.iter().copied().chain([*entry]).collect(),
                    });
                }
            }
            written.extend(added);
            next += 1;
        }
        Self { written }
    }

    /// Whether applying one of the entries that `picked` accepts writes `path`.
    fn any_writes(&self, picked: impl Fn(usize) -> bool, path: &Path) -> bool {
        let place = Place::new(path.to_path_buf());
        self.written.iter().any(|written| {
            picked(written.entry)
                && (crate::edits::same_target(path, &written.place.path)
                    || written.tree && !place.beneath(&written.place).is_empty())
        })
    }
}

/// A path as written, and with the links in it followed.
struct Place {
    path: PathBuf,
    resolved: PathBuf,
}

impl Place {
    fn new(path: PathBuf) -> Self {
        let (existing, tail) = crate::edits::split_existing(&path);
        let mut resolved = existing.canonicalize().unwrap_or(existing);
        resolved.extend(tail);
        Self { path, resolved }
    }

    /// This path relative to `dir`, as written and with links followed. The two
    /// differ for a path through a link inside `dir`, and it lies beneath `dir`
    /// under both names.
    fn beneath(&self, dir: &Place) -> Vec<PathBuf> {
        let mut found = [
            self.path.strip_prefix(&dir.path),
            self.resolved.strip_prefix(&dir.resolved),
        ]
        .into_iter()
        .flatten()
        .map(Path::to_path_buf)
        .collect::<Vec<_>>();
        found.dedup();
        found
    }
}

/// Whether a permissions-only entry leaves its owner able to write its target,
/// which for a `directory` also takes the right to search it.
fn makes_writable(req: &FileRequest, directory: bool) -> bool {
    let needed = if directory { 0o300 } else { 0o200 };
    req.permissions.is_none_or(|mode| mode & needed == needed)
}

/// Whether applying `req` makes `path` a directory, by writing beneath it.
fn writes_beneath(req: &FileRequest, path: &Path) -> bool {
    let beneath = |target: &Path| target != path && target.starts_with(path);
    beneath(&req.target)
        || walks_source_dir(req)
            && walk_source_files(req)
                .is_ok_and(|walk| walk.iter().any(|(_, target)| beneath(target)))
}

/// Whether `req` sets permissions on something that other entries have to
/// write first. A directory that is already there may need its mode fixed
/// before anything can be written inside it, so it keeps its place, unless
/// the mode it gets takes the owner's write access away.
fn waits_for_creators(req: &FileRequest) -> bool {
    req.mode == FileMode::Permissions
        && !std::fs::symlink_metadata(&req.target)
            .is_ok_and(|meta| makes_writable(req, meta.is_dir()))
}

/// Whether `other` creates the target of the permissions-only entry `req`, or
/// what lies beneath it.
fn creates_for_permissions(other: &FileRequest, req: &FileRequest) -> bool {
    !matches!(other.mode, FileMode::Permissions | FileMode::Absent)
        && (other.target.starts_with(&req.target)
            // only a directory has anything beneath it, also one whose source
            // an earlier entry has yet to create
            || matches!(
                other.mode,
                FileMode::SymlinkEach | FileMode::Copy | FileMode::Symlink
            ) && req.target.starts_with(&other.target))
}

/// [`dependency_layers`] given every entry of the config (`known`), which
/// tells a name that is not part of a narrowed apply from a misspelt one.
fn layering(requests: &[FileRequest], known: &[FileRequest]) -> Result<Vec<Vec<usize>>> {
    let mut edges: Vec<Vec<usize>> = vec![];
    for req in requests {
        let mut edge = vec![];
        for dep in &req.depends {
            let in_apply = dependency_matches(dep, requests);
            if in_apply.is_empty() && dependency_matches(dep, known).is_empty() {
                bail!(
                    "files: [dotfiles].\"{}\": depends names {dep:?}, which is neither a dotfile group nor the target of an entry",
                    req.target_raw
                );
            }
            // an entry of a group that names its own group waits for the rest
            edge.extend(in_apply.into_iter().filter(|&found| {
                !(req.group.as_deref() == Some(dep.as_str()) && found == edges.len())
            }));
        }
        edges.push(edge);
    }
    // a permissions-only entry never creates its target, so while the target
    // is missing it waits for the entries that create it or what lies beneath
    // it, unless one of those waits for it, however indirectly. Its dependents
    // then wait for it in turn.
    for (index, req) in requests.iter().enumerate() {
        if !waits_for_creators(req) {
            continue;
        }
        for (creator, other) in requests.iter().enumerate() {
            if creator != index
                && creates_for_permissions(other, req)
                && !waits_for(creator, index, &edges)
            {
                edges[index].push(creator);
            }
        }
    }
    let mut layer_of: Vec<Option<usize>> = vec![None; requests.len()];
    let mut path = vec![];
    for index in 0..requests.len() {
        layer_for(index, requests, &edges, &mut layer_of, &mut path)?;
    }
    let mut layers: Vec<Vec<usize>> = vec![];
    for (index, layer) in layer_of.into_iter().enumerate() {
        let layer = layer.expect("every request has a layer");
        if layers.len() <= layer {
            layers.resize(layer + 1, vec![]);
        }
        layers[layer].push(index);
    }
    Ok(layers)
}

/// Whether `req` deploys a tree of files under its target.
fn walks_directory(req: &FileRequest) -> bool {
    req.mode == FileMode::SymlinkEach
        || matches!(req.mode, FileMode::Copy | FileMode::Symlink) && req.source.is_dir()
}

/// Whether request `from` waits for `to`, directly or through other entries.
fn waits_for(from: usize, to: usize, edges: &[Vec<usize>]) -> bool {
    let mut seen = vec![false; edges.len()];
    let mut pending = vec![from];
    while let Some(index) = pending.pop() {
        for &dep in &edges[index] {
            if dep == to {
                return true;
            }
            if !seen[dep] {
                seen[dep] = true;
                pending.push(dep);
            }
        }
    }
    false
}

/// Whether the source of a narrowed request became a file since its paths were
/// picked from a directory. That file would replace the whole target.
fn narrowed_to_file(req: &FileRequest) -> bool {
    !req.only.is_empty() && req.source.exists() && !req.source.is_dir()
}

fn narrowed_to_file_reason(req: &FileRequest) -> String {
    format!(
        "[dotfiles].\"{}\": {} is no longer a directory; apply {} as a whole",
        req.target_raw,
        req.source.display_user(),
        req.target.display_user()
    )
}

/// Whether `source` is a directory an earlier round creates, also as the parent
/// of a target, or a path in one.
fn pending_directory(source: &Path, pending: &[(PathBuf, bool)]) -> bool {
    let source = lexical_normalize(source);
    pending.iter().any(|(target, walks)| {
        *walks && source.starts_with(target) || *target != source && target.starts_with(&source)
    })
}

/// Whether `source` is a path an earlier round creates: a target itself, a
/// directory above one, or a file beneath one that deploys a directory.
fn pending_source(source: &Path, pending: &[(PathBuf, bool)]) -> bool {
    let source = lexical_normalize(source);
    pending_directory(&source, pending) || pending.iter().any(|(target, _)| *target == source)
}

/// The indices of the requests a `depends` item names: the members of a
/// dotfile group, else the entry whose target it is.
fn dependency_matches(dep: &str, requests: &[FileRequest]) -> Vec<usize> {
    let members = requests
        .iter()
        .enumerate()
        .filter(|(_, req)| req.group.as_deref() == Some(dep))
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    if !members.is_empty() {
        return members;
    }
    let target = resolve_target_arg(dep);
    requests
        .iter()
        .enumerate()
        .filter(|(_, req)| req.target == target)
        .map(|(index, _)| index)
        .collect()
}

/// One more than the deepest layer among the dependencies of `index`,
/// failing on a cycle. `path` holds the requests being resolved.
fn layer_for(
    index: usize,
    requests: &[FileRequest],
    edges: &[Vec<usize>],
    layer_of: &mut [Option<usize>],
    path: &mut Vec<usize>,
) -> Result<usize> {
    if let Some(layer) = layer_of[index] {
        return Ok(layer);
    }
    if let Some(start) = path.iter().position(|&seen| seen == index) {
        let cycle = path[start..]
            .iter()
            .chain([&index])
            .map(|&seen| requests[seen].target_raw.as_str())
            .collect::<Vec<_>>();
        bail!("files: depends form a cycle: {}", cycle.join(" -> "));
    }
    path.push(index);
    let mut layer = 0;
    for &dep in &edges[index] {
        layer = layer.max(layer_for(dep, requests, edges, layer_of, path)? + 1);
    }
    path.pop();
    layer_of[index] = Some(layer);
    Ok(layer)
}

impl ApplyPlan<'_> {
    /// Nothing to write or reconcile: executing would only report that every
    /// file is applied.
    /// The requests this plan would write.
    pub fn planned_requests(&self) -> Vec<&FileRequest> {
        self.todo.iter().map(|(req, _)| *req).collect()
    }

    pub fn is_noop(&self) -> bool {
        self.todo.is_empty() && self.reconciliation.stale_links.is_empty()
    }
}

/// What the apply confirmation lists for one request: directory copies are
/// expanded to the files that would be created or overwritten.
fn confirmation_lines(req: &FileRequest, rendered: Option<&str>) -> Result<Vec<String>> {
    if removes_target(req, rendered) {
        let mut lines = vec![format!("rm {}", req.target.display_user())];
        lines.extend(backup_lines(req, rendered));
        return Ok(lines);
    }
    if req.mode != FileMode::Copy || !req.source.is_dir() {
        let edited = if edited_copy_targets(req).is_empty() {
            ""
        } else {
            " (edited since mise last wrote it)"
        };
        let mut lines = outgrown_lines(&outgrown_links(req)?);
        lines.push(format!("{}{edited}", describe(req)?));
        lines.extend(repointed_lines(&repointed_links(req)?));
        lines.extend(backup_lines(req, rendered));
        return Ok(lines);
    }
    let edited = edited_copy_targets(req)
        .into_iter()
        .map(|(_, target)| target)
        .collect::<HashSet<_>>();
    let root = &req.target;
    let mut lines = vec![];
    let outgrown = outgrown_links(req)?;
    match std::fs::symlink_metadata(root) {
        // the link at or above it is listed below
        _ if is_beneath(root, &outgrown) => {}
        // a dangling link stays in place and the copy into it fails
        Ok(_) if !root.exists() => {
            return Ok(vec![format!(
                "conflict (dangling symlink): {}",
                root.display_user()
            )]);
        }
        // a file (or a link to one) at the root is replaced by the directory
        // under `--force`, even when the source directory is empty
        Ok(_) if !root.is_dir() => {
            lines.push(format!("replace {} with a directory", root.display_user()));
        }
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            // Windows reports a file used as a parent as not found too
            if let Some(blocker) = root.ancestors().skip(1).find(|dir| is_blocking_dir(dir)) {
                return Ok(vec![format!(
                    "conflict (not a directory): {}",
                    blocker.display_user()
                )]);
            }
            lines.push(format!("create {}", root.display_user()));
        }
        // e.g. a parent that is a file, or a path that cannot be read
        Err(err) => {
            return Ok(vec![format!("conflict ({err}): {}", root.display_user())]);
        }
    }
    lines.extend(outgrown_lines(&outgrown));
    for (src, tgt) in walk_source_files(req)? {
        if is_beneath(&tgt, &outgrown) {
            lines.push(format!("create {}", tgt.display_user()));
            continue;
        }
        // a file where a parent directory belongs blocks everything below it
        let blocker = tgt
            .ancestors()
            .skip(1)
            .take_while(|dir| dir.starts_with(root) && *dir != root.as_path())
            .find(|dir| is_blocking_dir(dir));
        if let Some(blocker) = blocker {
            let line = format!("conflict (not a directory): {}", blocker.display_user());
            if !lines.contains(&line) {
                lines.push(line);
            }
            continue;
        }
        let link_text = match copy_kind(req, &src)? {
            CopyKind::Link(text) if link_in_place(&tgt, &text) => continue,
            CopyKind::Link(text) => Some(text),
            CopyKind::Content => None,
        };
        let verb = match std::fs::symlink_metadata(&tgt) {
            Err(_) => "create",
            Ok(meta) if meta.file_type().is_symlink() => "replace symlink",
            Ok(meta) if meta.is_file() => {
                // apply rewrites every existing file with the source's content
                // and mode, so only a file that already matches both is skipped
                if link_text.is_none() && file_matches(&src, &tgt, &meta) {
                    continue;
                }
                "overwrite"
            }
            // apply cannot copy a file over a directory and stops with an error
            Ok(_) => "conflict (not a file):",
        };
        let note = if edited.contains(&tgt) {
            " (edited since mise last wrote it)"
        } else {
            ""
        };
        let link = link_text.map_or_else(String::new, |text| {
            format!(" -> {}", printable(&text.display_user()))
        });
        lines.push(format!("{verb} {}{link}{note}", tgt.display_user()));
    }
    lines.extend(backup_lines(req, rendered));
    Ok(lines)
}

/// The copy targets an apply would overwrite with different content that no
/// history tracks, so neither `mise dot undo` nor a rollback can bring the
/// edit back. A file mise has no record of counts: it may be the user's.
fn unrecoverable_overwrites(config: &Config, plan: &ApplyPlan<'_>) -> Result<Vec<String>> {
    // loaded when a path needs classifying, so a tracking error surfaces then
    // and not for an apply that overwrites nothing
    let mut tracked: Option<crate::history::tracked::TrackedSet> = None;
    // history keeps the path: covered by an entry and not left out by an
    // exclude rule, and this run records history
    let mut is_tracked = |path: &Path| -> Result<bool> {
        if !crate::history::config::can_record() {
            return Ok(false);
        }
        if tracked.is_none() {
            tracked = Some(crate::history::tracked::TrackedSet::from_config(config)?);
        }
        let Some(set) = tracked.as_ref() else {
            return Ok(false);
        };
        if !set.would_capture(path)? {
            return Ok(false);
        }
        // history saves a symlinked directory as the link alone, so a file
        // reached through one below the tracked path is not kept
        let Some(owner) = set.entry_for(path) else {
            return Ok(false);
        };
        let through_link = path
            .ancestors()
            .skip(1)
            .take_while(|dir| dir.starts_with(&owner.path) && *dir != owner.path.as_path())
            .any(file::is_symlink_or_junction);
        Ok(!through_link)
    };
    let mut out = vec![];
    for (req, _) in &plan.todo {
        if req.mode != FileMode::Copy || keeps_existing(req) {
            continue;
        }
        let mut pairs = vec![];
        // what is seen through a link apply replaces stays where it is
        let outgrown = outgrown_links(req)?;
        if req.source.is_dir() {
            // a file or link where the directory belongs is replaced by it
            // under `--force`, whatever the source holds
            // (a link to a directory stays and the files go through it)
            if req.target.exists()
                && !req.target.is_dir()
                && !is_beneath(&req.target, &outgrown)
                && !is_tracked(&req.target)?
            {
                out.push(req.target.display_user().to_string());
            }
            // an unreadable source stops the apply before anything is written
            for (src, tgt) in walk_source_files(req)? {
                // a link that already holds the text is left alone
                if is_beneath(&tgt, &outgrown)
                    || matches!(copy_kind(req, &src)?, CopyKind::Link(text) if link_holds(&tgt, &text))
                {
                    continue;
                }
                pairs.push((src, tgt));
            }
        } else if !is_beneath(&req.target, &outgrown) {
            pairs.push((req.source.clone(), req.target.clone()));
        }
        for (src, tgt) in pairs {
            let Ok(meta) = std::fs::symlink_metadata(&tgt) else {
                continue;
            };
            // a link is replaced by a file, which history cannot bring back
            let replaced = if meta.file_type().is_symlink() {
                true
            } else if meta.is_file() {
                // a mode-only difference is a repair, not a lost edit
                !matches!((std::fs::read(&tgt), std::fs::read(&src)), (Ok(a), Ok(b)) if a == b)
            } else {
                // `--force` removes a directory where a file copy belongs,
                // with everything in it; inside a directory copy it is a
                // conflict that stops the apply instead
                meta.is_dir() && !req.source.is_dir()
            };
            let kept = if !replaced {
                true
            } else if meta.is_dir() {
                // every file the removal takes must be kept by history
                // and the directory itself, which an undo must recreate
                let mut all = is_tracked(&tgt)?;
                if all {
                    for file in files_under(&tgt)? {
                        if !is_tracked(&file)? {
                            all = false;
                            break;
                        }
                    }
                }
                all
            } else {
                is_tracked(&tgt)?
            };
            if !kept {
                out.push(tgt.display_user().to_string());
            }
        }
    }
    Ok(out)
}

/// The files and links below `dir`, none followed. A directory that cannot be
/// listed is an error, so the apply stops before removing what it cannot see.
fn files_under(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut out = vec![];
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        let entries = std::fs::read_dir(&next)
            .wrap_err_with(|| format!("cannot list {}", next.display_user()))?;
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                stack.push(path);
            } else {
                out.push(path);
            }
        }
    }
    Ok(out)
}

/// Without a terminal nobody can confirm replacing a copy target that holds
/// content history cannot restore, so apply fails and names `--yes` instead of
/// discarding it silently.
fn refuse_unattended_overwrite(config: &Config, plan: &ApplyPlan<'_>) -> Result<()> {
    let targets = unrecoverable_overwrites(config, plan)?;
    if targets.is_empty() {
        return Ok(());
    }
    bail!(
        "files: applying would overwrite {} and nothing keeps the current content, but there was nobody to ask; run `mise dot diff` to review it, then pass --yes to proceed non-interactively",
        targets.iter().take(5).join(", ")
            + &if targets.len() > 5 {
                format!(" and {} more", targets.len() - 5)
            } else {
                String::new()
            }
    )
}

/// Something sits at `dir` that is not a directory, a dangling symlink
/// included, so nothing can be created below it.
fn is_blocking_dir(dir: &Path) -> bool {
    std::fs::symlink_metadata(dir).is_ok() && !dir.is_dir()
}

fn file_matches(src: &Path, tgt: &Path, tgt_meta: &std::fs::Metadata) -> bool {
    let Ok(src_meta) = std::fs::metadata(src) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if src_meta.permissions().mode() & 0o7777 != tgt_meta.permissions().mode() & 0o7777 {
            return false;
        }
    }
    #[cfg(not(unix))]
    let _ = (&src_meta, tgt_meta);
    matches!((std::fs::read(tgt), std::fs::read(src)), (Ok(a), Ok(b)) if a == b)
}

pub fn execute_apply(
    config: &Config,
    plan: ApplyPlan<'_>,
    opts: &ApplyOpts,
    written: &mut Vec<PathBuf>,
) -> Result<bool> {
    execute_layer(config, plan, opts, written, true)
}

/// Remove one of the links that reconciliation found stale.
fn remove_reconciled_link(
    link: &ManagedLink,
    reconciliation: &SymlinkEachReconciliation,
    written: &mut Vec<PathBuf>,
) -> Result<()> {
    if link_points_to(&link.source, &link.target) {
        crate::managed_files::refuse_untrusted_parent_as_root(&link.target)?;
        let item = link.target.display_user().to_string();
        // parents up to the entry target may be pruned once empty
        let root = reconciliation
            .targets
            .iter()
            .find(|target| link.target.starts_with(target));
        let mut paths = vec![(link.target.clone(), Capture::Full)];
        if let Some(root) = root {
            paths.extend(
                dirs_between(&link.target, root)
                    .into_iter()
                    .map(|dir| (dir, Capture::Shallow)),
            );
        }
        let pending = journal::begin_changes_with(DOTFILES_PART, &item, paths)?;
        // a junction or directory symlink is refused by `remove_file` on Windows
        file::remove_symlink_or_junction(&link.target)?;
        written.push(link.target.clone());
        journal::commit_changes(pending);
    }
    Ok(())
}

/// [`execute_apply`]; `announce_noop` is whether a plan with nothing to do
/// says so, which a dependency round that is not the last one does not.
fn execute_layer(
    config: &Config,
    plan: ApplyPlan<'_>,
    opts: &ApplyOpts,
    written: &mut Vec<PathBuf>,
    announce_noop: bool,
) -> Result<bool> {
    let has_reconciliation = !plan.reconciliation.stale_links.is_empty();
    if plan.todo.is_empty() && !has_reconciliation {
        if !opts.dry_run {
            track_walking_targets(config, plan.requests)?;
            prune_after_apply([], &plan);
            for req in plan.record_symlink_each {
                let pending = journal::begin_changes(
                    DOTFILES_PART,
                    &req.target_raw,
                    [symlink_each_state_path(req)],
                )?;
                save_symlink_each_state(req);
                journal::commit_changes(pending);
            }
            record_target_digests(&plan.record_digests)?;
            crate::dotfile_groups::record_applied(
                plan.requests
                    .iter()
                    .filter(|req| records_group_ownership(&[], req)),
            );
        }
        if announce_noop {
            info!("files: all files are applied");
        }
        return Ok(true);
    }
    if opts.dry_run {
        for link in &plan.reconciliation.stale_links {
            miseprintln!("rm {}", link.target.display_user());
        }
        for (req, rendered) in &plan.todo {
            // template state wasn't computed (no rendering on dry runs), so
            // the entry may already be converged
            let conditional = req.mode == FileMode::Template && rendered.is_none();
            let suffix = if conditional { " (if changed)" } else { "" };
            let edited = match edited_copy_targets(req).len() {
                0 => String::new(),
                1 if !req.source.is_dir() => " (edited since mise last wrote it)".to_string(),
                n => format!(" ({n} edited since mise last wrote them)"),
            };
            let removes = removes_target(req, rendered.as_deref());
            if !removes {
                for line in outgrown_lines(&outgrown_links(req)?) {
                    miseprintln!("{line}");
                }
            }
            miseprintln!("{}{suffix}{edited}", describe(req)?);
            for line in backup_lines(req, rendered.as_deref()) {
                miseprintln!("{line}");
            }
            if !removes {
                for line in repointed_lines(&repointed_links(req)?) {
                    miseprintln!("{line}");
                }
            }
            // a source an earlier round writes is not there to compare yet
            let deferred = req.mode.has_source() && !req.source.exists() && !keeps_existing(req);
            if opts.verbose && !conditional && !deferred {
                print_diff(config, req, rendered.as_deref())?;
            }
        }
        return Ok(true);
    }
    for (req, rendered) in &plan.todo {
        if req.mode == FileMode::Template
            && let Some(rendered) = rendered
        {
            warn_if_template_target_edited(req, rendered);
        }
        warn_if_copy_targets_edited(req);
    }
    if !opts.yes && !Settings::get().yes && !console::user_attended_stderr() {
        refuse_unattended_overwrite(config, &plan)?;
    }
    if prompt::should_ask(opts.yes) {
        let list = plan
            .todo
            .iter()
            .map(|(r, _)| r.target_raw.clone())
            .chain(
                plan.reconciliation
                    .targets
                    .iter()
                    .map(|target| target.display_user()),
            )
            .unique()
            .collect::<Vec<_>>()
            .join(", ");
        for link in &plan.reconciliation.stale_links {
            eprintln!("  rm {}", link.target.display_user());
        }
        for (req, rendered) in &plan.todo {
            for line in confirmation_lines(req, rendered.as_deref())? {
                eprintln!("  {line}");
            }
        }
        eprintln!(
            "files: applying makes the live targets match the repository, replacing local edits.\n\
             files: run `mise dot diff` to review the differences first."
        );
        if !prompt::confirm_with_default(format!("files: apply {list}?"), false)?.is_yes() {
            info!("files: skipped");
            return Ok(false);
        }
    }
    // a walking entry's target is shared with the user's files, so what a later removal may take
    // with it is only what mise created there; what is there now is told apart before writing
    track_walking_targets(config, plan.requests)?;
    // those only a narrowed request needs gone stay until its source is checked
    let overlaps = |link: &ManagedLink, req: &FileRequest| {
        let meets = |path: &Path| link.target.starts_with(path) || path.starts_with(&link.target);
        if req.only.is_empty() {
            meets(&req.target)
        } else {
            req.only.iter().any(|path| meets(path))
        }
    };
    let (held, stale): (Vec<_>, Vec<_>) =
        plan.reconciliation.stale_links.iter().partition(|link| {
            let mut overlapping = plan
                .todo
                .iter()
                .filter(|(req, _)| overlaps(link, req))
                .peekable();
            overlapping.peek().is_some() && overlapping.all(|(req, _)| !req.only.is_empty())
        });
    for link in stale {
        remove_reconciled_link(link, &plan.reconciliation, written)?;
    }
    let mut removals = vec![];
    let mut done = vec![];
    let mut seeded: Vec<&FileRequest> = vec![];
    // the request being applied, and where its writes start in `written`
    let mut current = None;
    let applied = (|| -> Result<()> {
        for (req, rendered) in &plan.todo {
            current = Some((*req, written.len()));
            recheck_removal(req, rendered.as_deref(), opts.force)?;
            refuse_untrusted_parents(req)?;
            // its paths were picked from a directory, which may also be gone now
            if !req.only.is_empty() && !req.source.is_dir() {
                bail!("{}", narrowed_to_file_reason(req));
            }
            if !req.only.is_empty() {
                for link in held.iter().filter(|link| overlaps(link, req)) {
                    remove_reconciled_link(link, &plan.reconciliation, written)?;
                }
                // what was removed is not something this entry wrote
                current = Some((*req, written.len()));
            }
            // before anything changes, so a link that cannot be recorded is not made
            crate::copied_links::record(req)?;
            // a link to a source directory unfolded into a real one is a directory mise made
            let unfolded = written.len();
            let unfold = match req.mode {
                FileMode::SymlinkEach => record_replaced_links(req)
                    .and_then(|()| outgrown_links(req))
                    .and_then(|links| unfold_links(links, written))
                    .and_then(|()| unfold_source_links(req, written)),
                FileMode::Absent => Ok(()),
                _ if removes_target(req, rendered.as_deref()) => Ok(()),
                _ => outgrown_links(req).and_then(|links| {
                    if !links.is_empty() && shares_target(req) {
                        ensure_sources_copyable(req)?;
                    }
                    unfold_links(links, written)
                }),
            };
            let unfolded = written[unfolded..].to_vec();
            if records_created_dirs(req) {
                record_created_dirs(req, &unfolded);
            }
            // what was unfolded stays unfolded when a later step fails, so it is recorded then too
            let recording = |result: Result<()>| {
                if result.is_err() && shares_target(req) {
                    crate::created_dirs::record(&req.target, &unfolded);
                }
                result
            };
            recording(unfold)?;
            // the files beneath an unfolded link can be vetted themselves now
            if !unfolded.is_empty() {
                recording(refuse_untrusted_parents(req))?;
            }
            // the links the entry recorded as its own, which a failed apply may finish pruning
            // (see `settle_failed_apply`)
            // each with where it points now, which the captured link must match exactly
            let mut stale = HashMap::new();
            if req.mode == FileMode::SymlinkEach {
                recording(stale_links(req).map(|links| {
                    stale.extend(links.into_iter().filter_map(|link| {
                        std::fs::read_link(&link).ok().map(|dest| (link, dest))
                    }));
                }))?;
            }
            let mut pending = None;
            recording((|| {
                pending = Some(journal::begin_changes_with(
                    DOTFILES_PART,
                    &req.target_raw,
                    touched_paths(req)?,
                )?);
                Ok(())
            })())?;
            let pending = pending.expect("journal begun");
            let start = written.len();
            // what is missing now is what a failed apply may have to take away again
            let mut created = missing_ancestors(&req.target);
            let walks = shares_target(req);
            // what a forced apply replaces with a directory, which is then mise's too
            // (counted once the apply has run, as it may follow a link rather than replace it)
            let mut replaceable = vec![];
            if walks {
                if std::fs::symlink_metadata(&req.target).is_err() {
                    created.push(req.target.clone());
                }
                if opts.force && blocks_dir(&req.target) {
                    replaceable.push((req.target.clone(), vec![req.target.clone()]));
                }
                // and the directories the walk creates beneath it
                for (_, target) in walk_source_files(req).unwrap_or_default() {
                    created.extend(missing_ancestors(&target));
                    if opts.force {
                        replaceable.extend(replaceable_ancestors(&req.target, &target));
                    }
                }
            }
            let applied = match apply_one(req, rendered.as_deref(), written) {
                Ok(()) => Ok(pending),
                Err(err) => {
                    settle_failed_apply(req, &created, &stale, pending);
                    Err(err)
                }
            };
            if walks {
                let replaced = replaceable
                    .into_iter()
                    .filter(|(blocker, _)| !blocks_dir(blocker) && blocker.is_dir())
                    .flat_map(|(_, dirs)| dirs);
                let mut made = [created.as_slice(), unfolded.as_slice()].concat();
                made.extend(replaced);
                crate::created_dirs::record(&req.target, &made);
            }
            let pending = applied?;
            // a target that appeared since planning is left alone and not
            // written, so it is not this group's to prune
            if req.create_if_missing && written[start..].contains(&req.target) {
                seeded.push(*req);
            }
            if apply_removes_target(req, rendered.as_deref()) {
                removals.push(*req);
            }
            if req.mode == FileMode::SymlinkEach {
                save_symlink_each_state(req);
            }
            journal::commit_changes(pending);
            if removes_target(req, rendered.as_deref()) {
                info!(
                    "files: removed {} (template rendered empty)",
                    req.target.display_user()
                );
            } else {
                info!("files: {}", describe_applied(req)?);
            }
            done.push(*req);
        }
        Ok(())
    })();
    if let Err(err) = applied {
        // what the entries before the failure wrote is a group's all the
        // same. Only those, and entries that needed no change, are
        // recorded: a target still waiting to be written may hold the
        // user's edits, which must not be recorded as mise's
        crate::dotfile_groups::record_applied(plan.requests.iter().filter(|req| {
            (done.iter().any(|d| std::ptr::eq(*d, *req))
                || !plan.todo.iter().any(|(todo, _)| std::ptr::eq(*todo, *req)))
                && records_group_ownership(&seeded, req)
        }));
        // the entry that failed may have written some of its files, such
        // as part of a copied tree; those, and only those, are recorded
        if let Some((req, start)) = current
            && !done.iter().any(|d| std::ptr::eq(*d, req))
        {
            crate::dotfile_groups::record_written(req, &written[start..]);
        }
        return Err(err);
    }
    prune_after_apply(removals, &plan);
    record_target_digests(&plan.record_digests)?;
    for req in plan.record_symlink_each {
        if !plan.todo.iter().any(|(todo, _)| std::ptr::eq(*todo, req)) {
            let pending = journal::begin_changes(
                DOTFILES_PART,
                &req.target_raw,
                [symlink_each_state_path(req)],
            )?;
            save_symlink_each_state(req);
            journal::commit_changes(pending);
        }
    }
    cleanup_reconciled_directories(&plan.reconciliation)?;
    crate::dotfile_groups::record_applied(
        plan.requests
            .iter()
            .filter(|req| records_group_ownership(&seeded, req)),
    );
    let applied = plan
        .todo
        .iter()
        .map(|(r, _)| r.target_raw.clone())
        .chain(
            plan.reconciliation
                .targets
                .iter()
                .map(|target| target.display_user()),
        )
        .unique()
        .collect::<Vec<_>>();
    info!("files: applied {}", applied.join(", "));
    Ok(true)
}

/// Plan and validate an apply without changing targets. Templates are rendered
/// here so execution writes exactly the content that was validated.
pub fn plan_apply<'a>(
    config: &Config,
    requests: &'a [FileRequest],
    opts: &ApplyOpts,
    secrets: &SecretValues,
) -> Result<ApplyPlan<'a>> {
    let active_requests = files_from_config(config)?;
    plan_apply_with_active(config, requests, &active_requests, opts, secrets)
}

/// Plan an apply against the requests that will be active when it executes.
/// This is used by transactional config updates that apply before saving the
/// prospective configuration.
pub fn plan_apply_with_active<'a>(
    config: &Config,
    requests: &'a [FileRequest],
    active_requests: &[FileRequest],
    opts: &ApplyOpts,
    secrets: &SecretValues,
) -> Result<ApplyPlan<'a>> {
    plan_apply_after(config, requests, active_requests, opts, secrets, &[])
}

/// [`plan_apply_with_active`] for a round of dependent entries. `pending` are
/// the targets earlier rounds will create, which a dry run has not written, and
/// whether each is a directory with files beneath it: a source there is not
/// missing, only not yet written.
fn plan_apply_after<'a>(
    config: &Config,
    requests: &'a [FileRequest],
    active_requests: &[FileRequest],
    opts: &ApplyOpts,
    secrets: &SecretValues,
    pending: &[(PathBuf, bool)],
) -> Result<ApplyPlan<'a>> {
    validate_composed_file_footprints(requests)?;
    // pre-rendered template output rides along so it's written as compared,
    // and exec() in templates runs once per apply
    let mut todo: Vec<(&FileRequest, Option<String>)> = vec![];
    let mut missing_sources = vec![];
    let mut broken = vec![];
    let mut conflicts = vec![];
    let mut record_symlink_each = vec![];
    let mut record_digests = vec![];
    let mut prune_leftovers = vec![];
    let mut missing_permission_targets = vec![];
    for (index, req) in requests.iter().enumerate() {
        // a tracked file is never written: history captures it as it is
        if req.mode == FileMode::Track {
            continue;
        }
        // as root, a link another user made in a parent directory would send
        // the write wherever that user likes, so it is never followed
        if let Some(reason) = untrusted_parents(req).unwrap_or_else(|err| Some(err.to_string())) {
            broken.push(format!("  [dotfiles].\"{}\": {reason}", req.target_raw));
            continue;
        }
        // report every problem in one pass instead of fix-and-retry — a
        // render or check failure on one entry must not hide the rest
        if opts.dry_run
            && req.mode.has_source()
            && !req.source.exists()
            && pending_source(&req.source, pending)
        {
            // nothing to compare with or walk until the earlier round has run;
            // what does not depend on the source is still checked: how a copy
            // or a walk meets its target depends on what the source will be
            if !matches!(req.mode, FileMode::SymlinkEach | FileMode::Copy) {
                conflicts.extend(find_conflicts(req)?);
            }
            todo.push((req, None));
            continue;
        }
        // what an earlier entry puts there is not written yet in a dry run, or
        // when both are in this round. `execute_layer` checks the source again,
        // for what paths as written do not tell
        let replaced = || {
            let source = lexical_normalize(&req.source);
            let mut created = pending.to_vec();
            add_created(&mut created, &requests[..index]);
            created
                .iter()
                .rfind(|(target, _)| *target == source)
                .is_some_and(|(_, walks)| !walks)
        };
        if !req.only.is_empty() && (replaced() || narrowed_to_file(req)) {
            broken.push(format!("  {}", narrowed_to_file_reason(req)));
            continue;
        }
        if req.mode.has_source() && !req.source.exists() && !keeps_existing(req) {
            missing_sources.push(format!(
                "  [dotfiles].\"{}\": {}",
                req.target_raw,
                req.source.display_user()
            ));
            continue;
        }
        // a permissions-only entry never creates its target and never
        // follows a link there: nothing to do is not an error. A missing
        // directory another entry of this apply creates is decided once
        // every entry is planned.
        if req.mode == FileMode::Permissions
            && let Some(reason) = permissions_target_unavailable(req)?
        {
            if std::fs::symlink_metadata(&req.target).is_err() {
                missing_permission_targets.push((req, reason));
            } else {
                warn!(
                    "[dotfiles].\"{}\": {reason}; permissions not set",
                    req.target_raw
                );
            }
            continue;
        }
        // rendering can run exec() and reading from fnox can prompt — a dry
        // run must not execute anything, so list these entries without
        // computing their current state
        if opts.dry_run
            && matches!(req.mode, FileMode::Template | FileMode::Fnox)
            && !keeps_existing(req)
        {
            conflicts.extend(find_conflicts(req)?);
            todo.push((req, None));
            continue;
        }
        let rendered = match req.mode {
            FileMode::Template | FileMode::Fnox if !keeps_existing(req) => {
                match computed_content(config, req, secrets) {
                    Ok(rendered) => Some(rendered),
                    // already carries the entry's context
                    Err(err) => {
                        broken.push(format!("  {err}"));
                        continue;
                    }
                }
            }
            _ => None,
        };
        match check_rendered(req, rendered.as_deref()) {
            Ok(FileState::Applied) => {
                // a target already gone can still leave directories an
                // earlier prune could not remove; retry them after the run
                if apply_removes_target(req, rendered.as_deref()) && has_leftover_created_dirs(req)
                {
                    prune_leftovers.push(req);
                }
                if req.mode == FileMode::SymlinkEach && symlink_each_state_needs_update(req)? {
                    record_symlink_each.push(req);
                }
                if let Some(update) = target_digest_update(req, rendered) {
                    record_digests.push((req, update));
                }
                continue;
            }
            Ok(_) => {}
            Err(err) => {
                broken.push(format!("  [dotfiles].\"{}\": {err}", req.target_raw));
                continue;
            }
        }
        if removes_target(req, rendered.as_deref()) {
            if matches!(empty_render_target(req)?, EmptyRenderTarget::Conflict(_)) {
                conflicts.push(req.target.clone());
            }
        } else {
            conflicts.extend(find_conflicts(req)?);
        }
        todo.push((req, rendered));
    }
    let mut problems = vec![];
    if !missing_sources.is_empty() {
        problems.push(format!(
            "sources do not exist:\n{}",
            missing_sources.join("\n")
        ));
    }
    if !broken.is_empty() {
        problems.push(format!("entries with errors:\n{}", broken.join("\n")));
    }
    if !conflicts.is_empty() && !opts.force {
        problems.push(format!(
            "refusing to overwrite existing files ({}):\n{}",
            opts.force_hint,
            conflicts
                .iter()
                .map(|p| format!("  {}", p.display_user()))
                .collect::<Vec<_>>()
                .join("\n")
        ));
    }
    if !problems.is_empty() {
        bail!("files: {}", problems.join("\nfiles: "));
    }
    // entries run in order, so one that creates a directory a
    // permissions-only entry names has made it by the time the chmod runs
    let mut deferred = vec![];
    for (req, reason) in missing_permission_targets {
        if todo.iter().any(|(other, _)| {
            // an absent entry removes rather than creates
            !matches!(other.mode, FileMode::Permissions | FileMode::Absent)
                && other.target.starts_with(&req.target)
        }) || opts.dry_run && pending_source(&req.target, pending)
        {
            deferred.push((req, None));
        } else {
            warn!(
                "[dotfiles].\"{}\": {reason}; permissions not set",
                req.target_raw
            );
        }
    }
    todo.extend(deferred);
    let claimed_dirs = if !prune_leftovers.is_empty()
        || todo.iter().any(|(req, rendered)| {
            apply_removes_target(req, rendered.as_deref()) && !removal_created_dirs(req).is_empty()
        }) {
        claimed_dirs(active_requests)?
    } else {
        HashSet::new()
    };
    Ok(ApplyPlan {
        todo,
        record_symlink_each,
        record_digests,
        prune_leftovers,
        claimed_dirs,
        reconciliation: plan_symlink_each_reconciliation(active_requests, requests)?,
        requests,
    })
}

/// What [`apply_one`] would move to a backup for a forced `req`, going by what
/// is on disk. What it merely overwrites, merges into or chmods is not here.
fn moved_aside(req: &FileRequest, rendered: Option<&str>) -> Vec<PathBuf> {
    // what is seen through a link apply replaces stays where it is
    if outgrown_links(req).is_ok_and(|links| is_beneath(&req.target, &links)) {
        return vec![];
    }
    // a link holds only its destination, so it is never moved aside
    let real = |path: &Path| {
        path.symlink_metadata()
            .ok()
            .filter(|_| !file::is_symlink_or_junction(path))
    };
    let target = &req.target;
    let moves_target = if removes_target(req, rendered) {
        // a file mise wrote is deleted; anyone else's is kept
        !matches!(
            empty_render_target(req),
            Ok(EmptyRenderTarget::Absent | EmptyRenderTarget::Owned)
        ) && real(target).is_some()
    } else {
        match req.mode {
            FileMode::Symlink => real(target).is_some(),
            FileMode::SymlinkEach => {
                // files where links go, and whatever blocks a directory
                let mut moved = vec![];
                let folded = folded_source_links(req).unwrap_or_default();
                for (source, leaf) in walk_source_files(req).unwrap_or_default() {
                    // what is seen through a link apply replaces stays put.
                    // One at the target itself is written through, unless it
                    // leads into the source
                    let through_link = folded.iter().any(|(link, _)| leaf.starts_with(link))
                        || leaf
                            .ancestors()
                            .skip(1)
                            .take_while(|dir| *dir != target && dir.starts_with(target))
                            .any(file::is_symlink_or_junction);
                    if through_link {
                        continue;
                    }
                    if real(&leaf).is_some()
                        && !matches!(
                            check_symlink(&source, &leaf, req.relative),
                            Ok(FileState::Applied)
                        )
                    {
                        moved.push(leaf.clone());
                    }
                    moved.extend(
                        leaf.ancestors()
                            .skip(1)
                            .take_while(|dir| dir.starts_with(target))
                            .filter(|dir| real(dir).is_some_and(|meta| !meta.is_dir()))
                            .map(Path::to_path_buf),
                    );
                }
                // the target too, when the source holds no file
                if real(target).is_some_and(|meta| !meta.is_dir()) {
                    moved.push(target.clone());
                }
                return moved;
            }
            // a copied directory is merged into, a file at its root is not
            FileMode::Copy if req.source.is_dir() => {
                real(target).is_some_and(|meta| !meta.is_dir())
            }
            // writing a file overwrites a file, and moves only a directory
            FileMode::Copy | FileMode::Template | FileMode::Content | FileMode::Fnox => {
                real(target).is_some_and(|meta| meta.is_dir())
            }
            FileMode::Permissions | FileMode::Absent | FileMode::Track => false,
        }
    };
    moves_target.then(|| target.clone()).into_iter().collect()
}

/// Where a plan says what applying `req` would replace is kept.
fn backup_lines(req: &FileRequest, rendered: Option<&str>) -> Vec<String> {
    let mut moved = moved_aside(req, rendered);
    moved.sort();
    moved.dedup();
    moved
        .iter()
        .map(|path| {
            format!(
                "  {} would be moved to {}",
                printable(&path.display_user()),
                printable(&crate::apply_backup::planned(path).display_user())
            )
        })
        .collect()
}

/// The plan classified a removal's target before the confirmation prompt; an
/// edit made since then must not be removed without `--force`.
/// The plan vetted the target's parents before the confirmation prompt and
/// any template ran; root looks again before it writes, and before the journal
/// opens, so a refusal leaves nothing to recover. The files a walked directory
/// places are vetted here too: a link at the target, or beneath it, is a
/// parent of theirs. See [`crate::managed_files::untrusted_parent_as_root`].
fn refuse_untrusted_parents(req: &FileRequest) -> Result<()> {
    use crate::managed_files::refuse_untrusted_parent_as_root;
    if !crate::managed_files::checks_parents_as_root() {
        return Ok(());
    }
    let outgrown = outgrown_links(req)?;
    refuse_untrusted_parent_as_root(vetted_path(&req.target, &outgrown))?;
    if walks_source_dir(req) {
        for target in vetted_targets(req, &outgrown)? {
            refuse_untrusted_parent_as_root(&target)?;
        }
    }
    Ok(())
}

/// Why root refuses `req` before anything is written: the plan asks what
/// [`refuse_untrusted_parents`] asks at the moment of the change, for the
/// target and every file a walked directory places, so a dry run fails where
/// apply would.
fn untrusted_parents(req: &FileRequest) -> Result<Option<String>> {
    untrusted_parents_for(req, crate::managed_files::checks_parents_as_root())
}

/// [`untrusted_parents`] with whether mise runs as root passed in.
fn untrusted_parents_for(req: &FileRequest, as_root: bool) -> Result<Option<String>> {
    let outgrown = if as_root {
        outgrown_links(req)?
    } else {
        vec![]
    };
    untrusted_parents_beside(req, as_root, &outgrown)
}

/// [`untrusted_parents_for`] with the links apply unfolds first passed in.
fn untrusted_parents_beside(
    req: &FileRequest,
    as_root: bool,
    outgrown: &[PathBuf],
) -> Result<Option<String>> {
    use crate::managed_files::untrusted_parent_for;
    if let Some(reason) = untrusted_parent_for(vetted_path(&req.target, outgrown), as_root)? {
        return Ok(Some(reason));
    }
    if as_root && walks_source_dir(req) {
        for target in vetted_targets(req, outgrown)? {
            if let Some(reason) = untrusted_parent_for(&target, as_root)? {
                return Ok(Some(format!("{}: {reason}", target.display_user())));
            }
        }
    }
    Ok(None)
}

/// The paths whose parents root vets before a walked directory is written:
/// every file it places.
fn vetted_targets(req: &FileRequest, outgrown: &[PathBuf]) -> Result<Vec<PathBuf>> {
    Ok(walk_source_files(req)?
        .into_iter()
        .map(|(_, target)| vetted_path(&target, outgrown).to_path_buf())
        .unique()
        .collect())
}

/// The path whose parents root vets before it writes `path`. Apply puts a
/// directory in place of an `outgrown` link before it writes beneath it, so
/// such a file is never reached through the link, and the link is what is
/// vetted for it.
fn vetted_path<'a>(path: &'a Path, outgrown: &'a [PathBuf]) -> &'a Path {
    outgrown
        .iter()
        .find(|link| path.starts_with(link))
        .map_or(path, PathBuf::as_path)
}

/// Whether `req` places each file of a source directory under its target,
/// so that a link beneath the target is a parent of what it writes.
fn walks_source_dir(req: &FileRequest) -> bool {
    (req.mode == FileMode::SymlinkEach || req.mode == FileMode::Copy) && req.source.is_dir()
}

fn recheck_removal(req: &FileRequest, rendered: Option<&str>, force: bool) -> Result<()> {
    if !force
        && removes_target(req, rendered)
        && let EmptyRenderTarget::Conflict(reason) = empty_render_target(req)?
    {
        bail!(
            "files: {} changed during apply: {reason}; use --force to remove it",
            req.target.display_user()
        );
    }
    Ok(())
}

/// The digest a converged template or single-file copy must record, if any.
/// Recording every template, not just `remove_empty` ones, means turning
/// `remove_empty` on later still finds the evidence that the current file is
/// mise's. A copy can match its source without a write, such as after `mise dot
/// add` took an edit into the source; without a new record the next source
/// would seem to overwrite that edit.
fn target_digest_update(req: &FileRequest, rendered: Option<String>) -> Option<String> {
    let digest = match req.mode {
        // what `create_if_missing` left alone may be the user's
        FileMode::Copy if !req.source.is_dir() && !keeps_existing(req) => {
            mise_util::hash::file_hash_sha256(&req.source, None).ok()?
        }
        FileMode::Template => {
            let rendered = rendered?;
            // a converged removal wrote nothing; the record keeps the last write
            if removes_target(req, Some(&rendered)) {
                return None;
            }
            content_digest(&rendered)
        }
        _ => return None,
    };
    let recorded = load_target_state(req).and_then(|state| state.content_digest);
    // a target that cannot be read passes for converged by its mode alone
    // (`permissions = "0200"`, say), which does not prove what it holds
    let holds = || LastWrite::of(&req.target, Some(&digest)) == LastWrite::Unchanged;
    (recorded.as_ref() != Some(&digest) && holds()).then_some(digest)
}

/// Journal and write the records of converged templates and copies.
fn record_target_digests(updates: &[(&FileRequest, String)]) -> Result<()> {
    for (req, digest) in updates {
        let pending =
            journal::begin_changes(DOTFILES_PART, &req.target_raw, [target_state_path(req)])?;
        save_target_digest(req, digest.clone());
        journal::commit_changes(pending);
    }
    Ok(())
}

fn cleanup_reconciled_directories(reconciliation: &SymlinkEachReconciliation) -> Result<()> {
    let created = crate::created_dirs::CreatedDirs::load();
    for target in &reconciliation.targets {
        let removed = remove_empty_dirs_upward(
            reconciliation
                .stale_links
                .iter()
                .filter(|link| link.target.starts_with(target))
                .filter_map(|link| link.target.parent()),
            |dir| dir != target && dir.starts_with(target) && created.may_remove(target, dir),
        )?;
        crate::created_dirs::forget(&removed);
    }
    Ok(())
}

pub struct UnapplyOpts {
    pub dry_run: bool,
    pub verbose: bool,
    /// remove targets whose ownership cannot be verified from their current
    /// state (for example a modified copy)
    pub force: bool,
    pub yes: bool,
}

#[derive(Debug)]
pub struct UnapplyPlan<'a> {
    req: &'a FileRequest,
    paths: Vec<PathBuf>,
    /// directory-walking modes share their target with unmanaged files, so
    /// only remove directories after their managed children are gone and only
    /// while they are empty
    cleanup_empty_dirs: bool,
    /// template dry-runs do not render, so the removal is conditional
    conditional: bool,
    /// remove persistent symlink-each ownership after successful cleanup
    clear_symlink_each_state: bool,
}

/// Remove configured whole-file entries without recursively deleting
/// directories that may contain unmanaged files. Symlinks carry their own
/// ownership evidence. Copies and templates must still match their source
/// unless `--force` was given.
pub fn plan_unapply<'a>(
    requests: &'a [FileRequest],
    opts: &UnapplyOpts,
) -> Result<Vec<UnapplyPlan<'a>>> {
    let mut todo = vec![];
    let mut problems = vec![];
    for req in requests {
        match plan_unapply_one(req, opts) {
            Ok(Some(plan)) => todo.push(plan),
            Ok(None) => {}
            Err(err) => problems.push(format!("  [dotfiles].\"{}\": {err}", req.target_raw)),
        }
    }
    if !problems.is_empty() {
        bail!(
            "files: cannot unapply these entries:\n{}",
            problems.join("\n")
        );
    }
    Ok(todo)
}

/// Resolve checks that may execute user-authored template functions. This runs
/// only after interactive confirmation, but still before any mutation.
pub fn resolve_unapply(
    config: &Config,
    plans: &mut Vec<UnapplyPlan<'_>>,
    opts: &UnapplyOpts,
    secrets: &SecretValues,
) -> Result<()> {
    if opts.dry_run {
        return Ok(());
    }
    let mut problems = vec![];
    let rendered = plans
        .iter()
        .map(|plan| {
            if plan.conditional {
                match computed_content(config, plan.req, secrets) {
                    Ok(rendered) => Some(rendered),
                    Err(err) => {
                        problems.push(format!("  [dotfiles].\"{}\": {err}", plan.req.target_raw));
                        None
                    }
                }
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    if !problems.is_empty() {
        bail!(
            "files: cannot unapply these entries:\n{}",
            problems.join("\n")
        );
    }

    // Template functions can change any selected target. Refresh every plan
    // only after all templates have rendered so no stale validation is used.
    let mut refreshed = Vec::with_capacity(plans.len());
    for (plan, rendered) in std::mem::take(plans).into_iter().zip(rendered) {
        let result = if let Some(rendered) = rendered {
            let mut paths = IndexMap::new();
            plan_expected_content(rendered.as_bytes(), &plan.req.target, false, &mut paths).map(
                |_| {
                    Some(UnapplyPlan {
                        req: plan.req,
                        paths: paths.into_keys().collect(),
                        cleanup_empty_dirs: false,
                        conditional: false,
                        clear_symlink_each_state: false,
                    })
                },
            )
        } else {
            plan_unapply_one(plan.req, opts)
        };
        match result {
            Ok(Some(plan)) => refreshed.push(plan),
            Ok(None) => {}
            Err(err) => problems.push(format!("  [dotfiles].\"{}\": {err}", plan.req.target_raw)),
        }
    }
    if !problems.is_empty() {
        bail!(
            "files: cannot unapply these entries:\n{}",
            problems.join("\n")
        );
    }
    *plans = refreshed;
    Ok(())
}

pub fn execute_unapply(
    config: &Config,
    plans: &[UnapplyPlan<'_>],
    opts: &UnapplyOpts,
) -> Result<()> {
    let todo = plans;
    if todo.is_empty() {
        info!("files: all files are unapplied");
        return Ok(());
    }
    if opts.dry_run {
        let created = crate::created_dirs::CreatedDirs::load();
        for plan in todo {
            for path in &plan.paths {
                let suffix = if plan.conditional {
                    " (if unchanged)"
                } else {
                    ""
                };
                miseprintln!("rm {}{suffix}", path.display_user());
            }
            for dir in prunable_created_dirs(plan.req) {
                miseprintln!("rmdir {} (if empty)", dir.display_user());
            }
            if plan.cleanup_empty_dirs && created.may_remove(&plan.req.target, &plan.req.target) {
                miseprintln!("rmdir {} (if empty)", plan.req.target.display_user());
            }
            if opts.verbose && plan.cleanup_empty_dirs {
                miseprintln!(
                    "  preserve unmanaged files under {}",
                    plan.req.target.display_user()
                );
            }
        }
        return Ok(());
    }
    if prompt::should_ask(opts.yes) {
        let list = todo
            .iter()
            .map(|plan| plan.req.target_raw.clone())
            .join(", ");
        if !prompt::confirm(format!("files: unapply {list}?"))?.is_yes() {
            info!("files: skipped");
            return Ok(());
        }
    }
    // The records go with their targets, so they are read up front. A plan
    // with no paths only clears the record of a target that is already gone;
    // the directories mise created for it may still be there and empty.
    let removals = todo
        .iter()
        .map(|plan| (plan.req, recorded_created_dirs(plan.req)))
        .filter(|(_, dirs)| !dirs.is_empty())
        .collect::<Vec<_>>();
    // Directories mise created go only when no entry that stays needs them.
    // Loaded before anything changes, so a config that cannot be read fails
    // the unapply rather than leaving it half done.
    let claimed = if !removals.is_empty() {
        let unapplied = todo
            .iter()
            .map(|plan| lexical_normalize(&plan.req.target))
            .collect::<HashSet<_>>();
        claimed_dirs(
            files_from_config(config)?
                .iter()
                .filter(|req| !unapplied.contains(&lexical_normalize(&req.target))),
        )?
    } else {
        HashSet::new()
    };
    for plan in todo {
        // every path, not only the target: a link beneath a walked directory
        // is a parent of the files in it
        for path in &plan.paths {
            crate::managed_files::refuse_untrusted_parent_as_root(path)?;
        }
        let mut paths: Vec<(PathBuf, Capture)> = plan
            .paths
            .iter()
            .map(|path| (path.clone(), Capture::Full))
            .collect();
        if plan.clear_symlink_each_state {
            paths.push((symlink_each_state_path(plan.req), Capture::Full));
        }
        let clear_target_state = target_state_path(plan.req).exists();
        if clear_target_state {
            paths.push((target_state_path(plan.req), Capture::Full));
        }
        if plan.cleanup_empty_dirs {
            // the upward walk removes directories that end up empty
            for path in &plan.paths {
                paths.extend(
                    dirs_between(path, &plan.req.target)
                        .into_iter()
                        .map(|dir| (dir, Capture::Shallow)),
                );
            }
            paths.push((plan.req.target.clone(), Capture::Shallow));
        }
        let pending = journal::begin_changes_with(DOTFILES_PART, &plan.req.target_raw, paths)?;
        let unapplied = unapply_one(plan);
        // also what went before a failure
        crate::copied_dirs::forget_missing(plan.req);
        unapplied?;
        if plan.clear_symlink_each_state {
            remove_symlink_each_state(plan.req)?;
        }
        if clear_target_state {
            remove_target_state(plan.req)?;
        }
        journal::commit_changes(pending);
    }
    // once every target is gone, so siblings no longer hold their parents
    prune_created_dirs(&removals, &claimed, &dirs::TILDE_HOME, false);
    info!(
        "files: unapplied {}",
        todo.iter()
            .map(|plan| plan.req.target_raw.clone())
            .join(", ")
    );
    Ok(())
}

fn plan_unapply_one<'a>(
    req: &'a FileRequest,
    opts: &UnapplyOpts,
) -> Result<Option<UnapplyPlan<'a>>> {
    let mut paths = IndexMap::<PathBuf, ()>::new();
    let mut cleanup_empty_dirs = false;
    let mut conditional = false;
    let mut clear_symlink_each_state = false;
    // as root, a parent link another user made is never followed
    if let Some(reason) = crate::managed_files::untrusted_parent_as_root(&req.target)? {
        bail!("{reason}");
    }
    // what is seen through a link apply has yet to replace is not mise's
    // (a link at a walked directory's target is removed whole or not at all)
    let target_is_link = file::is_symlink_or_junction(&req.target);
    let outgrown = if target_is_link && walks_source_dir(req) {
        vec![]
    } else {
        outgrown_links(req)?
    };
    if records_created_dirs(req)
        && (!req.target.exists() && !req.target.is_symlink() || !outgrown.is_empty())
    {
        // Nothing to remove, but a record left by an earlier removal (a
        // `remove_empty` apply, or the user deleting the file) still claims
        // the path and the directories mise created for it; execute clears
        // the record and prunes those directories with the (empty) plan.
        return Ok(target_state_path(req).exists().then_some(UnapplyPlan {
            req,
            paths: vec![],
            cleanup_empty_dirs: false,
            conditional: false,
            clear_symlink_each_state: false,
        }));
    }
    match req.mode {
        // A Windows file link that came out as a copy is planned by content further down; one
        // that is a real symlink belongs here, where the link target is what identifies it as
        // ours. `plan_expected_content` requires a non-symlink, so routing a symlink there
        // would make unapply demand `--force`.
        FileMode::Symlink
            if !(cfg!(windows) && req.source.is_file() && !req.target.is_symlink()) =>
        {
            if req.target.is_symlink() {
                let dest = std::fs::read_link(&req.target)?;
                // `link_points_to` also resolves a relative link whose source
                // is gone, which `canonicalize` cannot
                if opts.force || link_points_to(&req.source, &req.target) {
                    paths.insert(req.target.clone(), ());
                } else {
                    bail!(
                        "target symlink points to {}, use --force to remove it",
                        dest.display_user()
                    );
                }
            } else if req.target.exists() {
                if opts.force {
                    paths.insert(req.target.clone(), ());
                } else {
                    bail!("target is not the managed symlink, use --force to remove it");
                }
            }
        }
        FileMode::SymlinkEach if !cfg!(windows) || windows_symlinks() => {
            clear_symlink_each_state = symlink_each_state_path(req).exists();
            if req.target.is_symlink() || (req.target.exists() && !req.target.is_dir()) {
                if opts.force {
                    paths.insert(req.target.clone(), ());
                } else {
                    bail!("target is not the managed directory, use --force to remove it");
                }
            } else if req.target.is_dir() {
                for path in owned_links(req)? {
                    paths.insert(path, ());
                }
                // files an earlier apply copied, before `dotfiles.windows_symlinks` was on,
                // are removed on the same terms as a `copy` entry's
                // (a missing source has nothing to compare them with, and must not stop the
                // recorded links from being removed)
                if cfg!(windows) && req.source.is_dir() {
                    for (source, target) in walk_source_files(req)? {
                        if !target.is_symlink() {
                            plan_regular_file(&source, &target, opts.force, &mut paths)?;
                        }
                    }
                }
                cleanup_empty_dirs = true;
            }
        }
        FileMode::Copy | FileMode::SymlinkEach if req.source.is_dir() => {
            if target_is_link || (req.target.exists() && !req.target.is_dir()) {
                if opts.force {
                    paths.insert(req.target.clone(), ());
                } else {
                    bail!("target is not the managed directory, use --force to remove it");
                }
            } else if req.target.is_dir() {
                for (source, target) in walk_source_files(req)? {
                    if is_beneath(&target, &outgrown) {
                        continue;
                    }
                    // only a copy recreates links, so only it classifies them
                    if req.mode == FileMode::Copy
                        && let CopyKind::Link(text) = copy_kind(req, &source)?
                    {
                        plan_copied_link(&text, &target, opts.force, &mut paths)?;
                    } else {
                        plan_regular_file(&source, &target, opts.force, &mut paths)?;
                    }
                }
                cleanup_empty_dirs = true;
            }
        }
        FileMode::Copy => {
            if req.target.is_dir() && !req.source.exists() {
                bail!("source directory is missing, so managed children cannot be identified");
            }
            plan_single_file(req, opts, &mut paths)?;
        }
        // a tracked file was never written by mise: stop tracking it with
        // `mise dot untrack`, the file itself stays
        FileMode::Track => {
            info!(
                "files: {} is tracked in place; nothing to remove (use `mise dot untrack` to stop tracking it)",
                req.target.display_user()
            );
            return Ok(None);
        }
        // undoing an absence would mean recreating a file mise never wrote
        FileMode::Absent => {
            debug!(
                "files: {} is declared absent; nothing to unapply",
                req.target.display_user()
            );
            return Ok(None);
        }
        // mise only changed the permissions of a file it does not own, so
        // unapplying never removes it, not even with --force
        FileMode::Permissions => {
            debug!(
                "files: {} has only its permissions managed; nothing to remove",
                req.target.display_user()
            );
            return Ok(None);
        }
        // an absent target was handled above
        FileMode::Content => {
            if opts.force {
                paths.insert(req.target.clone(), ());
            } else {
                plan_inline_file(req, &mut paths)?;
            }
        }
        // Reading from fnox can prompt. Like a template's render, the content
        // is compared only after the complete unapply plan has been confirmed.
        FileMode::Fnox => {
            paths.insert(req.target.clone(), ());
            conditional = !opts.force;
        }
        FileMode::Symlink => {
            plan_single_file(req, opts, &mut paths)?;
        }
        FileMode::SymlinkEach => {
            bail!("mode symlink-each requires the source to be a directory");
        }
        FileMode::Template => {
            if opts.force {
                paths.insert(req.target.clone(), ());
            } else if opts.dry_run {
                // Rendering may execute commands. Keep dry-run inert, matching
                // apply/status policy, and describe the removal as conditional.
                paths.insert(req.target.clone(), ());
                conditional = true;
            } else {
                if !req.source.exists() {
                    bail!("source is missing; use --force to remove the target");
                }
                // Rendering may execute user-authored commands. Defer it until
                // after the complete unapply plan has been confirmed.
                conditional = true;
            }
        }
    }
    if paths.is_empty() && !cleanup_empty_dirs && !conditional && !clear_symlink_each_state {
        Ok(None)
    } else {
        Ok(Some(UnapplyPlan {
            req,
            paths: paths.into_keys().collect(),
            cleanup_empty_dirs,
            conditional,
            clear_symlink_each_state,
        }))
    }
}

fn plan_inline_file(req: &FileRequest, paths: &mut IndexMap<PathBuf, ()>) -> Result<()> {
    if !req.target.is_symlink()
        && req.target.is_file()
        && file::read(&req.target)? == req.content.as_deref().expect("inline content").as_bytes()
    {
        paths.insert(req.target.clone(), ());
    } else if req.target.exists() || req.target.is_symlink() {
        bail!("target differs from the managed content, use --force to remove it");
    }
    Ok(())
}

fn plan_single_file(
    req: &FileRequest,
    opts: &UnapplyOpts,
    paths: &mut IndexMap<PathBuf, ()>,
) -> Result<()> {
    if !req.source.exists() && req.target.exists() && !opts.force {
        bail!("source is missing; use --force to remove the target");
    }
    if opts.force && (req.target.exists() || req.target.is_symlink()) {
        paths.insert(req.target.clone(), ());
    } else if req.source.exists() {
        plan_regular_file(&req.source, &req.target, false, paths)?;
    }
    Ok(())
}

fn plan_regular_file(
    source: &Path,
    target: &Path,
    force: bool,
    paths: &mut IndexMap<PathBuf, ()>,
) -> Result<()> {
    if !target.exists() && !target.is_symlink() {
        return Ok(());
    }
    if source.is_file() {
        plan_expected_content(&file::read(source)?, target, force, paths)
    } else if force {
        paths.insert(target.to_path_buf(), ());
        Ok(())
    } else {
        bail!(
            "cannot verify {}; use --force to remove it",
            target.display_user()
        )
    }
}

/// Plan the removal of a symlink a directory copy recreated with `text`.
fn plan_copied_link(
    text: &Path,
    target: &Path,
    force: bool,
    paths: &mut IndexMap<PathBuf, ()>,
) -> Result<()> {
    let Ok(meta) = std::fs::symlink_metadata(target) else {
        return Ok(());
    };
    if link_holds(target, text) || force && !meta.is_dir() {
        paths.insert(target.to_path_buf(), ());
        Ok(())
    } else if meta.is_dir() {
        bail!(
            "{} is a directory, not the managed symlink; remove it yourself",
            target.display_user()
        )
    } else {
        bail!(
            "{} is not the managed symlink to {}; use --force to remove it",
            target.display_user(),
            text.display_user()
        )
    }
}

fn plan_expected_content(
    expected: &[u8],
    target: &Path,
    force: bool,
    paths: &mut IndexMap<PathBuf, ()>,
) -> Result<()> {
    if force || (target.is_file() && !target.is_symlink() && file::read(target)? == expected) {
        paths.insert(target.to_path_buf(), ());
        Ok(())
    } else {
        bail!(
            "{} differs from its managed source; use --force to remove it",
            target.display_user()
        )
    }
}

/// All symlinks under a symlink-each target that point exactly where this
/// entry maps that relative path. Unlike stale-link pruning this includes
/// both current and deleted source files because unapply removes the entry's
/// complete observable footprint.
fn legacy_owned_links(req: &FileRequest) -> Result<Vec<PathBuf>> {
    if !req.target.is_dir() || req.target.is_symlink() {
        return Ok(vec![]);
    }
    let mut out = vec![];
    for entry in walkdir::WalkDir::new(&req.target).sort_by_file_name() {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                debug!("files: walking {}: {err}", req.target.display_user());
                continue;
            }
        };
        if !entry.file_type().is_symlink() {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(&req.target) else {
            continue;
        };
        let dest = match std::fs::read_link(entry.path()) {
            Ok(dest) => dest,
            Err(err) => {
                debug!("files: reading {}: {err}", entry.path().display_user());
                continue;
            }
        };
        let Some(source_rel) = linked_source_rel(req, entry.path(), rel, &dest) else {
            continue;
        };
        // Excluded paths are outside this entry's managed footprint. Even an
        // exact source-shaped link there may have been created by the user.
        if is_excluded(&source_rel, &req.exclude) {
            continue;
        }
        let expected = req.source.join(&source_rel);
        if link_points_at(entry.path(), &dest, &expected)
            || points_at_same_file(entry.path(), &expected)
        {
            out.push(entry.path().to_path_buf());
        }
    }
    Ok(out)
}

fn owned_links(req: &FileRequest) -> Result<Vec<PathBuf>> {
    let state = match load_symlink_each_state(req) {
        LoadedSymlinkEachState::Present(state) => state,
        LoadedSymlinkEachState::Missing | LoadedSymlinkEachState::Invalid => {
            return legacy_owned_links(req);
        }
    };
    let mut out = IndexMap::<PathBuf, ()>::new();
    for link in state.links {
        if link_points_to(&link.source, &link.target) {
            out.insert(link.target, ());
        }
    }
    Ok(out.into_keys().collect())
}

fn unapply_one(plan: &UnapplyPlan<'_>) -> Result<()> {
    let mut parents = vec![];
    for path in &plan.paths {
        debug!("files: removing {}", path.display_user());
        // links first: a Windows directory symlink or junction is refused by `remove_file`.
        // A real directory is only reached for a forced type conflict, where the user
        // explicitly asked to remove the declared whole target.
        remove_existing(path)?;
        if let Some(parent) = path.parent() {
            parents.push(parent.to_path_buf());
        }
    }
    if plan.cleanup_empty_dirs && plan.req.target.is_dir() {
        parents.push(plan.req.target.clone());
        // the walk ends at the target: its parent does not start with it
        let created = crate::created_dirs::CreatedDirs::load();
        let removed = remove_empty_dirs_upward(parents.iter().map(PathBuf::as_path), |dir| {
            dir.starts_with(&plan.req.target) && created.may_remove(&plan.req.target, dir)
        })?;
        crate::created_dirs::forget(&removed);
    }
    Ok(())
}

/// existing paths this entry would have to delete or replace — not counting
/// content overwrites by copy/template (those are the declared intent) or
/// re-pointing symlinks (always mise-owned territory)
fn find_conflicts(req: &FileRequest) -> Result<Vec<PathBuf>> {
    // A symlink at the target is one mise made, so it is re-pointable. Anything else that is
    // there — a regular file or a directory — belongs to someone else and needs `--force`.
    //
    // Windows used to exempt regular files here, on the grounds that a file link becomes a copy
    // on that platform so an existing file is only a content update. That reasoning holds for
    // `copy` mode, which is declared as overwriting; for a `symlink` entry it meant the copy
    // silently destroyed a file the user wrote, with no `--force` and no message — while unix
    // refused the same apply.
    //
    // That includes the copies `symlink-each` makes on Windows without
    // `dotfiles.windows_symlinks`: once the source changes, a stale copy cannot be told from one
    // somebody edited, so refreshing it needs `--force` as well. The Windows docs say so.
    let file_link_conflicts =
        |target: &Path| -> Result<bool> { Ok(target.exists() && !target.is_symlink()) };
    let mut out = vec![];
    // what is seen through a link apply replaces is not in the way
    if is_beneath(&req.target, &outgrown_links(req)?) {
        return Ok(out);
    }
    match req.mode {
        FileMode::Symlink => {
            if file_link_conflicts(&req.target)? {
                out.push(req.target.clone());
            }
        }
        FileMode::SymlinkEach => {
            // a file seen through a folded link is the source itself, and
            // apply unfolds the link before it links anything there
            let folded = folded_source_links(req)?;
            // a regular file where the target directory (or a nested one)
            // should go blocks the whole entry, and so does a directory link
            // the user made beneath the target: links written through it
            // would land in wherever it points, outside the entry. The target
            // itself may be a link to the directory that holds the links, as
            // may anything above it.
            for dir in needed_dirs(req)? {
                if dir.exists() && !dir.is_dir()
                    || blocking_dir_link(req, &dir) && !folded.iter().any(|(link, _)| *link == dir)
                {
                    out.push(dir);
                }
            }
            for (_source, target) in walk_source_files(req)? {
                if folded.iter().any(|(link, _)| target.starts_with(link)) {
                    continue;
                }
                if file_link_conflicts(&target)? {
                    out.push(target);
                }
            }
        }
        FileMode::Copy | FileMode::Template => {
            // a dir where a file should go (or vice versa) must be removed;
            // file-over-file is an ordinary overwrite
            if req.target.exists() && req.target.is_dir() != req.source.is_dir() {
                out.push(req.target.clone());
            }
        }
        FileMode::Content | FileMode::Fnox => {
            if req.target.is_dir() {
                out.push(req.target.clone());
            }
        }
        // removal is the declared intent; a directory is refused by
        // `check_absent` instead, even with --force
        FileMode::Track | FileMode::Absent | FileMode::Permissions => {}
    }
    Ok(out)
}

/// What a narrowed directory entry is limited to, for the lines that name the
/// whole tree.
fn narrowed_note(req: &FileRequest) -> String {
    if req.only.is_empty() {
        String::new()
    } else {
        let only = req.only.iter().map(|path| path.display_user()).join(", ");
        format!(" (only {only})")
    }
}

fn describe(req: &FileRequest) -> Result<String> {
    let src = req.source.display_user();
    let tgt = req.target.display_user();
    // `ln -r` (GNU) is the familiar spelling of a relative link
    let ln = if req.relative { "ln -sfr" } else { "ln -sf" };
    let only = narrowed_note(req);
    Ok(match req.mode {
        FileMode::Track => format!("track {tgt} in place"),
        FileMode::Absent => format!("rm {tgt}"),
        FileMode::Symlink => format!("{ln} {src} {tgt}"),
        // a directory an earlier round has yet to write has nothing to walk
        FileMode::SymlinkEach if !req.source.exists() => {
            format!("{ln} {src}/* into {tgt}/ (once {src} is written)")
        }
        FileMode::SymlinkEach => {
            let stale = stale_links(req)?.len();
            let removals = match stale {
                0 => String::new(),
                n => format!(", rm {n} stale link(s)"),
            };
            // Windows copies each file (see `link_path`), so say `cp` rather than promise links
            let files = walk_source_files(req)?;
            let copies = windows_each_copies(&files);
            match (copies, files.len() - copies) {
                (0, links) => {
                    format!("{ln} {src}/* into {tgt}/ ({links} files){removals}{only}")
                }
                (copies, 0) => {
                    format!("cp {src}/* into {tgt}/ ({copies} files){removals}{only}")
                }
                (copies, links) => {
                    format!("cp {copies} and {ln} {links} of {src}/* into {tgt}/{removals}{only}")
                }
            }
        }
        FileMode::Copy if req.source.is_dir() => format!("cp -r {src} {tgt}{only}"),
        FileMode::Copy => format!("cp {src} {tgt}"),
        FileMode::Template => format!("render {src} -> {tgt}"),
        FileMode::Content => format!("write inline content to {tgt}"),
        FileMode::Fnox => format!("write the file fnox stores for {tgt}"),
        FileMode::Permissions => format!("chmod {:04o} {tgt}", req.permissions.unwrap_or_default()),
    })
}

/// The links applying `req` would point somewhere else, each with where it
/// points now, so a plan shows what it lets go of. Re-pointing needs no
/// `--force`, and the old destination is recorded nowhere else.
fn repointed_links(req: &FileRequest) -> Result<Vec<(PathBuf, PathBuf)>> {
    if is_beneath(&req.target, &outgrown_links(req)?) {
        return Ok(vec![]);
    }
    let old_destination = |source: &Path, target: &Path| {
        if !file::is_symlink_or_junction(target) || link_points_to(source, target) {
            return None;
        }
        let dest = std::fs::read_link(target).ok()?;
        Some((target.to_path_buf(), dest))
    };
    Ok(match req.mode {
        FileMode::Symlink => old_destination(&req.source, &req.target)
            .into_iter()
            .collect(),
        FileMode::SymlinkEach if req.source.is_dir() => {
            // a link into the source that apply unfolds into a directory is
            // not re-pointed, and neither is what is seen through it
            let folded = folded_source_links(req)?;
            let unfolds = |path: &Path| folded.iter().any(|(link, _)| path.starts_with(link));
            // a directory link the user made where a directory belongs
            let dirs = needed_dirs(req)?
                .into_iter()
                .filter(|dir| !unfolds(dir) && blocking_dir_link(req, dir))
                .filter_map(|dir| {
                    let dest = std::fs::read_link(&dir).ok()?;
                    Some((dir, dest))
                })
                .collect::<Vec<_>>();
            let beneath_dirs = |path: &Path| dirs.iter().any(|(dir, _)| path.starts_with(dir));
            let links = walk_source_files(req)?
                .into_iter()
                .filter(|(_, target)| !unfolds(target) && !beneath_dirs(target))
                .filter_map(|(source, target)| old_destination(&source, &target))
                .collect::<Vec<_>>();
            dirs.into_iter().chain(links).collect()
        }
        _ => vec![],
    })
}

/// [`repointed_links`] as the lines a plan lists under an entry.
fn repointed_lines(links: &[(PathBuf, PathBuf)]) -> Vec<String> {
    links
        .iter()
        .map(|(link, dest)| {
            format!(
                "  {} currently links to {}",
                printable(&link.display_user()),
                printable(&dest.display_user())
            )
        })
        .collect()
}

/// `text` with control characters escaped. What a link points at is chosen
/// by whoever made it, and must not redraw the plan shown for approval.
fn printable(text: &str) -> String {
    text.chars()
        .flat_map(|c| {
            let escaped = c.is_control().then(|| c.escape_default());
            let plain = escaped.is_none().then_some(c);
            escaped.into_iter().flatten().chain(plain)
        })
        .collect()
}

fn describe_applied(req: &FileRequest) -> Result<String> {
    let src = req.source.display_user();
    let tgt = format!("{}{}", req.target.display_user(), narrowed_note(req));
    Ok(match req.mode {
        FileMode::Track => format!("tracked {tgt} in place"),
        FileMode::Absent => format!("removed {tgt}"),
        // Windows copies a file it refuses to link (see `link_path`)
        FileMode::Symlink if symlink_fell_back_to_copy(req) => format!(
            "copied {src} to {tgt}: Windows refused a symlink, so the copy does not follow its source (to link it, turn on Developer Mode and dotfiles.windows_symlinks, then run `mise dot apply --force \"{tgt}\"`, which replaces the copy)"
        ),
        FileMode::Symlink => format!("created symlink {tgt} -> {src}"),
        // Windows copies each file (see `link_path`), so don't report links it didn't make
        FileMode::SymlinkEach => {
            let files = walk_source_files(req)?;
            let copies = windows_each_copies(&files);
            match (copies, files.len() - copies) {
                (0, links) => format!("created {links} symlink(s) from {src} in {tgt}"),
                (copies, 0) => format!("copied {copies} file(s) from {src} to {tgt}"),
                (copies, links) => {
                    format!("copied {copies} file(s) and linked {links} from {src} in {tgt}")
                }
            }
        }
        FileMode::Copy => format!("copied {src} to {tgt}"),
        FileMode::Template => format!("rendered {src} to {tgt}"),
        FileMode::Content => format!("wrote inline content to {tgt}"),
        FileMode::Fnox => format!("wrote the file fnox stores for {tgt}"),
        FileMode::Permissions => format!(
            "set permissions of {tgt} to {:04o}",
            req.permissions.unwrap_or_default()
        ),
    })
}

fn print_diff(config: &Config, req: &FileRequest, rendered: Option<&str>) -> Result<()> {
    if removes_target(req, rendered) {
        match empty_render_target(req)? {
            EmptyRenderTarget::Absent => {}
            EmptyRenderTarget::Owned => {
                miseprintln!(
                    "  template renders empty: remove {}",
                    req.target.display_user()
                );
                if let Some(current) = current_regular_file_for_diff(req)?
                    && !current.is_empty()
                {
                    print_content_diff(config, req, &current, &[])?;
                }
            }
            // apply refuses these without --force, so they are not removals
            EmptyRenderTarget::Conflict(reason) => miseprintln!(
                "  template renders empty, but {reason}: {} is kept unless applied with --force",
                req.target.display_user()
            ),
        }
        return Ok(());
    }
    if !(req.mode == FileMode::Copy && req.source.is_dir())
        && let Some(link) = outgrown_links(req)?.first()
    {
        miseprintln!("  file type differs: {}", outgrown_reason(link));
        miseprintln!("  missing: {}", req.target.display_user());
        return Ok(());
    }
    match req.mode {
        FileMode::Track => {}
        FileMode::Absent => {
            if req.target.is_symlink() {
                let dest = std::fs::read_link(&req.target)?;
                miseprintln!(
                    "  current symlink: {} -> {}",
                    req.target.display_user(),
                    dest.display_user()
                );
            } else {
                miseprintln!("  current: {} exists", req.target.display_user());
            }
            miseprintln!("  desired: {} absent", req.target.display_user());
        }
        FileMode::Symlink => {
            if req.target.is_symlink() {
                let dest = std::fs::read_link(&req.target)?;
                miseprintln!(
                    "  current symlink: {} -> {}",
                    req.target.display_user(),
                    dest.display_user()
                );
            } else if req.target.exists() {
                miseprintln!("  current: {} exists", req.target.display_user());
            } else {
                miseprintln!("  current: {} missing", req.target.display_user());
            }
            miseprintln!(
                "  desired symlink: {} -> {}",
                req.target.display_user(),
                req.source.display_user()
            );
            if !req.target.is_symlink() && req.target.is_file() {
                print_link_conflict(config, &req.source, &req.target)?;
            }
        }
        FileMode::SymlinkEach => {
            miseprintln!(
                "  desired symlink-each: {} files from {}",
                walk_source_files(req)?.len(),
                req.source.display_user()
            );
            print_symlink_each_diffs(config, req)?;
            for path in stale_links(req)? {
                miseprintln!("  stale link to remove: {}", path.display_user());
            }
        }
        FileMode::Copy | FileMode::Template if req.source.is_file() => {
            let desired = match req.mode {
                FileMode::Template => rendered.unwrap_or_default().as_bytes().to_vec(),
                _ => file::read(&req.source)?,
            };
            if let Some(current) = current_regular_file_for_diff(req)?
                && current != desired
            {
                print_content_diff(config, req, &current, &desired)?;
            }
            print_permissions_diff(req)?;
        }
        FileMode::Copy | FileMode::Template => {
            miseprintln!(
                "  desired directory contents: {} -> {}",
                req.source.display_user(),
                req.target.display_user()
            );
            if req.mode == FileMode::Copy && (req.target.is_dir() || !req.target.exists()) {
                print_dir_entry_diffs(config, req)?;
            }
        }
        FileMode::Content => {
            let desired = req.content.as_deref().expect("inline content").as_bytes();
            if let Some(current) = current_regular_file_for_diff(req)?
                && current != desired
            {
                print_content_diff(config, req, &current, desired)?;
            }
            print_permissions_diff(req)?;
        }
        // the file is a secret, so a difference is named but never printed
        FileMode::Fnox => {
            if let Some(desired) = rendered
                && let Some(current) = current_regular_file_for_diff(req)?
                && current != desired.as_bytes()
            {
                miseprintln!(
                    "  content differs from the file fnox stores (not shown): {}",
                    req.target.display_user()
                );
            }
            print_permissions_diff(req)?;
        }
        FileMode::Permissions => match permissions_target_unavailable(req)? {
            Some(reason) => miseprintln!("  current: {reason}"),
            None => print_permissions_diff(req)?,
        },
    }
    Ok(())
}

/// Print the permission change apply would make to an existing regular file
/// or directory (never through a symlink).
fn print_permissions_diff(req: &FileRequest) -> Result<()> {
    #[cfg(unix)]
    if !req.target.is_symlink()
        && (req.target.is_file() || req.mode == FileMode::Permissions && req.target.exists())
        && let Some(desired) = desired_permissions(req)?
    {
        let current = permission_bits(&std::fs::symlink_metadata(&req.target)?);
        if current != desired {
            miseprintln!(
                "  permissions differ: {current:04o} (current) -> {desired:04o} (desired)"
            );
        }
    }
    #[cfg(not(unix))]
    let _ = req;
    Ok(())
}

/// Read a regular target without following a symlink. Non-file targets are
/// described structurally and return no bytes to compare.
fn current_regular_file_for_diff(req: &FileRequest) -> Result<Option<Vec<u8>>> {
    if req.target.is_symlink() {
        let dest = std::fs::read_link(&req.target)?;
        miseprintln!(
            "  file type differs: current symlink {} -> {}; desired regular file",
            req.target.display_user(),
            dest.display_user()
        );
        return Ok(None);
    }
    if req.target.is_file() {
        return match file::read(&req.target) {
            Ok(current) => Ok(Some(current)),
            // a mode such as 0200 can deny even the owner read access
            Err(err) if is_permission_denied(&err) => {
                miseprintln!("  current: {} is not readable", req.target.display_user());
                Ok(None)
            }
            Err(err) => Err(err),
        };
    }
    if req.target.exists() {
        miseprintln!(
            "  file type differs: current directory {}; desired regular file",
            req.target.display_user()
        );
        return Ok(None);
    }
    miseprintln!("  current: {} missing", req.target.display_user());
    Ok(Some(vec![]))
}

fn print_content_diff(
    config: &Config,
    req: &FileRequest,
    current: &[u8],
    desired: &[u8],
) -> Result<()> {
    let desired_label = match req.mode {
        FileMode::Content => None,
        _ => Some(req.source.as_path()),
    };
    print_file_diff(config, &req.target, desired_label, current, desired)
}

/// Print the content diff of one file; `source` is `None` for inline content.
fn print_file_diff(
    config: &Config,
    target: &Path,
    source: Option<&Path>,
    current: &[u8],
    desired: &[u8],
) -> Result<()> {
    miseprintln!(
        "  content differs: {} -> {}",
        source.map_or_else(|| "inline".to_string(), |s| s.display_user()),
        target.display_user()
    );
    let mut opts = diffy::DiffOptions::new();
    opts.set_original_filename(format!("{} (current)", target.display_user()))
        .set_modified_filename(format!(
            "{} (desired)",
            source.unwrap_or(target).display_user()
        ));
    match (str::from_utf8(current), str::from_utf8(desired)) {
        (Ok(current), Ok(desired)) => {
            let current = config.redact(current);
            let desired = config.redact(desired);
            let patch = opts.create_patch(&current, &desired);
            miseprint!("{}", diffy::PatchFormatter::new().fmt_patch(&patch))?;
        }
        _ => miseprintln!("  binary content differs"),
    }
    Ok(())
}

/// Per-file changes of a directory copy: each file whose target is missing,
/// replaced by another type, or different gets its own hunks.
fn print_dir_entry_diffs(config: &Config, req: &FileRequest) -> Result<()> {
    let outgrown = outgrown_links(req)?;
    for link in &outgrown {
        miseprintln!("  file type differs: {}", outgrown_reason(link));
    }
    for (source, target) in walk_source_files(req)? {
        if is_beneath(&target, &outgrown) {
            miseprintln!("  missing: {}", target.display_user());
            continue;
        }
        let desired = match copy_kind(req, &source)? {
            CopyKind::Link(text) => {
                print_copied_link_diff(&text, &target)?;
                continue;
            }
            CopyKind::Content => file::read(&source)?,
        };
        if target.is_symlink() {
            miseprintln!(
                "  file type differs: {} is a symlink",
                target.display_user()
            );
        } else if target.is_dir() {
            miseprintln!(
                "  file type differs: {} is a directory",
                target.display_user()
            );
        } else if let Err(err) = std::fs::symlink_metadata(&target) {
            match err.kind() {
                std::io::ErrorKind::NotFound => {
                    miseprintln!("  missing: {}", target.display_user())
                }
                std::io::ErrorKind::NotADirectory => miseprintln!(
                    "  file type differs: a parent of {} is a file",
                    target.display_user()
                ),
                std::io::ErrorKind::PermissionDenied => {
                    miseprintln!("  current: {} is not accessible", target.display_user())
                }
                _ => return Err(err.into()),
            }
        } else {
            if let Some((current, desired)) = copy_mode_drift(&source, &target)? {
                miseprintln!(
                    "  permissions differ: {}: {current:04o} (current) -> {desired:04o} (desired)",
                    target.display_user()
                );
            }
            match file::read(&target) {
                Ok(current) if current != desired => {
                    print_file_diff(config, &target, Some(&source), &current, &desired)?
                }
                Ok(_) => {}
                Err(err) if is_permission_denied(&err) => {
                    miseprintln!("  current: {} is not readable", target.display_user())
                }
                Err(err) => return Err(err),
            }
        }
    }
    Ok(())
}

/// How `target` differs from the symlink to `text` a directory copy puts there.
fn print_copied_link_diff(text: &Path, target: &Path) -> Result<()> {
    if link_in_place(target, text) {
        return Ok(());
    }
    let target_name = target.display_user();
    if link_holds(target, text) {
        miseprintln!("  link kind differs: {target_name} (file or directory link)");
        return Ok(());
    }
    let text = printable(&text.display_user());
    match std::fs::symlink_metadata(target) {
        Ok(meta) if meta.file_type().is_symlink() => {
            let current = std::fs::read_link(target)?;
            miseprintln!(
                "  link differs: {target_name}: {} (current) -> {text} (desired)",
                printable(&current.display_user())
            );
        }
        Ok(meta) => {
            let what = if meta.is_dir() { "directory" } else { "file" };
            miseprintln!(
                "  file type differs: {target_name} is a {what}, the source is a symlink to {text}"
            );
        }
        Err(err) => match err.kind() {
            std::io::ErrorKind::NotFound => {
                miseprintln!("  missing: {target_name} (symlink to {text})")
            }
            std::io::ErrorKind::NotADirectory => {
                miseprintln!("  file type differs: a parent of {target_name} is a file")
            }
            std::io::ErrorKind::PermissionDenied => {
                miseprintln!("  current: {target_name} is not accessible")
            }
            _ => return Err(err.into()),
        },
    }
    Ok(())
}

/// Per-file changes of a `symlink-each` entry, in the terms `find_conflicts`
/// uses: a link that is missing or points elsewhere is named, and a file that
/// apply would replace only with `--force` is shown against its source.
fn print_symlink_each_diffs(config: &Config, req: &FileRequest) -> Result<()> {
    // files seen through a folded link are the sources themselves, and files
    // below a directory apply has to replace first are not what gets linked
    let mut skipped = vec![];
    for (link, _) in folded_source_links(req)? {
        miseprintln!(
            "  folded link: {} links to its source directory; apply replaces it with a directory of links",
            link.display_user()
        );
        skipped.push(link);
    }
    // outermost first, as apply creates them, so a blocker hides the
    // directories below it rather than being reported alongside them
    let mut dirs = needed_dirs(req)?;
    dirs.sort_by_key(|dir| dir.components().count());
    for dir in dirs {
        if skipped.iter().any(|skip| dir.starts_with(skip)) {
            continue;
        }
        if dir.exists() && !dir.is_dir() {
            let what = if dir.is_symlink() {
                "a link to a file"
            } else {
                "a file"
            };
            miseprintln!(
                "  conflict: {} is {what} where a directory belongs; apply replaces it only with --force",
                dir.display_user()
            );
            skipped.push(dir);
        } else if blocking_dir_link(req, &dir) {
            miseprintln!(
                "  conflict: {} is a link to a directory; apply replaces it with a directory of links only with --force",
                dir.display_user()
            );
            skipped.push(dir);
        }
    }
    for (source, target) in walk_source_files(req)? {
        if skipped.iter().any(|skip| target.starts_with(skip)) {
            continue;
        }
        // classified by what is on disk, as `find_conflicts` does: a regular
        // file is a conflict even where Windows would accept it as the copy
        // it makes in place of a link
        match std::fs::symlink_metadata(&target) {
            Ok(meta) if meta.file_type().is_symlink() => {
                if let FileState::Differs(reason) = check_symlink(&source, &target, req.relative)? {
                    miseprintln!("  link differs: {}: {reason}", target.display_user())
                }
            }
            Ok(meta) if meta.is_dir() => miseprintln!(
                "  conflict: {} is a directory; apply replaces it only with --force",
                target.display_user()
            ),
            Ok(meta) if meta.is_file() => print_link_conflict(config, &source, &target)?,
            // a FIFO, socket or device is never opened: reading one can block
            Ok(_) => miseprintln!(
                "  conflict: {} is not a regular file; apply replaces it only with --force",
                target.display_user()
            ),
            Err(err) => match err.kind() {
                std::io::ErrorKind::NotFound => {
                    miseprintln!("  missing: {}", target.display_user())
                }
                std::io::ErrorKind::NotADirectory => miseprintln!(
                    "  file type differs: a parent of {} is a file",
                    target.display_user()
                ),
                std::io::ErrorKind::PermissionDenied => {
                    miseprintln!("  current: {} is not accessible", target.display_user())
                }
                _ => return Err(err.into()),
            },
        }
    }
    Ok(())
}

/// A regular file where a link belongs is a conflict: apply replaces it only
/// with `--force`. Show how it differs from the source the link would reach.
fn print_link_conflict(config: &Config, source: &Path, target: &Path) -> Result<()> {
    let current = match file::read(target) {
        Ok(current) => current,
        Err(err) if is_permission_denied(&err) => {
            miseprintln!(
                "  conflict: {} is not a link and is not readable; apply replaces it only with --force",
                target.display_user()
            );
            return Ok(());
        }
        Err(err) => return Err(err),
    };
    if !source.is_file() {
        // `is_file` follows links, and a source may itself be one
        let what = if source.is_symlink() {
            "a link to something other than a file"
        } else if source.is_dir() {
            "a directory"
        } else {
            "not a regular file"
        };
        miseprintln!(
            "  conflict: {} is a file, but {} is {what}; apply replaces it only with --force",
            target.display_user(),
            source.display_user()
        );
        return Ok(());
    }
    // a source the user cannot read can still be linked to
    let desired = match file::read(source) {
        Ok(desired) => desired,
        Err(err) if is_permission_denied(&err) => {
            miseprintln!(
                "  conflict: {} is not a link, and {} is not readable to compare; apply replaces it only with --force",
                target.display_user(),
                source.display_user()
            );
            return Ok(());
        }
        Err(err) => return Err(err),
    };
    if current == desired {
        miseprintln!(
            "  conflict: {} has the same content as {}; apply replaces it only with --force",
            target.display_user(),
            source.display_user()
        );
        return Ok(());
    }
    miseprintln!(
        "  conflict: {} is not a link; apply replaces it only with --force",
        target.display_user()
    );
    print_file_diff(config, target, Some(source), &current, &desired)
}

/// Print the changes required to converge whole-file dotfile entries.
/// Templates are rendered because a meaningful diff requires their desired
/// content, matching the trust and execution semantics of dotfiles status.
pub fn print_diffs(
    config: &Config,
    requests: &[FileRequest],
    secrets: &SecretValues,
) -> Result<()> {
    let mut changed = false;
    let mut problems = vec![];
    for req in requests {
        if req.mode == FileMode::Track {
            continue;
        }
        if req.mode.has_source() && !req.source.exists() && !keeps_existing(req) {
            miseprintln!("{}: source missing", req.target_raw);
            changed = true;
            continue;
        }
        let rendered = match req.mode {
            FileMode::Template | FileMode::Fnox if !keeps_existing(req) => {
                match computed_content(config, req, secrets) {
                    Ok(rendered) => Some(rendered),
                    Err(err) => {
                        problems.push(format!("  \"{}\": {err}", req.target_raw));
                        continue;
                    }
                }
            }
            _ => None,
        };
        match check_rendered(req, rendered.as_deref()) {
            Ok(FileState::Applied) => continue,
            Ok(_) => {}
            Err(err) => {
                problems.push(format!("  \"{}\": {err}", req.target_raw));
                continue;
            }
        }
        changed = true;
        miseprintln!("dotfile differs: {}", req.target.display_user());
        if let Err(err) = print_diff(config, req, rendered.as_deref()) {
            problems.push(format!("  \"{}\": {err}", req.target_raw));
        }
    }
    if !problems.is_empty() {
        bail!(
            "files: cannot diff these entries, fix them manually:\n{}",
            problems.join("\n")
        );
    }
    if !changed {
        info!("files: all files are applied");
    }
    Ok(())
}

const DOTFILES_PART: &str = "dotfiles";

/// Every path `apply_one` may create, replace, or remove for `req`, with how
/// deeply to capture it first: a path that gets replaced is captured whole,
/// a directory that stays a directory only by existence.
fn touched_paths(req: &FileRequest) -> Result<Vec<(PathBuf, Capture)>> {
    let mut paths: IndexMap<PathBuf, Capture> = IndexMap::new();
    for dir in missing_ancestors(&req.target) {
        paths.insert(dir, Capture::Shallow);
    }
    // a directory that will keep being a directory is never walked; a file
    // or link in the way of one is replaced and captured whole
    let dir_capture = |dir: &Path| {
        if dir.is_dir() {
            Capture::Shallow
        } else {
            Capture::Full
        }
    };
    match req.mode {
        FileMode::Track => {}
        // only the mode changes; a directory's contents stay untouched
        FileMode::Permissions => {
            paths.insert(req.target.clone(), dir_capture(&req.target));
        }
        // captured whole, so rollback restores a removed file or link
        FileMode::Absent | FileMode::Symlink | FileMode::Content | FileMode::Fnox => {
            paths.insert(req.target.clone(), Capture::Full);
        }
        FileMode::Template => {
            paths.insert(req.target.clone(), Capture::Full);
            // the ownership record changes with the target, so a rollback
            // restores the two together
            paths.insert(target_state_path(req), Capture::Full);
        }
        FileMode::Copy => {
            if req.source.is_dir() {
                paths.insert(req.target.clone(), dir_capture(&req.target));
                for (_, target) in walk_source_files(req)? {
                    // intermediate directories the copy creates on the way
                    // down; an existing one keeps being a directory
                    for dir in missing_ancestors(&target) {
                        paths.entry(dir).or_insert(Capture::Shallow);
                    }
                    paths.insert(target, Capture::Full);
                }
            } else {
                paths.insert(req.target.clone(), Capture::Full);
                // the record of what mise wrote changes with the target
                paths.insert(target_state_path(req), Capture::Full);
            }
        }
        FileMode::SymlinkEach => {
            for dir in needed_dirs(req)? {
                let capture = dir_capture(&dir);
                paths.insert(dir, capture);
            }
            for (_, target) in walk_source_files(req)? {
                paths.insert(target, Capture::Full);
            }
            let stale = stale_links(req)?;
            for path in &stale {
                paths.insert(path.clone(), Capture::Full);
            }
            // Journal removed parents after their children, so crash recovery
            // recreates directories (including their modes) before the links.
            for dir in stale
                .iter()
                .flat_map(|path| dirs_between(path, &req.target))
                .sorted_by_key(|path| std::cmp::Reverse(path.components().count()))
                .unique()
            {
                paths.entry(dir).or_insert(Capture::Shallow);
            }
            paths.insert(symlink_each_state_path(req), Capture::Full);
        }
    }
    // Directories a removal empties are journaled by `prune_created_dirs`,
    // which runs after the whole batch.
    if records_created_dirs(req) {
        // the record gains the directories created on the way: the only
        // shallow paths of a single-file entry are the missing ancestors
        if paths.values().any(|capture| *capture == Capture::Shallow) {
            paths.entry(target_state_path(req)).or_insert(Capture::Full);
        }
    }
    Ok(paths.into_iter().collect())
}

/// Directories strictly between `path` and `root`, deepest first: the ones an
/// upward cleanup may remove once they are empty.
fn dirs_between(path: &Path, root: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![];
    let mut dir = path.parent();
    while let Some(d) = dir {
        if d == root || !d.starts_with(root) {
            break;
        }
        dirs.push(d.to_path_buf());
        dir = d.parent();
    }
    dirs
}

/// Remove each of `starts` and then its parents while `may_remove` allows it
/// and the directory is empty, stopping each walk at the first directory that
/// stays. Deepest starts go first, so emptying a nested directory can empty
/// its parent too. Returns the removed directories.
fn remove_empty_dirs_upward<'a>(
    starts: impl IntoIterator<Item = &'a Path>,
    may_remove: impl Fn(&Path) -> bool,
) -> Result<Vec<PathBuf>> {
    let mut removed = vec![];
    for start in starts
        .into_iter()
        .sorted_by_key(|dir| std::cmp::Reverse(dir.components().count()))
        .unique()
    {
        let mut dir = Some(start);
        while let Some(d) = dir {
            // a link to a directory is somebody's own, never an empty directory of ours
            if !may_remove(d)
                || file::is_symlink_or_junction(d)
                || !d.is_dir()
                || d.read_dir()?.next().is_some()
            {
                break;
            }
            debug!("files: removing empty directory {}", d.display_user());
            file::remove_dir(d)?;
            removed.push(d.to_path_buf());
            dir = d.parent();
        }
    }
    Ok(removed)
}

/// Whether `req` deploys each file of a source directory under its target, which it shares with
/// files mise does not manage.
fn shares_target(req: &FileRequest) -> bool {
    req.mode == FileMode::SymlinkEach || req.mode == FileMode::Copy && req.source.is_dir()
}

/// What `req` has already deployed under its target and still holds there: links of its source,
/// the links its `symlink-each` record names, and the paths its group's record owns under the
/// target. Used to tell the directories an earlier mise created from the user's, before mise
/// recorded them. A file that merely exists where the entry would copy one is not evidence: it may
/// be the user's.
fn deployed_under(req: &FileRequest) -> Vec<PathBuf> {
    let mut paths = vec![];
    if req.mode == FileMode::SymlinkEach {
        paths.extend(
            walk_source_files(req)
                .unwrap_or_default()
                .into_iter()
                .filter(|(source, target)| link_points_to(source, target))
                .map(|(_, target)| target),
        );
        if let LoadedSymlinkEachState::Present(state) = load_symlink_each_state(req) {
            paths.extend(
                state
                    .links
                    .into_iter()
                    .filter(|link| link_points_to(&link.source, &link.target))
                    .map(|link| link.target),
            );
        }
        // and the links reconciliation is about to remove as this entry's
        paths.extend(stale_links(req).unwrap_or_default());
    }
    if let Some(group) = &req.group
        && let Some(record) = crate::dotfile_groups::load_record(group)
    {
        let target = lexical_normalize(&req.target);
        paths.extend(
            record
                .paths
                .into_iter()
                .filter(|path| lexical_normalize(&path.root) == target && path.is_owned())
                .map(|path| path.target),
        );
    }
    paths
}

/// Start tracking the targets of the walking entries of `requests` that are not tracked yet,
/// including those of entries that need no change. Entries can share a target, so what every
/// active entry on it deployed there counts, whichever round or selection applies it.
fn track_walking_targets<'a>(
    config: &Config,
    requests: impl IntoIterator<Item = &'a FileRequest>,
) -> Result<()> {
    let record = crate::created_dirs::CreatedDirs::load();
    let requests = requests
        .into_iter()
        .filter(|req| shares_target(req))
        .collect::<Vec<_>>();
    if requests.is_empty() {
        return Ok(());
    }
    // whether a target is tracked is unknown, and recording one is impossible, so nothing is
    // written under a walking target until the record is fixed
    record.ensure_readable()?;
    let requests = requests
        .into_iter()
        .filter(|req| !record.tracks(&req.target))
        .collect::<Vec<_>>();
    if requests.is_empty() {
        return Ok(());
    }
    // one slot per target, whatever letter case each entry spells it in where that is the same
    // directory, with each entry's paths respelled under the slot's spelling
    let mut deployed: Vec<(PathBuf, Vec<PathBuf>)> = vec![];
    for req in &requests {
        let target = lexical_normalize(&req.target);
        if !deployed
            .iter()
            .any(|(slot, _)| file::same_location_ignoring_case(slot, &target))
        {
            deployed.push((target, vec![]));
        }
    }
    let active = files_from_config(config).unwrap_or_default();
    for req in requests.into_iter().chain(&active) {
        if !shares_target(req) {
            continue;
        }
        let target = lexical_normalize(&req.target);
        if let Some((slot, paths)) = deployed
            .iter_mut()
            .find(|(slot, _)| file::same_location_ignoring_case(slot, &target))
        {
            paths.extend(deployed_under(req).into_iter().map(|path| {
                let path = lexical_normalize(&path);
                match path.strip_prefix(&target) {
                    Ok(rel) => slot.join(rel),
                    Err(_) => path,
                }
            }));
        }
    }
    crate::created_dirs::track(deployed)
}

/// The ancestors of `path` beneath `root` that exist as something other than a real directory,
/// such as a file or a link, which a forced apply may replace with a directory. Each comes with the
/// directories that would then be new: itself, and every one between it and `path`, wherever the
/// old link showed one. `root` is not among them, as a link there is followed.
fn replaceable_ancestors(root: &Path, path: &Path) -> Vec<(PathBuf, Vec<PathBuf>)> {
    let ancestors = path
        .ancestors()
        .skip(1)
        .take_while(|dir| *dir != root && dir.starts_with(root))
        .collect::<Vec<_>>();
    ancestors
        .iter()
        .enumerate()
        .filter(|(_, dir)| blocks_dir(dir))
        .map(|(at, dir)| {
            let beneath = ancestors[..=at].iter().map(|d| d.to_path_buf()).collect();
            (dir.to_path_buf(), beneath)
        })
        .collect()
}

/// Whether `path` is there as something other than a real directory: a file or a link.
fn blocks_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| !meta.is_dir())
        || file::is_symlink_or_junction(path)
}

/// Ancestors of `path` that do not exist yet, outermost first.
pub(crate) fn missing_ancestors(path: &Path) -> Vec<PathBuf> {
    let mut missing = vec![];
    let mut dir = path.parent();
    while let Some(d) = dir {
        if d.exists() || d.as_os_str().is_empty() {
            break;
        }
        missing.push(d.to_path_buf());
        dir = d.parent();
    }
    missing.reverse();
    missing
}

/// Write one entry. Each path is appended to `written` at the point it is
/// first mutated — after the removal of what was there, or else after its
/// own write lands — so a caller sees exactly the files that changed when a
/// later write fails: the target of a whole-file entry, each file a
/// directory copy or symlink-each places, anything cleared to make room, and
/// each stale link symlink-each prunes. A symlink to a directory also lists
/// the files it exposes, so a `[history.reload]` glob under the target
/// matches. Directories created on the way are not listed.
fn apply_one(req: &FileRequest, rendered: Option<&str>, written: &mut Vec<PathBuf>) -> Result<()> {
    if removes_target(req, rendered) {
        // conflicts were vetted (or --force given) when the plan was made
        debug!(
            "files: rm {} (template rendered empty)",
            req.target.display_user()
        );
        // what mise cannot show it wrote is only removed under `--force`, and is kept
        let users = matches!(empty_render_target(req)?, EmptyRenderTarget::Conflict(_));
        if (users && crate::apply_backup::move_aside(&req.target)?.is_some())
            || remove_existing(&req.target)?
        {
            written.push(req.target.clone());
        }
        // The record keeps what mise last wrote, so a file brought back by
        // `mise dot undo` is still recognised as mise's own.
        return Ok(());
    }
    // the plan saw nothing here; a file that appeared since is the user's
    if keeps_existing(req) {
        debug!("files: {} exists, leaving it", req.target.display_user());
        return Ok(());
    }
    debug!("files: {}", describe(req)?);
    if req.mode == FileMode::Absent {
        // checked again here, not only when planning: a directory that
        // appeared since must still never be removed
        if check_absent(&req.target)? != FileState::Applied {
            if file::is_symlink_or_junction(&req.target) {
                // removes the link itself by handle; a Windows directory
                // link needs this (`remove_file` refuses it), and the
                // directory it points to is never entered
                file::remove_symlink_or_junction(&req.target)?;
            } else {
                file::remove_file(&req.target)?;
            }
            written.push(req.target.clone());
        }
        return Ok(());
    }
    // what is missing now is what mise creates, and so may remove again
    let created_dirs = if records_created_dirs(req) {
        missing_ancestors(&req.target)
    } else {
        vec![]
    };
    // before any directory is created, or anything removed: a link Windows then refused would
    // leave a parent behind, and a `--force` replacement of a blocking file with nothing in
    // its place
    ensure_windows_links_possible(req)?;
    if req.mode != FileMode::Permissions
        && let Some(parent) = req.target.parent()
    {
        file::create_dir_all(parent)?;
    }
    match req.mode {
        FileMode::Symlink => {
            move_aside_recorded(&req.target, written)?;
            replace_recorded(&req.target, written, || {
                link_path(
                    &req.source,
                    &req.target,
                    req.relative,
                    if windows_symlinks() {
                        WindowsLink::Link
                    } else {
                        WindowsLink::TryLink
                    },
                )
            })?;
            // the link is in place; listing what it exposes only feeds
            // reload matching, so a walk that fails must not fail the apply
            if req.source.is_dir() {
                match walk_source_files(req) {
                    Ok(files) => written.extend(files.into_iter().map(|(_, target)| target)),
                    Err(err) => warn!(
                        "files: cannot list {} for reload matching: {err:#}",
                        req.source.display_user()
                    ),
                }
            }
        }
        FileMode::SymlinkEach => {
            // `unfold_source_links` has replaced every folded link by now; a
            // link written beneath one that remained would land in the source
            let folded = folded_source_links(req)?;
            misplaced_source_link(req, &folded)?;
            if let Some((link, _)) = folded.first() {
                bail!(
                    "{} still links into {}; refusing to write through it",
                    link.display_user(),
                    req.source.display_user()
                );
            }
            // conflicts were vetted (or --force given): clear anything
            // blocking a directory we need
            // outermost first: once a link is gone, the paths that went through
            // it no longer reach whatever it pointed at
            let mut dirs = needed_dirs(req)?;
            dirs.sort_by_key(|dir| dir.components().count());
            for dir in dirs {
                if (dir.exists() && !dir.is_dir() || blocking_dir_link(req, &dir))
                    && (crate::apply_backup::move_aside(&dir)?.is_some() || remove_existing(&dir)?)
                {
                    written.push(dir);
                }
            }
            // even an empty source dir must produce the target dir, or the
            // entry would never converge
            file::create_dir_all(&req.target)?;
            for (source, target) in walk_source_files(req)? {
                if check_symlink(&source, &target, req.relative)? == FileState::Applied {
                    continue;
                }
                if let Some(parent) = target.parent() {
                    file::create_dir_all(parent)?;
                }
                move_aside_recorded(&target, written)?;
                replace_recorded(&target, written, || {
                    link_path(
                        &source,
                        &target,
                        req.relative,
                        if windows_symlinks() {
                            WindowsLink::Link
                        } else {
                            WindowsLink::Copy
                        },
                    )
                })?;
            }
            prune_stale_links(req, written)?;
        }
        FileMode::Copy => {
            if req.source.is_dir() {
                // additive: overwrite matching files, leave files mise
                // doesn't manage in place — only a type mismatch (vetted
                // as a conflict) removes the target
                if req.target.exists() && !req.target.is_dir() {
                    move_aside_recorded(&req.target, written)?;
                    if remove_existing(&req.target)? {
                        written.push(req.target.clone());
                    }
                }
                // even an empty source dir must produce the target dir,
                // or the entry would never converge
                file::create_dir_all(&req.target)?;
                // per-file instead of a directory copy so a symlink at a
                // destination is replaced, not written through
                let mut links = vec![];
                for (source, target) in walk_source_files(req)? {
                    if let Some(parent) = target.parent() {
                        file::create_dir_all(parent)?;
                    }
                    if let CopyKind::Link(text) = copy_kind(req, &source)? {
                        place_copied_link(&text, &target, written)?;
                        links.push(target);
                        continue;
                    }
                    if target.is_symlink() {
                        // a link is replaced: recorded once it is gone. The
                        // source is opened and checked first and the copy
                        // reads from that handle, so one that cannot be
                        // copied leaves the link alone and one that changes
                        // meanwhile cannot leave the target missing
                        let mut from = CopySource::open(&source, &target)?;
                        file::remove_symlink_or_junction(&target)?;
                        written.push(target.clone());
                        let to = create_private(&target)
                            .wrap_err_with(copy_failure(&source, &target))?;
                        from.copy_into(to, from.source_mode())?;
                    } else if target.is_file() {
                        // a file that already matches in content and mode is
                        // left alone, as the plan shows: rewriting it would
                        // bump its mtime and count it as written, firing
                        // `[history.reload]` for a file that did not change
                        if let Ok(meta) = std::fs::metadata(&target)
                            && file_matches(&source, &target, &meta)
                        {
                            continue;
                        }
                        // with the same content only the mode is set, which
                        // also works on a target nobody may write to
                        #[cfg(unix)]
                        if check_copy(&source, &target).is_ok_and(|s| s == FileState::Applied)
                            && let Some((_, desired)) = copy_mode_drift(&source, &target)?
                        {
                            chmod_no_follow(&target, desired)?;
                            written.push(target);
                            continue;
                        }
                        overwrite_recorded(&source, &target, written)?;
                    } else {
                        match std::fs::symlink_metadata(&target) {
                            // absent: recorded once it exists, even if the
                            // copy that created it then failed
                            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                                create_recorded(&target, written, || {
                                    file::copy(&source, &target)?;
                                    restore_copied_mode(&source, &target)
                                })?;
                            }
                            // something else is there (a directory, say):
                            // a copy that fails leaves it as it was, so it
                            // is recorded only once the copy succeeded
                            Ok(_) => {
                                file::copy(&source, &target)?;
                                written.push(target.clone());
                            }
                            Err(err) => return Err(err.into()),
                        }
                    }
                }
                // Windows links are typed, and one made before the directory
                // it points at was taken for a link to a file. One may lead
                // through another that only now gets its kind, so go again
                // while anything changes
                for _ in 0..links.len() {
                    let mut changed = false;
                    for link in &links {
                        if file::symlink_needs_retype(link) {
                            file::retype_symlink(link)?;
                            changed = true;
                            if !written.contains(link) {
                                written.push(link.clone());
                            }
                        }
                    }
                    if !changed {
                        break;
                    }
                }
            } else {
                move_aside_directory(&req.target, written)?;
                replace_recorded(&req.target, written, || write_target(req, rendered))?;
                save_copy_state(req);
                // the copy took the source's permissions; an explicit
                // `permissions` overrides them
                #[cfg(unix)]
                if let Some(permissions) = req.permissions {
                    set_mode(&req.target, permissions)?;
                }
                if req.permissions.is_none() {
                    restore_copied_mode(&req.source, &req.target)?;
                }
            }
        }
        FileMode::Template => {
            move_aside_directory(&req.target, written)?;
            replace_recorded(&req.target, written, || write_target(req, rendered))?;
            let rendered = rendered.expect("rendered template content");
            #[cfg(unix)]
            match req.permissions {
                Some(permissions) => set_mode(&req.target, permissions)?,
                None => {
                    std::fs::set_permissions(&req.target, req.source.metadata()?.permissions())?
                }
            }
            save_target_state(req, rendered);
        }
        FileMode::Track => unreachable!("tracked files are never written"),
        FileMode::Absent => unreachable!("absent targets are removed above"),
        FileMode::Content => {
            move_aside_directory(&req.target, written)?;
            replace_recorded(&req.target, written, || write_target(req, rendered))?;
            #[cfg(unix)]
            set_mode(&req.target, req.permissions.unwrap_or(0o600))?;
        }
        FileMode::Fnox => {
            move_aside_directory(&req.target, written)?;
            replace_recorded(&req.target, written, || write_target(req, rendered))?;
            #[cfg(unix)]
            if let Some(permissions) = req.permissions {
                set_mode(&req.target, permissions)?;
            }
        }
        FileMode::Permissions => {
            // planning skipped a missing target or a symlink; this check only
            // gives the clearer message, the chmod itself never follows a
            // link that appeared since
            if let Some(reason) = permissions_target_unavailable(req)? {
                bail!("[dotfiles].\"{}\": {reason}", req.target_raw);
            }
            #[cfg(unix)]
            if let Some(permissions) = req.permissions {
                chmod_no_follow(&req.target, permissions)
                    .wrap_err_with(|| format!("[dotfiles].\"{}\"", req.target_raw))?;
                written.push(req.target.clone());
            }
        }
    }
    record_created_dirs(req, &created_dirs);
    Ok(())
}

/// Put the symlink a directory copy recreates at `target`, in place of the
/// file or link there. A directory is never cleared for it.
fn place_copied_link(text: &Path, target: &Path, written: &mut Vec<PathBuf>) -> Result<()> {
    if link_holds(target, text) {
        return Ok(());
    }
    match std::fs::symlink_metadata(target) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            create_recorded(target, written, || file::restore_symlink(text, target))
        }
        Err(err) => Err(err.into()),
        Ok(meta) if meta.is_file() || meta.file_type().is_symlink() => {
            // made beside the target and renamed over it, so a link that
            // cannot be created leaves what was there
            file::replace_symlink(text, target)?;
            written.push(target.to_path_buf());
            Ok(())
        }
        Ok(meta) => bail!(
            "{} is {} where a symlink to {} belongs; remove it first",
            target.display_user(),
            if meta.is_dir() {
                "a directory"
            } else {
                "not a regular file"
            },
            text.display_user()
        ),
    }
}

/// Move the real file or directory at `target`, which a link is about to
/// replace, to a backup (see [`crate::apply_backup`]).
fn move_aside_recorded(target: &Path, written: &mut Vec<PathBuf>) -> Result<()> {
    if crate::apply_backup::move_aside(target)?.is_some() {
        written.push(target.to_path_buf());
    }
    Ok(())
}

/// [`move_aside_recorded`] for an entry that writes a file: overwriting a file
/// is what it is for, so only a directory in the way is kept.
fn move_aside_directory(target: &Path, written: &mut Vec<PathBuf>) -> Result<()> {
    if target.is_dir() && !file::is_symlink_or_junction(target) {
        move_aside_recorded(target, written)?;
    }
    Ok(())
}

/// Create the single file `req` writes at its cleared target. It is
/// readable only by its owner while its content is written, whatever the
/// umask, and never more open than the mode it ends with: a target meant to
/// be private is never briefly open to others.
fn write_target(req: &FileRequest, rendered: Option<&str>) -> Result<()> {
    match req.mode {
        FileMode::Copy => {
            // an explicit `permissions` replaces the source's mode, so that
            // mode must never be applied first; without one, `fs::copy`
            // creates the target with the source's mode, which is its final one
            #[cfg(unix)]
            if let Some(permissions) = req.permissions {
                use std::os::unix::fs::PermissionsExt as _;
                let mut from = CopySource::open(&req.source, &req.target)?;
                let to = create_private(&req.target)
                    .wrap_err_with(copy_failure(&req.source, &req.target))?;
                return from.copy_into(to, std::fs::Permissions::from_mode(permissions));
            }
            file::copy(&req.source, &req.target)
        }
        FileMode::Template => {
            write_private(&req.target, rendered.expect("rendered template content"))
        }
        FileMode::Content => {
            write_private(&req.target, req.content.as_deref().expect("inline content"))
        }
        FileMode::Fnox => write_private(&req.target, rendered.expect("content fnox stores")),
        mode => unreachable!("{} entries do not write one file", mode.name()),
    }
}

/// Give the file just copied to `target` its source's mode where the copy did
/// not keep it whole: `fs::copy` can lose the setuid and setgid bits (Linux
/// clears them when the content is written, macOS when it clones the file),
/// and the target would then differ right after apply.
fn restore_copied_mode(source: &Path, target: &Path) -> Result<()> {
    #[cfg(unix)]
    if let Some((_, desired)) = copy_mode_drift(source, target)? {
        set_mode(target, desired)?;
    }
    #[cfg(not(unix))]
    let _ = (source, target);
    Ok(())
}

#[cfg(unix)]
pub(crate) fn set_mode(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    Ok(())
}

/// Set the mode of a file mise does not own without ever following a symlink
/// at `path`: the check and the chmod act on one descriptor, so a link
/// swapped in after planning is refused instead of redirecting the change.
#[cfg(unix)]
fn chmod_no_follow(path: &Path, mode: u32) -> Result<()> {
    use nix::errno::Errno;
    use nix::fcntl::{OFlag, open};
    use nix::sys::stat::{Mode, fchmod};

    let mode = Mode::from_bits_truncate(mode as nix::libc::mode_t);
    let flags = OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
    // a write-only file cannot be opened for reading, nor a directory for
    // writing; either descriptor is enough for fchmod
    for access in [OFlag::O_RDONLY, OFlag::O_WRONLY] {
        match open(path, flags | access, Mode::empty()) {
            Ok(fd) => {
                fchmod(&fd, mode).wrap_err_with(|| {
                    format!("failed to set permissions of {}", path.display_user())
                })?;
                return Ok(());
            }
            Err(Errno::EACCES | Errno::EISDIR) => continue,
            Err(Errno::ELOOP) => bail!(
                "{} is a symlink, which is never followed",
                path.display_user()
            ),
            Err(err) => {
                return Err(err)
                    .wrap_err_with(|| format!("failed to open {}", path.display_user()));
            }
        }
    }
    // a target its owner can neither read nor write (mode 0000) cannot be
    // opened for either, but its owner may still change its mode
    chmod_unopenable_no_follow(path, mode)
}

/// Linux: an `O_PATH` descriptor needs no read or write permission, and with
/// `O_NOFOLLOW` it refers to a final symlink itself, which the type check
/// then refuses. Linux has no `fchmod` for such a descriptor, so the change
/// goes through its `/proc/self/fd` entry, which resolves to the opened inode
/// rather than to the path again. (`fchmodat` with `AT_SYMLINK_NOFOLLOW`
/// fails with `ENOTSUP` on older kernels and C libraries.)
#[cfg(target_os = "linux")]
fn chmod_unopenable_no_follow(path: &Path, mode: nix::sys::stat::Mode) -> Result<()> {
    use nix::fcntl::{AT_FDCWD, OFlag, open};
    use nix::sys::stat::{FchmodatFlags, Mode, SFlag, fchmodat, fstat};
    use std::os::fd::AsRawFd;

    let fd = open(
        path,
        OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .wrap_err_with(|| format!("failed to open {}", path.display_user()))?;
    let kind = SFlag::from_bits_truncate(fstat(&fd)?.st_mode) & SFlag::S_IFMT;
    if kind == SFlag::S_IFLNK {
        bail!(
            "{} is a symlink, which is never followed",
            path.display_user()
        );
    }
    if kind != SFlag::S_IFREG && kind != SFlag::S_IFDIR {
        bail!("{} is not a file or directory", path.display_user());
    }
    let descriptor = PathBuf::from(format!("/proc/self/fd/{}", fd.as_raw_fd()));
    fchmodat(AT_FDCWD, &descriptor, mode, FchmodatFlags::FollowSymlink)
        .wrap_err_with(|| format!("failed to set permissions of {}", path.display_user()))
}

/// Other Unix systems (macOS, the BSDs) implement `fchmodat` with
/// `AT_SYMLINK_NOFOLLOW` directly. There it changes a symlink's own mode
/// rather than failing, so a link is refused first; one swapped in after that
/// check only has its own mode changed, never its target's.
#[cfg(all(unix, not(target_os = "linux")))]
fn chmod_unopenable_no_follow(path: &Path, mode: nix::sys::stat::Mode) -> Result<()> {
    use nix::errno::Errno;
    use nix::fcntl::AT_FDCWD;
    use nix::sys::stat::{FchmodatFlags, fchmodat};

    let file_type = std::fs::symlink_metadata(path)
        .wrap_err_with(|| format!("failed to inspect {}", path.display_user()))?
        .file_type();
    if file_type.is_symlink() {
        bail!(
            "{} is a symlink, which is never followed",
            path.display_user()
        );
    }
    if !file_type.is_file() && !file_type.is_dir() {
        bail!("{} is not a file or directory", path.display_user());
    }
    match fchmodat(AT_FDCWD, path, mode, FchmodatFlags::NoFollowSymlink) {
        Ok(()) => Ok(()),
        // one errno on some systems, two on others
        Err(err) if err == Errno::ENOTSUP || err == Errno::EOPNOTSUPP => bail!(
            "cannot set permissions of {} without following symlinks on this system; make it readable or writable by its owner first",
            path.display_user()
        ),
        Err(err) => Err(err)
            .wrap_err_with(|| format!("failed to set permissions of {}", path.display_user())),
    }
}

/// delete this entry's leftover links (see [`stale_links`]) and any directory
/// they emptied out. A directory only goes when the links we just removed were
/// all that was in it and the entry has no source file left that needs it, so
/// user content — and the target directory itself — always survives.
fn prune_stale_links(req: &FileRequest, written: &mut Vec<PathBuf>) -> Result<()> {
    let stale = stale_links(req)?;
    if stale.is_empty() {
        return Ok(());
    }
    for path in &stale {
        debug!("files: removing stale link {}", path.display_user());
        // a junction or directory symlink (a deleted directory link in the source) is refused
        // by `remove_file` on Windows
        file::remove_symlink_or_junction(path)?;
        written.push(path.clone());
    }
    // a directory a narrowed apply empties may still be needed by the rest of the tree
    let needed: HashSet<PathBuf> = needed_dirs(&req.whole())?.into_iter().collect();
    let created = crate::created_dirs::CreatedDirs::load();
    let removed = remove_empty_dirs_upward(stale.iter().filter_map(|p| p.parent()), |dir| {
        dir != req.target
            && dir.starts_with(&req.target)
            && !needed.contains(dir)
            && created.may_remove(&req.target, dir)
    })?;
    crate::created_dirs::forget(&removed);
    Ok(())
}

/// remove whatever sits at `path` so it can be replaced — conflicts have
/// already been vetted (or --force given) by the time this runs
fn remove_existing(path: &Path) -> Result<bool> {
    if file::is_symlink_or_junction(path) {
        // a Windows directory link (junction) is refused by `remove_file`
        file::remove_symlink_or_junction(path)?;
    } else if path.is_file() {
        file::remove_file(path)?;
    } else if path.is_dir() {
        file::remove_all(path)?;
    } else {
        return Ok(false);
    }
    Ok(true)
}

/// A copy source held open, so the destination is touched only once the
/// source has been opened and checked, and the copy reads from that same
/// handle — a source replaced or removed meanwhile cannot leave the
/// destination cleared with nothing to put in its place.
struct CopySource<'a> {
    file: std::fs::File,
    metadata: std::fs::Metadata,
    source: &'a Path,
    target: &'a Path,
}

impl<'a> CopySource<'a> {
    /// Open `source` for copying to `target`, with the check `fs::copy`
    /// performs before it touches its destination: the source must be a
    /// regular file (or a link to one).
    fn open(source: &'a Path, target: &'a Path) -> Result<Self> {
        let failed = copy_failure(source, target);
        let file = std::fs::File::open(source).wrap_err_with(&failed)?;
        let metadata = file.metadata().wrap_err_with(&failed)?;
        if !metadata.is_file() {
            bail!(
                "{}: the source path is neither a regular file nor a symlink to a regular file",
                failed()
            );
        }
        Ok(Self {
            file,
            metadata,
            source,
            target,
        })
    }

    /// Write the source's content into the open `to`, then give it `mode`.
    /// `to` is made private to its owner first, so a file being overwritten
    /// in place does not show new content under its old, wider mode.
    fn copy_into(&mut self, mut to: std::fs::File, mode: std::fs::Permissions) -> Result<()> {
        let failed = copy_failure(self.source, self.target);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            to.set_permissions(std::fs::Permissions::from_mode(FNOX_PERMISSIONS))
                .wrap_err_with(&failed)?;
        }
        std::io::copy(&mut self.file, &mut to).wrap_err_with(&failed)?;
        to.set_permissions(mode).wrap_err_with(&failed)?;
        Ok(())
    }

    /// The source's permission bits, which a copy takes as `fs::copy` would.
    fn source_mode(&self) -> std::fs::Permissions {
        self.metadata.permissions()
    }
}

fn copy_failure<'a>(source: &'a Path, target: &'a Path) -> impl Fn() -> String + 'a {
    move || {
        format!(
            "failed copy: {} -> {}",
            source.display_user(),
            target.display_user()
        )
    }
}

/// Overwrite the existing regular file at `target` with `source` in place,
/// as `file::copy` would (content and permission bits), recording the target
/// in `written` once it has been opened for truncation — the first mutation.
/// The source is opened and checked first, so a source that is not a regular
/// file (a directory behind a link, say) fails before the target is touched.
/// An open that fails (a read-only target file or filesystem) changes
/// nothing and records nothing.
///
/// The file is replaced by a new one instead when its current mode lets
/// someone read it whom the new mode does not ([`mode_drops_readers`]): a
/// reader who opened the old file keeps its handle after a chmod, and would
/// read the new content through it. See [`replace_copy_recorded`].
fn overwrite_recorded(source: &Path, target: &Path, written: &mut Vec<PathBuf>) -> Result<()> {
    let mut from = CopySource::open(source, target)?;
    if let Ok(current) = std::fs::symlink_metadata(target)
        && mode_drops_readers(&current.permissions(), &from.source_mode())
    {
        return replace_copy_recorded(&mut from, &current, written);
    }
    let to = std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(target)
        .wrap_err_with(copy_failure(source, target))?;
    written.push(target.to_path_buf());
    from.copy_into(to, from.source_mode())
}

/// Replace the existing file at the copy's target, whose metadata is
/// `current`, with a new file holding the source's content.
///
/// The replacement keeps what an in-place overwrite keeps: the old file's
/// owner and group, with the source's content and mode. mise refuses, and
/// leaves the target as it was, when it could not overwrite the target in
/// place (it cannot open it for writing) or cannot give the new file the old
/// owner and group. The new file is written beside the target and takes its
/// name only once its content, owner and mode are all in place, so a copy
/// that fails part-way leaves the old file, and the target is recorded in
/// `written` only once it has been replaced.
fn replace_copy_recorded(
    from: &mut CopySource<'_>,
    current: &std::fs::Metadata,
    written: &mut Vec<PathBuf>,
) -> Result<()> {
    let target = from.target;
    let failed = copy_failure(from.source, target);
    std::fs::OpenOptions::new()
        .write(true)
        .open(target)
        .wrap_err_with(&failed)?;
    let parent = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let new = tempfile::Builder::new()
        .prefix(".mise-")
        .tempfile_in(parent)
        .wrap_err_with(&failed)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let owner = (Some(current.uid().into()), Some(current.gid().into()));
        nix::unistd::fchown(new.as_file(), owner.0, owner.1)
            .wrap_err_with(|| format!("{}: could not keep the file's owner", failed()))?;
    }
    #[cfg(not(unix))]
    let _ = current;
    let mode = from.source_mode();
    from.copy_into(new.as_file().try_clone().wrap_err_with(&failed)?, mode)?;
    new.as_file().sync_all().wrap_err_with(&failed)?;
    new.persist(target)
        .map_err(|err| err.error)
        .wrap_err_with(&failed)?;
    written.push(target.to_path_buf());
    Ok(())
}

/// Whether a file at mode `current` can be read by a group or other user
/// that mode `new` would shut out. Only such a change makes writing new
/// content into the existing file a leak: whoever can open it now can open
/// it under `new` too. Windows has no such bits, so nothing is shut out.
fn mode_drops_readers(current: &std::fs::Permissions, new: &std::fs::Permissions) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        current.mode() & 0o044 & !new.mode() != 0
    }
    #[cfg(not(unix))]
    {
        let _ = (current, new);
        false
    }
}

/// Run `write` against a `target` that does not exist yet, recording the
/// target in `written` if it exists afterwards: after a successful write,
/// and after one that failed only once it had created the file (its on-disk
/// state changed either way). A write that failed before creating anything
/// records nothing.
pub(crate) fn create_recorded(
    target: &Path,
    written: &mut Vec<PathBuf>,
    write: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let result = write();
    if result.is_ok() || std::fs::symlink_metadata(target).is_ok() {
        written.push(target.to_path_buf());
    }
    result
}

/// Clear `target` and run `write` in its place, recording the target in
/// `written` at its first mutation: right after the removal when something
/// was there (a write that then fails still leaves the old content gone),
/// otherwise as [`create_recorded`] does.
fn replace_recorded(
    target: &Path,
    written: &mut Vec<PathBuf>,
    write: impl FnOnce() -> Result<()>,
) -> Result<()> {
    if remove_existing(target)? {
        written.push(target.to_path_buf());
        return write();
    }
    create_recorded(target, written, write)
}

/// Whether `dotfiles.windows_symlinks` is on. Only Windows consults it: elsewhere files are
/// always linked.
fn windows_symlinks() -> bool {
    cfg!(windows) && Settings::get().dotfiles.windows_symlinks
}

/// How many `symlink-each` entries `link_path` copies: on Windows every regular file unless
/// `dotfiles.windows_symlinks` links them, while a source that is not a file (a directory link)
/// still gets a junction. A link already reaching its source is left in place, not copied: it
/// is what an apply with the setting on made before it was turned off.
fn windows_each_copies(files: &[(PathBuf, PathBuf)]) -> usize {
    if cfg!(windows) && !windows_symlinks() {
        files
            .iter()
            .filter(|(source, target)| source.is_file() && !link_points_to(source, target))
            .count()
    } else {
        0
    }
}

/// Prove the links `req` makes can be created, for the entries that may need a Windows file
/// link (see `ensure_windows_link_possible`).
fn ensure_windows_links_possible(req: &FileRequest) -> Result<()> {
    match req.mode {
        FileMode::Symlink => {
            if let Some(dir) = req.target.parent() {
                ensure_windows_link_possible(&req.source, dir)?;
            }
        }
        FileMode::SymlinkEach => {
            if windows_symlinks()
                && let Some((source, _)) = walk_source_files(req)?
                    .into_iter()
                    .find(|(source, _)| source.is_file())
            {
                ensure_windows_link_possible(&source, &req.target)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// With `dotfiles.windows_symlinks` on, prove a file link can be created in `links_in` (the
/// directory the links will go in, which may not exist yet) before `replace_recorded` removes
/// what is there: the removal comes first, so a link Windows then refuses would leave neither
/// the old file nor a new one.
fn ensure_windows_link_possible(source: &Path, links_in: &Path) -> Result<()> {
    #[cfg(windows)]
    if windows_symlinks() && source.is_file() {
        // a short name, not derived from any target's: a filename near the 255-character limit
        // must still leave room for it. Unique, so a file of the user's can never be the one
        // that gets removed: only a link this call created is.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let name = format!(".mise-probe-{}-{nanos:x}", std::process::id());
        // the nearest directory that exists, `links_in` itself when it does
        let dir = links_in.ancestors().find(|dir| dir.is_dir());
        let probe = dir.map_or_else(|| PathBuf::from(&name), |dir| dir.join(&name));
        std::os::windows::fs::symlink_file(source, &probe).wrap_err_with(|| {
            format!(
                "cannot link {} into {}; turn on Developer Mode or run elevated, or set dotfiles.windows_symlinks = false",
                source.display_user(),
                links_in.display_user()
            )
        })?;
        std::fs::remove_file(&probe)?;
    }
    #[cfg(not(windows))]
    let _ = (source, links_in);
    Ok(())
}

/// What `link_path` does with a regular file on Windows. Other platforms and directory sources
/// ignore it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WindowsLink {
    /// always copy. `symlink-each` does this by default: its unapply planner only reads links
    /// when `dotfiles.windows_symlinks` is on, and otherwise falls through to the content
    /// comparison, which rejects a symlink and would make unapply demand `--force`.
    Copy,
    /// link when Windows allows it, else copy. Windows grants
    /// SYMBOLIC_LINK_FLAG_ALLOW_UNPRIVILEGED_CREATE when Developer Mode is on, so a file
    /// symlink is often creatable without elevation -- `windows_shim_mode` already relies on
    /// that. Junctions only cover directories, so a copy stays the fallback.
    TryLink,
    /// link or fail (`dotfiles.windows_symlinks`): a silent copy would leave a target that no
    /// longer follows its source
    Link,
}

fn link_path(
    source: &Path,
    target: &Path,
    relative: bool,
    windows_link: WindowsLink,
) -> Result<()> {
    #[cfg(windows)]
    if source.is_file() {
        match windows_link {
            WindowsLink::Copy => file::copy(source, target)?,
            WindowsLink::TryLink => {
                if std::os::windows::fs::symlink_file(source, target).is_err() {
                    file::copy(source, target)?;
                }
            }
            WindowsLink::Link => std::os::windows::fs::symlink_file(source, target).wrap_err_with(|| {
                format!(
                    "cannot link {} to {}; turn on Developer Mode or run elevated, or set dotfiles.windows_symlinks = false",
                    target.display_user(),
                    source.display_user()
                )
            })?,
        }
        return Ok(());
    }
    #[cfg(not(windows))]
    let _ = windows_link;
    if relative {
        file::make_symlink(&relative_link_path(source, target), target)?;
    } else {
        file::make_symlink(source, target)?;
    }
    Ok(())
}

/// The path a link at `target` should hold to reach `source` relatively.
///
/// The kernel resolves `..` in a link against the directory the link
/// physically sits in, so a path worked out from the configured spelling is
/// only used when it resolves to the source from there (it does not when
/// the link's directory is itself reached through a symlink). Otherwise the
/// path runs between the canonical locations, and if even that cannot be
/// worked out the link stays absolute.
pub fn relative_link_path(source: &Path, target: &Path) -> PathBuf {
    let Some(parent) = target.parent() else {
        return source.to_path_buf();
    };
    // `physical_path` rather than `canonicalize`: a `symlink-each` source may
    // be a dangling link, which must still get a relative link or the entry
    // would never converge
    let physical_source = physical_path(source);
    let source = lexical_normalize(source);
    let resolves =
        |rel: &Path| resolve_relative_link(target, rel).is_some_and(|p| p == physical_source);
    if let Some(rel) = pathdiff::diff_paths(&source, lexical_normalize(parent))
        && resolves(&rel)
    {
        return rel;
    }
    if let Ok(canonical_parent) = parent.canonicalize()
        && let Some(rel) = pathdiff::diff_paths(&physical_source, canonical_parent)
        && resolves(&rel)
    {
        return rel;
    }
    source
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_arg_from_cwd_starts_a_relative_path_at_the_current_directory() {
        assert_eq!(target_arg_from_cwd("~/.zshrc").unwrap(), "~/.zshrc");
        // an absolute path on every platform (`/etc/hosts` is not one on Windows)
        let absolute = dirs::CWD.as_ref().unwrap().join("hosts");
        let absolute = absolute.to_string_lossy();
        assert_eq!(target_arg_from_cwd(&absolute).unwrap(), absolute);
        let resolved = target_arg_from_cwd("./config.toml").unwrap();
        let expected = dirs::CWD.as_ref().unwrap().join("config.toml");
        assert_eq!(resolve_target_arg(&resolved), expected);
        assert!(!resolved.starts_with('.'));
    }

    /// A group's entries are whole-file entries or edits, so they read the `FileTomlTable` and
    /// `EditTomlTable` keys; `group` is set by the group itself.
    #[test]
    fn group_entry_keys_match_the_declaration() {
        use mise_config::de::struct_fields;
        use mise_config::dotfiles::DotfileGroupEntryTableDecl;
        use std::collections::BTreeSet;
        let parsed: BTreeSet<&str> = struct_fields::<FileTomlTable>()
            .iter()
            .chain(struct_fields::<crate::edits::EditTomlTable>())
            .copied()
            .filter(|key| *key != "group")
            .collect();
        let declared: BTreeSet<&str> = struct_fields::<DotfileGroupEntryTableDecl>()
            .iter()
            .copied()
            .collect();
        assert_eq!(parsed, declared);
    }

    /// `schema/mise.json` lists the values of an enumerated key from the declaration types, which
    /// nothing parses into, so each list must be the values the parsers accept.
    #[test]
    fn enumerated_values_match_the_declaration() {
        use crate::dotfile_groups::GROUP_MODES;
        use crate::edits::{LinePosition, TEMPLATE_ENGINES};
        use mise_config::dotfiles::{
            DotfileGroupDecl, DotfileGroupEntryTableDecl, DotfileTableDecl,
        };
        use mise_config::schema::property_enum;
        use mise_util::structured_merge::Format;
        use std::collections::BTreeSet;
        use std::fmt::Debug;
        use strum::IntoEnumIterator;

        /// Every declared value is accepted, and every variant has exactly one declared name.
        fn names_every_variant<T: IntoEnumIterator + PartialEq + Debug>(
            key: &str,
            declared: &BTreeSet<String>,
            parse: impl Fn(&str) -> Option<T>,
        ) {
            let parsed: Vec<T> = declared
                .iter()
                .map(|value| {
                    parse(value).unwrap_or_else(|| {
                        panic!("{key} = {value:?} is declared, but the parser rejects it")
                    })
                })
                .collect();
            for variant in T::iter() {
                assert_eq!(
                    parsed.iter().filter(|parsed| **parsed == variant).count(),
                    1,
                    "the parser accepts a {key} for {variant:?}, which must be declared once"
                );
            }
        }
        let strings = |values: &[&str]| -> BTreeSet<String> {
            values.iter().map(|value| value.to_string()).collect()
        };

        // an entry of [dotfiles] and an entry of a group go through the same parsers
        let entries = [
            (
                property_enum::<DotfileTableDecl>("mode"),
                property_enum::<DotfileTableDecl>("manifest"),
                property_enum::<DotfileTableDecl>("format"),
                property_enum::<DotfileTableDecl>("position"),
                property_enum::<DotfileTableDecl>("template"),
            ),
            (
                property_enum::<DotfileGroupEntryTableDecl>("mode"),
                property_enum::<DotfileGroupEntryTableDecl>("manifest"),
                property_enum::<DotfileGroupEntryTableDecl>("format"),
                property_enum::<DotfileGroupEntryTableDecl>("position"),
                property_enum::<DotfileGroupEntryTableDecl>("template"),
            ),
        ];
        // the modes a config can name; `Content` and `Permissions` follow from an entry's keys
        let modes: BTreeSet<String> = FileMode::iter()
            .filter(|mode| FileMode::parse(mode.name()) == Some(*mode))
            .map(|mode| mode.name().to_string())
            .chain([TRACK_LOCAL.to_string()])
            .collect();
        for (mode, manifest, format, position, template) in entries {
            assert_eq!(mode, modes);
            names_every_variant("manifest", &manifest, FileManifest::parse);
            names_every_variant("format", &format, Format::from_name);
            names_every_variant("position", &position, LinePosition::parse);
            assert_eq!(template, strings(&TEMPLATE_ENGINES));
        }

        assert_eq!(
            property_enum::<DotfileGroupDecl>("mode"),
            strings(&GROUP_MODES)
        );
        for mode in GROUP_MODES {
            assert!(FileMode::parse(mode).is_some(), "{mode}");
        }
        names_every_variant(
            "manifest",
            &property_enum::<DotfileGroupDecl>("manifest"),
            FileManifest::parse,
        );
    }

    /// `schema/mise.json` describes a `[dotfiles]` entry from
    /// `mise_config::dotfiles::DotfileTableDecl`. A table is read as a whole-file entry or an
    /// edit, so together those two parsers must read exactly the keys it declares.
    #[test]
    fn dotfile_keys_match_the_declaration() {
        use mise_config::de::struct_fields;
        use mise_config::dotfiles::{DotfileTableDecl, DotfileVariantDecl};
        use std::collections::BTreeSet;
        let parsed: BTreeSet<&str> = struct_fields::<FileTomlTable>()
            .iter()
            .chain(struct_fields::<crate::edits::EditTomlTable>())
            .copied()
            // a [dotfiles] entry takes no group; only a group's own entries are in one
            .filter(|key| *key != "group")
            .collect();
        let declared: BTreeSet<&str> = struct_fields::<DotfileTableDecl>()
            .iter()
            .copied()
            .collect();
        assert_eq!(parsed, declared);

        // a variant is its `target` plus a history selector
        let parsed: BTreeSet<&str> = struct_fields::<crate::history::select::Variant>()
            .iter()
            .copied()
            .chain(["target"])
            .collect();
        let declared: BTreeSet<&str> = struct_fields::<DotfileVariantDecl>()
            .iter()
            .copied()
            .collect();
        assert_eq!(parsed, declared);
    }

    #[test]
    fn destination_variants_survive_incoming_config_preflight() -> Result<()> {
        let path = dirs::HOME.join(".config/mise/config.toml");
        let body = r#"
[dotfiles."vscode/settings.json"]
mode = "copy"
variants = [
    { os = "macos", target = "~/Library/Application Support/Code/User/settings.json" },
    { os = "linux", profile = "work", target = "/etc/example/settings.json" },
    { os = "windows", target = 'C:\Users\example\settings.json' },
]
"#;
        let mut configs = ConfigMap::new();
        configs.insert(path.clone(), crate::host::parse_config_body(body, &path)?);
        validate_incoming_files(&configs)?;

        // Validate inactive destinations too, before accepting shared config.
        let invalid = body.replace(
            "~/Library/Application Support/Code/User/settings.json",
            "relative/settings.json",
        );
        configs.insert(
            path.clone(),
            crate::host::parse_config_body(&invalid, &path)?,
        );
        assert!(validate_incoming_files(&configs).is_err());
        Ok(())
    }

    #[test]
    fn variant_target_templates_are_checked_in_incoming_config_preflight() -> Result<()> {
        let path = dirs::HOME.join(".config/mise/config.toml");
        let check = |target: &str, mode: &str| -> Result<()> {
            let body = format!(
                "[dotfiles.example]\nmode = \"{mode}\"\nvariants = [{{ default = true, target = '{target}' }}]\n"
            );
            let mut configs = ConfigMap::new();
            configs.insert(path.clone(), crate::host::parse_config_body(&body, &path)?);
            validate_incoming_files(&configs)
        };
        check("{{ xdg_config_home }}/example", "absent")?;
        // a control block may drop the wildcard, so only the render can tell
        check(
            "{% if false %}*{% endif %}{{ xdg_config_home }}/example",
            "absent",
        )?;
        assert!(check("{{", "absent").is_err());
        assert!(check("{{ xdg_config_home }}/*", "absent").is_err());
        Ok(())
    }

    #[test]
    fn fnox_entries_need_no_source_in_incoming_config() -> Result<()> {
        let path = dirs::HOME.join(".config/mise/config.toml");
        let check = |body: &str| -> Result<()> {
            let mut configs = ConfigMap::new();
            configs.insert(path.clone(), crate::host::parse_config_body(body, &path)?);
            validate_incoming_files(&configs)
        };
        let outside_home = if cfg!(windows) {
            r"C:\service\credentials"
        } else {
            "/etc/service/credentials"
        };
        check(&format!(
            "[dotfiles]\n'{outside_home}' = {{ mode = \"fnox\" }}\n"
        ))?;
        check(
            "[dotfiles]\n\"~/.npmrc\" = { mode = \"fnox\", permissions = \"0640\", variants = [{ os = \"linux\", target = \"~/.config/npm/npmrc\" }] }\n",
        )?;
        assert!(
            check("[dotfiles]\n\"~/.npmrc\" = { mode = \"fnox\", variants = [{ default = true, target = \"~/.config/*\" }] }\n")
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn destination_variants_infer_safe_root_relative_sources() -> Result<()> {
        let entry: FileTomlEntry = toml::from_str(
            r#"
mode = "copy"
variants = [
    { os = "macos", target = "~/Library/Application Support/Code/User/settings.json" },
    { os = "linux", target = "~/.config/Code/User/settings.json" },
]
"#,
        )?;
        let FileTomlEntry::Table(table) = entry else {
            bail!("expected a table entry with variants");
        };
        let FileTomlTable {
            source,
            content,
            mode,
            variants: Some(variants),
            ..
        } = *table
        else {
            bail!("expected a table entry with variants");
        };
        assert_eq!(
            validate_file_variants(
                "vscode/settings.json",
                source.as_deref(),
                content.as_deref(),
                mode.as_deref(),
                false,
                &variants,
            )?,
            Some(PathBuf::from("vscode/settings.json"))
        );
        for key in [
            "",
            ".",
            "../settings.json",
            "vscode/../settings.json",
            "~/.settings.json",
        ] {
            assert!(logical_source_path(key).is_err(), "{key}");
        }
        Ok(())
    }

    #[test]
    fn destination_variants_reject_unknown_fields_in_all_modes() {
        for mode in ["copy", "track"] {
            for field in ["oss", "profle", "targte"] {
                let input = format!(
                    r#"mode = "{mode}"
variants = [{{ {field} = "linux" }}]"#
                );
                assert!(toml::from_str::<FileTomlEntry>(&input).is_err(), "{input}");
            }
        }
    }

    #[test]
    fn destination_variant_paths_accept_foreign_absolute_syntax() {
        for target in [
            "~/settings.json",
            "/etc/example/settings.json",
            "C:/Users/example/settings.json",
            r"C:\Users\example\settings.json",
            r"\\server\share\settings.json",
        ] {
            assert!(variant_target_is_absolute(target), "{target}");
        }
        for target in ["settings.json", "./settings.json", "C:settings.json", ""] {
            assert!(!variant_target_is_absolute(target), "{target}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn stale_link_parent_directories_have_recovery_preimages() -> Result<()> {
        use crate::history::journal::{JournalEntry, PathSnapshot, PathState};
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let source = root.join("source");
        let target = root.join("target");
        std::fs::create_dir_all(&source)?;
        let nested = target.join("nested");
        std::fs::create_dir_all(&nested)?;
        std::fs::set_permissions(&nested, std::fs::Permissions::from_mode(0o700))?;
        for name in ["a", "b"] {
            std::os::unix::fs::symlink(source.join("nested").join(name), nested.join(name))?;
        }
        let req = link_req(&source, &target, FileMode::SymlinkEach);
        let state = temp.path().join("recovery");
        let mut journal = touched_paths(&req)?
            .into_iter()
            .map(|(path, capture)| {
                let prior = PathSnapshot::capture_with(&state, &path, capture);
                JournalEntry::PathChanged {
                    part: "dotfiles".into(),
                    item: "test".into(),
                    path,
                    prior,
                }
            })
            .collect::<Vec<_>>();
        let mut written = vec![];
        prune_stale_links(&req, &mut written)?;
        assert!(!nested.exists());
        // the removed links are listed, the pruned directory is not
        assert_eq!(written, vec![nested.join("a"), nested.join("b")]);
        let committed = journal
            .iter()
            .enumerate()
            .filter_map(|(seq, entry)| {
                let JournalEntry::PathChanged { path, .. } = entry else {
                    return None;
                };
                Some(JournalEntry::Committed {
                    seq: seq as u32,
                    after: PathState::observe(path),
                })
            })
            .collect::<Vec<_>>();
        journal.extend(committed);
        crate::history::recovery::recover(&state, &journal)?;
        assert_eq!(
            std::fs::metadata(&nested)?.permissions().mode() & 0o777,
            0o700
        );
        for name in ["a", "b"] {
            assert_eq!(
                std::fs::read_link(nested.join(name))?,
                source.join("nested").join(name)
            );
        }
        Ok(())
    }

    #[test]
    fn configuration_reload_discards_old_declaration_diagnostics() {
        let target = "~/.mise-diagnostic-reset-test";
        record_invalid(
            target,
            Path::new("diagnostic-reset.toml"),
            "invalid mode",
            false,
        );
        assert!(
            invalid_declarations()
                .iter()
                .any(|item| item.target == target)
        );
        clear_invalid_declarations();
        assert!(
            !invalid_declarations()
                .iter()
                .any(|item| item.target == target)
        );
    }

    #[test]
    fn test_file_mode_parse() {
        assert_eq!(FileMode::parse("symlink"), Some(FileMode::Symlink));
        assert_eq!(FileMode::parse("symlink-each"), Some(FileMode::SymlinkEach));
        assert_eq!(FileMode::parse("copy"), Some(FileMode::Copy));
        assert_eq!(FileMode::parse("template"), Some(FileMode::Template));
        assert_eq!(FileMode::parse("absent"), Some(FileMode::Absent));
        assert_eq!(FileMode::Absent.name(), "absent");
        assert!(!FileMode::Absent.has_source());
        assert_eq!(FileMode::parse("fnox"), Some(FileMode::Fnox));
        assert_eq!(FileMode::Fnox.name(), "fnox");
        assert!(!FileMode::Fnox.has_source());
        assert_eq!(FileMode::parse("hardlink"), None);
    }

    fn absent_req(target: &Path) -> FileRequest {
        FileRequest {
            target_raw: target.to_string_lossy().to_string(),
            target: target.to_path_buf(),
            source: PathBuf::new(),
            content: None,
            mode: FileMode::Absent,
            exclude: vec![],
            include: None,
            manifest: None,
            permissions: None,
            base: PathBuf::from("/"),
            origin: ResourceOrigin {
                config: PathBuf::from("/mise.toml"),
                config_root: PathBuf::from("/"),
                environment: vec![],
                source: None,
            },
            policy: FilePolicy::for_mode(FileMode::Absent),
            variants: vec![],
            enabled: true,
            remove_empty: false,
            create_if_missing: false,
            dot_prefix: false,
            relative: false,
            group: None,
            depends: vec![],
            requires_tools: false,
            only: vec![],
        }
    }

    fn dependent(target: &str, group: Option<&str>, depends: &[&str]) -> FileRequest {
        FileRequest {
            group: group.map(str::to_string),
            depends: depends.iter().map(|dep| dep.to_string()).collect(),
            ..absent_req(Path::new(target))
        }
    }

    #[test]
    fn without_depends_everything_is_one_layer() -> Result<()> {
        let requests = [dependent("/h/a", None, &[]), dependent("/h/b", None, &[])];
        assert_eq!(layering(&requests, &requests)?, vec![vec![0, 1]]);
        Ok(())
    }

    #[test]
    fn a_dependent_waits_for_a_group_or_an_entry_target() -> Result<()> {
        let requests = [
            dependent("/h/.workrc", None, &["secrets", "/h/.npmrc"]),
            dependent("/h/.ssh/key", Some("secrets"), &[]),
            dependent("/h/.config/age.toml", Some("secrets"), &[]),
            dependent("/h/.npmrc", None, &["/h/.ssh/key"]),
            dependent("/h/.plain", None, &[]),
        ];
        // the key first, then .npmrc that waits for it, then .workrc that waits for both
        assert_eq!(
            layering(&requests, &requests)?,
            vec![vec![1, 2, 4], vec![3], vec![0]]
        );
        Ok(())
    }

    #[test]
    fn a_cycle_is_an_error_naming_the_entries() {
        let requests = [
            dependent("/h/a", None, &["/h/b"]),
            dependent("/h/b", None, &["/h/a"]),
        ];
        let err = layering(&requests, &requests).unwrap_err().to_string();
        assert!(
            err.contains("depends form a cycle: /h/a -> /h/b -> /h/a"),
            "{err}"
        );
    }

    #[test]
    fn a_name_nothing_answers_to_is_an_error() {
        let requests = [dependent("/h/a", None, &["secrts"])];
        let err = layering(&requests, &requests).unwrap_err().to_string();
        assert!(err.contains("\"secrts\""), "{err}");
    }

    #[test]
    fn a_dependency_left_out_of_a_narrowed_apply_is_satisfied() -> Result<()> {
        let all = [
            dependent("/h/.workrc", None, &["secrets"]),
            dependent("/h/.ssh/key", Some("secrets"), &[]),
        ];
        assert_eq!(layering(&all[..1], &all)?, vec![vec![0]]);
        Ok(())
    }

    #[test]
    fn an_entry_of_a_group_that_names_its_group_waits_for_the_rest() -> Result<()> {
        let requests = [
            dependent("/h/a", Some("g"), &["g"]),
            dependent("/h/b", Some("g"), &[]),
        ];
        assert_eq!(layering(&requests, &requests)?, vec![vec![1], vec![0]]);
        Ok(())
    }

    #[test]
    fn a_permissions_only_entry_waits_for_the_entries_that_create_beneath_it() -> Result<()> {
        let mut chmod = dependent("/h/.ssh", None, &[]);
        chmod.mode = FileMode::Permissions;
        let mut key = dependent("/h/.ssh/key", None, &["/h/seed"]);
        key.mode = FileMode::Content;
        let requests = [chmod, key, dependent("/h/seed", None, &[])];
        // the key is written in the second round, so the chmod of its directory follows it
        assert_eq!(
            layering(&requests, &requests)?,
            vec![vec![2], vec![1], vec![0]]
        );
        Ok(())
    }

    #[test]
    fn a_permissions_only_entry_others_wait_for_runs_before_them() -> Result<()> {
        let mut chmod = dependent("/h/.secret", None, &[]);
        chmod.mode = FileMode::Permissions;
        let requests = [
            chmod,
            dependent("/h/.rc", None, &["/h/.secret"]),
            dependent("/h/later", None, &["/h/.rc"]),
        ];
        assert_eq!(
            layering(&requests, &requests)?,
            vec![vec![0], vec![1], vec![2]]
        );
        Ok(())
    }

    #[test]
    fn a_permissions_only_entry_waits_for_a_tree_that_creates_its_directory() -> Result<()> {
        let mut chmod = dependent("/h/.ssh", None, &[]);
        chmod.mode = FileMode::Permissions;
        let mut tree = dependent("/h", Some("home"), &["/h/seed"]);
        tree.mode = FileMode::SymlinkEach;
        let requests = [chmod, tree, dependent("/h/seed", None, &[])];
        assert_eq!(
            layering(&requests, &requests)?,
            vec![vec![2], vec![1], vec![0]]
        );
        Ok(())
    }

    #[test]
    fn an_indirect_wait_for_a_permissions_entry_is_not_a_cycle() -> Result<()> {
        let mut chmod = dependent("/h/.ssh", None, &[]);
        chmod.mode = FileMode::Permissions;
        let mut key = dependent("/h/.ssh/key", None, &["/h/mid"]);
        key.mode = FileMode::Content;
        let requests = [chmod, key, dependent("/h/mid", None, &["/h/.ssh"])];
        // the key waits for mid, which waits for the chmod: the chmod cannot also wait for the key
        assert_eq!(
            layering(&requests, &requests)?,
            vec![vec![0], vec![2], vec![1]]
        );
        Ok(())
    }

    #[test]
    fn a_permissions_only_entry_for_an_existing_directory_keeps_its_place() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let ssh = dir.path().join(".ssh");
        std::fs::create_dir(&ssh)?;
        let mut chmod = dependent(&ssh.to_string_lossy(), None, &[]);
        chmod.mode = FileMode::Permissions;
        let mut key = dependent(&ssh.join("key").to_string_lossy(), None, &["/h/seed"]);
        key.mode = FileMode::Content;
        let requests = [chmod, key, dependent("/h/seed", None, &[])];
        // the directory exists, so its mode is fixed before the key is written inside it
        assert_eq!(layering(&requests, &requests)?, vec![vec![0, 2], vec![1]]);
        Ok(())
    }

    #[test]
    fn a_read_only_mode_for_an_existing_directory_follows_the_writes_into_it() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let ssh = dir.path().join(".ssh");
        std::fs::create_dir(&ssh)?;
        let mut chmod = dependent(&ssh.to_string_lossy(), None, &[]);
        chmod.mode = FileMode::Permissions;
        chmod.permissions = Some(0o500);
        let mut key = dependent(&ssh.join("key").to_string_lossy(), None, &["/h/seed"]);
        key.mode = FileMode::Content;
        let requests = [chmod, key, dependent("/h/seed", None, &[])];
        assert_eq!(
            layering(&requests, &requests)?,
            vec![vec![2], vec![1], vec![0]]
        );
        Ok(())
    }

    #[test]
    fn an_entry_naming_its_own_target_is_a_cycle() {
        let requests = [dependent("/h/a", None, &["/h/a"])];
        let err = layering(&requests, &requests).unwrap_err().to_string();
        assert!(err.contains("depends form a cycle: /h/a -> /h/a"), "{err}");
    }

    #[test]
    fn a_deselected_group_is_a_known_name() -> Result<()> {
        let applied = [dependent("/h/.workrc", None, &["secrets"])];
        let mut deselected = dependent("/h/.ssh/key", Some("secrets"), &[]);
        deselected.enabled = false;
        let known = [applied[0].clone(), deselected];
        assert_eq!(layering(&applied, &known)?, vec![vec![0]]);
        Ok(())
    }

    #[test]
    fn a_pass_that_selects_some_entries_takes_what_they_wait_for() {
        let all = [
            dependent("/h/.config/mise/conf.d/x.toml", None, &["/h/.ssh/key"]),
            dependent("/h/.ssh/key", None, &[]),
            dependent("/h/.other", None, &[]),
        ];
        let kept = with_dependencies(&all, |req| req.target.ends_with("x.toml"));
        let targets = kept
            .iter()
            .map(|req| req.target_raw.as_str())
            .collect::<Vec<_>>();
        assert_eq!(targets, ["/h/.config/mise/conf.d/x.toml", "/h/.ssh/key"]);
    }

    #[test]
    fn dependents_of_an_entry_that_needs_tools_wait_with_it() {
        let files = vec![
            dependent("/h/early", None, &[]),
            dependent("/h/last", None, &["/h/next"]),
            dependent("/h/next", None, &["secrets"]),
            FileRequest {
                requires_tools: true,
                ..dependent("/h/key", Some("secrets"), &["/h/early"])
            },
        ];
        let split = split_by_tools(files, vec![]);
        let targets = |files: &[FileRequest]| {
            files
                .iter()
                .map(|req| req.target_raw.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(targets(&split.early.0), ["/h/early"]);
        assert_eq!(targets(&split.late.0), ["/h/last", "/h/next", "/h/key"]);
    }

    #[test]
    fn trees_deployed_above_their_own_sources_are_followed_once() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let home = dir.path();
        // as groups that all deploy into the home directory do
        let files = (0..12)
            .map(|i| {
                let source = home.join(format!("dotfiles/{i}"));
                std::fs::create_dir_all(source.join("dotfiles"))?;
                std::fs::write(source.join(format!("rc{i}")), "x")?;
                Ok(link_req(&source, home, FileMode::Copy))
            })
            .collect::<Result<Vec<_>>>()?;
        let writers = Writers::new(&files);
        assert!(writers.any_writes(|i| i == 3, &home.join("rc3")));
        assert!(!writers.any_writes(|i| i == 3, &home.join("rc4")));
        assert!(!writers.any_writes(|_| true, &home.join("notes")));
        // one whose source is missing can write into all of the others
        let mut files = files;
        std::fs::remove_dir_all(home.join("dotfiles/0"))?;
        assert!(Writers::new(&files).any_writes(|i| i == 3, &home.join("notes")));
        // and one into its own source does not go on forever
        files.truncate(1);
        files[0] = link_req(home, &home.join("backup"), FileMode::Copy);
        assert!(!Writers::new(&files).any_writes(|_| true, &home.join("notes")));
        Ok(())
    }

    #[test]
    fn permissions_wait_for_the_tools_only_when_a_late_entry_creates_the_target() {
        let permissions = |mode: u32, depends: &[&str]| FileRequest {
            mode: FileMode::Permissions,
            permissions: Some(mode),
            ..dependent("/h/dir", None, depends)
        };
        let content = |target: &str, requires_tools: bool, depends: &[&str]| FileRequest {
            mode: FileMode::Content,
            requires_tools,
            ..dependent(target, None, depends)
        };
        let is_late = |files: Vec<FileRequest>| {
            let split = split_by_tools(files, vec![]);
            split.late.0.iter().any(|req| req.target_raw == "/h/dir")
        };
        let late = || content("/h/dir/late", true, &[]);
        let early = || content("/h/dir/early", false, &[]);
        assert!(is_late(vec![permissions(0o700, &[]), late()]));
        assert!(!is_late(vec![permissions(0o700, &[]), early()]));
        // the early entry creates the directory, which must not stay open
        // until the tools are installed
        assert!(!is_late(vec![permissions(0o700, &[]), early(), late()]));
        // but read-only permissions would stop the late entry
        assert!(is_late(vec![permissions(0o500, &[]), early(), late()]));
        // and so would a directory that cannot be searched
        assert!(is_late(vec![permissions(0o600, &[]), early(), late()]));
        // an entry that waits for the permissions cannot hold them up
        assert!(!is_late(vec![
            permissions(0o700, &[]),
            content("/h/dir/late", true, &["/h/dir"]),
        ]));
    }

    #[test]
    fn edits_wait_for_the_late_entry_that_writes_their_file() -> Result<()> {
        use crate::edits::{EditOp, EditRequest, LinePosition};
        let tmp = tempfile::tempdir()?;
        let source = tmp.path().join("source");
        let edit = |path: &str| EditRequest {
            path_raw: path.into(),
            path: path.into(),
            id: "x".into(),
            op: EditOp::Line {
                line: "x".into(),
                position: LinePosition::Append,
            },
            base: PathBuf::from("/"),
            config_path: PathBuf::from("/mise.toml"),
            origin: absent_req(Path::new("/h")).origin,
            group: None,
            requires_tools: false,
            depends: vec![],
        };
        let late = || {
            let tree = FileRequest {
                requires_tools: true,
                ..link_req(&source, Path::new("/h"), FileMode::Copy)
            };
            let split = split_by_tools(vec![tree], vec![edit("/h/a"), edit("/h/b")]);
            split
                .late
                .1
                .into_iter()
                .map(|edit| edit.path_raw)
                .collect::<Vec<_>>()
        };
        // an earlier entry may still create the source, with anything in it
        assert_eq!(late(), ["/h/a", "/h/b"]);
        std::fs::create_dir(&source)?;
        std::fs::write(source.join("a"), "")?;
        assert_eq!(late(), ["/h/a"]);
        // another entry adds the file to the source, or to the source of that
        // one, which copies the tree back again
        let trees = |sources: &[(&Path, &Path)]| {
            sources
                .iter()
                .map(|(source, target)| FileRequest {
                    requires_tools: *target == Path::new("/h"),
                    ..link_req(source, target, FileMode::Copy)
                })
                .collect::<Vec<_>>()
        };
        let other = tmp.path().join("other");
        std::fs::create_dir(&other)?;
        let mut files = trees(&[
            (&source, Path::new("/h")),
            (&other, &source),
            (&source, &other),
        ]);
        let waits = |files: &[FileRequest]| {
            !split_by_tools(files.to_vec(), vec![edit("/h/b")])
                .late
                .1
                .is_empty()
        };
        assert!(!waits(&files));
        files.push(FileRequest {
            mode: FileMode::Content,
            ..link_req(&source, &other.join("b"), FileMode::Copy)
        });
        assert!(waits(&files));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn edits_wait_for_a_late_entry_that_names_their_file_another_way() -> Result<()> {
        use crate::edits::{EditOp, EditRequest, LinePosition};
        let tmp = tempfile::tempdir()?;
        let home = tmp.path().join("home");
        let source = tmp.path().join("source");
        std::fs::create_dir_all(home.join("real"))?;
        std::fs::create_dir_all(source.join("link"))?;
        std::fs::write(source.join("link/conf"), "")?;
        std::os::unix::fs::symlink(home.join("real"), home.join("link"))?;
        let waits = |target: &Path, path: &str, mode: FileMode| {
            let edit = EditRequest {
                path_raw: path.into(),
                path: home.join(path),
                id: "x".into(),
                op: EditOp::Line {
                    line: "x".into(),
                    position: LinePosition::Append,
                },
                base: PathBuf::from("/"),
                config_path: PathBuf::from("/mise.toml"),
                origin: absent_req(Path::new("/h")).origin,
                group: None,
                requires_tools: false,
                depends: vec![],
            };
            let late = FileRequest {
                requires_tools: true,
                ..link_req(&source, target, mode)
            };
            !split_by_tools(vec![late], vec![edit]).late.1.is_empty()
        };
        // a file that another entry writes through a link inside the source is
        // deployed where the link leads
        std::fs::create_dir(source.join("dir"))?;
        std::os::unix::fs::symlink("dir", source.join("alias"))?;
        let written = FileRequest {
            mode: FileMode::Content,
            ..link_req(&source, &source.join("alias/new"), FileMode::Copy)
        };
        let tree = link_req(&source, &home, FileMode::Copy);
        let writers = Writers::new(&[tree, written]);
        assert!(writers.any_writes(|i| i == 0, &home.join("dir/new")));
        assert!(!writers.any_writes(|i| i == 0, &home.join("dir/other")));
        std::fs::remove_file(source.join("alias"))?;

        let file = home.join("link/conf");
        assert!(waits(&file, "real/conf", FileMode::Content));
        assert!(!waits(&file, "real/other", FileMode::Content));
        assert!(waits(&home, "real/conf", FileMode::Copy));
        assert!(!waits(&home, "real/other", FileMode::Copy));
        // a link with another name
        std::fs::write(home.join("real/conf"), "")?;
        std::os::unix::fs::symlink(home.join("real/conf"), home.join("alias"))?;
        assert!(waits(&home, "alias", FileMode::Copy));
        Ok(())
    }

    #[test]
    fn a_dry_run_finds_directories_that_are_listed_before_their_source() {
        let copy = |source: &str, target: &str| {
            link_req(Path::new(source), Path::new(target), FileMode::Copy)
        };
        let mut pending = vec![];
        add_created(
            &mut pending,
            &[
                copy("/none/b", "/none/c"),
                copy("/none/a", "/none/b"),
                FileRequest {
                    mode: FileMode::Content,
                    ..copy("/none", "/none/a/file")
                },
            ],
        );
        let walks = pending.iter().map(|(_, walks)| *walks).collect::<Vec<_>>();
        assert_eq!(walks, [true, true, false]);
    }

    #[cfg(unix)]
    #[test]
    fn a_dry_run_does_not_count_on_a_dangling_link_that_stays() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(tmp.path().join("gone"), &link)?;
        let seed = |target: &Path| FileRequest {
            create_if_missing: true,
            ..link_req(Path::new("/none"), target, FileMode::Content)
        };
        let new = tmp.path().join("new");
        let mut pending = vec![];
        add_created(&mut pending, &[seed(&link), seed(&new)]);
        assert!(!pending_source(&link, &pending));
        assert!(pending_source(&new, &pending));
        Ok(())
    }

    #[test]
    fn edits_of_one_file_wait_together() {
        use crate::edits::{BlockSource, EditOp, EditRequest};
        let merge = |id: &str, path: &str, missing_only: bool, requires_tools: bool| EditRequest {
            path_raw: path.into(),
            path: path.into(),
            id: id.into(),
            op: EditOp::Merge {
                prune: false,
                source: BlockSource::Inline("a = 1".into()),
                format: mise_util::structured_merge::Format::Toml,
                template: false,
                missing_only,
                permissions: None,
            },
            base: PathBuf::from("/"),
            config_path: PathBuf::from("/mise.toml"),
            origin: absent_req(Path::new("/h")).origin,
            group: None,
            requires_tools,
            depends: vec![],
        };
        let split = split_by_tools(
            vec![],
            vec![
                merge("defaults", "/h/a.toml", true, false),
                merge("early", "/h/a.toml", false, false),
                merge("late", "/h/a.toml", false, true),
                merge("elsewhere", "/h/b.toml", true, false),
            ],
        );
        let ids = |edits: &[EditRequest]| edits.iter().map(|e| e.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(&split.early.1), ["elsewhere"]);
        assert_eq!(ids(&split.late.1), ["defaults", "early", "late"]);
    }

    fn validate_incoming_body(body: &str) -> Result<()> {
        let path = dirs::HOME.join(".config/mise/config.toml");
        let mut configs = ConfigMap::new();
        configs.insert(path.clone(), crate::host::parse_config_body(body, &path)?);
        validate_incoming_files(&configs)
    }

    #[test]
    fn absent_entries_take_no_source() -> Result<()> {
        validate_incoming_body(
            r#"
[dotfiles]
"~/.oldrc" = { mode = "absent" }
"#,
        )?;
        for extra in [
            r#"source = "oldrc""#,
            r#"content = "x""#,
            r#"manifest = "git""#,
            r#"exclude = ["*.bak"]"#,
            r#"permissions = "0600""#,
            "encrypt = true",
        ] {
            let body = format!(
                r#"
[dotfiles."~/.oldrc"]
mode = "absent"
{extra}
"#
            );
            assert!(validate_incoming_body(&body).is_err(), "{extra}");
        }
        Ok(())
    }

    /// A destination override needs no source when the entry removes it.
    #[test]
    fn absent_entries_accept_destination_variants() -> Result<()> {
        validate_incoming_body(
            r#"
[dotfiles."~/.oldrc"]
mode = "absent"
variants = [
    { os = "windows", target = 'C:\Users\example\oldrc' },
    { os = ["linux", "macos"] },
]
"#,
        )
    }

    #[test]
    fn merged_absent_entries_have_no_source() -> Result<()> {
        let origin = absent_req(Path::new("/unused")).origin;
        let mut merged = IndexMap::new();
        let entry: FileTomlEntry = toml::from_str(r#"mode = "absent""#)?;
        merge_file_entry(
            "~/.oldrc".into(),
            entry,
            Path::new("/"),
            &origin,
            &None,
            &mut merged,
        );
        let [request] = merged.values().collect::<Vec<_>>()[..] else {
            bail!("expected one absent request");
        };
        assert_eq!(request.mode, FileMode::Absent);
        assert_eq!(request.target, dirs::HOME.join(".oldrc"));
        assert_eq!(request.source, PathBuf::new());

        // a pattern is rejected rather than checked as a literal path
        assert!(
            validate_incoming_body(
                r#"
[dotfiles]
"~/.old*" = { mode = "absent" }
"#
            )
            .is_err()
        );
        // so is one a variant selects as its destination
        let err = validate_incoming_body(
            r#"
[dotfiles."~/.oldrc"]
mode = "absent"
variants = [{ os = "windows", target = "~/.old[0-9]" }, { default = true }]
"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("cannot use wildcards"), "{err}");
        let mut merged = IndexMap::new();
        let entry: FileTomlEntry = toml::from_str(r#"mode = "absent""#)?;
        merge_file_entry(
            "~/.old*".into(),
            entry,
            Path::new("/"),
            &origin,
            &None,
            &mut merged,
        );
        assert!(merged.is_empty());

        let mut merged = IndexMap::new();
        let entry: FileTomlEntry = toml::from_str(
            r#"mode = "absent"
source = "oldrc""#,
        )?;
        merge_file_entry(
            "~/.oldrc".into(),
            entry,
            Path::new("/"),
            &origin,
            &None,
            &mut merged,
        );
        assert!(merged.is_empty());
        Ok(())
    }

    #[test]
    fn absent_claims_its_target_in_the_footprint() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("source");
        let target = dir.path().join("target");
        file::write(&source, "content")?;

        let err = validate_composed_file_footprints(&[
            absent_req(&target),
            link_req(&source, &target, FileMode::Copy),
        ])
        .unwrap_err();
        assert!(err.to_string().contains("conflicting dotfile declarations"));
        // a permissions-only entry cannot chmod a file an absent entry removes
        let mut permissions_only = absent_req(&target);
        permissions_only.mode = FileMode::Permissions;
        permissions_only.permissions = Some(0o600);
        let err = validate_composed_file_footprints(&[absent_req(&target), permissions_only])
            .unwrap_err();
        assert!(err.to_string().contains("conflicting dotfile declarations"));
        // a file beneath an absent target would need it as a directory
        let err = validate_composed_file_footprints(&[
            absent_req(&target),
            link_req(&source, &target.join("nested"), FileMode::Copy),
        ])
        .unwrap_err();
        assert!(err.to_string().contains("conflicting dotfile declarations"));
        Ok(())
    }

    #[test]
    fn absent_removes_a_file_without_a_content_check() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let target = dir.path().join("oldrc");
        let req = absent_req(&target);
        assert_eq!(check_rendered(&req, None)?, FileState::Applied);

        file::write(&target, "anything")?;
        assert_eq!(
            check_rendered(&req, None)?,
            FileState::Differs("present".into())
        );
        assert!(find_conflicts(&req)?.is_empty());
        assert_eq!(touched_paths(&req)?, vec![(target.clone(), Capture::Full)]);

        let mut written = vec![];
        apply_one(&req, None, &mut written)?;
        assert!(!target.exists());
        assert_eq!(written, vec![target.clone()]);
        assert_eq!(check_rendered(&req, None)?, FileState::Applied);

        // converged: nothing is removed or recorded
        let mut written = vec![];
        apply_one(&req, None, &mut written)?;
        assert!(written.is_empty());
        Ok(())
    }

    /// Not `#[cfg(unix)]`: `make_symlink` writes a junction on Windows, a
    /// directory link that must be removed as a link, not refused as a
    /// directory, and never entered.
    #[test]
    fn absent_removes_a_symlink_but_not_what_it_points_at() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let pointee = dir.path().join("pointee");
        let target = dir.path().join("link");
        file::create_dir_all(&pointee)?;
        file::write(pointee.join("keep"), "keep")?;
        file::make_symlink(&pointee, &target)?;
        let req = absent_req(&target);
        assert!(matches!(check_rendered(&req, None)?, FileState::Differs(_)));

        // the journal captures the link itself (std reports a junction as a
        // symlink), never walking into the directory it points to; undo
        // restores it with `make_symlink`, which writes a junction again
        let state = tempfile::tempdir()?;
        for (path, capture) in touched_paths(&req)? {
            let snapshot = journal::PathSnapshot::capture_with(state.path(), &path, capture);
            assert!(
                matches!(snapshot, journal::PathSnapshot::Symlink { .. }),
                "{}",
                snapshot.describe()
            );
        }

        let mut written = vec![];
        apply_one(&req, None, &mut written)?;
        assert!(!target.is_symlink());
        assert!(pointee.join("keep").is_file());
        Ok(())
    }

    #[test]
    fn absent_under_a_file_is_already_applied() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let parent = dir.path().join("oldrc");
        file::write(&parent, "a file, not a directory")?;
        let req = absent_req(&parent.join("x"));
        assert_eq!(check_rendered(&req, None)?, FileState::Applied);
        let mut written = vec![];
        apply_one(&req, None, &mut written)?;
        assert!(written.is_empty());
        assert!(parent.is_file());
        Ok(())
    }

    #[test]
    fn absent_refuses_a_directory() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let target = dir.path().join("olddir");
        file::create_dir_all(&target)?;
        file::write(target.join("keep"), "keep")?;
        let req = absent_req(&target);

        let err = check_rendered(&req, None).unwrap_err();
        assert!(err.to_string().contains("is a directory"), "{err}");
        let mut written = vec![];
        assert!(apply_one(&req, None, &mut written).is_err());
        assert!(written.is_empty());
        assert!(target.join("keep").is_file());
        Ok(())
    }

    /// Deserializing a whole-file entry would drop the edit keys, turning an
    /// edit into a removal of the file it meant to edit.
    #[test]
    fn absent_entries_reject_edit_keys() {
        for extra in [
            r#"block = "x""#,
            r#"line = "x""#,
            r#"template = "tera""#,
            r#"comment = ";""#,
            r#"position = "prepend""#,
        ] {
            let value: toml::Value =
                toml::from_str(&format!("mode = \"absent\"\n{extra}")).expect("toml");
            assert!(
                parse_file_entry("~/.oldrc", value, Path::new("/mise.toml")).is_none(),
                "{extra}"
            );
        }
    }

    /// `format` belongs to a merge; on a whole-file entry it would be dropped
    /// silently and the file linked or copied over the one being merged into.
    #[test]
    fn a_block_or_line_edit_with_variants_is_not_a_whole_file_entry() {
        for edit in ["block = \"text\"", "line = \"text\""] {
            let value: toml::Value =
                toml::from_str(&format!("{edit}\nvariants = [{{ profile = \"work\" }}]")).unwrap();
            assert!(file_entry_from_toml("~/.config/t.conf/id", value).is_none());
        }
    }

    #[test]
    fn whole_file_entries_reject_format() {
        for entry in [
            "source = \"s.json\"\nformat = \"jsonc\"",
            "mode = \"copy\"\nsource = \"s.json\"\nformat = \"jsonc\"",
        ] {
            let value: toml::Value = toml::from_str(entry).expect("toml");
            assert!(
                parse_file_entry("~/settings.json", value, Path::new("/mise.toml")).is_none(),
                "{entry}"
            );
        }
    }

    /// Only regular files and symlinks are removed: a socket (like a FIFO or
    /// device node) may belong to a running service.
    #[cfg(unix)]
    #[test]
    fn absent_refuses_special_files() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let target = dir.path().join("socket");
        let _listener = std::os::unix::net::UnixListener::bind(&target)?;
        let req = absent_req(&target);

        let err = check_rendered(&req, None).unwrap_err();
        assert!(
            err.to_string().contains("not a regular file or symlink"),
            "{err}"
        );
        let mut written = vec![];
        assert!(apply_one(&req, None, &mut written).is_err());
        assert!(written.is_empty());
        assert!(std::fs::symlink_metadata(&target).is_ok());
        Ok(())
    }

    #[test]
    fn absent_rejects_an_edit_on_the_same_file() -> Result<()> {
        use crate::edits::{EditOp, EditRequest, LinePosition};
        let target = dirs::HOME.join(".oldrc");
        let origin = absent_req(&target).origin;
        let edit = |path: &Path| EditRequest {
            path_raw: path.display().to_string(),
            path: path.to_path_buf(),
            id: "x".into(),
            op: EditOp::Line {
                line: "x".into(),
                position: LinePosition::Append,
            },
            base: PathBuf::from("/"),
            config_path: PathBuf::from("/mise.toml"),
            origin: origin.clone(),
            group: None,
            requires_tools: false,
            depends: vec![],
        };
        let err =
            validate_absent_edit_targets(&[absent_req(&target)], &[edit(&target)]).unwrap_err();
        assert!(err.to_string().contains("conflicting dotfile declarations"));
        // another spelling of the same path
        let dotted = dirs::HOME.join(".dir").join("..").join(".oldrc");
        assert!(validate_absent_edit_targets(&[absent_req(&target)], &[edit(&dotted)]).is_err());
        validate_absent_edit_targets(&[absent_req(&target)], &[edit(&target.with_extension("x"))])?;
        // a whole-file entry of another mode may still be edited
        let copy = link_req(&target, &target, FileMode::Copy);
        validate_absent_edit_targets(&[copy], &[edit(&target)])?;
        Ok(())
    }

    #[test]
    fn absent_has_nothing_to_unapply() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let target = dir.path().join("oldrc");
        file::write(&target, "put back by hand")?;
        let req = absent_req(&target);
        let opts = UnapplyOpts {
            dry_run: false,
            verbose: false,
            force: true,
            yes: true,
        };
        assert!(plan_unapply_one(&req, &opts)?.is_none());
        Ok(())
    }

    fn patterns(patterns: &[&str]) -> Vec<glob::Pattern> {
        patterns
            .iter()
            .map(|p| glob::Pattern::new(p).unwrap())
            .collect()
    }

    /// A list mise cannot read in full is an error naming the entry and
    /// the pattern, never a shorter list. A shorter `exclude` captures
    /// files the user asked to leave out; a shorter — or empty —
    /// `include` captures the whole tree they asked to narrow.
    #[test]
    fn an_unparsable_pattern_list_is_an_error_naming_the_pattern() {
        for key in ["exclude", "include"] {
            let error = compile_patterns(key, Some(vec!["fine/**".into(), "[".into()]))
                .expect_err("an unparsable pattern is an error");
            assert!(error.contains(key), "{error}");
            assert!(error.contains('['), "{error}");
        }
        // a list that reads in full is kept exactly, empty or not
        assert_eq!(
            compile_patterns("include", Some(vec![]))
                .unwrap()
                .map(|patterns| patterns.len()),
            Some(0),
            "a declared empty list stays a declared empty list"
        );
        assert!(compile_patterns("include", None).unwrap().is_none());
    }

    #[test]
    fn test_exclude_bare_pattern_matches_any_component() {
        let pats = patterns(&["mise.toml"]);
        assert!(is_excluded(Path::new("mise.toml"), &pats));
        assert!(is_excluded(Path::new("nested/mise.toml"), &pats));
        assert!(!is_excluded(Path::new("mise.toml.bak"), &pats));
        assert!(!is_excluded(Path::new("other.toml"), &pats));
    }

    #[test]
    fn test_exclude_wildcard_matches_by_component() {
        let pats = patterns(&["*.md"]);
        assert!(is_excluded(Path::new("README.md"), &pats));
        assert!(is_excluded(Path::new("docs/guide.md"), &pats));
        assert!(!is_excluded(Path::new("README.txt"), &pats));
    }

    #[test]
    fn test_exclude_slash_pattern_is_anchored() {
        let pats = patterns(&["nvim/spell"]);
        assert!(is_excluded(Path::new("nvim/spell"), &pats));
        // matching a directory takes everything under it
        assert!(is_excluded(Path::new("nvim/spell/en.add"), &pats));
        // but the same name elsewhere in the tree is untouched
        assert!(!is_excluded(Path::new("config/nvim/spell"), &pats));
        assert!(!is_excluded(Path::new("spell"), &pats));
    }

    /// A leading `/` anchors to the root as in gitignore; left as written
    /// it could never match a relative path, and the exclusion silently
    /// did nothing.
    #[test]
    fn test_exclude_leading_slash_is_the_root() {
        let pats = patterns(&["/rules/*.md"]);
        assert!(is_excluded(Path::new("rules/one.md"), &pats));
        assert!(!is_excluded(Path::new("other/rules/one.md"), &pats));
        assert!(is_selected(Path::new("rules/one.md"), &pats));
        // it never matched before, so it has no deprecated reading to
        // keep: `*` stops at `/` in an exclusion too
        assert!(!is_excluded(Path::new("rules/deep/two.md"), &pats));
        assert!(!is_selected(Path::new("rules/deep/two.md"), &pats));

        // a name with a leading `/` is anchored too, unlike a bare name
        let pats = patterns(&["/cache"]);
        assert!(is_excluded(Path::new("cache"), &pats));
        assert!(is_excluded(Path::new("cache/blob"), &pats));
        assert!(!is_excluded(Path::new("app/cache"), &pats));
        assert!(!is_excluded(Path::new("app/cache/blob"), &pats));
        assert!(!is_excluded(Path::new("cached"), &pats));

        // only one `/` is the root, and the root alone names the entry
        // itself, which its own list never does
        for pattern in ["/", "//cache"] {
            let pats = patterns(&[pattern]);
            assert!(!is_excluded(Path::new("cache"), &pats), "{pattern}");
            assert!(!is_excluded(Path::new("cache/blob"), &pats), "{pattern}");
        }
    }

    /// A directory walk on Windows yields `\`-separated paths, and a
    /// rooted pattern matches them as the glob matcher equates the two
    /// separators there — as an unrooted `nvim/spell` already does.
    #[cfg(windows)]
    #[test]
    fn test_exclude_leading_slash_matches_backslash_paths() {
        for pattern in ["/rules/*.md", "\\rules\\*.md"] {
            let pats = patterns(&[pattern]);
            assert!(is_excluded(Path::new("rules\\one.md"), &pats), "{pattern}");
            assert!(
                !is_excluded(Path::new("app\\rules\\one.md"), &pats),
                "{pattern}"
            );
        }
    }

    #[test]
    fn test_include_slash_pattern_star_stops_at_separator() {
        // gitignore semantics: in a pattern with `/`, `*` and `?` match
        // within one component and only `**` crosses separators
        let pats = patterns(&["rules/*.md"]);
        assert!(is_selected(Path::new("rules/one.md"), &pats));
        assert!(!is_selected(Path::new("rules/deep/two.md"), &pats));
        let pats = patterns(&["*/cache"]);
        assert!(is_selected(Path::new("app/cache"), &pats));
        assert!(is_selected(Path::new("app/cache/index"), &pats));
        assert!(!is_selected(Path::new("app/sub/cache"), &pats));
        let pats = patterns(&["rules/**/*.md"]);
        assert!(is_selected(Path::new("rules/one.md"), &pats));
        assert!(is_selected(Path::new("rules/deep/two.md"), &pats));
        // a wildcard naming a directory still takes everything under it
        let pats = patterns(&["rules/*"]);
        assert!(is_selected(Path::new("rules/deep/two.md"), &pats));
        // a separator-free pattern still matches a name at any depth
        let pats = patterns(&["*.md"]);
        assert!(is_selected(Path::new("rules/deep/two.md"), &pats));
    }

    #[test]
    fn test_exclude_slash_pattern_star_still_crosses_separator() {
        // an exclusion never narrows under a user: what the older reading
        // dropped stays dropped (with a deprecation warning)
        let pats = patterns(&["rules/*.md"]);
        assert!(is_excluded(Path::new("rules/one.md"), &pats));
        assert!(is_excluded(Path::new("rules/deep/two.md"), &pats));
        assert!(!is_excluded(Path::new("rules/deep/two.txt"), &pats));
        let pats = patterns(&["*/cache"]);
        assert!(is_excluded(Path::new("app/sub/cache"), &pats));
    }

    #[test]
    fn test_exclude_directory_component_takes_children() {
        let pats = patterns(&[".git"]);
        assert!(is_excluded(Path::new(".git"), &pats));
        assert!(is_excluded(Path::new(".git/config"), &pats));
        assert!(!is_excluded(Path::new("git/config"), &pats));
    }

    #[test]
    fn test_exclude_empty_matches_nothing() {
        assert!(!is_excluded(Path::new("mise.toml"), &[]));
    }

    #[test]
    fn a_later_layer_overrides_a_track_entry_exclude_list() {
        let request = |exclude: Vec<&str>, explicit: bool| FileRequest {
            target_raw: "~/.codex".into(),
            target: PathBuf::from("/home/test/.codex"),
            source: PathBuf::new(),
            content: None,
            mode: FileMode::Track,
            exclude: exclude
                .into_iter()
                .map(|p| glob::Pattern::new(p).unwrap())
                .collect(),
            include: None,
            manifest: None,
            permissions: None,
            base: PathBuf::from("/home/test"),
            origin: crate::resources::ResourceOrigin {
                config: PathBuf::from("/home/test/.config/mise/config.toml"),
                config_root: PathBuf::from("/home/test/.config/mise"),
                environment: vec![],
                source: None,
            },
            policy: FilePolicy {
                explicit: ExplicitFields {
                    exclude: explicit,
                    ..Default::default()
                },
                ..FilePolicy::for_mode(FileMode::Track)
            },
            variants: vec![],
            enabled: true,
            remove_empty: false,
            create_if_missing: false,
            dot_prefix: false,
            relative: false,
            group: None,
            depends: vec![],
            requires_tools: false,
            only: vec![],
        };
        let mut first = request(vec!["sessions"], true);
        first.override_from(request(vec!["cache"], true));
        assert_eq!(first.exclude[0].as_str(), "cache");
        assert!(first.policy.explicit.exclude);
        let mut first = request(vec!["sessions"], true);
        first.override_from(request(vec![], false));
        assert_eq!(first.exclude[0].as_str(), "sessions");

        // a repeat that leaves `requires_tools` out keeps it
        let mut first = request(vec![], false);
        first.requires_tools = true;
        first.override_from(request(vec![], false));
        assert!(first.requires_tools);
        let mut later = request(vec![], false);
        later.policy.explicit.requires_tools = true;
        first.override_from(later);
        assert!(!first.requires_tools);
    }

    #[test]
    fn test_wildcard_target_expansion() {
        let captures = wildcard_captures(
            "/repo/dotfiles/config/*.toml",
            Path::new("/repo/dotfiles/config/starship.toml"),
        )
        .unwrap();
        let target = expand_target_pattern("/home/me/.config/*.toml", &captures).unwrap();
        assert_eq!(target, PathBuf::from("/home/me/.config/starship.toml"));
    }

    #[test]
    fn test_recursive_wildcard_target_expansion() {
        let captures = wildcard_captures(
            "/repo/dotfiles/config/**/*.toml",
            Path::new("/repo/dotfiles/config/a/b/tool.toml"),
        )
        .unwrap();
        let target = expand_target_pattern("/home/me/.config/**/*.toml", &captures).unwrap();
        assert_eq!(target, PathBuf::from("/home/me/.config/a/b/tool.toml"));
    }

    #[test]
    fn test_recursive_wildcard_matches_zero_directories() {
        let captures = wildcard_captures(
            "/repo/dotfiles/config/**/*.toml",
            Path::new("/repo/dotfiles/config/tool.toml"),
        )
        .unwrap();
        let target = expand_target_pattern("/home/me/.config/**/*.toml", &captures).unwrap();
        assert_eq!(target, PathBuf::from("/home/me/.config/tool.toml"));
    }

    #[test]
    fn test_question_mark_target_expansion() {
        let captures = wildcard_captures(
            "/repo/dotfiles/config/app?.toml",
            Path::new("/repo/dotfiles/config/app1.toml"),
        )
        .unwrap();
        let target = expand_target_pattern("/home/me/.config/app?.toml", &captures).unwrap();
        assert_eq!(target, PathBuf::from("/home/me/.config/app1.toml"));
    }

    #[test]
    fn test_character_class_target_expansion() {
        let captures = wildcard_captures(
            "/repo/dotfiles/config/theme-[ab].toml",
            Path::new("/repo/dotfiles/config/theme-a.toml"),
        )
        .unwrap();
        let target = expand_target_pattern("/home/me/.config/theme-[ab].toml", &captures).unwrap();
        assert_eq!(target, PathBuf::from("/home/me/.config/theme-a.toml"));
    }

    /// On unix a backslash is an ordinary file-name character, so a source
    /// file named `..\mise\conf.d\zz.toml` is one file inside the target
    /// directory, not a path that climbs out of it.
    #[cfg(unix)]
    #[test]
    fn test_wildcard_expansion_keeps_backslash_in_file_name() {
        let captures = wildcard_captures(
            "/repo/presets/**/*.toml",
            Path::new(r"/repo/presets/..\mise\conf.d\zz.toml"),
        )
        .unwrap();
        let target = expand_target_pattern("/home/me/.config/app/**/*.toml", &captures).unwrap();
        assert_eq!(
            target,
            PathBuf::from(r"/home/me/.config/app/..\mise\conf.d\zz.toml")
        );
        assert_eq!(target.parent(), Some(Path::new("/home/me/.config/app")));
    }

    #[cfg(unix)]
    #[test]
    fn directory_copy_replaces_only_links_to_its_own_source() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("source");
        let target = dir.path().join("target");
        let elsewhere = dir.path().join("elsewhere");
        for name in ["sub", "other"] {
            file::create_dir_all(source.join(name))?;
            file::write(source.join(name).join("f"), name)?;
        }
        file::create_dir_all(elsewhere.join("sub"))?;
        let req = link_req(&source, &target, FileMode::Copy);

        // the whole directory, as `symlink` leaves it
        std::os::unix::fs::symlink(&source, &target)?;
        assert_eq!(outgrown_links(&req)?, vec![target.clone()]);
        assert!(matches!(check_copy_dir(&req)?, FileState::Differs(_)));
        assert!(find_conflicts(&req)?.is_empty());

        // a link to somewhere else is the user's
        file::remove_file(&target)?;
        std::os::unix::fs::symlink(&elsewhere, &target)?;
        assert!(outgrown_links(&req)?.is_empty());

        // beneath the target, at its place and not
        file::remove_file(&target)?;
        file::create_dir_all(&target)?;
        std::os::unix::fs::symlink(source.join("sub"), target.join("sub"))?;
        assert_eq!(outgrown_links(&req)?, vec![target.join("sub")]);
        std::os::unix::fs::symlink(source.join("sub"), target.join("other"))?;
        let err = check_copy_dir(&req).unwrap_err().to_string();
        assert!(
            err.contains("not to the directory that belongs there"),
            "{err}"
        );
        assert!(err.contains("so mise can copy the files"), "{err}");
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn test_windows_separator_wildcard_expansion() {
        let captures = wildcard_captures(
            r"C:\repo\dotfiles\config\*.toml",
            Path::new(r"C:\repo\dotfiles\config\starship.toml"),
        )
        .unwrap();
        let target = expand_target_pattern(r"C:\Users\me\.config\*.toml", &captures).unwrap();
        assert_eq!(
            target,
            PathBuf::from(native_path_separators("C:/Users/me/.config/starship.toml"))
        );
    }

    #[cfg(windows)]
    #[test]
    fn test_windows_separator_recursive_wildcard_expansion() {
        let captures = wildcard_captures(
            r"C:\repo\dotfiles\config\**\*.toml",
            Path::new(r"C:\repo\dotfiles\config\tool.toml"),
        )
        .unwrap();
        let target = expand_target_pattern(r"C:\Users\me\.config\**\*.toml", &captures).unwrap();
        assert_eq!(
            target,
            PathBuf::from(native_path_separators("C:/Users/me/.config/tool.toml"))
        );
    }

    fn link_req(source: &Path, target: &Path, mode: FileMode) -> FileRequest {
        FileRequest {
            target_raw: target.to_string_lossy().to_string(),
            target: target.to_path_buf(),
            source: source.to_path_buf(),
            // These tests are about link and copy modes, which read the file at `source`. Inline
            // content is the other kind of entry and has nothing to do with what they assert.
            content: None,
            mode,
            exclude: vec![],
            include: None,
            manifest: None,
            permissions: None,
            base: source.parent().expect("source parent").to_path_buf(),
            origin: ResourceOrigin {
                config: PathBuf::from("/mise.toml"),
                config_root: PathBuf::from("/"),
                environment: vec![],
                source: Some(source.to_path_buf()),
            },
            policy: FilePolicy::for_mode(mode),
            variants: vec![],
            enabled: true,
            remove_empty: false,
            create_if_missing: false,
            dot_prefix: false,
            relative: false,
            group: None,
            depends: vec![],
            requires_tools: false,
            only: vec![],
        }
    }

    #[cfg(unix)]
    #[test]
    fn copy_kind_recreates_links_and_copies_files_from_outside_the_source() -> Result<()> {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("home");
        file::create_dir_all(source.join("dot-a/b"))?;
        file::write(source.join("file"), "x")?;
        file::write(dir.path().join("outside"), "x")?;
        let mut req = link_req(&source, &dir.path().join("target"), FileMode::Copy);
        let outside = dir.path().join("outside");
        let link = |text: &str| CopyKind::Link(PathBuf::from(text));
        for (at, text, expected) in [
            ("to-file", "file", link("file")),
            ("to-dir", "dot-a", link("dot-a")),
            ("dangling", "missing", link("missing")),
            ("dot-a/b/up", "../../file", link("../../file")),
            // leaves the source, and leads to a file
            ("out", "../outside", CopyKind::Content),
            ("dot-a/b/out", "../../../outside", CopyKind::Content),
            ("out-and-back", "../home/file", CopyKind::Content),
            // leaves the source for no file that could be copied
            ("out-dir", "../home/dot-a", link("../home/dot-a")),
            ("out-dangling", "../missing", link("../missing")),
            (
                "absolute",
                outside.to_str().unwrap(),
                CopyKind::Link(outside.clone()),
            ),
        ] {
            symlink(text, source.join(at))?;
            assert_eq!(copy_kind(&req, &source.join(at))?, expected, "{at}");
        }
        assert_eq!(copy_kind(&req, &source.join("file"))?, CopyKind::Content);
        req.dot_prefix = true;
        assert_eq!(copy_kind(&req, &source.join("to-dir"))?, link(".a"));
        assert_eq!(
            copy_kind(&req, &source.join("out-dir"))?,
            link("../home/dot-a")
        );
        // names beyond a link out of the source are not deployed, so they stay
        let external = dir.path().join("external");
        file::create_dir_all(external.join("dot-config"))?;
        symlink(&external, source.join("dot-external"))?;
        symlink("dot-a", source.join("dot-inner"))?;
        symlink(source.join("dot-a"), source.join("dot-absolute"))?;
        symlink("dot-absolute", source.join("dot-chain"))?;
        symlink("dot-loop", source.join("dot-loop"))?;
        file::create_dir_all(source.join("dot-a/dot-c"))?;
        for (at, text, expected) in [
            (
                "through-out",
                "dot-external/dot-config",
                ".external/dot-config",
            ),
            ("through-in", "dot-inner/dot-c", ".inner/.c"),
            ("through-missing", "dot-missing/dot-c", ".missing/.c"),
            // an absolute link is deployed leading into the source itself
            ("through-absolute", "dot-absolute/dot-c", ".absolute/dot-c"),
            ("through-chain", "dot-chain/dot-c", ".chain/dot-c"),
            ("through-loop", "dot-loop/dot-c", ".loop/dot-c"),
        ] {
            symlink(text, source.join(at))?;
            assert_eq!(copy_kind(&req, &source.join(at))?, link(expected), "{at}");
        }
        Ok(())
    }

    fn symlink_req(source: &Path, target: &Path) -> FileRequest {
        link_req(source, target, FileMode::Symlink)
    }

    #[test]
    fn apply_one_keeps_what_it_replaces_and_names_repointed_links() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let _backups = crate::apply_backup::RemoveBackups;
        let source = dir.path().join("source");
        file::create_dir_all(&source)?;
        file::write(source.join("conf"), "managed")?;

        // a directory in the way of a file is kept whole
        let target = dir.path().join("settings");
        file::create_dir_all(&target)?;
        file::write(target.join("mine"), "mine")?;
        let req = link_req(&source.join("conf"), &target, FileMode::Copy);
        assert_eq!(backup_lines(&req, None).len(), 1);
        apply_one(&req, None, &mut vec![])?;
        assert_eq!(file::read_to_string(&target)?, "managed");
        let backups = crate::apply_backup::backups_of(&target);
        assert_eq!(backups.len(), 1);
        assert_eq!(file::read_to_string(backups[0].join("mine"))?, "mine");

        // overwriting a file is what copy mode is for
        file::write(&target, "edited")?;
        assert!(backup_lines(&req, None).is_empty());
        apply_one(&req, None, &mut vec![])?;
        assert_eq!(crate::apply_backup::backups_of(&target).len(), 1);

        // a link says where it pointed only when apply would move it
        let link = dir.path().join("linked");
        let req = symlink_req(&source, &link);
        assert_eq!(repointed_links(&req)?, vec![]);
        let elsewhere = dir.path().join("elsewhere");
        file::create_dir_all(&elsewhere)?;
        link_path(&elsewhere, &link, false, WindowsLink::TryLink)?;
        assert_eq!(repointed_links(&req)?.len(), 1);
        apply_one(&req, None, &mut vec![])?;
        assert_eq!(repointed_links(&req)?, vec![]);
        assert!(crate::apply_backup::backups_of(&link).is_empty());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn what_is_behind_a_directory_link_is_not_moved() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("source");
        file::create_dir_all(source.join("sub"))?;
        file::write(source.join("sub/conf"), "managed")?;
        let elsewhere = dir.path().join("elsewhere");
        file::create_dir_all(&elsewhere)?;
        file::write(elsewhere.join("conf"), "theirs")?;
        let target = dir.path().join("target");
        file::create_dir_all(&target)?;
        std::os::unix::fs::symlink(&elsewhere, target.join("sub"))?;

        let req = link_req(&source, &target, FileMode::SymlinkEach);
        assert!(moved_aside(&req, None).is_empty());
        Ok(())
    }

    #[test]
    fn a_plan_escapes_control_characters() {
        assert_eq!(printable("a\x1b[2Kb\n"), "a\\u{1b}[2Kb\\n");
    }

    #[test]
    fn apply_one_lists_only_the_files_it_wrote() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("source");
        file::create_dir_all(source.join("sub"))?;
        file::write(source.join("a.toml"), "a")?;
        file::write(source.join("sub/b.toml"), "b")?;
        let file_source = dir.path().join("file");
        file::write(&file_source, "file")?;

        // a single-file copy lists its target once it is written, not the
        // directories created on the way
        let target = dir.path().join("one/settings.toml");
        let mut written = vec![];
        apply_one(
            &link_req(&file_source, &target, FileMode::Copy),
            None,
            &mut written,
        )?;
        assert_eq!(written, vec![target]);

        // a directory copy lists each file as it lands
        let target = dir.path().join("all");
        let mut written = vec![];
        apply_one(
            &link_req(&source, &target, FileMode::Copy),
            None,
            &mut written,
        )?;
        written.sort();
        assert_eq!(
            written,
            vec![target.join("a.toml"), target.join("sub/b.toml")]
        );

        // a directory copy that fails part-way lists the files written
        // before the failure and nothing after it: a file where `sub` must
        // become a directory stops the walk after `a.toml`
        let target = dir.path().join("partial");
        file::create_dir_all(&target)?;
        file::write(target.join("sub"), "in the way")?;
        let mut written = vec![];
        assert!(
            apply_one(
                &link_req(&source, &target, FileMode::Copy),
                None,
                &mut written
            )
            .is_err()
        );
        assert_eq!(written, vec![target.join("a.toml")]);

        // a write that fails before touching its target lists nothing
        let target = dir.path().join("partial/sub/settings.toml");
        let mut written = vec![];
        assert!(
            apply_one(
                &link_req(&file_source, &target, FileMode::Copy),
                None,
                &mut written
            )
            .is_err()
        );
        assert!(written.is_empty());

        // an existing target that was cleared before the write failed is
        // mutated (its old content is gone), so it is listed
        let target = dir.path().join("replaced");
        file::write(&target, "old")?;
        let missing_source = dir.path().join("missing");
        let mut written = vec![];
        assert!(
            apply_one(
                &link_req(&missing_source, &target, FileMode::Copy),
                None,
                &mut written
            )
            .is_err()
        );
        assert!(!target.exists());
        assert_eq!(written, vec![target]);
        // the same failed write against an absent target lists nothing
        let target = dir.path().join("never");
        let mut written = vec![];
        assert!(
            apply_one(
                &link_req(&missing_source, &target, FileMode::Copy),
                None,
                &mut written
            )
            .is_err()
        );
        assert!(written.is_empty());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn directory_copy_leaves_an_existing_file_alone_when_the_source_is_not_a_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("source");
        file::create_dir_all(&source)?;
        // a socket walks as a file-like entry but cannot be opened as one
        let _socket = std::os::unix::net::UnixListener::bind(source.join("entry"))?;
        let target = dir.path().join("target");
        file::create_dir_all(&target)?;
        file::write(target.join("entry"), "keep me")?;

        let mut written = vec![];
        assert!(
            apply_one(
                &link_req(&source, &target, FileMode::Copy),
                None,
                &mut written
            )
            .is_err()
        );
        assert_eq!(file::read_to_string(target.join("entry"))?, "keep me");
        assert!(written.is_empty());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn directory_copy_leaves_an_existing_link_alone_when_the_source_is_not_a_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("source");
        file::create_dir_all(&source)?;
        let _socket = std::os::unix::net::UnixListener::bind(source.join("entry"))?;
        let elsewhere = dir.path().join("elsewhere");
        file::write(&elsewhere, "keep me")?;
        let target = dir.path().join("target");
        file::create_dir_all(&target)?;
        std::os::unix::fs::symlink(&elsewhere, target.join("entry"))?;

        // the source cannot be copied, so the link it would replace stays
        let mut written = vec![];
        assert!(
            apply_one(
                &link_req(&source, &target, FileMode::Copy),
                None,
                &mut written
            )
            .is_err()
        );
        assert_eq!(std::fs::read_link(target.join("entry"))?, elsewhere);
        assert!(written.is_empty());
        Ok(())
    }

    #[test]
    fn directory_copy_does_not_record_an_existing_directory_the_copy_left_alone() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("source");
        file::create_dir_all(&source)?;
        file::write(source.join("entry"), "file")?;
        // a directory where the copy wants a file: the copy fails without
        // touching it, so nothing changed and nothing is recorded
        let target = dir.path().join("target");
        file::create_dir_all(target.join("entry"))?;
        let mut written = vec![];
        assert!(
            apply_one(
                &link_req(&source, &target, FileMode::Copy),
                None,
                &mut written
            )
            .is_err()
        );
        assert!(target.join("entry").is_dir());
        assert!(written.is_empty());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn remove_empty_dirs_upward_leaves_a_directory_link() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let empty = dir.path().join("empty");
        std::fs::create_dir(&empty)?;
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&empty, &link)?;
        let removed = remove_empty_dirs_upward([link.as_path()], |_| true)?;
        assert!(removed.is_empty());
        assert!(link.is_symlink());
        assert!(empty.is_dir());
        Ok(())
    }

    #[test]
    fn create_recorded_lists_a_target_the_failed_write_created() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let target = dir.path().join("created");
        // the write created the file before failing: its state changed
        let mut written = vec![];
        let result = create_recorded(&target, &mut written, || {
            file::write(&target, "partial")?;
            bail!("disk full")
        });
        assert!(result.is_err());
        assert_eq!(written, vec![target.clone()]);
        // the write failed before creating anything: nothing to reload
        let target = dir.path().join("never");
        let mut written = vec![];
        let result = create_recorded(&target, &mut written, || bail!("permission denied"));
        assert!(result.is_err());
        assert!(written.is_empty());
        // and a successful write is recorded as before
        let mut written = vec![];
        create_recorded(&target, &mut written, || file::write(&target, "ok"))?;
        assert_eq!(written, vec![target]);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn directory_copy_records_an_existing_file_only_once_it_is_opened_for_writing() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("source");
        file::create_dir_all(&source)?;
        file::write(source.join("a.toml"), "new")?;
        let target = dir.path().join("target");
        file::create_dir_all(&target)?;
        file::write(target.join("a.toml"), "old")?;

        // an existing writable file is overwritten in place and recorded
        let mut written = vec![];
        apply_one(
            &link_req(&source, &target, FileMode::Copy),
            None,
            &mut written,
        )?;
        assert_eq!(written, vec![target.join("a.toml")]);
        assert_eq!(file::read_to_string(target.join("a.toml"))?, "new");

        // a read-only existing file cannot be opened for truncation: nothing
        // changes and nothing is recorded (root can open it regardless, so
        // the case is skipped there)
        file::write(target.join("a.toml"), "old")?;
        std::fs::set_permissions(
            target.join("a.toml"),
            std::fs::Permissions::from_mode(0o444),
        )?;
        if std::fs::OpenOptions::new()
            .write(true)
            .open(target.join("a.toml"))
            .is_ok()
        {
            return Ok(());
        }
        let mut written = vec![];
        assert!(
            apply_one(
                &link_req(&source, &target, FileMode::Copy),
                None,
                &mut written
            )
            .is_err()
        );
        assert!(written.is_empty());
        assert_eq!(file::read_to_string(target.join("a.toml"))?, "old");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn directory_symlink_listing_is_best_effort() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("source");
        file::create_dir_all(source.join("sub"))?;
        file::write(source.join("sub/hidden.toml"), "x")?;
        // an unreadable subdirectory makes the walk fail (unless running as
        // root, where the walk simply succeeds); the link still lands and is
        // recorded either way
        std::fs::set_permissions(source.join("sub"), std::fs::Permissions::from_mode(0o000))?;
        let target = dir.path().join("target");
        let mut written = vec![];
        let result = apply_one(&symlink_req(&source, &target), None, &mut written);
        std::fs::set_permissions(source.join("sub"), std::fs::Permissions::from_mode(0o755))?;
        result?;
        assert!(target.is_symlink());
        assert_eq!(written.first(), Some(&target));
        Ok(())
    }

    #[test]
    fn composed_symlink_each_allows_disjoint_leaves() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source_a = dir.path().join("a");
        let source_b = dir.path().join("b");
        let target = dir.path().join("target");
        file::create_dir_all(source_a.join("conf.d"))?;
        file::create_dir_all(source_b.join("conf.d"))?;
        file::write(source_a.join("conf.d/a.toml"), "a")?;
        file::write(source_b.join("conf.d/b.toml"), "b")?;

        validate_composed_file_footprints(&[
            link_req(&source_a, &target, FileMode::SymlinkEach),
            link_req(&source_b, &target, FileMode::SymlinkEach),
        ])?;
        Ok(())
    }

    #[test]
    fn reconciliation_preserves_every_active_contributor_for_selected_target() {
        let target = PathBuf::from("/home/example");
        let state = |source: &str, leaf: &str| SymlinkEachState {
            version: SYMLINK_EACH_STATE_VERSION,
            source: PathBuf::from(source),
            target: target.clone(),
            links: vec![ManagedLink {
                source: PathBuf::from(source).join(leaf),
                target: target.join(leaf),
            }],
            group: None,
            replacing: vec![],
        };
        let home = state("/repo/home", ".zshrc");
        let work = state("/repo/work", ".gitconfig");
        let selected_targets = [target].into_iter().collect();

        let reconciliation =
            reconcile_symlink_each_states(&[home, work.clone()], &selected_targets, &[work]);

        assert!(reconciliation.stale_links.is_empty());
        assert!(reconciliation.targets.is_empty());
    }

    #[test]
    fn reconciliation_preserves_ownership_for_missing_active_source() {
        let target = PathBuf::from("/home/example");
        let stored = SymlinkEachState {
            version: SYMLINK_EACH_STATE_VERSION,
            source: PathBuf::from("/repo/home"),
            target: target.clone(),
            links: vec![ManagedLink {
                source: PathBuf::from("/repo/home/.zshrc"),
                target: target.join(".zshrc"),
            }],
            group: None,
            replacing: vec![],
        };
        let active = SymlinkEachState {
            links: vec![],
            ..stored.clone()
        };
        let selected_targets = [target].into_iter().collect();

        let reconciliation = reconcile_symlink_each_states(&[active], &selected_targets, &[stored]);

        assert!(reconciliation.stale_links.is_empty());
        assert!(reconciliation.targets.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn reconciliation_leaves_links_beneath_a_users_directory_link() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source_dir = dir.path().join("src");
        let outside = dir.path().join("outside");
        let target = dir.path().join("home");
        file::create_dir_all(&source_dir)?;
        file::create_dir_all(&outside)?;
        file::create_dir_all(&target)?;
        file::write(source_dir.join("a"), "managed")?;
        std::os::unix::fs::symlink(source_dir.join("a"), outside.join("a"))?;
        std::os::unix::fs::symlink(&outside, target.join("sub"))?;
        let stored = SymlinkEachState {
            version: SYMLINK_EACH_STATE_VERSION,
            source: source_dir.clone(),
            target: target.clone(),
            links: vec![ManagedLink {
                source: source_dir.join("a"),
                target: target.join("sub/a"),
            }],
            group: None,
            replacing: vec![],
        };
        let active = SymlinkEachState {
            source: dir.path().join("other-src"),
            links: vec![],
            ..stored.clone()
        };
        let selected_targets = [target].into_iter().collect();

        let reconciliation = reconcile_symlink_each_states(&[active], &selected_targets, &[stored]);

        assert!(reconciliation.stale_links.is_empty());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn normalized_source_matches_dangling_managed_link() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source_dir = dir.path().join("profile");
        let source = source_dir.join("../profile/.zshrc");
        let target = dir.path().join("target");
        file::create_dir_all(&source_dir)?;
        file::write(&source, "managed")?;
        std::os::unix::fs::symlink(&source, &target)?;
        file::remove_file(&source)?;

        assert!(link_points_to(&lexical_normalize(&source), &target));
        Ok(())
    }

    #[test]
    fn legacy_symlink_each_state_paths_are_normalized() {
        let state = SymlinkEachState {
            version: SYMLINK_EACH_STATE_VERSION,
            source: PathBuf::from("/repo/./home"),
            target: PathBuf::from("/home/example/../example"),
            links: vec![ManagedLink {
                source: PathBuf::from("/repo/home/config/../.zshrc"),
                target: PathBuf::from("/home/example/./.zshrc"),
            }],
            group: None,
            replacing: vec![],
        };

        assert_eq!(
            normalize_symlink_each_state(state),
            SymlinkEachState {
                version: SYMLINK_EACH_STATE_VERSION,
                source: PathBuf::from("/repo/home"),
                target: PathBuf::from("/home/example"),
                links: vec![ManagedLink {
                    source: PathBuf::from("/repo/home/.zshrc"),
                    target: PathBuf::from("/home/example/.zshrc"),
                }],
                group: None,
                replacing: vec![],
            }
        );
    }

    #[test]
    fn composed_symlink_each_rejects_duplicate_state_identity() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("source");
        let target = dir.path().join("target");
        file::create_dir_all(&source)?;
        let ordinary = link_req(&source, &target, FileMode::SymlinkEach);
        let mut git_manifest = ordinary.clone();
        git_manifest.manifest = Some(FileManifest::Git);

        let err = validate_composed_file_footprints(&[ordinary, git_manifest]).unwrap_err();
        assert!(err.to_string().contains("conflicting symlink-each"));
        Ok(())
    }

    #[test]
    fn composed_symlink_each_rejects_duplicate_leaves() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source_a = dir.path().join("a");
        let source_b = dir.path().join("b");
        let target = dir.path().join("target");
        file::create_dir_all(&source_a)?;
        file::create_dir_all(&source_b)?;
        file::write(source_a.join("shared"), "a")?;
        file::write(source_b.join("shared"), "b")?;

        let err = validate_composed_file_footprints(&[
            link_req(&source_a, &target, FileMode::SymlinkEach),
            link_req(&source_b, &target, FileMode::SymlinkEach),
        ])
        .unwrap_err();
        assert!(
            err.to_string()
                .contains(&target.join("shared").to_string_lossy().to_string())
        );
        Ok(())
    }

    #[test]
    fn composed_symlink_each_rejects_file_directory_collisions() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source_a = dir.path().join("a");
        let source_b = dir.path().join("b");
        let target = dir.path().join("target");
        file::create_dir_all(&source_a)?;
        file::create_dir_all(source_b.join("shared"))?;
        file::write(source_a.join("shared"), "a")?;
        file::write(source_b.join("shared/nested"), "b")?;

        let err = validate_composed_file_footprints(&[
            link_req(&source_a, &target, FileMode::SymlinkEach),
            link_req(&source_b, &target, FileMode::SymlinkEach),
        ])
        .unwrap_err();
        assert!(
            err.to_string()
                .contains(&target.join("shared").to_string_lossy().to_string())
        );
        Ok(())
    }

    /// Nested declarations may share directories when their concrete leaves
    /// remain disjoint.
    #[test]
    fn tracking_does_not_claim_an_apply_footprint() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("source");
        let target = dir.path().join("target");
        file::write(&source, "managed")?;
        for requests in [
            vec![
                link_req(&source, &target, FileMode::Track),
                link_req(&source, &target.join("nested"), FileMode::Copy),
            ],
            vec![
                link_req(&source, &target.join("nested"), FileMode::Copy),
                link_req(&source, &target, FileMode::Track),
            ],
        ] {
            validate_composed_file_footprints(&requests)?;
        }
        Ok(())
    }

    #[test]
    fn managed_directory_can_contain_explicitly_tracked_children() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("source");
        let target = dir.path().join("target");
        file::create_dir_all(&source)?;
        file::write(source.join("native"), "managed")?;
        for mode in [FileMode::Copy, FileMode::SymlinkEach] {
            let requests = vec![
                link_req(&source, &target, mode),
                link_req(&source, &target.join("native"), FileMode::Track),
            ];
            validate_composed_file_footprints(&requests)?;
            let reversed = requests.into_iter().rev().collect::<Vec<_>>();
            validate_composed_file_footprints(&reversed)?;
        }
        Ok(())
    }

    #[test]
    fn composed_file_footprints_allow_disjoint_nested_leaves() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source_tree = dir.path().join("tree");
        let source_file = dir.path().join("nested");
        let target = dir.path().join("target");
        file::create_dir_all(&source_tree)?;
        file::write(source_tree.join("owned-by-tree"), "tree")?;
        file::write(&source_file, "nested")?;

        validate_composed_file_footprints(&[
            link_req(&source_tree, &target, FileMode::Copy),
            link_req(
                &source_file,
                &target.join("owned-separately"),
                FileMode::Copy,
            ),
        ])?;
        Ok(())
    }

    /// A nested whole-file declaration cannot also be owned by a directory
    /// copy, regardless of declaration order.
    #[test]
    fn composed_file_footprints_reject_directory_copy_nested_leaf() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source_tree = dir.path().join("tree");
        let source_file = dir.path().join("nested");
        let target = dir.path().join("target");
        file::create_dir_all(&source_tree)?;
        file::write(source_tree.join("shared"), "tree")?;
        file::write(&source_file, "nested")?;
        let tree = link_req(&source_tree, &target, FileMode::Copy);
        let nested = link_req(&source_file, &target.join("shared"), FileMode::Copy);

        for requests in [
            [tree.clone(), nested.clone()],
            [nested.clone(), tree.clone()],
        ] {
            let err = validate_composed_file_footprints(&requests).unwrap_err();
            assert!(err.to_string().contains("conflicting dotfile declarations"));
            assert!(
                err.to_string()
                    .contains(&target.join("shared").to_string_lossy().to_string())
            );
            assert!(!err.to_string().contains("note:"));
        }
        Ok(())
    }

    /// A whole-resource leaf cannot occupy a path another declaration needs
    /// as a directory.
    #[test]
    fn composed_file_footprints_reject_leaf_required_as_directory() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source_tree = dir.path().join("tree");
        let source_file = dir.path().join("nested");
        let target = dir.path().join("target");
        file::create_dir_all(&source_tree)?;
        file::write(&source_file, "nested")?;

        let err = validate_composed_file_footprints(&[
            link_req(&source_tree, &target, FileMode::Symlink),
            link_req(&source_file, &target.join("nested"), FileMode::Copy),
        ])
        .unwrap_err();
        assert!(err.to_string().contains("conflicting dotfile declarations"));
        assert!(
            err.to_string()
                .contains(&target.to_string_lossy().to_string())
        );
        Ok(())
    }

    /// A declaration whose source is unavailable still reserves its target,
    /// preventing a filtered apply from writing a nested declaration there.
    #[test]
    fn composed_file_footprints_reserve_missing_source_target() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let missing = dir.path().join("missing");
        let source_file = dir.path().join("nested");
        let target = dir.path().join("target");
        file::write(&source_file, "nested")?;

        let err = validate_composed_file_footprints(&[
            link_req(&missing, &target, FileMode::Copy),
            link_req(&source_file, &target.join("nested"), FileMode::Copy),
        ])
        .unwrap_err();
        assert!(err.to_string().contains("conflicting dotfile declarations"));
        assert!(
            err.to_string()
                .contains(&target.to_string_lossy().to_string())
        );
        assert!(err.to_string().contains("note: the source does not exist"));
        Ok(())
    }

    /// An unavailable symlink-each contributor reserves the shared target as
    /// a directory, allowing a sibling's known leaves to remain composable.
    #[test]
    fn composed_file_footprints_keep_missing_symlink_each_directory_shaped() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let missing = dir.path().join("missing");
        let source_tree = dir.path().join("tree");
        let target = dir.path().join("target");
        file::create_dir_all(&source_tree)?;
        file::write(source_tree.join("known"), "known")?;

        validate_composed_file_footprints(&[
            link_req(&missing, &target, FileMode::SymlinkEach),
            link_req(&source_tree, &target, FileMode::SymlinkEach),
        ])?;
        Ok(())
    }

    /// The fix: a file the user wrote is not mise's to replace. This used to pass on Windows,
    /// where the entry applied and overwrote it with no `--force` and no message.
    #[test]
    fn an_unmanaged_file_at_the_target_is_a_conflict() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("source");
        let target = dir.path().join("target");
        file::write(&source, "managed")?;
        file::write(&target, "the user's own file")?;

        assert_eq!(
            find_conflicts(&symlink_req(&source, &target))?,
            vec![target]
        );
        Ok(())
    }

    /// The control for the test above: the two cases that must *not* start blocking. A symlink
    /// is one mise made, so re-pointing it is the normal path and would be a regression to
    /// refuse; a missing target has nothing to protect.
    #[test]
    fn a_managed_symlink_and_a_missing_target_are_not_conflicts() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("source");
        file::write(&source, "managed")?;

        let absent = dir.path().join("absent");
        assert!(find_conflicts(&symlink_req(&source, &absent))?.is_empty());

        // Created directly rather than through `link_path`, which copies on Windows: the point
        // here is what `find_conflicts` does when a symlink *is* present.
        let link = dir.path().join("link");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&source, &link)?;
        #[cfg(windows)]
        let created = std::os::windows::fs::symlink_file(&source, &link).is_ok();
        #[cfg(unix)]
        let created = true;
        if created {
            assert!(link.is_symlink(), "precondition: target must be a symlink");
            assert!(find_conflicts(&symlink_req(&source, &link))?.is_empty());
        }
        Ok(())
    }

    /// `symlink-each` shares the predicate, so it gains the same protection: a file the user
    /// wrote inside the target directory is not mise's to replace either. Asserted separately
    /// because it reaches `file_link_conflicts` through `walk_source_files` rather than
    /// directly, and the mode is the half of this change most likely to be overlooked.
    #[test]
    fn symlink_each_also_treats_an_unmanaged_file_as_a_conflict() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("source");
        let target = dir.path().join("target");
        // `file::write` does not create parents, and the target directory must already exist or
        // `needed_dirs` would report it as its own conflict and drown the assertion.
        file::create_dir_all(&source)?;
        file::create_dir_all(&target)?;
        file::write(source.join("one"), "managed")?;
        file::write(source.join("two"), "managed")?;
        // Only `one` is squatted on; `two` has nothing in its way.
        file::write(target.join("one"), "the user's own file")?;

        assert_eq!(
            find_conflicts(&link_req(&source, &target, FileMode::SymlinkEach))?,
            vec![target.join("one")]
        );
        Ok(())
    }

    /// A directory where a file belongs blocked before this change and still does — the
    /// type-mismatch case is untouched.
    #[test]
    fn a_directory_at_the_target_is_still_a_conflict() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("source");
        let target = dir.path().join("target");
        file::write(&source, "managed")?;
        file::create_dir_all(&target)?;

        assert_eq!(
            find_conflicts(&symlink_req(&source, &target))?,
            vec![target]
        );
        Ok(())
    }

    /// `link_path` produces either a symlink or a copy on Windows depending on a privilege the
    /// test runner may or may not have, so these assert the property that has to hold for both:
    /// whichever form lands, `check_symlink` reads it as Applied. Branching on what actually
    /// happened rather than on an assumed privilege keeps this meaningful on a runner without
    /// Developer Mode, where only the copy path is exercised.
    #[test]
    fn link_path_result_is_recognised_whichever_form_it_takes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("dotfile");
        let target = dir.path().join("linked");
        file::write(&source, "contents")?;

        link_path(&source, &target, false, WindowsLink::TryLink)?;

        assert!(
            target.exists() || target.is_symlink(),
            "link_path produced nothing"
        );
        assert_eq!(check_symlink(&source, &target, false)?, FileState::Applied);
        Ok(())
    }

    /// `dotfiles.windows_symlinks` makes `link_path` link or fail, never fall back to a copy.
    /// Which of the two happens depends on the runner's privilege, so assert the property that
    /// holds for both: a symlink on success, and nothing at all on failure.
    #[cfg(windows)]
    #[test]
    fn link_path_link_never_leaves_a_copy() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("dotfile");
        let target = dir.path().join("linked");
        file::write(&source, "contents")?;

        match link_path(&source, &target, false, WindowsLink::Link) {
            Ok(()) => assert!(target.is_symlink(), "Link must produce a symlink"),
            Err(err) => {
                assert!(!target.exists(), "a failed Link must not leave a copy");
                assert!(format!("{err:#}").contains("windows_symlinks"), "{err:#}");
            }
        }
        Ok(())
    }

    /// `symlink-each` stays on the Windows copy path unless `dotfiles.windows_symlinks` is on.
    /// Pinned because the two modes share `link_path`: making it symlink for everyone would
    /// route `symlink-each` unapply through a planner that rejects symlinks.
    #[cfg(windows)]
    #[test]
    fn symlink_each_still_copies_on_windows() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("dotfile");
        let target = dir.path().join("copied");
        file::write(&source, "contents")?;

        link_path(&source, &target, false, WindowsLink::Copy)?;

        assert!(
            !target.is_symlink(),
            "symlink-each must not create a symlink"
        );
        assert_eq!(file::read_to_string(&target)?, "contents");
        Ok(())
    }

    /// A directory link (a junction on Windows) is removed as a link: `remove_file` is refused
    /// for one there, and the directory it points to must survive.
    #[test]
    fn remove_existing_removes_a_directory_link_not_its_target() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("a");
        let target = dir.path().join("link");
        file::create_dir_all(&source)?;
        file::write(source.join("keep"), "x")?;
        link_path(&source, &target, false, WindowsLink::TryLink)?;

        assert!(remove_existing(&target)?);

        assert!(!file::entry_exists(&target));
        assert!(source.join("keep").exists());
        Ok(())
    }

    /// The control for the test above: a target that is neither a copy of the source nor a link
    /// to it must not read as Applied, or the assertion there would hold for the wrong reason.
    #[test]
    fn check_symlink_rejects_an_unrelated_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("dotfile");
        let target = dir.path().join("unrelated");
        file::write(&source, "contents")?;
        file::write(&target, "something else")?;

        assert!(!matches!(
            check_symlink(&source, &target, false)?,
            FileState::Applied
        ));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn relative_link_reaches_the_source_and_survives_a_move() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let home = dir.path().join("home");
        let source = home.join("dotfiles/foo");
        let target = home.join(".config/foo");
        file::create_dir_all(source.parent().unwrap())?;
        file::write(&source, "contents")?;
        file::create_dir_all(target.parent().unwrap())?;

        link_path(&source, &target, true, WindowsLink::TryLink)?;

        assert_eq!(
            std::fs::read_link(&target)?,
            PathBuf::from("../dotfiles/foo")
        );
        assert_eq!(check_symlink(&source, &target, true)?, FileState::Applied);
        // either setting accepts a relative link that reaches the source
        assert_eq!(check_symlink(&source, &target, false)?, FileState::Applied);

        let moved = dir.path().join("moved");
        std::fs::rename(&home, &moved)?;
        assert_eq!(file::read_to_string(moved.join(".config/foo"))?, "contents");
        Ok(())
    }

    /// Turning `relative` on must convert a link an earlier apply made.
    #[cfg(unix)]
    #[test]
    fn relative_rejects_an_absolute_link_to_the_source() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("dotfile");
        let target = dir.path().join("linked");
        file::write(&source, "contents")?;
        link_path(&source, &target, false, WindowsLink::TryLink)?;

        assert!(matches!(
            check_symlink(&source, &target, true)?,
            FileState::Differs(_)
        ));
        Ok(())
    }

    /// `..` in a link resolves against the directory the link physically
    /// sits in, so a link directory reached through a symlink must not get
    /// a path computed from its configured spelling.
    #[cfg(unix)]
    #[test]
    fn relative_link_resolves_from_a_symlinked_link_directory() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("home/dotfiles/foo");
        let real_config = dir.path().join("elsewhere/config");
        let config = dir.path().join("home/.config");
        file::create_dir_all(source.parent().unwrap())?;
        file::write(&source, "contents")?;
        file::create_dir_all(&real_config)?;
        file::make_symlink(&real_config, &config)?;
        let target = config.join("foo");

        link_path(&source, &target, true, WindowsLink::TryLink)?;

        assert!(std::fs::read_link(&target)?.is_relative());
        assert_eq!(file::read_to_string(&target)?, "contents");
        assert_eq!(check_symlink(&source, &target, true)?, FileState::Applied);
        Ok(())
    }

    /// Builds `home/dotfiles/foo` and a `home/.config` that is a symlink to
    /// `elsewhere/config`, returning (source, link directory, root).
    #[cfg(unix)]
    fn symlinked_link_dir() -> Result<(tempfile::TempDir, PathBuf, PathBuf)> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("home/dotfiles/foo");
        let real_config = dir.path().join("elsewhere/config");
        let config = dir.path().join("home/.config");
        file::create_dir_all(source.parent().unwrap())?;
        file::write(&source, "contents")?;
        file::create_dir_all(&real_config)?;
        file::make_symlink(&real_config, &config)?;
        Ok((dir, source, config))
    }

    /// Unapply and `symlink-each` pruning must still own a link written from
    /// the canonical link directory once its source file is deleted.
    #[cfg(unix)]
    #[test]
    fn relative_link_in_a_symlinked_directory_is_owned_after_its_source_goes() -> Result<()> {
        let (_dir, source, config) = symlinked_link_dir()?;
        let target = config.join("foo");
        link_path(&source, &target, true, WindowsLink::TryLink)?;
        std::fs::remove_file(&source)?;

        assert!(link_points_to(&source, &target));
        Ok(())
    }

    /// Read from the configured spelling, `../dotfiles/foo` in `~/.config`
    /// names `~/dotfiles/foo`, but physically it leads somewhere else. That
    /// link is not mise's to remove.
    #[cfg(unix)]
    #[test]
    fn relative_link_matching_only_as_text_is_not_owned() -> Result<()> {
        let (dir, source, config) = symlinked_link_dir()?;
        let other = dir.path().join("elsewhere/dotfiles/foo");
        file::create_dir_all(other.parent().unwrap())?;
        file::write(&other, "someone else's")?;
        let target = config.join("foo");
        file::make_symlink(Path::new("../dotfiles/foo"), &target)?;

        assert!(!link_points_to(&source, &target));
        assert!(!matches!(
            check_symlink(&source, &target, true)?,
            FileState::Applied
        ));
        Ok(())
    }

    /// A dangling symlink in a `symlink-each` source still gets a relative
    /// link, or the entry would be rewritten on every apply.
    #[cfg(unix)]
    #[test]
    fn relative_link_to_a_dangling_source_converges() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("dotfiles/dangling");
        let target = dir.path().join("home/dangling");
        file::create_dir_all(source.parent().unwrap())?;
        file::create_dir_all(target.parent().unwrap())?;
        file::make_symlink(&dir.path().join("nowhere"), &source)?;

        link_path(&source, &target, true, WindowsLink::Copy)?;

        assert_eq!(
            std::fs::read_link(&target)?,
            PathBuf::from("../dotfiles/dangling")
        );
        assert_eq!(check_symlink(&source, &target, true)?, FileState::Applied);
        Ok(())
    }

    /// `alias/../dotfile` leaves wherever `alias` really leads, not the
    /// directory the link sits in, so it names a different file here.
    #[cfg(unix)]
    #[test]
    fn relative_link_through_a_symlink_then_parent_is_not_owned() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("dotfile");
        let other = dir.path().join("real/dotfile");
        file::write(&source, "mine")?;
        file::create_dir_all(dir.path().join("real/sub"))?;
        file::write(&other, "someone else's")?;
        file::make_symlink(&dir.path().join("real/sub"), &dir.path().join("alias"))?;
        let target = dir.path().join("link");
        file::make_symlink(Path::new("alias/../dotfile"), &target)?;
        assert_eq!(file::read_to_string(&target)?, "someone else's");

        assert!(!link_points_to(&source, &target));
        std::fs::remove_file(&other)?;
        assert!(!link_points_to(&source, &target));
        Ok(())
    }

    fn permissions_req(target: &Path, permissions: u32) -> FileRequest {
        FileRequest {
            source: PathBuf::new(),
            mode: FileMode::Permissions,
            permissions: Some(permissions),
            policy: FilePolicy::for_mode(FileMode::Permissions),
            ..link_req(Path::new("/unused"), target, FileMode::Copy)
        }
    }

    fn incoming(body: &str) -> Result<()> {
        let path = dirs::HOME.join(".config/mise/config.toml");
        let mut configs = ConfigMap::new();
        configs.insert(path.clone(), crate::host::parse_config_body(body, &path)?);
        validate_incoming_files(&configs)
    }

    #[test]
    fn incoming_merge_entries_are_validated_as_edits() -> Result<()> {
        incoming(
            "[dotfiles]\n\"~/a/settings.json/shared\" = { source = \"s.json\", merge = true }\n",
        )?;
        for entry in [
            r#"{ source = "s.json", merge = true, exclude = [] }"#,
            r#"{ source = "s.json", merge = true, mode = "copy" }"#,
        ] {
            let body = format!("[dotfiles]\n\"~/a/settings.json/shared\" = {entry}\n");
            assert!(incoming(&body).is_err(), "{entry}");
        }
        // an omitted source is inferred, which only works under $HOME
        assert!(
            incoming(&format!(
                "[dotfiles]\n\"{}/settings.json/shared\" = {{ merge = true }}\n",
                if cfg!(windows) {
                    "C:/outside"
                } else {
                    "/outside"
                }
            ))
            .is_err()
        );
        assert!(
            incoming("[dotfiles]\n\"~/a/notes.txt/shared\" = { source = \"s\", merge = true }\n")
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn permissions_parse_as_octal_strings() {
        assert_eq!(parse_permissions("0600").unwrap(), 0o600);
        assert_eq!(parse_permissions("0o750").unwrap(), 0o750);
        assert_eq!(parse_permissions("600").unwrap(), 0o600);
        for invalid in ["", "0800", "rw-------", "17777"] {
            assert!(parse_permissions(invalid).is_err(), "{invalid:?}");
        }
    }

    /// A table holding only `permissions` is a whole-file entry, not an
    /// edit, and it infers no source.
    #[test]
    fn a_permissions_only_table_is_a_whole_file_entry() {
        let value: toml::Value = toml::from_str(r#"permissions = "0600""#).unwrap();
        let Some(FileTomlEntry::Table(table)) = file_entry_from_toml("~/.ssh/config", value) else {
            panic!("expected a whole-file table entry");
        };
        let FileTomlTable {
            source,
            permissions,
            ..
        } = *table;
        assert_eq!(source, None);
        assert_eq!(permissions.as_deref(), Some("0600"));

        // an edit key keeps the table an edit entry
        let value: toml::Value = toml::from_str("block = \"x\"\npermissions = \"0600\"").unwrap();
        assert!(file_entry_from_toml("~/.bashrc/id", value).is_none());
    }

    #[test]
    fn incoming_permissions_accept_file_writing_entries() -> Result<()> {
        incoming(
            r#"
[dotfiles]
"~/.ssh/config" = { permissions = "0600" }
"~/.netrc" = { source = "netrc.tera", mode = "template", permissions = "0600" }
"~/.config/app.toml" = { source = "app.toml", mode = "copy", permissions = "0640" }
"~/.config/token" = { content = "secret\n", permissions = "0400" }
"#,
        )
    }

    #[test]
    fn incoming_permissions_reject_unsupported_combinations() {
        for (entry, expected) in [
            (r#"{ permissions = "0600", mode = "track" }"#, "track"),
            (
                r#"{ source = "x", mode = "symlink", permissions = "0600" }"#,
                "mode copy or template",
            ),
            (
                r#"{ source = "x", mode = "symlink-each", permissions = "0600" }"#,
                "mode copy or template",
            ),
            (r#"{ permissions = "0999" }"#, "octal"),
            (
                r#"{ permissions = "0600", exclude = ["*.bak"] }"#,
                "permissions-only",
            ),
            (
                r#"{ permissions = "0600", encrypt = false }"#,
                "permissions-only",
            ),
            (
                r#"{ source = "x", mode = "copy", manifest = "git", permissions = "0600" }"#,
                "manifest",
            ),
            (r#"{ permissions = "0600" }"#, "wildcards"),
        ] {
            let key = if expected == "wildcards" {
                "~/.ssh/id_*"
            } else {
                "~/.ssh/config"
            };
            let err = incoming(&format!("[dotfiles]\n\"{key}\" = {entry}\n"))
                .expect_err(entry)
                .to_string();
            assert!(err.contains(expected), "{entry}: {err}");
        }
    }

    /// A copy takes its source's mode, so a source whose mode alone changed is
    /// drift. In a directory copy only the mode is set: the target is not
    /// rewritten, which a read-only one would refuse.
    #[cfg(unix)]
    #[test]
    fn a_mode_only_change_of_a_copy_source_is_applied() -> Result<()> {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let mode = |path: &Path, mode| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        };
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("source");
        file::create_dir_all(source.join("bin"))?;
        file::write(source.join("bin/hello"), "hi")?;
        file::write(source.join("bin/other"), "other")?;
        mode(&source.join("bin/hello"), 0o444)?;

        let tree = link_req(&source, &dir.path().join("tree"), FileMode::Copy);
        let single = link_req(
            &source.join("bin/hello"),
            &dir.path().join("single"),
            FileMode::Copy,
        );
        for req in [&tree, &single] {
            apply_one(req, None, &mut vec![])?;
            assert_eq!(check_rendered(req, None)?, FileState::Applied);
        }

        mode(&source.join("bin/hello"), 0o755)?;
        assert_eq!(
            check_rendered(&tree, None)?,
            FileState::Differs("permissions of bin/hello differ".into())
        );
        assert_eq!(
            check_rendered(&single, None)?,
            FileState::Differs("permissions differ".into())
        );
        let hello = tree.target.join("bin/hello");
        let inode = std::fs::metadata(&hello)?.ino();
        for (req, target) in [(&tree, &hello), (&single, &single.target)] {
            let mut written = vec![];
            apply_one(req, None, &mut written)?;
            assert_eq!(&written, std::slice::from_ref(target));
            assert_eq!(permission_bits(&std::fs::metadata(target)?), 0o755);
            assert_eq!(file::read_to_string(target)?, "hi");
            assert_eq!(check_rendered(req, None)?, FileState::Applied);
        }
        assert_eq!(std::fs::metadata(&hello)?.ino(), inode);
        Ok(())
    }

    /// One apply leaves a copy with every bit of its source's mode, also the
    /// ones `fs::copy` can lose.
    #[cfg(unix)]
    #[test]
    fn a_new_copy_keeps_the_setuid_bit_of_its_source() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("source");
        file::create_dir_all(&source)?;
        file::write(source.join("tool"), "tool")?;
        set_mode(&source.join("tool"), 0o4755)?;

        let tree = link_req(&source, &dir.path().join("tree"), FileMode::Copy);
        let single = link_req(
            &source.join("tool"),
            &dir.path().join("single"),
            FileMode::Copy,
        );
        for (req, target) in [
            (&tree, tree.target.join("tool")),
            (&single, single.target.clone()),
        ] {
            apply_one(req, None, &mut vec![])?;
            assert_eq!(permission_bits(&std::fs::metadata(target)?), 0o4755);
            assert_eq!(check_rendered(req, None)?, FileState::Applied);
        }
        Ok(())
    }

    /// A FIFO where a directory copy puts a file is written through, not
    /// replaced, so it keeps its own mode.
    #[cfg(unix)]
    #[test]
    fn a_copy_leaves_the_mode_of_a_fifo_in_its_place() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("source");
        file::create_dir_all(&source)?;
        file::write(source.join("pipe"), "content")?;
        set_mode(&source.join("pipe"), 0o755)?;
        let tree = link_req(&source, &dir.path().join("tree"), FileMode::Copy);
        let fifo = tree.target.join("pipe");
        file::create_dir_all(&tree.target)?;
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRUSR)?;
        set_mode(&fifo, 0o600)?;

        let reader = std::thread::spawn({
            let fifo = fifo.clone();
            move || std::fs::read(fifo)
        });
        apply_one(&tree, None, &mut vec![])?;
        assert_eq!(reader.join().unwrap()?, b"content");
        restore_copied_mode(&source.join("pipe"), &fifo)?;
        assert_eq!(permission_bits(&std::fs::symlink_metadata(&fifo)?), 0o600);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_permissions_only_entry_changes_only_the_mode() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let target = dir.path().join("config");
        file::write(&target, "user content")?;
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644))?;
        let req = permissions_req(&target, 0o600);

        assert_eq!(
            check_rendered(&req, None)?,
            FileState::Differs("permissions differ".into())
        );
        assert!(find_conflicts(&req)?.is_empty());
        let mut written = vec![];
        apply_one(&req, None, &mut written)?;
        assert_eq!(written, vec![target.clone()]);
        assert_eq!(
            std::fs::metadata(&target)?.permissions().mode() & 0o7777,
            0o600
        );
        assert_eq!(file::read_to_string(&target)?, "user content");
        assert_eq!(check_rendered(&req, None)?, FileState::Applied);

        // unapply never removes a file mise only chmods, even with --force
        let opts = UnapplyOpts {
            dry_run: false,
            verbose: false,
            force: true,
            yes: true,
        };
        assert!(plan_unapply_one(&req, &opts)?.is_none());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_permissions_only_entry_skips_missing_targets_and_links() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;

        let missing = dir.path().join("missing/config");
        let req = permissions_req(&missing, 0o600);
        // nothing to adjust counts as satisfied; status names the reason
        assert_eq!(check_rendered(&req, None)?, FileState::Applied);
        assert!(permissions_target_absent(&req).is_some());
        assert!(permissions_target_unavailable(&req)?.is_some());
        // applying is refused rather than creating the file or its parent
        assert!(apply_one(&req, None, &mut vec![]).is_err());
        assert!(!missing.parent().unwrap().exists());

        let real = dir.path().join("real");
        file::write(&real, "linked")?;
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o644))?;
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link)?;
        let req = permissions_req(&link, 0o600);
        assert!(matches!(
            check_rendered(&req, None)?,
            FileState::Differs(reason) if reason.contains("symlink")
        ));
        assert!(apply_one(&req, None, &mut vec![]).is_err());
        assert_eq!(
            std::fs::metadata(&real)?.permissions().mode() & 0o7777,
            0o644,
            "the link must not be followed"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn permissions_override_what_copies_and_templates_would_set() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("source");
        file::write(&source, "managed")?;
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o644))?;
        let mode_of = |path: &Path| -> Result<u32> {
            Ok(std::fs::metadata(path)?.permissions().mode() & 0o7777)
        };

        for mode in [FileMode::Copy, FileMode::Template, FileMode::Content] {
            let target = dir.path().join(mode.name());
            let mut req = link_req(&source, &target, mode);
            req.permissions = Some(0o600);
            if mode == FileMode::Content {
                req.content = Some("managed".into());
            }
            let rendered = (mode == FileMode::Template).then_some("managed");
            apply_one(&req, rendered, &mut vec![])?;
            assert_eq!(mode_of(&target)?, 0o600, "{}", mode.name());
            assert_eq!(check_rendered(&req, rendered)?, FileState::Applied);

            // drift is reported, and applying again repairs it
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644))?;
            assert_eq!(
                check_rendered(&req, rendered)?,
                FileState::Differs("permissions differ".into()),
                "{}",
                mode.name()
            );
            apply_one(&req, rendered, &mut vec![])?;
            assert_eq!(mode_of(&target)?, 0o600, "{}", mode.name());
        }
        Ok(())
    }

    #[test]
    fn composed_file_footprints_scope_permissions_only_entries() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source_file = dir.path().join("file");
        let source_tree = dir.path().join("tree");
        file::write(&source_file, "file")?;
        file::create_dir_all(&source_tree)?;
        file::write(source_tree.join("config"), "tree")?;
        let target = dir.path().join("target");

        // chmodding a directory another entry writes into claims nothing
        let copy = link_req(&source_file, &target.join("config"), FileMode::Copy);
        let directory = permissions_req(&target, 0o700);
        validate_composed_file_footprints(&[directory.clone(), copy.clone()])?;
        validate_composed_file_footprints(&[copy, directory])?;

        // but it must not fight another entry over a file that entry writes
        let tree = link_req(&source_tree, &target, FileMode::Copy);
        let leaf = permissions_req(&target.join("config"), 0o600);
        for requests in [[tree.clone(), leaf.clone()], [leaf, tree.clone()]] {
            let err = validate_composed_file_footprints(&requests).unwrap_err();
            assert!(err.to_string().contains("conflicting dotfile declarations"));
        }

        // permissions on a directory copy apply to no single file
        let mut tree = tree;
        tree.permissions = Some(0o600);
        let err = validate_composed_file_footprints(&[tree]).unwrap_err();
        assert!(err.to_string().contains("requires a file source"));
        Ok(())
    }

    #[test]
    fn incoming_permissions_reject_edit_entries() {
        let err =
            incoming("[dotfiles]\n\"~/.bashrc/id\" = { block = \"x\", permissions = \"0600\" }\n")
                .unwrap_err()
                .to_string();
        assert!(err.contains("whole-file entries"), "{err}");
    }

    #[test]
    fn incoming_dotfiles_entries_take_no_group() {
        for body in [
            "[dotfiles]\n\"~/.gitconfig\" = { source = \"git\", group = \"work\" }\n",
            "[dotfiles]\n\"~/.bashrc/id\" = { block = \"x\", group = \"work\" }\n",
        ] {
            let err = format!("{:#}", incoming(body).unwrap_err());
            assert!(
                err.contains("take no group") || err.contains("whole-file entries"),
                "{err}"
            );
        }
    }

    /// The chmod acts on a descriptor opened without following a link, so a
    /// symlink swapped in after planning is refused, and a target its owner
    /// cannot read or write is still reachable.
    #[cfg(unix)]
    #[test]
    fn chmod_no_follow_refuses_links_and_reaches_unreadable_targets() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let mode_of =
            |path: &Path| -> Result<u32> { Ok(permission_bits(&std::fs::symlink_metadata(path)?)) };

        let real = dir.path().join("real");
        file::write(&real, "real")?;
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o644))?;
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link)?;
        let err = chmod_no_follow(&link, 0o600).unwrap_err().to_string();
        assert!(err.contains("symlink"), "{err}");
        assert_eq!(mode_of(&real)?, 0o644);

        for from in [0o000, 0o200, 0o400] {
            let target = dir.path().join(format!("file{from:o}"));
            file::write(&target, "content")?;
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(from))?;
            chmod_no_follow(&target, 0o600)?;
            assert_eq!(mode_of(&target)?, 0o600, "from {from:o}");
        }

        let directory = dir.path().join("directory");
        file::create_dir_all(&directory)?;
        chmod_no_follow(&directory, 0o700)?;
        assert_eq!(mode_of(&directory)?, 0o700);
        Ok(())
    }

    /// A file whose mode is set after it is written must not be readable by
    /// others while it is being written: an `0600` secret copied from an
    /// `0644` source, or rendered from a template, would otherwise exist for a
    /// moment with the umask's mode, long enough for another user to open it.
    #[cfg(unix)]
    #[test]
    fn targets_that_get_a_mode_later_are_created_owner_only() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("source");
        file::write(&source, "secret")?;
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o644))?;
        for mode in [
            FileMode::Copy,
            FileMode::Template,
            FileMode::Content,
            FileMode::Fnox,
        ] {
            let target = dir.path().join(mode.name());
            let mut req = link_req(&source, &target, mode);
            req.permissions = Some(0o640);
            req.content = (mode == FileMode::Content).then(|| "secret".into());
            let rendered = matches!(mode, FileMode::Template | FileMode::Fnox).then_some("secret");

            write_target(&req, rendered)?;
            assert_eq!(
                permission_bits(&std::fs::metadata(&target)?) & !0o640,
                0,
                "{} is more open than its mode before that mode is set",
                mode.name()
            );
            assert_eq!(std::fs::read_to_string(&target)?, "secret");

            std::fs::remove_file(&target)?;
            apply_one(&req, rendered, &mut vec![])?;
            assert_eq!(
                permission_bits(&std::fs::metadata(&target)?),
                0o640,
                "{}",
                mode.name()
            );
        }
        Ok(())
    }

    /// As root, the plan refuses a directory entry when a file it would place
    /// lies beneath a link, as apply does, not only when the target itself
    /// crosses one.
    #[cfg(unix)]
    #[test]
    fn the_plan_checks_the_files_a_directory_entry_places_as_root() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("source");
        file::create_dir_all(source.join("nested"))?;
        file::write(source.join("nested").join("file"), "x")?;
        let target = dir.path().join("target");
        let elsewhere = dir.path().join("elsewhere");
        file::create_dir_all(&target)?;
        // the group may write here, so root does not take the link beneath for its own
        std::fs::set_permissions(&target, std::os::unix::fs::PermissionsExt::from_mode(0o770))?;
        file::create_dir_all(&elsewhere)?;
        std::os::unix::fs::symlink(&elsewhere, target.join("nested"))?;
        // the target alone crosses no link
        assert_eq!(
            crate::managed_files::untrusted_parent_for(&target, true)?,
            None
        );
        for mode in [FileMode::Copy, FileMode::SymlinkEach] {
            let req = link_req(&source, &target, mode);
            assert_eq!(untrusted_parents_for(&req, false)?, None, "{}", mode.name());
            let reason = untrusted_parents_for(&req, true)?
                .unwrap_or_else(|| panic!("{}: a placed file crosses a link", mode.name()));
            assert!(reason.contains("nested"), "{}: {reason}", mode.name());
        }
        // a link apply replaces with a directory first is no parent of the file
        let req = link_req(&source, &target, FileMode::Copy);
        let outgrown = [target.join("nested")];
        assert_eq!(untrusted_parents_beside(&req, true, &outgrown)?, None);
        // and neither is it for an entry of one file
        let one = link_req(
            &source.join("nested/file"),
            &target.join("nested/file"),
            FileMode::Copy,
        );
        assert!(untrusted_parents_for(&one, true)?.is_some());
        assert_eq!(untrusted_parents_beside(&one, true, &outgrown)?, None);
        // but the link itself must not lie beneath one
        std::os::unix::fs::symlink(dir.path(), target.join("up"))?;
        file::create_dir_all(source.join("up/link"))?;
        file::write(source.join("up/link/file"), "x")?;
        let outgrown = [target.join("nested"), target.join("up/link")];
        let reason = untrusted_parents_beside(&req, true, &outgrown)?.expect("crosses a link");
        assert!(reason.contains("up"), "{reason}");
        Ok(())
    }

    /// Which mode changes shut a reader out, and so need a new file.
    #[cfg(unix)]
    #[test]
    fn mode_drops_readers_only_when_a_reader_loses_access() {
        use std::os::unix::fs::PermissionsExt;
        for (current, new, drops) in [
            (0o644, 0o600, true),
            (0o640, 0o600, true),
            (0o604, 0o640, true),
            (0o644, 0o644, false),
            (0o600, 0o644, false),
            (0o600, 0o600, false),
            (0o622, 0o600, false),
            (0o640, 0o440, false),
        ] {
            assert_eq!(
                mode_drops_readers(
                    &std::fs::Permissions::from_mode(current),
                    &std::fs::Permissions::from_mode(new)
                ),
                drops,
                "{current:o} -> {new:o}"
            );
        }
    }

    /// Overwriting a copy whose new mode shuts out readers of the old one
    /// writes a new file: a handle opened on the old file before the change
    /// still reads only the old content. When nobody loses access the file
    /// is overwritten in place.
    #[cfg(unix)]
    #[test]
    fn an_overwrite_that_narrows_the_mode_does_not_reach_old_readers() -> Result<()> {
        use std::io::Read as _;
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("source");
        let target = dir.path().join("target");
        file::write(&source, "secret")?;
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o600))?;

        file::write(&target, "old")?;
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644))?;
        let mut reader = std::fs::File::open(&target)?;
        let mut written = vec![];
        overwrite_recorded(&source, &target, &mut written)?;
        let mut seen = String::new();
        reader.read_to_string(&mut seen)?;
        assert_eq!(seen, "old");
        assert_eq!(std::fs::read_to_string(&target)?, "secret");
        assert_eq!(permission_bits(&std::fs::metadata(&target)?), 0o600);
        assert_eq!(written, vec![target.clone()]);

        let inode = std::fs::metadata(&target)?.ino();
        file::write(&source, "secret 2")?;
        overwrite_recorded(&source, &target, &mut vec![])?;
        assert_eq!(std::fs::metadata(&target)?.ino(), inode);
        assert_eq!(std::fs::read_to_string(&target)?, "secret 2");
        Ok(())
    }

    /// What replacing a copy whose mode narrows keeps, and when it refuses:
    /// the replacement keeps the old file's owner and group, a target mise
    /// cannot write is refused, and a copy that fails part-way leaves the old
    /// file in place.
    #[cfg(unix)]
    #[test]
    fn a_narrowing_replacement_keeps_the_owner_or_leaves_the_target() -> Result<()> {
        use std::io::Read as _;
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        // a group of ours other than the one new files get, when we have one
        let other_group = mise_util::unix_accounts::process_groups()?
            .into_iter()
            .find(|gid| *gid != nix::unistd::getegid());
        let unreadable = Path::new("/proc/self/mem");
        for (name, target_mode, source, replaced) in [
            ("writable", 0o644, None, true),
            ("read-only", 0o444, None, false),
            ("copy fails", 0o644, Some(unreadable), false),
        ] {
            if source.is_some_and(|source| !source.exists()) {
                continue;
            }
            // root opens a read-only file for writing, so nothing is refused
            if target_mode & 0o200 == 0 && nix::unistd::geteuid().is_root() {
                continue;
            }
            let dir = tempfile::tempdir()?;
            let target = dir.path().join("target");
            let secret = dir.path().join("source");
            file::write(&secret, "secret")?;
            std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600))?;
            file::write(&target, "old")?;
            if let Some(gid) = other_group {
                nix::unistd::chown(&target, None, Some(gid))?;
            }
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(target_mode))?;
            let before = std::fs::metadata(&target)?;
            let mut reader = std::fs::File::open(&target)?;
            let mut written = vec![];
            let result = overwrite_recorded(source.unwrap_or(&secret), &target, &mut written);
            let after = std::fs::metadata(&target)?;
            assert_eq!(result.is_ok(), replaced, "{name}: {result:?}");
            assert_eq!(
                (after.uid(), after.gid()),
                (before.uid(), before.gid()),
                "{name}"
            );
            let mut seen = String::new();
            reader.read_to_string(&mut seen)?;
            assert_eq!(seen, "old", "{name}");
            if replaced {
                assert_eq!(std::fs::read_to_string(&target)?, "secret", "{name}");
                assert_eq!(permission_bits(&after), 0o600, "{name}");
                assert_eq!(written, vec![target.clone()], "{name}");
            } else {
                assert_eq!(after.ino(), before.ino(), "{name}");
                assert_eq!(std::fs::read_to_string(&target)?, "old", "{name}");
                assert_eq!(permission_bits(&after), target_mode, "{name}");
                assert_eq!(written, Vec::<PathBuf>::new(), "{name}");
            }
            let leftovers = std::fs::read_dir(dir.path())?.count();
            assert_eq!(leftovers, 2, "{name}: only the source and target remain");
        }
        Ok(())
    }

    /// A declared mode that denies the owner read access leaves content that
    /// cannot be compared; the mode is still checked instead of failing.
    #[cfg(unix)]
    #[test]
    fn a_write_only_copy_is_checked_by_its_mode() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("source");
        file::write(&source, "managed")?;
        let target = dir.path().join("target");
        let mut req = link_req(&source, &target, FileMode::Copy);
        req.permissions = Some(0o200);

        apply_one(&req, None, &mut vec![])?;
        assert_eq!(permission_bits(&std::fs::metadata(&target)?), 0o200);
        assert_eq!(check_rendered(&req, None)?, FileState::Applied);

        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o000))?;
        assert_eq!(
            check_rendered(&req, None)?,
            FileState::Differs("permissions differ".into())
        );
        apply_one(&req, None, &mut vec![])?;
        assert_eq!(permission_bits(&std::fs::metadata(&target)?), 0o200);
        Ok(())
    }

    /// Drift to a mode that denies the owner read access makes the content
    /// unreadable; it must read as a permission difference apply repairs, not
    /// as a broken entry. Root reads any file, so the case needs a non-root
    /// user to mean anything.
    #[cfg(unix)]
    #[test]
    fn drift_to_an_unreadable_mode_is_repaired() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        if nix::unistd::geteuid().is_root() {
            return Ok(());
        }
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("source");
        file::write(&source, "managed")?;
        for mode in [FileMode::Copy, FileMode::Template, FileMode::Content] {
            let target = dir.path().join(mode.name());
            let mut req = link_req(&source, &target, mode);
            req.permissions = Some(0o600);
            if mode == FileMode::Content {
                req.content = Some("managed".into());
            }
            let rendered = (mode == FileMode::Template).then_some("managed");
            apply_one(&req, rendered, &mut vec![])?;

            for drifted in [0o000, 0o200] {
                std::fs::set_permissions(&target, std::fs::Permissions::from_mode(drifted))?;
                assert_eq!(
                    check_rendered(&req, rendered)?,
                    FileState::Differs("permissions differ".into()),
                    "{} at {drifted:o}",
                    mode.name()
                );
                apply_one(&req, rendered, &mut vec![])?;
                assert_eq!(permission_bits(&std::fs::metadata(&target)?), 0o600);
                assert_eq!(file::read_to_string(&target)?, "managed");
                assert_eq!(check_rendered(&req, rendered)?, FileState::Applied);
            }
        }
        Ok(())
    }

    /// The fallback for a target that cannot be opened for reading or
    /// writing: it works on files and directories and never follows a link.
    #[cfg(unix)]
    #[test]
    fn chmod_of_an_unopenable_target_never_follows_links() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let mode = |bits| nix::sys::stat::Mode::from_bits_truncate(bits);

        let target = dir.path().join("file");
        file::write(&target, "content")?;
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o000))?;
        chmod_unopenable_no_follow(&target, mode(0o600))?;
        assert_eq!(permission_bits(&std::fs::symlink_metadata(&target)?), 0o600);

        let directory = dir.path().join("directory");
        file::create_dir_all(&directory)?;
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o000))?;
        chmod_unopenable_no_follow(&directory, mode(0o700))?;
        assert_eq!(
            permission_bits(&std::fs::symlink_metadata(&directory)?),
            0o700
        );

        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&target, &link)?;
        assert!(chmod_unopenable_no_follow(&link, mode(0o644)).is_err());
        assert_eq!(permission_bits(&std::fs::symlink_metadata(&target)?), 0o600);
        Ok(())
    }

    fn template_req(dir: &Path, remove_empty: bool) -> Result<FileRequest> {
        let source = dir.join("source.tera");
        file::write(&source, "")?;
        let mut req = link_req(&source, &dir.join("target"), FileMode::Template);
        req.remove_empty = remove_empty;
        Ok(req)
    }

    #[test]
    fn confirmation_lines_list_directory_copy_files() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("src");
        let tgt = dir.path().join("tgt");
        file::create_dir_all(&src)?;
        file::create_dir_all(&tgt)?;
        file::write(src.join("same"), "a")?;
        file::write(tgt.join("same"), "a")?;
        file::write(src.join("changed"), "new")?;
        file::write(tgt.join("changed"), "old")?;
        file::write(src.join("fresh"), "x")?;
        let req = link_req(&src, &tgt, FileMode::Copy);
        #[cfg(unix)]
        {
            file::write(src.join("link"), "a")?;
            std::os::unix::fs::symlink(tgt.join("same"), tgt.join("link"))?;
        }
        let lines = confirmation_lines(&req, None)?;
        let blocked = dir.path().join("blocked");
        file::write(&blocked, "file")?;
        let root = confirmation_lines(&link_req(&src, &blocked, FileMode::Copy), None)?;
        assert!(root[0].starts_with("replace ") && root[0].ends_with("with a directory"));
        assert!(
            root.last().unwrap().contains(" would be moved to "),
            "{root:?}"
        );
        #[cfg(unix)]
        assert!(lines[2].starts_with("replace symlink ") && lines[2].ends_with("link"));
        #[cfg(unix)]
        let lines: Vec<_> = lines.into_iter().filter(|l| !l.ends_with("link")).collect();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].starts_with("overwrite ") && lines[0].ends_with("changed"));
        assert!(lines[1].starts_with("create ") && lines[1].ends_with("fresh"));
        Ok(())
    }

    #[test]
    fn confirmation_lines_cover_directory_copy_edge_cases() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let empty = dir.path().join("empty");
        file::create_dir_all(&empty)?;
        let missing = dir.path().join("missing");
        let lines = confirmation_lines(&link_req(&empty, &missing, FileMode::Copy), None)?;
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].starts_with("create ") && lines[0].ends_with("missing"));

        let src = dir.path().join("src");
        file::create_dir_all(src.join("sub"))?;
        file::write(src.join("sub/config"), "x")?;
        let tgt = dir.path().join("tgt");
        file::create_dir_all(&tgt)?;
        file::write(tgt.join("sub"), "a file")?;
        let lines = confirmation_lines(&link_req(&src, &tgt, FileMode::Copy), None)?;
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].starts_with("conflict (not a directory): ") && lines[0].ends_with("sub"));

        let under_file = tgt.join("sub").join("deeper");
        let lines = confirmation_lines(&link_req(&src, &under_file, FileMode::Copy), None)?;
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].starts_with("conflict ("), "{lines:?}");

        #[cfg(unix)]
        {
            let sub_link = tgt.join("sub");
            file::remove_file(&sub_link)?;
            std::os::unix::fs::symlink(dir.path().join("nowhere"), &sub_link)?;
            let lines = confirmation_lines(&link_req(&src, &tgt, FileMode::Copy), None)?;
            assert_eq!(lines.len(), 1, "{lines:?}");
            assert!(
                lines[0].starts_with("conflict (not a directory): "),
                "{lines:?}"
            );
        }

        #[cfg(unix)]
        {
            let dangling = dir.path().join("dangling");
            std::os::unix::fs::symlink(dir.path().join("nowhere"), &dangling)?;
            let lines = confirmation_lines(&link_req(&src, &dangling, FileMode::Copy), None)?;
            assert_eq!(lines.len(), 1, "{lines:?}");
            assert!(lines[0].starts_with("conflict (dangling symlink): "));
        }
        Ok(())
    }

    #[test]
    fn confirmation_lines_show_empty_template_removal() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let req = template_req(dir.path(), true)?;
        let lines = confirmation_lines(&req, Some(""))?;
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with("rm "), "{lines:?}");
        Ok(())
    }

    #[test]
    fn relative_is_rejected_outside_symlink_modes() -> Result<()> {
        let path = dirs::HOME.join(".config/mise/config.toml");
        let validate = |entry: &str| -> Result<()> {
            let body = format!("[dotfiles]\n\"~/.relative-test\" = {entry}\n");
            let mut configs = ConfigMap::new();
            configs.insert(path.clone(), crate::host::parse_config_body(&body, &path)?);
            validate_incoming_files(&configs)
        };
        validate(r#"{ source = "a", mode = "symlink", relative = true }"#)?;
        validate(r#"{ source = "a", mode = "symlink-each", relative = true }"#)?;
        validate(r#"{ source = "a", mode = "copy", relative = false }"#)?;
        for entry in [
            r#"{ source = "a", mode = "copy", relative = true }"#,
            r#"{ source = "a.tera", mode = "template", relative = true }"#,
            r#"{ content = "x", relative = true }"#,
            r#"{ permissions = "0600", relative = true }"#,
            r#"{ mode = "absent", relative = true }"#,
            r#"{ mode = "track", relative = true }"#,
            r#"{ block = "x", relative = true }"#,
            r#"{ line = "x", relative = false }"#,
        ] {
            assert!(validate(entry).is_err(), "{entry} should be rejected");
        }
        Ok(())
    }

    #[test]
    fn remove_empty_is_rejected_outside_template_mode() -> Result<()> {
        let path = dirs::HOME.join(".config/mise/config.toml");
        let validate = |entry: &str| -> Result<()> {
            let body = format!("[dotfiles]\n\"~/.remove-empty-test\" = {entry}\n");
            let mut configs = ConfigMap::new();
            configs.insert(path.clone(), crate::host::parse_config_body(&body, &path)?);
            validate_incoming_files(&configs)
        };
        validate(r#"{ source = "a.tera", mode = "template", remove_empty = true }"#)?;
        validate(
            r#"{ source = "a.tera", mode = "template", permissions = "0600", remove_empty = true }"#,
        )?;
        for entry in [
            r#"{ permissions = "0600", remove_empty = true }"#,
            r#"{ mode = "absent", remove_empty = true }"#,
            r#"{ source = "a", mode = "copy", remove_empty = true }"#,
            r#"{ source = "a", mode = "symlink", remove_empty = true }"#,
            r#"{ content = "x", remove_empty = true }"#,
            r#"{ mode = "track", remove_empty = true }"#,
        ] {
            assert!(validate(entry).is_err(), "{entry} should be rejected");
        }

        let origin = ResourceOrigin {
            config: PathBuf::from("/mise.toml"),
            config_root: PathBuf::from("/"),
            environment: vec![],
            source: None,
        };
        let merge = |entry: &str| {
            let entry: FileTomlEntry = toml::from_str(entry).unwrap();
            let mut merged = IndexMap::new();
            merge_file_entry(
                "~/.remove-empty-test".into(),
                entry,
                Path::new("/"),
                &origin,
                &None,
                &mut merged,
            );
            merged.into_values().collect::<Vec<_>>()
        };
        let accepted = merge("source = \"a.tera\"\nmode = \"template\"\nremove_empty = true");
        assert!(accepted[0].remove_empty);
        assert!(merge("source = \"a\"\nmode = \"copy\"\nremove_empty = true").is_empty());
        assert!(merge("content = \"x\"\nremove_empty = true").is_empty());
        assert!(merge("permissions = \"0600\"\nremove_empty = true").is_empty());
        assert!(merge("mode = \"absent\"\nremove_empty = true").is_empty());
        Ok(())
    }

    #[test]
    fn create_if_missing_is_rejected_outside_copy_template_and_content() -> Result<()> {
        let path = dirs::HOME.join(".config/mise/config.toml");
        let validate = |entry: &str| -> Result<()> {
            let body = format!("[dotfiles]\n\"~/.create-if-missing-test\" = {entry}\n");
            let mut configs = ConfigMap::new();
            configs.insert(path.clone(), crate::host::parse_config_body(&body, &path)?);
            validate_incoming_files(&configs)
        };
        validate(r#"{ source = "a", mode = "copy", create_if_missing = true }"#)?;
        validate(r#"{ source = "a.tera", mode = "template", create_if_missing = true }"#)?;
        validate(r#"{ content = "x", permissions = "0600", create_if_missing = true }"#)?;
        validate(r#"{ source = "a", mode = "symlink", create_if_missing = false }"#)?;
        for entry in [
            r#"{ source = "a", mode = "symlink", create_if_missing = true }"#,
            r#"{ source = "a", mode = "symlink-each", create_if_missing = true }"#,
            r#"{ permissions = "0600", create_if_missing = true }"#,
            r#"{ mode = "absent", create_if_missing = true }"#,
            r#"{ mode = "track", create_if_missing = true }"#,
        ] {
            assert!(validate(entry).is_err(), "{entry} should be rejected");
        }

        let origin = ResourceOrigin {
            config: PathBuf::from("/mise.toml"),
            config_root: PathBuf::from("/"),
            environment: vec![],
            source: None,
        };
        let merge = |entry: &str| {
            let entry: FileTomlEntry = toml::from_str(entry).unwrap();
            let mut merged = IndexMap::new();
            merge_file_entry(
                "~/.create-if-missing-test".into(),
                entry,
                Path::new("/"),
                &origin,
                &None,
                &mut merged,
            );
            merged.into_values().collect::<Vec<_>>()
        };
        for entry in [
            "source = \"a\"\nmode = \"copy\"\ncreate_if_missing = true",
            "source = \"a.tera\"\nmode = \"template\"\ncreate_if_missing = true",
            "content = \"x\"\ncreate_if_missing = true",
        ] {
            let accepted = merge(entry);
            assert!(accepted[0].create_if_missing, "{entry}");
        }
        assert!(!merge("source = \"a\"\nmode = \"copy\"")[0].create_if_missing);
        for entry in [
            "source = \"a\"\nmode = \"symlink\"\ncreate_if_missing = true",
            "permissions = \"0600\"\ncreate_if_missing = true",
            "mode = \"absent\"\ncreate_if_missing = true",
            "mode = \"track\"\ncreate_if_missing = true",
        ] {
            assert!(merge(entry).is_empty(), "{entry}");
        }
        Ok(())
    }

    #[test]
    fn track_local_is_tracking_kept_on_this_machine() -> Result<()> {
        let origin = ResourceOrigin {
            config: PathBuf::from("/mise.toml"),
            config_root: PathBuf::from("/"),
            environment: vec![],
            source: None,
        };
        let merge = |entry: &str| {
            let entry: FileTomlEntry = toml::from_str(entry).unwrap();
            let mut merged = IndexMap::new();
            merge_file_entry(
                "~/.track-local-test".into(),
                entry,
                Path::new("/"),
                &origin,
                &None,
                &mut merged,
            );
            merged.into_values().collect::<Vec<_>>()
        };
        let local = merge("mode = \"track-local\"");
        assert_eq!(local[0].mode, FileMode::Track);
        assert!(local[0].policy.local);
        assert!(!merge("mode = \"track\"")[0].policy.local);
        assert!(
            merge("mode = \"track-local\"\nallow_plaintext = true")[0]
                .policy
                .local
        );
        // it never leaves this machine, so it takes nothing about sharing
        assert!(merge("mode = \"track-local\"\nencrypt = true").is_empty());
        assert!(merge("mode = \"track-local\"\nencrypt = false").is_empty());
        assert!(merge("mode = \"track-local\"\nvariants = [{ machine = true }]").is_empty());

        // a later layer repeating the entry keeps it local
        let mut earlier = local[0].clone();
        earlier.override_from(merge("mode = \"track\"\nautosave = false").remove(0));
        assert!(earlier.policy.local);
        assert!(!earlier.policy.autosave);

        // and incoming configuration accepts it
        let path = dirs::HOME.join(".config/mise/config.toml");
        let body = "[dotfiles]\n\"~/.track-local-test\" = { mode = \"track-local\" }\n";
        let mut configs = ConfigMap::new();
        configs.insert(path.clone(), crate::host::parse_config_body(body, &path)?);
        validate_incoming_files(&configs)?;
        for extra in [
            "encrypt = false",
            "encrypt = true",
            "variants = [{ machine = true }]",
        ] {
            let body = format!(
                "[dotfiles]\n\"~/.track-local-test\" = {{ mode = \"track-local\", {extra} }}\n"
            );
            configs.insert(path.clone(), crate::host::parse_config_body(&body, &path)?);
            assert!(validate_incoming_files(&configs).is_err(), "{extra}");
        }
        Ok(())
    }

    #[test]
    fn dot_prefix_is_rejected_outside_directory_walking_modes() -> Result<()> {
        let path = dirs::HOME.join(".config/mise/config.toml");
        let validate = |entry: &str| -> Result<()> {
            let body = format!("[dotfiles]\n\"~/.dot-prefix-test\" = {entry}\n");
            let mut configs = ConfigMap::new();
            configs.insert(path.clone(), crate::host::parse_config_body(&body, &path)?);
            validate_incoming_files(&configs)
        };
        validate(r#"{ source = "a", mode = "symlink-each", dot_prefix = true }"#)?;
        validate(r#"{ source = "a", mode = "copy", dot_prefix = true }"#)?;
        validate(r#"{ source = "a", mode = "symlink", dot_prefix = false }"#)?;
        for entry in [
            r#"{ source = "a", mode = "symlink", dot_prefix = true }"#,
            r#"{ source = "a", mode = "template", dot_prefix = true }"#,
            r#"{ content = "x", dot_prefix = true }"#,
            r#"{ permissions = "0600", dot_prefix = true }"#,
            r#"{ mode = "absent", dot_prefix = true }"#,
            r#"{ mode = "track", dot_prefix = true }"#,
        ] {
            assert!(validate(entry).is_err(), "{entry} should be rejected");
        }
        // an edit that also says dot_prefix is not a whole-file entry whose
        // block would be dropped, and preflight names the stray key
        let err = validate(r#"{ block = "x", dot_prefix = true }"#)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("dot_prefix applies to whole-file entries"),
            "{err}"
        );
        assert!(
            file_entry_from_toml(
                "~/.dot-prefix-test/edit",
                toml::from_str("block = \"x\"\ndot_prefix = true")?,
            )
            .is_none()
        );

        let origin = ResourceOrigin {
            config: PathBuf::from("/mise.toml"),
            config_root: PathBuf::from("/"),
            environment: vec![],
            source: None,
        };
        let merge = |entry: &str| {
            let entry: FileTomlEntry = toml::from_str(entry).unwrap();
            let mut merged = IndexMap::new();
            merge_file_entry(
                "~/.dot-prefix-test".into(),
                entry,
                Path::new("/"),
                &origin,
                &None,
                &mut merged,
            );
            merged.into_values().collect::<Vec<_>>()
        };
        let accepted = merge("source = \"a\"\nmode = \"symlink-each\"\ndot_prefix = true");
        assert!(accepted[0].dot_prefix);
        assert!(merge("source = \"a\"\nmode = \"symlink\"\ndot_prefix = true").is_empty());
        assert!(merge("content = \"x\"\ndot_prefix = true").is_empty());
        assert!(merge("mode = \"absent\"\ndot_prefix = true").is_empty());
        assert!(merge("mode = \"track\"\ndot_prefix = true").is_empty());
        Ok(())
    }

    #[test]
    fn dot_prefix_maps_each_dot_component() {
        let mut req = link_req(Path::new("/src"), Path::new("/home"), FileMode::SymlinkEach);
        let rel = Path::new("dot-config/foo/dot-rc");
        assert_eq!(target_rel(&req, rel), rel);
        req.dot_prefix = true;
        for (source, target) in [
            ("dot-bashrc", ".bashrc"),
            ("dot-config/foo/config.toml", ".config/foo/config.toml"),
            ("dot-config/foo/dot-rc", ".config/foo/.rc"),
            (".already", ".already"),
            ("plain/dot-", "plain/dot-"),
            ("dot-.", "dot-."),
            ("my-dot-file", "my-dot-file"),
        ] {
            assert_eq!(target_rel(&req, Path::new(source)), Path::new(target));
        }
    }

    #[test]
    fn dot_prefix_walks_and_rejects_colliding_names() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("src");
        let target = dir.path().join("home");
        file::create_dir_all(source.join("dot-config/app"))?;
        file::write(source.join("dot-bashrc"), "")?;
        file::write(source.join("dot-config/app/config.toml"), "")?;
        file::write(source.join("dot-git.md"), "")?;
        let mut req = link_req(&source, &target, FileMode::SymlinkEach);
        req.dot_prefix = true;
        // exclude still matches source names
        req.exclude = vec![glob::Pattern::new("dot-git.md")?];
        assert_eq!(
            walk_source_files(&req)?,
            vec![
                (source.join("dot-bashrc"), target.join(".bashrc")),
                (
                    source.join("dot-config/app/config.toml"),
                    target.join(".config/app/config.toml")
                ),
            ]
        );

        file::write(source.join(".bashrc"), "")?;
        let err = walk_source_files(&req).unwrap_err().to_string();
        assert!(err.contains("both deploy to"), "{err}");
        std::fs::remove_file(source.join(".bashrc"))?;

        file::write(source.join(".config"), "")?;
        let err = walk_source_files(&req).unwrap_err().to_string();
        assert!(err.contains("to be a directory"), "{err}");
        // builds that skip apply's footprint validation still check it
        assert!(directory_source_files(&req).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn legacy_cleanup_recognizes_relative_links() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("src");
        let target = dir.path().join("home");
        file::create_dir_all(source.join("dot-config"))?;
        file::create_dir_all(target.join(".config"))?;
        file::write(source.join("kept"), "")?;
        let plain = target.join("gone");
        let dotted = target.join(".config/gone");
        let kept = target.join("kept");
        // dangling: their sources were removed before any state was recorded
        file::make_symlink(&relative_link_path(&source.join("gone"), &plain), &plain)?;
        file::make_symlink(
            &relative_link_path(&source.join("dot-config/gone"), &dotted),
            &dotted,
        )?;
        file::make_symlink(&relative_link_path(&source.join("kept"), &kept), &kept)?;
        assert!(std::fs::read_link(&plain)?.is_relative());

        let mut req = link_req(&source, &target, FileMode::SymlinkEach);
        req.relative = true;
        assert_eq!(legacy_stale_links(&req)?, vec![plain.clone()]);
        assert_eq!(legacy_owned_links(&req)?, vec![plain.clone(), kept.clone()]);

        req.dot_prefix = true;
        assert_eq!(
            legacy_stale_links(&req)?,
            vec![dotted.clone(), plain.clone()]
        );
        assert_eq!(legacy_owned_links(&req)?, vec![dotted, plain, kept]);

        // a source directory reached through a symlink: links resolve to
        // where it really is, so the source root is compared canonically
        let alias = dir.path().join("alias");
        file::make_symlink(&source, &alias)?;
        let aliased = target.join(".config/aliased");
        file::make_symlink(
            &relative_link_path(&alias.join("dot-config/aliased"), &aliased),
            &aliased,
        )?;
        req.source = alias;
        assert!(legacy_stale_links(&req)?.contains(&aliased));
        assert!(legacy_owned_links(&req)?.contains(&aliased));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn legacy_cleanup_skips_group_requests() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("src");
        let target = dir.path().join("home");
        file::create_dir_all(source.join(".config/demo"))?;
        file::create_dir_all(target.join(".config"))?;
        // an entry's own link, at a path the group's walk excludes
        let entry = target.join(".config/demo");
        file::make_symlink(&source.join(".config/demo"), &entry)?;
        let mut req = link_req(&source, &target, FileMode::SymlinkEach);
        req.exclude = vec![glob::Pattern::new(".config/demo")?];
        assert_eq!(legacy_stale_links(&req)?, vec![entry]);
        req.group = Some("demo".into());
        assert!(legacy_stale_links(&req)?.is_empty());
        Ok(())
    }

    #[test]
    fn source_templates_read_vars_without_exec() -> Result<()> {
        let origin = ResourceOrigin {
            config: PathBuf::from("/mise.toml"),
            config_root: PathBuf::from("/"),
            environment: vec![],
            source: None,
        };
        let mut ctx = tera::Context::new();
        ctx.insert("vars", &IndexMap::from([("theme", "dark"), ("empty", "")]));
        let vars = ctx.get("vars").cloned();
        let render = |source: &str| render_source(source, &origin, &vars);

        // without template syntax the path is not touched, even a blank one
        assert_eq!(render("themes/kitty.conf")?, "themes/kitty.conf");
        assert_eq!(render("")?, "");
        assert_eq!(
            render("themes/{{ vars.theme }}/kitty.conf")?,
            "themes/dark/kitty.conf"
        );
        for (source, message) in [
            ("themes/{{ vars.nope }}", "nope"),
            ("{{ vars.empty }}", "not a usable path"),
            ("{{ exec(command='echo x') }}", "exec() is not available"),
        ] {
            let err = render(source).unwrap_err().to_string();
            assert!(err.contains(message), "{source}: {err}");
        }
        let target = render_group_target("~/{{ vars.theme }}", &origin, &vars)?;
        assert_eq!(target, "~/dark");
        let control = "~/{{ vars.theme }}{{ '\\n' }}";
        let err = render_group_target(control, &origin, &vars).unwrap_err();
        assert!(err.to_string().contains("not a usable path"), "{err}");
        let other = toml::from_str("variants = [{ os = 'no-such-os' }]")?;
        assert!(variants_exclude_machine(&toml::Value::Table(other)));
        assert!(!variants_exclude_machine(&toml::Value::String("a".into())));
        Ok(())
    }

    #[test]
    fn dot_prefix_requires_a_directory_source() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("dot-bashrc");
        file::write(&source, "")?;
        let mut req = link_req(&source, &dir.path().join(".bashrc"), FileMode::Copy);
        req.dot_prefix = true;
        let err = validate_composed_file_footprints(std::slice::from_ref(&req))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("dot_prefix requires the source to be a directory"),
            "{err}"
        );
        assert!(directory_source_files(&req).is_err());
        Ok(())
    }

    #[test]
    fn an_empty_render_classifies_the_target_by_ownership() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let req = template_req(dir.path(), true)?;
        assert_eq!(empty_render_target(&req)?, EmptyRenderTarget::Absent);
        assert_eq!(check_rendered(&req, Some(" \n"))?, FileState::Applied);

        // an empty or whitespace-only file holds nothing to lose
        file::write(&req.target, " \n\t")?;
        assert_eq!(empty_render_target(&req)?, EmptyRenderTarget::Owned);

        // content with no record is someone else's
        file::write(&req.target, "work = true\n")?;
        assert!(matches!(
            empty_render_target(&req)?,
            EmptyRenderTarget::Conflict(_)
        ));
        assert!(matches!(
            check_rendered(&req, Some(""))?,
            FileState::Differs(reason) if reason.contains("--force")
        ));

        // what mise last wrote is its own to remove
        save_target_state(&req, "work = true\n");
        assert_eq!(empty_render_target(&req)?, EmptyRenderTarget::Owned);
        assert!(matches!(
            check_rendered(&req, Some("\n"))?,
            FileState::Differs(reason) if reason.contains("will be removed")
        ));

        // a later edit takes it back
        file::write(&req.target, "work = true\nedited = 1\n")?;
        assert!(matches!(
            empty_render_target(&req)?,
            EmptyRenderTarget::Conflict(_)
        ));

        file::remove_file(&req.target)?;
        file::create_dir_all(&req.target)?;
        assert_eq!(
            empty_render_target(&req)?,
            EmptyRenderTarget::Conflict("it is a directory")
        );
        remove_target_state(&req)?;
        Ok(())
    }

    #[test]
    fn an_empty_render_without_remove_empty_still_writes_the_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let req = template_req(dir.path(), false)?;
        assert!(!removes_target(&req, Some("")));
        assert_eq!(check_rendered(&req, Some(""))?, FileState::Missing);
        Ok(())
    }

    #[test]
    fn apply_one_records_what_it_wrote_and_removes_it_when_it_renders_empty() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let req = template_req(dir.path(), true)?;
        let mut written = vec![];
        apply_one(&req, Some("work = true\n"), &mut written)?;
        assert_eq!(file::read_to_string(&req.target)?, "work = true\n");
        assert!(target_state_matches(&req, "work = true\n"));
        // converged with a current record: nothing to record
        assert_eq!(
            target_digest_update(&req, Some("work = true\n".into())),
            None
        );

        written.clear();
        apply_one(&req, Some("  \n"), &mut written)?;
        assert!(!req.target.exists());
        assert_eq!(written, vec![req.target.clone()]);
        // removed: converged, and the record still holds the last write so
        // a file brought back by undo is recognised
        assert_eq!(check_rendered(&req, Some(""))?, FileState::Applied);
        assert_eq!(target_digest_update(&req, Some(String::new())), None);
        assert!(target_state_matches(&req, "work = true\n"));
        remove_target_state(&req)?;
        Ok(())
    }

    #[test]
    fn a_converged_template_without_a_record_gets_one() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let req = template_req(dir.path(), false)?;
        file::write(&req.target, "work = true\n")?;
        assert_eq!(
            target_digest_update(&req, Some("work = true\n".into())),
            Some(content_digest("work = true\n"))
        );
        save_target_state(&req, "work = true\n");
        assert!(target_state_matches(&req, "work = true\n"));
        remove_target_state(&req)?;
        Ok(())
    }

    #[test]
    fn target_state_ignores_unknown_fields_and_defaults_missing_ones() -> Result<()> {
        let state: TargetState = toml::from_str("version = 1\ntarget = \"/x\"\nfuture = [1]\n")?;
        assert_eq!(
            state,
            TargetState {
                version: 1,
                target: PathBuf::from("/x"),
                content_digest: None,
                created_dirs: vec![],
            }
        );
        Ok(())
    }

    /// `home/.config` exists; `newapp/sub` under it is what mise created.
    fn created_dirs_fixture(home: &Path) -> Result<(PathBuf, Vec<PathBuf>)> {
        let newapp = home.join(".config/newapp");
        let sub = newapp.join("sub");
        file::create_dir_all(&sub)?;
        Ok((sub.join("work.toml"), vec![newapp, sub]))
    }

    /// Prune after the targets of `removals` are gone, each paired with the
    /// directories its record lists.
    fn prune_after(
        removals: &[(&Path, Vec<PathBuf>)],
        claimed: &HashSet<PathBuf>,
        home: &Path,
    ) -> Result<()> {
        let reqs = removals
            .iter()
            .map(|(target, _)| link_req(Path::new("/source"), target, FileMode::Copy))
            .collect::<Vec<_>>();
        let pairs = reqs
            .iter()
            .zip(removals)
            .map(|(req, (_, dirs))| (req, dirs.clone()))
            .collect::<Vec<_>>();
        prune_created_dirs(&pairs, claimed, home, false);
        Ok(())
    }

    #[test]
    fn a_failed_apply_removes_only_the_empty_dirs_it_created() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let target = tmp.path().join("new-parent/mid/target/file");
        let created = missing_ancestors(&target);
        std::fs::create_dir_all(target.parent().unwrap())?;
        remove_empty_created_dirs(&created);
        assert!(!tmp.path().join("new-parent").exists());

        // a directory something landed in stays, and so does everything above it
        std::fs::create_dir_all(target.parent().unwrap())?;
        std::fs::write(tmp.path().join("new-parent/mid/kept"), "")?;
        remove_empty_created_dirs(&created);
        assert!(!tmp.path().join("new-parent/mid/target").exists());
        assert!(tmp.path().join("new-parent/mid/kept").exists());

        // a link where a created directory was is not followed or removed
        let other = tmp.path().join("other");
        std::fs::create_dir(&other)?;
        std::fs::remove_file(tmp.path().join("new-parent/mid/kept"))?;
        file::make_symlink(&other, &tmp.path().join("new-parent/mid/target"))?;
        remove_empty_created_dirs(&created);
        assert!(tmp.path().join("new-parent/mid/target").is_symlink());
        assert!(other.is_dir());

        // directories created beneath an entry's target go too, children before parents
        let tree = tmp.path().join("tree");
        let created = vec![
            tree.clone(),
            tree.join("a"),
            tree.join("a/b"),
            tree.join("c"),
        ];
        std::fs::create_dir_all(tree.join("a/b"))?;
        std::fs::create_dir(tree.join("c"))?;
        remove_empty_created_dirs(&created);
        assert!(!tree.exists());
        Ok(())
    }

    #[test]
    fn removing_created_dirs_keeps_pre_existing_ones() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let home = dir.path().join("home");
        let (target, created) = created_dirs_fixture(&home)?;
        prune_after(&[(&target, created.clone())], &HashSet::new(), &home)?;
        assert!(!created[0].exists());
        assert!(home.join(".config").is_dir());
        Ok(())
    }

    #[test]
    fn removing_created_dirs_stops_at_one_holding_anything() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let home = dir.path().join("home");
        let (target, created) = created_dirs_fixture(&home)?;
        file::write(created[0].join("mine.toml"), "")?;
        prune_after(&[(&target, created.clone())], &HashSet::new(), &home)?;
        assert!(!created[1].exists());
        assert!(created[0].join("mine.toml").exists());

        // a directory still holding the target is not touched at all
        file::create_dir_all(&created[1])?;
        file::write(&target, "")?;
        prune_after(&[(&target, created.clone())], &HashSet::new(), &home)?;
        assert!(target.exists());
        Ok(())
    }

    #[test]
    fn removing_created_dirs_stops_at_one_not_recorded() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let home = dir.path().join("home");
        let (target, created) = created_dirs_fixture(&home)?;
        // only the outer one recorded: the walk never reaches it
        prune_after(&[(&target, created[..1].to_vec())], &HashSet::new(), &home)?;
        assert!(created[1].is_dir());
        // an old record with none removes nothing
        prune_after(&[(&target, vec![])], &HashSet::new(), &home)?;
        assert!(created[1].is_dir());
        Ok(())
    }

    #[test]
    fn removing_created_dirs_passes_over_one_already_gone() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let home = dir.path().join("home");
        let (target, created) = created_dirs_fixture(&home)?;
        // an earlier removal took `sub` and dropped it from the record, and
        // the user's file kept `newapp`; now that file is gone too
        file::remove_dir(&created[1])?;
        prune_after(&[(&target, created[..1].to_vec())], &HashSet::new(), &home)?;
        assert!(!created[0].exists());
        assert!(home.join(".config").is_dir());
        Ok(())
    }

    #[test]
    fn a_created_dir_that_cannot_be_checked_stays_recorded_without_failing() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let home = dir.path().join("home");
        let (target, created) = created_dirs_fixture(&home)?;
        // `sub` became a file, so looking inside it fails (ENOTDIR, even as
        // root) for a recorded directory beneath it
        file::remove_dir(&created[1])?;
        file::write(&created[1], "")?;
        let below = created[1].join("inner");
        let target_below = below.join("file");
        let mut recorded = created.clone();
        recorded.push(below.clone());
        let chain = created_dirs_to_prune(&target_below, &recorded, &home);
        assert_eq!(chain.first(), Some(&below));
        assert!(remove_created_dirs(&chain, &HashSet::new(), &home).is_empty());

        // the whole prune is best effort: nothing fails, the record keeps
        // what could not be removed, and the file in the way stays
        let source = dir.path().join("source");
        file::write(&source, "")?;
        let req = link_req(&source, &target_below, FileMode::Copy);
        record_created_dirs(&req, &recorded);
        prune_created_dirs(&[(&req, recorded.clone())], &HashSet::new(), &home, true);
        assert_eq!(recorded_created_dirs(&req), recorded);
        assert!(created[1].is_file());
        assert!(!target.exists());
        remove_target_state(&req)?;
        Ok(())
    }

    #[test]
    fn removing_created_dirs_never_removes_home_or_above() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let home = dir.path().join("home");
        file::create_dir_all(&home)?;
        let created = vec![dir.path().to_path_buf(), home.clone()];
        let target = home.join(".rc");
        assert!(created_dirs_to_prune(&target, &created, &home).is_empty());
        prune_after(&[(&target, created)], &HashSet::new(), &home)?;
        assert!(home.is_dir());
        Ok(())
    }

    #[test]
    fn removing_created_dirs_keeps_directories_outside_home() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let home = dir.path().join("home");
        file::create_dir_all(&home)?;
        // an absolute target outside home, such as /opt/newapp/file
        let newapp = dir.path().join("opt/newapp");
        file::create_dir_all(&newapp)?;
        let target = newapp.join("file");
        let created = vec![dir.path().join("opt"), newapp.clone()];
        assert!(created_dirs_to_prune(&target, &created, &home).is_empty());
        prune_after(&[(&target, created)], &HashSet::new(), &home)?;
        assert!(newapp.is_dir());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn removing_created_dirs_keeps_one_a_symlinked_ancestor_puts_outside_home() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let home = dir.path().join("home");
        file::create_dir_all(&home)?;
        // ~/.config -> <tmp>/opt/config: ~/.config/app is really outside home
        let outside = dir.path().join("opt/config");
        file::create_dir_all(outside.join("app"))?;
        std::os::unix::fs::symlink(&outside, home.join(".config"))?;
        let app = home.join(".config/app");
        let target = app.join("file");
        prune_after(&[(&target, vec![app.clone()])], &HashSet::new(), &home)?;
        assert!(outside.join("app").is_dir());

        // a symlinked ancestor that resolves inside home: the directory is
        // checked and removed at its resolved location
        let real = home.join("real-config");
        file::create_dir_all(real.join("app"))?;
        std::os::unix::fs::symlink(&real, home.join(".linked"))?;
        let linked = home.join(".linked/app");
        prune_after(
            &[(&linked.join("file"), vec![linked.clone()])],
            &HashSet::new(),
            &home,
        )?;
        assert!(!real.join("app").exists());
        assert!(real.is_dir());

        // the same layout with a real ~/.config inside home goes
        let dir = tempfile::tempdir()?;
        let home = dir.path().join("home");
        let app = home.join(".config/app");
        file::create_dir_all(&app)?;
        prune_after(
            &[(&app.join("file"), vec![app.clone()])],
            &HashSet::new(),
            &home,
        )?;
        assert!(!app.exists());
        Ok(())
    }

    #[test]
    fn removing_sibling_targets_prunes_their_shared_parent_in_any_order() -> Result<()> {
        for owner_first in [true, false] {
            let dir = tempfile::tempdir()?;
            let home = dir.path().join("home");
            let newapp = home.join(".config/newapp");
            file::create_dir_all(&newapp)?;
            // only the first entry written into newapp recorded it
            let owner = (newapp.join("a.toml"), vec![newapp.clone()]);
            let sibling = (newapp.join("b.toml"), vec![]);
            let mut removals = vec![
                (owner.0.as_path(), owner.1),
                (sibling.0.as_path(), sibling.1),
            ];
            if !owner_first {
                removals.reverse();
            }
            prune_after(&removals, &HashSet::new(), &home)?;
            assert!(!newapp.exists(), "owner first: {owner_first}");
            assert!(home.join(".config").is_dir());
        }

        // a sibling in a deeper directory it created itself, and a shallower
        // one whose parent another record lists
        let dir = tempfile::tempdir()?;
        let home = dir.path().join("home");
        let newapp = home.join(".config/newapp");
        let deep = newapp.join("p/q");
        file::create_dir_all(&deep)?;
        file::create_dir_all(newapp.join("t"))?;
        let s = deep.join("s");
        let t = newapp.join("t/u");
        let removals = [
            (
                s.as_path(),
                vec![newapp.clone(), newapp.join("p"), deep.clone()],
            ),
            (t.as_path(), vec![newapp.join("t")]),
        ];
        prune_after(&removals, &HashSet::new(), &home)?;
        assert!(!newapp.exists());
        Ok(())
    }

    #[test]
    fn removing_created_dirs_keeps_one_another_entry_needs() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let home = dir.path().join("home");
        let (target, created) = created_dirs_fixture(&home)?;
        let claimed = HashSet::from([created[0].clone()]);
        prune_after(&[(&target, created.clone())], &claimed, &home)?;
        assert!(!created[1].exists());
        assert!(created[0].is_dir());

        // a symlink-each entry claims its target and every directory below it
        let source = dir.path().join("links");
        file::create_dir_all(source.join("nested"))?;
        file::write(source.join("nested/file"), "")?;
        let links = link_req(&source, &created[0], FileMode::SymlinkEach);
        let claimed = claimed_dirs([&links])?;
        assert!(claimed.contains(&created[0]));
        assert!(claimed.contains(&created[0].join("nested")));

        // a permissions-only entry naming a directory claims it, and never
        // records directories of its own
        let perms = permissions_req(&created[0], 0o700);
        assert!(!records_created_dirs(&perms));
        let claimed = claimed_dirs([&perms])?;
        file::create_dir_all(&created[1])?;
        prune_after(&[(&target, created.clone())], &claimed, &home)?;
        assert!(!created[1].exists());
        assert!(created[0].is_dir());
        Ok(())
    }

    #[test]
    fn an_absent_entry_prunes_what_an_earlier_entry_for_its_target_created() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("source");
        file::write(&source, "copied")?;
        let newapp = dir.path().join("newapp");
        let target = newapp.join("sub/file");
        let copy = link_req(&source, &target, FileMode::Copy);
        apply_one(&copy, None, &mut vec![])?;

        // the entry is changed to mode = "absent": it records nothing, needs
        // nothing, and finds the copy's record under the same target
        let absent = absent_req(&target);
        assert!(!records_created_dirs(&absent));
        assert!(claimed_dirs([&absent])?.is_empty());
        assert!(apply_removes_target(&absent, None));
        let created = removal_created_dirs(&absent);
        assert_eq!(created, vec![newapp.clone(), newapp.join("sub")]);
        apply_one(&absent, None, &mut vec![])?;
        assert!(!target.exists());
        // the tempdir stands in for home
        prune_created_dirs(&[(&absent, created)], &HashSet::new(), dir.path(), true);
        assert!(!newapp.exists());
        assert!(removal_created_dirs(&absent).is_empty());
        remove_target_state(&copy)?;
        Ok(())
    }

    #[test]
    fn a_converged_removal_retries_leftover_created_dirs() -> Result<()> {
        // under the test home, since pruning never leaves it
        let dir = tempfile::Builder::new().tempdir_in(*dirs::HOME)?;
        let source = dir.path().join("source");
        file::write(&source, "copied")?;
        let newapp = dir.path().join("newapp");
        let target = newapp.join("sub/file");
        apply_one(
            &link_req(&source, &target, FileMode::Copy),
            None,
            &mut vec![],
        )?;
        // the target went but an earlier prune left the directories
        file::remove_file(&target)?;
        let absent = absent_req(&target);
        assert_eq!(check_rendered(&absent, None)?, FileState::Applied);
        assert!(apply_removes_target(&absent, None));
        assert!(has_leftover_created_dirs(&absent));

        let plan = ApplyPlan {
            todo: vec![],
            record_symlink_each: vec![],
            record_digests: vec![],
            prune_leftovers: vec![&absent],
            claimed_dirs: HashSet::new(),
            reconciliation: SymlinkEachReconciliation {
                stale_links: vec![],
                targets: vec![],
            },
            requests: &[],
        };
        prune_after_apply([], &plan);
        assert!(!newapp.exists());
        assert!(removal_created_dirs(&absent).is_empty());
        assert!(!has_leftover_created_dirs(&absent));
        remove_target_state(&absent)?;
        Ok(())
    }

    #[test]
    fn apply_one_records_the_directories_it_creates() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("source");
        file::write(&source, "copied")?;
        let newapp = dir.path().join("newapp");
        let req = link_req(&source, &newapp.join("sub/file"), FileMode::Copy);
        apply_one(&req, None, &mut vec![])?;
        let recorded = load_target_state(&req).expect("record").created_dirs;
        assert_eq!(recorded, vec![newapp.clone(), newapp.join("sub")]);

        // a second apply creates nothing and keeps what was recorded
        apply_one(&req, None, &mut vec![])?;
        assert_eq!(
            load_target_state(&req).expect("record").created_dirs,
            recorded
        );
        assert!(
            touched_paths(&req)?
                .iter()
                .any(|(path, _)| path == &target_state_path(&req))
        );

        // a symlink-each entry shares its target with unmanaged files
        let links = dir.path().join("links");
        file::create_dir_all(&links)?;
        let each = link_req(
            &links,
            &dir.path().join("each/target"),
            FileMode::SymlinkEach,
        );
        apply_one(&each, None, &mut vec![])?;
        assert!(load_target_state(&each).is_none());

        // pruning drops what it removed from the record; the tempdir stands
        // in for home
        file::remove_file(&req.target)?;
        prune_created_dirs(
            &[(&req, recorded_created_dirs(&req))],
            &HashSet::new(),
            dir.path(),
            true,
        );
        assert!(!newapp.exists());
        assert!(
            load_target_state(&req)
                .expect("record")
                .created_dirs
                .is_empty()
        );
        remove_target_state(&req)?;
        Ok(())
    }

    #[test]
    fn a_removal_rechecks_ownership_right_before_it_runs() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let req = template_req(dir.path(), true)?;
        let mut written = vec![];
        apply_one(&req, Some("work = true\n"), &mut written)?;
        // planned as owned, then edited while the prompt waited
        assert_eq!(empty_render_target(&req)?, EmptyRenderTarget::Owned);
        file::write(&req.target, "work = true\nmine = 1\n")?;
        assert!(recheck_removal(&req, Some(""), false).is_err());
        recheck_removal(&req, Some(""), true)?;
        // a write, or an unchanged owned target, needs no recheck
        recheck_removal(&req, Some("work = true\n"), false)?;
        file::write(&req.target, "work = true\n")?;
        recheck_removal(&req, Some(""), false)?;
        remove_target_state(&req)?;
        Ok(())
    }

    #[test]
    fn creating_a_parent_journals_it_with_the_record() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("source.tera");
        file::write(&source, "")?;
        let newapp = dir.path().join("newapp");
        let req = link_req(&source, &newapp.join("work.toml"), FileMode::Content);
        // the missing parent before the target, and the record it goes in
        let paths = touched_paths(&req)?;
        assert_eq!(paths[0], (newapp.clone(), Capture::Shallow));
        assert!(paths.contains(&(target_state_path(&req), Capture::Full)));
        Ok(())
    }

    #[test]
    fn unapply_clears_the_record_of_an_already_removed_target() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let req = template_req(dir.path(), true)?;
        let opts = UnapplyOpts {
            dry_run: false,
            verbose: false,
            force: false,
            yes: true,
        };
        assert!(plan_unapply_one(&req, &opts)?.is_none());
        save_target_state(&req, "work = true\n");
        let plan = plan_unapply_one(&req, &opts)?.expect("a plan that clears the record");
        assert!(plan.paths.is_empty());
        remove_target_state(&req)?;
        Ok(())
    }

    #[test]
    fn unapply_plans_every_single_file_kind_whose_target_is_gone_by_its_record() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("source");
        file::write(&source, "copied")?;
        let links = dir.path().join("links");
        file::create_dir_all(&links)?;
        let opts = UnapplyOpts {
            dry_run: false,
            verbose: false,
            force: false,
            yes: true,
        };
        for mode in [FileMode::Copy, FileMode::Symlink, FileMode::Content] {
            let newapp = dir.path().join(format!("{}-app", mode.name()));
            let mut req = link_req(&source, &newapp.join("sub/file"), mode);
            if mode == FileMode::Content {
                req.content = Some("inline".into());
            }
            apply_one(&req, None, &mut vec![])?;
            assert!(!recorded_created_dirs(&req).is_empty(), "{mode:?}");
            // the user deletes the file by hand
            file::remove_file(&req.target)?;
            let plan = plan_unapply_one(&req, &opts)?.expect("a plan that clears the record");
            assert!(plan.paths.is_empty(), "{mode:?}");
            remove_target_state(&req)?;
            // without a record there is nothing to do
            assert!(plan_unapply_one(&req, &opts)?.is_none(), "{mode:?}");
        }
        // a directory copy keeps no such record and plans as before
        let each = link_req(&links, &dir.path().join("each"), FileMode::Copy);
        assert!(plan_unapply_one(&each, &opts)?.is_none());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_target_is_a_conflict_force_can_clear() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let _backups = crate::apply_backup::RemoveBackups;
        let req = template_req(dir.path(), true)?;
        file::write(&req.target, "work = true\n")?;
        save_target_state(&req, "work = true\n");
        std::fs::set_permissions(&req.target, std::fs::Permissions::from_mode(0o000))?;
        // root reads any file, so ownership is still provable there
        if std::fs::read(&req.target).is_err() {
            assert_eq!(
                empty_render_target(&req)?,
                EmptyRenderTarget::Conflict("it cannot be read to confirm mise wrote it")
            );
            assert!(matches!(
                check_rendered(&req, Some(""))?,
                FileState::Differs(reason) if reason.contains("cannot be read")
            ));
            assert!(recheck_removal(&req, Some(""), false).is_err());
            recheck_removal(&req, Some(""), true)?;
        }
        // --force removes it: removal needs only the directory to be writable
        let mut written = vec![];
        apply_one(&req, Some(""), &mut written)?;
        assert!(std::fs::symlink_metadata(&req.target).is_err());
        remove_target_state(&req)?;
        Ok(())
    }
}
