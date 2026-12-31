//! `[dotfiles]` — declarative edits to files mise doesn't own,
//! applied by `mise dot apply` or `mise bootstrap`, and
//! removed by `mise dot unapply`.
//!
//! Where whole-file dotfile entries manage whole files, an edit owns one small piece
//! of a file something else owns — the `mise activate` line in a shell rc,
//! an entry in /etc/hosts. Entries are keyed by target path plus an id naming
//! each edit within the file:
//!
//! ```toml
//! [dotfiles]
//! "~/.zshrc/activate" = { block = 'eval "$(mise activate zsh)"' }
//! "~/.zshrc/aliases" = { source = "snippets/aliases.sh", template = "tera" }
//! "/etc/hosts/dev" = { line = "127.0.0.1 dev.local" }
//! ```
//!
//! A `block` is delimited by marker comments in the target file —
//! `# >>> mise:activate >>>` / `# <<< mise:activate <<<` — which double as
//! the ownership record: apply replaces only what's between them, so the
//! design stays stateless like the rest of `[dotfiles]`. A `line` ensures an
//! exact line exists, appending it if absent by default or prepending it when
//! `position = "prepend"`.
//!
//! Entries merge across the config hierarchy as a union keyed by
//! `(path, id)` — a more local config overrides an edit with the same id,
//! exactly like whole-file entries override by target.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use jdx_err::{Result, WrapErr, bail};
use mise_util::structured_merge::{self, Format, OwnedKey, Pruned};
use serde::Deserialize;

use crate::files::{FileState, lexical_normalize};
use crate::history::journal::{self, Capture};
use crate::host::{Config, ConfigMap};
use crate::merge_records;
use crate::resources::ResourceOrigin;
use crate::secrets::{self, SecretValues};
use mise_ui::prompt;
use mise_util::file;
use mise_util::path::PathExt;

/// one `[dotfiles]` edit entry as written in mise.toml. Operations stay loosely typed so configs using operations
/// from newer mise versions still parse (entries with no recognized
/// operation warn and are skipped)
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub(crate) enum EditTomlEntry {
    /// `activate = 'eval "$(mise activate zsh)"'` — inline block content
    Block(String),
    /// `aliases = { source = "...", template = "tera" }` /
    /// `dev = { line = "..." }`
    Table(EditTomlTable),
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct EditTomlTable {
    /// inline block content
    #[serde(default)]
    pub block: Option<String>,
    /// block content from a file (relative to the declaring config file)
    #[serde(default)]
    pub source: Option<String>,
    /// template engine to render the block content with; currently only
    /// `"tera"` (string-typed so engines from newer mise versions warn and
    /// skip instead of failing to parse)
    #[serde(default)]
    pub template: Option<String>,
    /// exact line to ensure exists
    #[serde(default)]
    pub line: Option<String>,
    /// where to insert a missing line; `"append"` (the default) or `"prepend"`
    #[serde(default)]
    pub position: Option<String>,
    /// comment prefix for the markers; inferred from the file extension
    /// when omitted
    #[serde(default)]
    pub comment: Option<String>,
    /// `merge = true` sets the keys in `source` on a structured target file
    /// (JSON, JSONC, TOML, YAML, or INI) and leaves every other key to the application
    /// that also writes it
    ///
    /// `merge = "missing"` sets only the keys of `source` the target has no
    /// value for, so a value the application changed stays
    #[serde(default)]
    pub merge: Option<MergeSetting>,
    /// format of a merge target whose extension doesn't name it, such as
    /// VS Code's `settings.json` (`"jsonc"`); string-typed so formats from
    /// newer mise versions warn and skip instead of failing to parse
    #[serde(default)]
    pub format: Option<String>,
    /// `merge = true` only: remove a key that left the source from the target,
    /// if it still holds the value mise last wrote
    #[serde(default)]
    pub prune: Option<bool>,
    /// merge only: octal permissions for the target when apply creates it;
    /// an existing target keeps the mode it has
    #[serde(default)]
    pub permissions: Option<String>,
    /// `mise bootstrap` applies this edit after it installs `[tools]`
    #[serde(default)]
    pub requires_tools: bool,
}

pub use mise_config::dotfiles::MergeSetting;

/// where a block's content comes from
#[derive(Debug, Clone, Eq, PartialEq)]
pub enum BlockSource {
    Inline(String),
    /// absolute path, resolved against the declaring config file
    File(PathBuf),
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub enum EditOp {
    Block {
        source: BlockSource,
        template: bool,
        comment: String,
    },
    Line {
        line: String,
        position: LinePosition,
    },
    /// set the keys of a JSON/TOML/YAML source on the target and leave the
    /// target's other keys alone
    Merge {
        source: BlockSource,
        template: bool,
        format: Format,
        /// only set keys the target has no value for
        missing_only: bool,
        /// take keys that left the source out of the target again
        prune: bool,
        /// the mode of the target when apply creates it (Unix only)
        permissions: Option<u32>,
    },
}

impl EditOp {
    /// the source file this edit reads, if it reads one
    pub fn source_file(&self) -> Option<&Path> {
        match self {
            Self::Block {
                source: BlockSource::File(path),
                ..
            }
            | Self::Merge {
                source: BlockSource::File(path),
                ..
            } => Some(path),
            _ => None,
        }
    }

    /// a merge that only fills in keys the target lacks
    fn fills_missing_only(&self) -> bool {
        matches!(
            self,
            Self::Merge {
                missing_only: true,
                ..
            }
        )
    }

    /// a merge that removes the keys its source no longer sets
    fn prunes(&self) -> bool {
        matches!(self, Self::Merge { prune: true, .. })
    }

    /// whether rendering the edit's content runs the template engine
    fn is_template(&self) -> bool {
        matches!(
            self,
            Self::Block { template: true, .. } | Self::Merge { template: true, .. }
        )
    }
}

#[derive(Debug, Clone, Copy, Default, Eq, PartialEq, strum::EnumIter)]
pub enum LinePosition {
    Prepend,
    #[default]
    Append,
}

impl LinePosition {
    /// The position an entry's `position` key names.
    pub(crate) fn parse(name: &str) -> Option<Self> {
        match name {
            "append" => Some(Self::Append),
            "prepend" => Some(Self::Prepend),
            _ => None,
        }
    }
}

/// The engines an entry's `template` key may name.
pub(crate) const TEMPLATE_ENGINES: [&str; 1] = ["tera"];

/// one edit, resolved against the config file that declared it
#[derive(Debug, Clone)]
pub struct EditRequest {
    /// target path as written in config (display)
    pub path_raw: String,
    /// absolute target path (`~` expanded)
    pub path: PathBuf,
    /// the entry's key within its file: merge identity and, for blocks, the
    /// marker name
    pub id: String,
    pub op: EditOp,
    /// directory of the declaring config file — base dir for relative
    /// sources and template functions like `exec` and `read_file`
    pub base: PathBuf,
    /// config file that declared this edit
    pub config_path: PathBuf,
    pub origin: ResourceOrigin,
    /// the `[dotfile_groups]` table that declared this edit; it applies only
    /// while that group is selected
    pub group: Option<String>,
    /// `mise bootstrap` applies the edit after it installs `[tools]`
    pub requires_tools: bool,
    /// what the edit's group depends on. Edits come after all whole files, so
    /// it matters only when one of those waits for `[tools]`
    pub depends: Vec<String>,
}

impl EditRequest {
    /// short operation label for status tables and dry-run output
    pub fn describe_op(&self) -> String {
        match &self.op {
            EditOp::Block { .. } => format!("block:{}", self.id),
            EditOp::Line { .. } => format!("line:{}", self.id),
            EditOp::Merge { .. } => format!("merge:{}", self.id),
        }
    }

    pub fn config_key(&self) -> String {
        format!("{}/{}", self.path_raw.trim_end_matches('/'), self.id)
    }
}

pub fn matches_target(req: &EditRequest, filters: &[String]) -> bool {
    filters.is_empty()
        || filters.iter().any(|filter| {
            filter == &req.path_raw
                || filter == &req.config_key()
                || filter == &format!("{}/{}", req.path.display_user(), req.id)
                || filter.rsplit_once('/').is_some_and(|(path, id)| {
                    id == req.id && {
                        let resolved = crate::files::resolve_target_arg(path);
                        resolved == req.path
                    }
                })
                || {
                    let resolved = crate::files::resolve_target_arg(filter);
                    resolved == req.path
                }
        })
}

/// Aggregate edit `[dotfiles]` entries, and the edits of the selected
/// `[dotfile_groups]`, across all loaded config files. Entries
/// union global -> local, keyed by `(path, id)`; a more local config overrides
/// an edit with the same id. Malformed entries warn and are skipped.
pub fn edits_from_config(config: &Config) -> Result<Vec<EditRequest>> {
    let mut composed: IndexMap<String, EditRequest> = IndexMap::new();
    let selection = crate::dotfile_groups::selection(&config.config_files());
    crate::files::reset_template_errors();
    for config_files in config.bootstrap_config_maps() {
        // an edit a group declares applies only while its group is selected,
        // so a deselected group's edit takes no part in the conflict checks
        for request in edits_from_config_files(&config_files)
            .into_iter()
            .chain(crate::dotfile_groups::group_edits(&config_files))
            .filter(|request| {
                crate::dotfile_groups::group_selected(
                    request.group.as_deref(),
                    selection.as_deref(),
                )
            })
        {
            let key = format!("{}\u{0}{}", request.path.display(), request.id);
            if let Some(existing) = composed.get_mut(&key) {
                if edit_requests_match(config, existing, &request) {
                    // either declaration can say that the edit needs the tools
                    existing.requires_tools |= request.requires_tools;
                    existing.depends.extend(request.depends);
                    continue;
                }
                bail!(
                    "conflicting dotfile edit declarations for {}/{}\n\n  first:\n    {}\n\n  second:\n    {}",
                    request.path.display(),
                    request.id,
                    existing.origin.conflict_description(),
                    request.origin.conflict_description(),
                );
            }
            composed.insert(key, request);
        }
    }
    crate::files::check_template_errors(config)?;
    let edits = composed.into_values().collect::<Vec<_>>();
    // every command that applies or reports edits loads them here, so the
    // contradiction is refused before either kind of entry is applied
    if !edits.is_empty() {
        crate::files::validate_absent_edit_targets(
            &crate::files::files_from_config(config)?,
            &edits,
        )?;
    }
    Ok(edits)
}

/// Returns whether sibling declarations produce the same file edit.
fn edit_requests_match(config: &Config, first: &EditRequest, second: &EditRequest) -> bool {
    first.path == second.path
        && first.id == second.id
        && first.op == second.op
        && (!first.op.is_template()
            || first.base == second.base
                && config.bootstrap_tera_ctx(&first.origin.config)
                    == config.bootstrap_tera_ctx(&second.origin.config))
}

pub(crate) fn edits_from_config_files(config_files: &ConfigMap) -> Vec<EditRequest> {
    let mut merged: IndexMap<String, EditRequest> = IndexMap::new();
    // sources that did not render, until a more local layer replaces the edit
    let mut unrendered: IndexMap<String, (String, jdx_err::Report)> = IndexMap::new();
    let edit_key = |path: &Path, id: &str| format!("{}\u{0}{}", path.display(), id);
    // config_files is ordered local -> global; reverse for global -> local
    for (cf_path, cf) in config_files.iter().rev() {
        let base = cf_path.parent().unwrap_or(Path::new(".")).to_path_buf();
        let Some(dotfiles) = cf.dotfiles_config() else {
            continue;
        };
        let vars = crate::files::path_vars(cf.as_ref(), cf_path);
        let origin = ResourceOrigin {
            config: cf_path.clone(),
            config_root: cf.config_root(),
            environment: crate::host::environments_for_config_path(cf_path),
            source: None,
        };
        for (path_and_id, value) in dotfiles.0 {
            let Some(mut entry) = edit_entry_from_toml(&path_and_id, value) else {
                continue;
            };
            if let EditTomlEntry::Table(table) = &mut entry
                && let Some(source) = &mut table.source
            {
                match crate::files::render_source(source, &origin, &vars) {
                    Ok(rendered) => *source = rendered,
                    Err(err) => {
                        let message = format!(
                            "[dotfiles].\"{path_and_id}\" in {}: {err}",
                            cf_path.display_user()
                        );
                        warn!("{message}, ignoring entry");
                        match split_edit_key(&path_and_id) {
                            Some((path_raw, id)) => {
                                unrendered.insert(
                                    edit_key(&file::replace_path(&path_raw), &id),
                                    (message, err),
                                );
                            }
                            None => crate::files::record_template_error(None, message, &err),
                        }
                        continue;
                    }
                }
            }
            match split_edit_key(&path_and_id) {
                Some((path_raw, id)) => match resolve_entry(&path_raw, id, entry, &base, cf_path) {
                    Ok(req) => {
                        let key = edit_key(&req.path, &req.id);
                        unrendered.shift_remove(&key);
                        merged.insert(key, req);
                    }
                    Err(err) => warn!("[dotfiles]: {err}"),
                },
                None => warn!(
                    "[dotfiles].\"{path_and_id}\": edit entries must end with an id path segment"
                ),
            }
        }
    }
    for (message, err) in unrendered.into_values() {
        crate::files::record_template_error(None, message, &err);
    }
    merged.into_values().collect()
}

/// keys that make an entry an edit of part of a file instead of a whole file
pub(crate) const EDIT_KEYS: [&str; 5] = ["block", "line", "template", "comment", "position"];

/// keys that only mean something on a whole-file entry
pub(crate) const WHOLE_FILE_KEYS: [&str; 18] = [
    "mode",
    "content",
    "permissions",
    "exclude",
    "include",
    "manifest",
    "autosave",
    "encrypt",
    "allow_plaintext",
    "variants",
    "enabled",
    "remove_empty",
    "create_if_missing",
    "relative",
    "main_checkout",
    "dot_prefix",
    "group",
    "depends",
];

/// the whole-file keys a merge rejects: all but `permissions`, which sets the
/// mode of a target the merge creates
fn merge_rejected_keys() -> impl Iterator<Item = &'static str> {
    WHOLE_FILE_KEYS
        .into_iter()
        .filter(|key| *key != "permissions")
}

/// Read one block, line, or merge entry of `[dotfile_groups.<group>.entries]`.
/// It is keyed like a `[dotfiles]` edit, and a relative `source` starts at
/// `base`, the group root. Unlike `[dotfiles]`, a key that only a whole-file
/// entry takes is an error, so the group is refused and not half applied.
pub(crate) fn group_edit(
    group: &str,
    path_and_id: &str,
    value: toml::Value,
    base: &Path,
    config_path: &Path,
) -> Result<EditRequest> {
    if let Some(table) = value.as_table() {
        let is_merge = crate::files::is_edit_merge(table);
        // a merge may set the mode of a target it creates
        for key in WHOLE_FILE_KEYS {
            if table.contains_key(key) && !(is_merge && key == "permissions") {
                bail!("{key} applies to whole-file entries, not block, line, or merge edits");
            }
        }
    }
    let entry: EditTomlEntry = value
        .try_into()
        .map_err(|err| jdx_err::err!("invalid edit entry: {err}"))?;
    let Some((path_raw, id)) = split_edit_key(path_and_id) else {
        bail!("edit entries must end with an id path segment");
    };
    let mut request = resolve_entry(&path_raw, id, entry, base, config_path)?;
    request.group = Some(group.to_string());
    Ok(request)
}

/// Check an incoming `merge` declaration the way the edit parser will read it,
/// so `mise dot pull` refuses one that would later be dropped. Templates are
/// not rendered.
pub(crate) fn validate_incoming_merge(
    path_and_id: &str,
    value: &toml::Value,
    config_path: &Path,
) -> Result<()> {
    if let Some(table) = value.as_table() {
        for key in merge_rejected_keys() {
            if table.contains_key(key) {
                bail!(
                    "dotfile {path_and_id}: {key} applies to whole-file entries, not merge edits"
                );
            }
        }
    }
    let entry: EditTomlEntry = value
        .clone()
        .try_into()
        .map_err(|err| jdx_err::err!("dotfile {path_and_id}: invalid merge entry: {err}"))?;
    let Some((path_raw, id)) = split_edit_key(path_and_id) else {
        bail!("dotfile {path_and_id}: edit entries must end with an id path segment");
    };
    let base = config_path.parent().unwrap_or(Path::new("."));
    resolve_entry(&path_raw, id, entry, base, config_path)
        .map(|_| ())
        .map_err(|err| jdx_err::err!("dotfile {path_and_id}: {err}"))
}

fn edit_entry_from_toml(path_and_id: &str, value: toml::Value) -> Option<EditTomlEntry> {
    match &value {
        toml::Value::Table(table) if crate::files::is_edit_merge(table) => {
            // a merge edits one structured file, so every key that shapes a
            // whole-file entry is a mistake worth naming, not silently dropped
            for key in merge_rejected_keys() {
                if table.contains_key(key) {
                    warn!(
                        "[dotfiles].\"{path_and_id}\": {key} applies to whole-file entries, not merge edits, ignoring entry"
                    );
                    return None;
                }
            }
        }
        toml::Value::Table(table) => {
            let has_edit_key = EDIT_KEYS.iter().any(|key| table.contains_key(*key));
            if !has_edit_key {
                // without an edit key a table that carries a whole-file key is
                // a whole-file entry; anything else is an edit mise cannot read
                let is_whole_file_table = table.is_empty()
                    || table.contains_key("source")
                    // an edit takes this one too
                    || table.contains_key("requires_tools")
                    || WHOLE_FILE_KEYS.iter().any(|key| table.contains_key(*key));
                if is_whole_file_table {
                    return None;
                }
            } else {
                // an edit owns lines in a file, not the file itself; dropping
                // the key silently would leave the declared mode, variants or
                // other whole-file setting unapplied
                for key in WHOLE_FILE_KEYS {
                    if table.contains_key(key) {
                        warn!(
                            "[dotfiles].\"{path_and_id}\": {key} applies to whole-file entries, not block or line edits, ignoring entry"
                        );
                        return None;
                    }
                }
            }
        }
        _ => return None,
    }
    match value.try_into() {
        Ok(entry) => Some(entry),
        Err(err) => {
            warn!("[dotfiles].\"{path_and_id}\": invalid edit entry: {err}");
            None
        }
    }
}

pub(crate) fn split_edit_key(path_and_id: &str) -> Option<(String, String)> {
    let (path, id) = path_and_id.rsplit_once('/')?;
    if path.is_empty() || path == "~" || path == "/" || id.is_empty() {
        return None;
    }
    Some((path.to_string(), id.to_string()))
}

fn resolve_entry(
    path_raw: &str,
    id: String,
    entry: EditTomlEntry,
    base: &Path,
    config_path: &Path,
) -> Result<EditRequest> {
    let path = file::replace_path(path_raw);
    if path.is_relative() {
        bail!("path \"{path_raw}\" must be absolute or start with ~/, ignoring entry");
    }
    let mut origin = ResourceOrigin {
        config: config_path.to_path_buf(),
        config_root: crate::host::config_root(config_path),
        environment: crate::host::environments_for_config_path(config_path),
        source: None,
    };
    let entry = match entry {
        EditTomlEntry::Block(inline) => EditTomlTable {
            block: Some(inline),
            source: None,
            template: None,
            line: None,
            position: None,
            comment: None,
            merge: None,
            format: None,
            prune: None,
            permissions: None,
            requires_tools: false,
        },
        EditTomlEntry::Table(table) => table,
    };
    if let Some(merge) = &entry.merge {
        check_merge_key_has_id(path_raw, &id, &path, &entry, merge)?;
    }
    if !is_valid_id(&id) {
        bail!(
            "\"{path_raw}\".{id:?}: ids may only contain letters, digits, '_', '-', and '.', ignoring entry"
        );
    }
    if let Some(merge) = &entry.merge {
        let op = merge_op(path_raw, &id, &path, &entry, merge, base, &mut origin)?;
        return Ok(EditRequest {
            path_raw: path_raw.to_string(),
            path,
            id,
            op,
            base: base.to_path_buf(),
            config_path: config_path.to_path_buf(),
            origin,
            group: None,
            requires_tools: entry.requires_tools,
            depends: vec![],
        });
    }
    if entry.format.is_some() {
        bail!("\"{path_raw}\".{id}: format is only valid with merge, ignoring entry")
    }
    if entry.prune.is_some() {
        bail!("\"{path_raw}\".{id}: prune is only valid with merge = true, ignoring entry")
    }
    let is_block = entry.block.is_some() || entry.source.is_some();
    let op = match (&is_block, &entry.line) {
        (true, Some(_)) => {
            bail!(
                "\"{path_raw}\".{id}: block/source and line are mutually exclusive, ignoring entry"
            )
        }
        (false, None) => {
            bail!(
                "\"{path_raw}\".{id}: no recognized operation (block, source, or line), ignoring entry"
            )
        }
        (true, None) => {
            if entry.position.is_some() {
                bail!("\"{path_raw}\".{id}: position is only valid with line, ignoring entry")
            }
            let source = match (entry.block, entry.source) {
                (Some(_), Some(_)) => {
                    bail!(
                        "\"{path_raw}\".{id}: block and source are mutually exclusive, ignoring entry"
                    )
                }
                (Some(inline), None) => BlockSource::Inline(inline),
                (None, Some(src)) => {
                    let src = file::replace_path(&src);
                    let src = if src.is_relative() {
                        base.join(src)
                    } else {
                        src
                    };
                    origin.source = Some(src.clone());
                    BlockSource::File(src)
                }
                (None, None) => unreachable!("is_block"),
            };
            let template = match entry.template.as_deref() {
                None => false,
                Some(engine) if TEMPLATE_ENGINES.contains(&engine) => true,
                Some(other) => {
                    bail!(
                        "\"{path_raw}\".{id}: unknown template engine '{other}' (expected \"tera\"), ignoring entry"
                    )
                }
            };
            let comment = entry
                .comment
                .unwrap_or_else(|| infer_comment(&path).to_string());
            EditOp::Block {
                source,
                template,
                comment,
            }
        }
        (false, Some(line)) => {
            // a "line" is matched against the file's individual lines, so an
            // embedded newline could never converge — use a block for
            // multi-line content
            if line.contains('\n') {
                bail!(
                    "\"{path_raw}\".{id}: line may not contain a newline; use a block for multi-line content, ignoring entry"
                )
            }
            let position = match entry.position.as_deref() {
                None => LinePosition::default(),
                Some(name) => LinePosition::parse(name).ok_or_else(|| {
                    jdx_err::err!(
                        "\"{path_raw}\".{id}: unknown line position '{name}' (expected \"append\" or \"prepend\"), ignoring entry"
                    )
                })?,
            };
            EditOp::Line {
                line: line.clone(),
                position,
            }
        }
    };
    Ok(EditRequest {
        path_raw: path_raw.to_string(),
        path,
        id,
        op,
        base: base.to_path_buf(),
        config_path: config_path.to_path_buf(),
        origin,
        group: None,
        requires_tools: entry.requires_tools,
        depends: vec![],
    })
}

/// the key is split at its last `/`, so a key written without an id reads as
/// `<parent dir>/<file name>`; name the missing id instead of blaming the
/// format. Only the key is checked: whether the target is a directory depends
/// on the filesystem, and a whole-file entry may replace it before this edit
/// runs.
fn check_merge_key_has_id(
    path_raw: &str,
    id: &str,
    path: &Path,
    entry: &EditTomlTable,
    merge: &MergeSetting,
) -> Result<()> {
    // an invalid merge setting is the error to report; the key is no help then
    if !matches!(merge, MergeSetting::Bool(true))
        && !matches!(merge, MergeSetting::Mode(mode) if mode == MergeSetting::MISSING)
    {
        return Ok(());
    }
    // every other error merge_op reports comes first: none of them is fixed by
    // adding an id or a format
    if entry.block.is_some()
        || entry.line.is_some()
        || entry.position.is_some()
        || entry.comment.is_some()
    {
        return Ok(());
    }
    // without a source the target must imply one. The key as parsed may not
    // (the home directory itself has none) while the corrected key does, so
    // the hint stays when either does; a format only fixes the parsed target.
    let implies_source = |target: &str| {
        crate::files::implied_source(&crate::files::resolve_target_arg(target)).is_ok()
    };
    let parsed_has_source = entry.source.is_some() || implies_source(path_raw);
    if !parsed_has_source && !implies_source(&format!("{path_raw}/{id}")) {
        return Ok(());
    }
    let id_looks_like_file = Format::from_path(Path::new(id)).is_some();
    let target_is_unformatted = entry.format.is_none() && Format::from_path(path).is_none();
    if id_looks_like_file && target_is_unformatted {
        let suggestion = suggested_key(path_raw, id)?;
        // a format only helps when the parsed id would be accepted as it is
        // and the parsed target can get a source
        let format_alternative = if is_valid_id(id) && parsed_has_source {
            ", otherwise set a format"
        } else {
            ""
        };
        // the corrected target may sit where no source can be inferred
        let source_note = if entry.source.is_none() && !implies_source(&format!("{path_raw}/{id}"))
        {
            " together with an explicit source"
        } else {
            ""
        };
        // show the key parts escaped so a control character cannot split the message
        let shown_path = escape_string(path_raw)?;
        let shown_id = escape_string(id)?;
        bail!(
            "{shown_path}.{shown_id}: {shown_id} was read as the id and {shown_path} as the target, which has no .json, .jsonc, .toml, .yaml, .yml, or .ini extension; if {shown_id} is the file to merge into, the key is missing its /<id> (for example {suggestion}{source_note}){format_alternative}, ignoring entry"
        );
    }
    Ok(())
}

/// the corrected key, written as a quoted TOML key. A JSON string is also a
/// valid TOML basic string, which keys allow; TOML forbids a raw DEL there,
/// which JSON leaves unescaped.
fn suggested_key(path_raw: &str, id: &str) -> Result<String> {
    escape_string(&format!("{path_raw}/{id}/shared"))
}

/// `s` as a quoted string with every control character escaped; a JSON string
/// is also a valid TOML basic string, but JSON leaves DEL raw
fn escape_string(s: &str) -> Result<String> {
    Ok(serde_json::to_string(s)?.replace('\u{7f}', "\\u007F"))
}

/// ids end up inside marker lines — keep them to characters that can't
/// collide with the marker syntax itself
fn is_valid_id(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|c| c.is_alphanumeric() || "_-.".contains(c))
}

/// the operation for `{ source = "...", merge = true }`
fn merge_op(
    path_raw: &str,
    id: &str,
    path: &Path,
    entry: &EditTomlTable,
    merge: &MergeSetting,
    base: &Path,
    origin: &mut ResourceOrigin,
) -> Result<EditOp> {
    let missing_only = match merge {
        MergeSetting::Bool(true) => false,
        MergeSetting::Mode(mode) if mode == MergeSetting::MISSING => true,
        _ => bail!(
            "\"{path_raw}\".{id}: merge must be true or \"missing\" when present, ignoring entry"
        ),
    };
    if missing_only && entry.prune.is_some() {
        bail!(
            "\"{path_raw}\".{id}: prune needs merge = true: a key that merge = \"missing\" sets may hold a value the application chose, ignoring entry"
        );
    }
    if entry.block.is_some() || entry.line.is_some() {
        bail!("\"{path_raw}\".{id}: merge cannot be combined with block or line, ignoring entry");
    }
    if entry.position.is_some() || entry.comment.is_some() {
        bail!("\"{path_raw}\".{id}: position and comment do not apply to merge, ignoring entry");
    }
    // like a symlink entry, an omitted source is the target's path under
    // dotfiles.root
    let source = match &entry.source {
        Some(source) => source.clone(),
        // normalized first, so `~/../x` is not taken for a target under $HOME
        None => crate::files::implied_source(&crate::files::resolve_target_arg(path_raw))
            .map_err(|err| jdx_err::err!("\"{path_raw}\".{id}: {err}, ignoring entry"))?
            .to_string_lossy()
            .into_owned(),
    };
    let format = match entry.format.as_deref() {
        Some(name) => Format::from_name(name).ok_or_else(|| {
            jdx_err::err!(
                "\"{path_raw}\".{id}: unknown format '{name}' (expected \"json\", \"jsonc\", \"toml\", \"yaml\", or \"ini\"), ignoring entry"
            )
        })?,
        None => Format::from_path(path).ok_or_else(|| {
            jdx_err::err!(
                "\"{path_raw}\".{id}: merge needs a .json, .jsonc, .toml, .yaml, .yml, or .ini target or a format, ignoring entry"
            )
        })?,
    };
    let source = file::replace_path(&source);
    let source = if source.is_relative() {
        base.join(source)
    } else {
        source
    };
    origin.source = Some(source.clone());
    let template = match entry.template.as_deref() {
        None => false,
        Some(engine) if TEMPLATE_ENGINES.contains(&engine) => true,
        Some(other) => {
            bail!(
                "\"{path_raw}\".{id}: unknown template engine '{other}' (expected \"tera\"), ignoring entry"
            )
        }
    };
    let permissions = match entry.permissions.as_deref() {
        None => None,
        Some(value) => {
            let mode = crate::files::parse_permissions(value)
                .map_err(|err| jdx_err::err!("\"{path_raw}\".{id}: {err}, ignoring entry"))?;
            #[cfg(unix)]
            {
                Some(mode)
            }
            #[cfg(not(unix))]
            {
                let _ = mode;
                crate::files::warn_permissions_ignored();
                None
            }
        }
    };
    Ok(EditOp::Merge {
        source: BlockSource::File(source),
        template,
        format,
        missing_only,
        prune: entry.prune == Some(true),
        permissions,
    })
}

/// comment prefix for marker lines, by file extension; `#` covers most
/// config and shell files (and extensionless files like `.zshrc`, `hosts`)
pub(crate) fn infer_comment(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "lua" => "--",
        "vim" | "vimrc" => "\"",
        "el" | "lisp" | "scm" => ";;",
        "ini" | "reg" => ";",
        "c" | "h" | "cpp" | "hpp" | "cc" | "js" | "ts" | "jsx" | "tsx" | "rs" | "go" | "java"
        | "kt" | "swift" | "cs" | "scala" | "php" | "zig" => "//",
        _ => "#",
    }
}

fn begin_marker(comment: &str, id: &str) -> String {
    format!("{comment} >>> mise:{id} >>> managed by mise — do not edit between markers")
}

fn end_marker(comment: &str, id: &str) -> String {
    format!("{comment} <<< mise:{id} <<<")
}

/// a line is a marker only when the pattern sits at the start of the line,
/// preceded by either the configured comment token or at most a short
/// generic one (`# `, `// `, `-- `, `<!-- `) — content that merely
/// *mentions* a marker (`echo ">>> mise:x >>>"`, docs) must not count as one
fn is_marker_line(line: &str, pat: &str, comment: &str) -> bool {
    let trimmed = line.trim_start();
    match trimmed.find(pat) {
        Some(idx) => {
            let prefix = trimmed[..idx].trim();
            // the configured comment always counts, however exotic (`REM`),
            // so markers we write are always markers we can find again
            prefix == comment || (prefix.len() <= 8 && !prefix.chars().any(|c| c.is_alphanumeric()))
        }
        None => false,
    }
}

/// locate an id's marker pair in the file's lines: Ok(None) = no markers,
/// Ok(Some((begin, end))) = line indexes, Err = corrupted markers
fn find_block(
    lines: &[&str],
    id: &str,
    comment: &str,
) -> std::result::Result<Option<(usize, usize)>, String> {
    let begin_pat = format!(">>> mise:{id} >>>");
    let end_pat = format!("<<< mise:{id} <<<");
    let begins: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, l)| is_marker_line(l, &begin_pat, comment))
        .map(|(i, _)| i)
        .collect();
    let ends: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, l)| is_marker_line(l, &end_pat, comment))
        .map(|(i, _)| i)
        .collect();
    match (begins.as_slice(), ends.as_slice()) {
        ([], []) => Ok(None),
        ([b], [e]) if b < e => Ok(Some((*b, *e))),
        ([_], [_]) => Err("end marker appears before begin marker".into()),
        ([], _) => Err("end marker without begin marker".into()),
        (_, []) => Err("begin marker without end marker".into()),
        _ => Err("duplicate markers".into()),
    }
}

/// Render the template source of a `merge = "missing"` entry. `secret()` renders
/// a placeholder, because which secrets are needed is only known once apply
/// compares the keys with the target.
fn render_source(config: &Config, req: &EditRequest, raw: &str) -> Result<String> {
    secrets::resolve(config, false)?
        .render_dotfile_deferred(config, raw, &req.base, &req.origin.config)
        .map_err(|err| {
            jdx_err::err!(
                "[dotfiles].\"{}/{}\": failed to render template: {err:#}",
                req.path_raw,
                req.id
            )
        })
}

/// `desired`, the rendered source of a `merge = "missing"` template, with the
/// secrets of the keys `text` lacks put in place of their placeholders, or
/// `None` when no secret is needed. A key the target already holds is never
/// resolved, so it asks for nothing. The template is not rendered again, so a
/// command in it runs once.
fn source_with_secrets(
    config: &Config,
    req: &EditRequest,
    desired: &str,
    text: &str,
    values: &SecretValues,
) -> Result<Option<String>> {
    let EditOp::Merge {
        template: true,
        format,
        missing_only: true,
        ..
    } = &req.op
    else {
        return Ok(None);
    };
    let Some(missing) = structured_merge::missing(*format, text, desired)? else {
        return Ok(None);
    };
    let names = secrets::deferred_names(&missing);
    if names.is_empty() {
        return Ok(None);
    }
    let mut filled = desired.to_string();
    for (name, value) in values.resolve_names(config, &names)? {
        filled = filled.replace(&secrets::deferred_text(&name), &value);
    }
    // the parse error would quote the filled text, secret values included
    structured_merge::contains(*format, "", &filled).map_err(|_| {
        jdx_err::err!(
            "[dotfiles].\"{}/{}\": the source is not valid once its secrets are filled in; \
             a value may need quoting or escaping",
            req.path_raw,
            req.id
        )
    })?;
    Ok(Some(filled))
}

/// the content a block should contain, resolved and rendered at most once
/// per check/apply cycle (templates may use exec())
fn desired_content(config: &Config, req: &EditRequest) -> Result<Option<String>> {
    let (source, template, comment) = match &req.op {
        EditOp::Block {
            source,
            template,
            comment,
        } => (source, template, Some(comment)),
        EditOp::Merge {
            source, template, ..
        } => (source, template, None),
        EditOp::Line { .. } => return Ok(None),
    };
    let id = &req.id;
    let raw = match source {
        BlockSource::Inline(s) => s.clone(),
        BlockSource::File(p) => file::read_to_string(p)?,
    };
    let content = if *template && req.op.fills_missing_only() {
        // `secret()` stays a placeholder: which keys the target lacks, and so
        // which secrets are needed, is only known once apply compares them
        render_source(config, req, &raw)?
    } else if *template {
        let mut tera = crate::tool_path::dotfile_tera(&req.base);
        let context = crate::host_context::dotfile_context(config, &req.origin.config);
        mise_util::tera::load_includes(&mut tera, &raw, &req.base)
            .and_then(|()| {
                crate::host::render_config_str(&mut tera, &raw, &context, &req.origin.config)
            })
            .map_err(|err| {
                jdx_err::err!(
                    "[dotfiles].\"{}/{}\": failed to render template: {}",
                    req.path_raw,
                    req.id,
                    mise_util::tera::error_chain(&err)
                )
            })?
    } else {
        raw
    };
    let Some(comment) = comment else {
        // the source is data, not a block: a trailing newline can be part of
        // a YAML block scalar, so keep it. Parse it now so a bad source is
        // reported before any entry is written, even when the target is
        // missing
        if let EditOp::Merge { format, .. } = &req.op {
            structured_merge::contains(*format, "", &content).map_err(|err| {
                let from = match source {
                    BlockSource::File(path) => format!(" {}", path.display()),
                    BlockSource::Inline(_) => String::new(),
                };
                jdx_err::err!(
                    "[dotfiles].\"{}/{}\": invalid merge source{from}: {err}",
                    req.path_raw,
                    req.id
                )
            })?;
        }
        return Ok(Some(content));
    };
    let content = content.trim_end_matches('\n').to_string();
    // a block containing its own marker lines would write a file that can't
    // be parsed back — refuse up front instead of corrupting on reapply
    for pat in [format!(">>> mise:{id} >>>"), format!("<<< mise:{id} <<<")] {
        if content.lines().any(|l| is_marker_line(l, &pat, comment)) {
            bail!(
                "[dotfiles].\"{}/{}\": block content may not contain its own marker lines",
                req.path_raw,
                req.id
            );
        }
    }
    Ok(Some(content))
}

/// Current state of one edit on this machine.
///
/// Note: comparing a template block against existing markers requires
/// rendering it, so this can run the template engine — including `exec()` —
/// from `mise dot status`. That's the same trust model as `[env]`
/// templates. Rendering only happens once every render-free outcome (symlink
/// target, missing file, absent or corrupted markers) has been ruled out,
/// and `--dry-run` skips template rendering entirely (see [`apply`]).
pub fn check(config: &Config, req: &EditRequest) -> Result<FileState> {
    let selected = if req.op.fills_missing_only() || req.op.prunes() {
        edits_from_config(config)?
    } else {
        vec![]
    };
    check_selected(config, req, &selected)
}

/// Inspect an edit after the earlier merges selected for this run.
pub fn check_selected(
    config: &Config,
    req: &EditRequest,
    selected: &[EditRequest],
) -> Result<FileState> {
    if let Some(p) = req.op.source_file()
        && !p.exists()
    {
        return Ok(FileState::SourceMissing);
    }
    match precheck(req)? {
        Some(EditCheck::State(state)) => Ok(state),
        Some(EditCheck::Blocked(reason)) => Ok(FileState::Differs(reason)),
        None => {
            let desired = desired_content(config, req)?;
            if let EditOp::Merge {
                format,
                missing_only: true,
                ..
            } = &req.op
            {
                // judged the way apply runs it: after the file's other merges
                let text =
                    projected_text(config, req, &file::read_to_string(&req.path)?, selected)?;
                let desired = desired.expect("resolved merge content");
                return Ok(
                    if structured_merge::missing(*format, &text, &desired)?.is_none() {
                        FileState::Applied
                    } else {
                        FileState::Differs("keys are missing".into())
                    },
                );
            }
            let state = block_state(req, desired.as_deref())?;
            if matches!(state, FileState::Applied)
                && let Some(desired) = desired.as_deref()
                && let Some(prune) = Prune::from_config(config, req, desired, selected)?
            {
                let pruned = prune.run(&file::read_to_string(&req.path)?)?;
                if !pruned.removed.is_empty() {
                    return Ok(FileState::Differs(format!(
                        "no longer in the source: {}",
                        pruned.removed.join(", ")
                    )));
                }
            }
            Ok(state)
        }
    }
}

/// A merge source rendered in this run.
type RenderedMerge<'a> = (&'a EditRequest, Format, String);

/// The keys a `prune = true` merge wrote and its source no longer sets, with
/// what decides whether they can go.
struct Prune {
    format: Format,
    /// every key the entry last wrote; once planned, only those to remove
    recorded: Vec<OwnedKey>,
    /// the source of the entry and of every other merge into the same file; a
    /// key any of them sets stays
    sources: Vec<String>,
    /// other merges into the file whose source this run does not read. A
    /// retired key may be one of theirs, so nothing is removed until an apply
    /// that reads them.
    unread: Vec<String>,
    /// a dry run does not render the template of another entry it lists, so
    /// what that entry sets is not known yet
    conditional: bool,
}

/// What pruning does to a target.
#[derive(Default)]
struct Planned {
    /// the text left, and the keys removed or given up
    pruned: Pruned,
    /// keys that would go, but wait for an apply that reads every other merge
    waiting: Vec<OwnedKey>,
}

impl Prune {
    /// `None` when `req` does not prune, or its source still sets every key it
    /// wrote. `others` are the config's edits. A template among them that is
    /// not in `rendered` is read only when it is one of `selected`, the
    /// entries the command looks at, and never rendered for a `dry_run`.
    fn new(
        config: &Config,
        req: &EditRequest,
        desired: &str,
        others: &[EditRequest],
        rendered: &[RenderedMerge<'_>],
        selected: &[EditRequest],
        dry_run: bool,
    ) -> Result<Option<Self>> {
        let Some((format, recorded)) = Self::recorded(req, desired)? else {
            return Ok(None);
        };
        let mut prune = Self {
            format,
            recorded,
            sources: vec![desired.to_string()],
            unread: vec![],
            conditional: false,
        };
        let is = |a: &EditRequest, b: &EditRequest| a.path == b.path && a.id == b.id;
        for other in others {
            let EditOp::Merge {
                format: other_format,
                ..
            } = &other.op
            else {
                continue;
            };
            if is(other, req) || !same_target(&other.path, &req.path) {
                continue;
            }
            let known = rendered.iter().find(|(known, ..)| is(known, other));
            let is_selected = selected.iter().any(|listed| is(listed, other));
            let source = if *other_format != format {
                None
            } else if let Some((.., source)) = known {
                Some(source.clone())
            } else if other.op.is_template() && dry_run && is_selected {
                prune.conditional = true;
                continue;
            } else if other.op.is_template() && !is_selected {
                None
            } else {
                // a source that cannot be read is reported by its own entry
                desired_content(config, other).ok().flatten()
            };
            match source {
                Some(source) => prune.sources.push(source),
                None => prune.unread.push(other.describe_op()),
            }
        }
        let retired = prune.retired()?;
        Ok((!retired.is_empty()).then_some(prune))
    }

    /// [`Self::new`] for a command that writes nothing and looks at the
    /// `selected` entries, so it finds what applying those would remove. The
    /// config is only read when a key is retired.
    fn from_config(
        config: &Config,
        req: &EditRequest,
        desired: &str,
        selected: &[EditRequest],
    ) -> Result<Option<Self>> {
        if Self::recorded(req, desired)?.is_none() {
            return Ok(None);
        }
        let others = edits_from_config(config)?;
        Self::new(config, req, desired, &others, &[], selected, false)
    }

    /// The record of an entry that prunes, when `desired` retires a key in it.
    fn recorded(req: &EditRequest, desired: &str) -> Result<Option<(Format, Vec<OwnedKey>)>> {
        let EditOp::Merge {
            format,
            prune: true,
            ..
        } = &req.op
        else {
            return Ok(None);
        };
        let recorded = merge_records::load(req);
        let retired = structured_merge::retired(*format, &recorded, &[desired])?;
        Ok((!retired.is_empty()).then_some((*format, recorded)))
    }

    fn sources(&self) -> Vec<&str> {
        self.sources.iter().map(String::as_str).collect()
    }

    fn retired(&self) -> Result<Vec<OwnedKey>> {
        structured_merge::retired(self.format, &self.recorded, &self.sources())
    }

    /// Decide on `text`, which already has the source merged in. From here on
    /// only the keys this removes can go, so a write removes no more than what
    /// was confirmed.
    fn plan(&mut self, text: &str) -> Result<Planned> {
        let planned = self.run_all(text)?;
        let (held, _) =
            structured_merge::compare(self.format, text, &self.recorded, &self.sources())?;
        self.recorded = held;
        Ok(planned)
    }

    fn run_all(&self, text: &str) -> Result<Planned> {
        if self.unread.is_empty() {
            return Ok(Planned {
                pruned: self.run(text)?,
                waiting: vec![],
            });
        }
        let (waiting, changed) =
            structured_merge::compare(self.format, text, &self.recorded, &self.sources())?;
        Ok(Planned {
            pruned: Pruned {
                text: text.to_string(),
                removed: vec![],
                changed: changed.iter().map(OwnedKey::display).collect(),
            },
            waiting,
        })
    }

    /// Take the retired keys out of `text`, which already has the source
    /// merged in.
    fn run(&self, text: &str) -> Result<Pruned> {
        if !self.unread.is_empty() {
            return Ok(Pruned {
                text: text.to_string(),
                ..Default::default()
            });
        }
        structured_merge::prune(self.format, text, &self.recorded, &self.sources())
    }

    /// Say what happened to the keys that left the source. The record drops
    /// all but the waiting ones next, so this is said once.
    fn report(&self, req: &EditRequest, planned: &Planned) {
        let path = req.path.display_user();
        let pruned = &planned.pruned;
        if !pruned.removed.is_empty() {
            info!("edits: removed {} from {path}", pruned.removed.join(", "));
        }
        if !pruned.changed.is_empty() {
            warn!(
                "edits: {} left the source of {} for {path}, but its value there is not known to be the one mise wrote, so it stays; remove it by hand if it is no longer needed",
                pruned.changed.join(", "),
                req.describe_op(),
            );
        }
        if !planned.waiting.is_empty() {
            let keys: Vec<_> = planned.waiting.iter().map(OwnedKey::display).collect();
            info!(
                "edits: {} left the source of {} for {path}; it stays until an apply that also includes {}",
                keys.join(", "),
                req.describe_op(),
                self.unread.join(", ")
            );
        }
    }
}

/// The text of `path`, empty when there is no such file.
fn current_text(path: &Path) -> Result<String> {
    if path.exists() {
        file::read_to_string(path)
    } else {
        Ok(String::new())
    }
}

/// The record of the keys `req` owns once it applied `desired`, with the
/// retired ones that are `waiting`, to commit after that. An entry that does
/// not prune has no record.
fn stage_record(
    req: &EditRequest,
    desired: &str,
    waiting: &[OwnedKey],
) -> Result<Option<merge_records::Staged>> {
    let EditOp::Merge { format, .. } = &req.op else {
        return Ok(None);
    };
    if !req.op.prunes() {
        merge_records::forget(req)?;
        return Ok(None);
    }
    let mut keys = structured_merge::owned_keys(*format, desired)?;
    keys.extend_from_slice(waiting);
    merge_records::stage(req, keys).map(Some)
}

/// The records to release when `requests` are unapplied: what the merges with
/// their targets and ids wrote, also those that they override in other loaded
/// config files. An entry of a group that is not selected is not unapplied.
pub fn records_of_edits(config: &Config, requests: &[EditRequest]) -> Result<Vec<PathBuf>> {
    let requests = requests
        .iter()
        .map(|req| (lexical_normalize(&req.path), req.id.as_str()))
        .collect::<HashSet<_>>();
    // the selection that `edits_from_config` applies to every config root
    let selection = crate::dotfile_groups::selection(&config.config_files());
    let selected =
        |group: Option<&str>| crate::dotfile_groups::group_selected(group, selection.as_deref());
    let picked = |merge: &DeclaredMerge| {
        requests.contains(&(lexical_normalize(&merge.target), merge.id.as_str()))
            && selected(merge.group.as_deref())
    };
    loaded_records(config, picked, |record| {
        requests.contains(&(record.target.clone(), record.id.as_str()))
            && selected(record.group.as_deref())
    })
}

/// The records to release when `groups` are unapplied: what their merges
/// wrote, also when the group has changed or is no longer declared.
pub fn records_of_groups(config: &Config, groups: &[String]) -> Result<Vec<PathBuf>> {
    let picked = |group: &Option<String>| group.as_ref().is_some_and(|name| groups.contains(name));
    loaded_records(
        config,
        |merge| picked(&merge.group),
        |record| picked(&record.group),
    )
}

/// The records of the loaded config files that `picked` accepts. One that
/// cannot be read is known by its path, which names its target, id and config
/// file: it is one of them when `declared` accepts every merge with these.
fn loaded_records(
    config: &Config,
    declared: impl Fn(&DeclaredMerge) -> bool,
    picked: impl Fn(&merge_records::MergeRecord) -> bool,
) -> Result<Vec<PathBuf>> {
    let configs = config
        .bootstrap_config_maps()
        .into_iter()
        .flatten()
        .map(|(path, _)| merge_records::config_identity(&path))
        .collect::<HashSet<_>>();
    let (ours, others): (Vec<_>, Vec<_>) = declared_merges(config).into_iter().partition(declared);
    let mut paths = ours
        .iter()
        .map(DeclaredMerge::record_path)
        .collect::<HashSet<_>>();
    // one file can declare the same target and id in a group and outside it
    for other in &others {
        paths.remove(&other.record_path());
    }
    let mut records = merge_records::list()?;
    records.retain(|(path, record)| match record {
        Some(record) => configs.contains(&record.config) && picked(record),
        None => paths.contains(path),
    });
    Ok(records.into_iter().map(|(path, _)| path).collect())
}

/// Stop owning the keys in `records`, so those that leave their sources later
/// stay. Any other record that cannot be read stays, with a warning: it may be
/// of an entry that is not unapplied. A `dry_run` prints them.
pub fn release_records(records: &[PathBuf], dry_run: bool) -> Result<()> {
    for (path, record) in merge_records::list()? {
        if record.is_none() && !records.contains(&path) {
            warn!(
                "edits: merge record {} cannot be read, so it stays; delete it if it is of a merge you unapplied, or a later apply with prune = true may remove keys mise no longer owns",
                path.display_user()
            );
        }
    }
    records
        .iter()
        .try_for_each(|path| merge_records::release(path, dry_run))
}

/// The merge edits of `groups`, whether or not they are selected.
pub fn merges_of_groups(config: &Config, groups: &[String]) -> Vec<EditRequest> {
    config
        .bootstrap_config_maps()
        .iter()
        .flat_map(crate::dotfile_groups::group_edits)
        .filter(|req| matches!(req.op, EditOp::Merge { .. }))
        .filter(|req| req.group.as_ref().is_some_and(|name| groups.contains(name)))
        .collect()
}

/// Forget what merges wrote that the loaded config files no longer declare.
pub fn forget_undeclared_keys(config: &Config) -> Result<()> {
    for merge in declared_merges(config) {
        merge_records::adopt_unidentified(&merge.target, &merge.id, &merge.config)?;
    }
    let (configs, declared) = declared_records(config);
    merge_records::forget_undeclared(&configs, &declared)
}

/// The loaded config files, and the record paths of the merges in them.
pub(crate) fn declared_records(config: &Config) -> (HashSet<PathBuf>, HashSet<PathBuf>) {
    let configs = config.bootstrap_config_maps().into_iter().flatten();
    let declared = declared_merges(config);
    (
        configs.map(|(path, _)| path).collect(),
        declared.iter().map(DeclaredMerge::record_path).collect(),
    )
}

/// A merge entry in one config file.
struct DeclaredMerge {
    target: PathBuf,
    id: String,
    config: PathBuf,
    group: Option<String>,
}

impl DeclaredMerge {
    fn record_path(&self) -> PathBuf {
        merge_records::record_path(&self.target, &self.id, &self.config)
    }
}

/// The merges in the loaded config files. An entry is declared while its key
/// is there, also when it is not valid, a more local file overrides it, or its
/// group is not selected.
fn declared_merges(config: &Config) -> Vec<DeclaredMerge> {
    let mut merges = vec![];
    for (path, cf) in config.bootstrap_config_maps().into_iter().flatten() {
        let mut tables = vec![];
        if let Some(dotfiles) = cf.dotfiles_config() {
            tables.push((None, dotfiles.0.into_iter().collect::<Vec<_>>()));
        }
        for (name, group) in cf.dotfile_groups_config().into_iter().flat_map(|g| g.0) {
            if let Some(entries) = group.get("entries").and_then(|entries| entries.as_table()) {
                tables.push((Some(name), entries.clone().into_iter().collect()));
            }
        }
        for (group, entries) in tables {
            for (key, value) in entries {
                if value.get("merge").is_some()
                    && let Some((path_raw, id)) = split_edit_key(&key)
                {
                    merges.push(DeclaredMerge {
                        target: file::replace_path(&path_raw),
                        id,
                        config: path.clone(),
                        group: group.clone(),
                    });
                }
            }
        }
    }
    merges
}

/// `text` as apply leaves it for a fill-only entry: enforced merges first,
/// then earlier defaults for the same file. Other entries see `text` unchanged.
fn projected_text(
    config: &Config,
    req: &EditRequest,
    text: &str,
    selected: &[EditRequest],
) -> Result<String> {
    if !req.op.fills_missing_only() {
        return Ok(text.to_string());
    }
    let mut text = text.to_string();
    let mut ordered = selected.iter().collect::<Vec<_>>();
    ordered.sort_by_key(|other| other.op.fills_missing_only());
    for other in ordered {
        let EditOp::Merge {
            format,
            missing_only,
            ..
        } = &other.op
        else {
            continue;
        };
        if other.path == req.path && other.id == req.id {
            break;
        }
        if !same_target(&other.path, &req.path) {
            continue;
        }
        if let Some(desired) = desired_content(config, other)? {
            if *missing_only {
                text = structured_merge::fill_missing(*format, &text, &desired)?;
            } else {
                text = structured_merge::merge(*format, &text, &desired)?;
            }
        }
    }
    Ok(text)
}

const SYMLINK_REASON: &str = "target is a symlink; edit the real file instead";
const MERGE_SYMLINK_REASON: &str = "target is a symlink; replace it with a copy of the real file before merging (the merge source may be trimmed to the owned keys only afterwards)";

/// a merge target that is a link to the merge's own source, as when the entry
/// used to be a `symlink`: the file behind it holds the application's state
fn links_to_merge_source(req: &EditRequest) -> bool {
    if !matches!(req.op, EditOp::Merge { .. }) {
        return false;
    }
    let Some(source) = req.op.source_file() else {
        return false;
    };
    matches!(
        (req.path.canonicalize(), source.canonicalize()),
        (Ok(target), Ok(source)) if target == source
    )
}

/// outcome of inspecting one edit: an ordinary state, or a condition mise
/// refuses to apply automatically (corrupted markers, symlink target)
enum EditCheck {
    State(FileState),
    Blocked(String),
}

/// everything that can be decided without rendered content: symlink targets,
/// file existence, marker integrity, and line presence. Returns Ok(None)
/// when the entry's markers exist and a content comparison (which may
/// require rendering) is still needed — callers must not render before this
/// has been consulted, so blocked entries never execute template code
fn precheck(req: &EditRequest) -> Result<Option<EditCheck>> {
    // as root, a link another user made in a parent directory would send the
    // edit wherever that user likes; the file behind it is not even read
    if let Some(reason) = crate::managed_files::untrusted_parent_as_root(&req.path)? {
        return Ok(Some(EditCheck::Blocked(reason)));
    }
    // edits write through symlinks into whatever they point at (often a
    // dotfile source) — surface that instead of silently doing it
    if req.path.is_symlink() {
        if links_to_merge_source(req) {
            return Ok(Some(EditCheck::State(FileState::Differs(
                "symlink to the merge source; apply replaces it with a copy".into(),
            ))));
        }
        return Ok(Some(EditCheck::Blocked(
            if matches!(req.op, EditOp::Merge { .. }) {
                MERGE_SYMLINK_REASON
            } else {
                SYMLINK_REASON
            }
            .into(),
        )));
    }
    if !req.path.exists() {
        return Ok(Some(EditCheck::State(FileState::Missing)));
    }
    let text = file::read_to_string(&req.path)?;
    match &req.op {
        EditOp::Block { comment, .. } => {
            match find_block(&text.lines().collect::<Vec<_>>(), &req.id, comment) {
                Err(reason) => Ok(Some(EditCheck::Blocked(reason))),
                Ok(None) => Ok(Some(EditCheck::State(FileState::Missing))),
                Ok(Some(_)) => Ok(None),
            }
        }
        // whether the owned keys are in place takes a parse of both sides
        EditOp::Merge { .. } => Ok(None),
        EditOp::Line { line, .. } => Ok(Some(EditCheck::State(
            if text
                .strip_prefix('\u{feff}')
                .unwrap_or(&text)
                .lines()
                .any(|candidate| candidate == line)
            {
                FileState::Applied
            } else {
                FileState::Missing
            },
        ))),
    }
}

/// content comparison for a block whose markers exist ([`precheck`]
/// returned None)
fn block_state(req: &EditRequest, desired: Option<&str>) -> Result<FileState> {
    let text = file::read_to_string(&req.path)?;
    let comment = match &req.op {
        EditOp::Block { comment, .. } => comment,
        EditOp::Merge {
            format,
            missing_only: true,
            ..
        } => {
            let desired = desired.expect("resolved merge content");
            return Ok(
                if structured_merge::missing(*format, &text, desired)?.is_none() {
                    FileState::Applied
                } else {
                    FileState::Differs("keys are missing".into())
                },
            );
        }
        EditOp::Merge { format, .. } => {
            let desired = desired.expect("resolved merge content");
            return Ok(if structured_merge::contains(*format, &text, desired)? {
                FileState::Applied
            } else {
                FileState::Differs("merged keys differ".into())
            });
        }
        EditOp::Line { .. } => unreachable!("only blocks and merges reach a content comparison"),
    };
    let id = &req.id;
    let lines: Vec<&str> = text.lines().collect();
    match find_block(&lines, id, comment) {
        Ok(Some((begin, end))) => {
            let current = lines[begin + 1..end].join("\n");
            if current == desired.expect("resolved block content") {
                Ok(FileState::Applied)
            } else {
                Ok(FileState::Differs("block content differs".into()))
            }
        }
        // precheck just vetted the markers; a race is a plain differs
        _ => Ok(FileState::Differs("markers changed during check".into())),
    }
}

/// Whether two edit targets are the same file under different names: equal
/// paths, existing files with the same identity (a hard link, or a case
/// variant on a case-insensitive volume), or missing files with the same name
/// in one directory reached by two spellings (a symlinked parent, say).
///
/// A missing file has no identity, so a case-only difference in its name is
/// not guessed at: whether the directory ignores case can't be learned without
/// writing to it. Once the first of two such entries has created the file, the
/// pair is compared by identity and a conflict between them is refused.
pub(crate) fn same_target(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    if let Some(same) = same_identity(a, b) {
        return same;
    }
    let (ancestor_a, tail_a) = split_existing(a);
    let (ancestor_b, tail_b) = split_existing(b);
    tail_a == tail_b
        && (ancestor_a == ancestor_b || same_identity(&ancestor_a, &ancestor_b).unwrap_or(false))
}

/// Whether two existing paths are one file, or `None` when either is missing.
/// On Unix this compares device and inode from `stat`, which opens nothing, so a
/// named pipe or another path that blocks on open cannot hang the check.
fn same_identity(a: &Path, b: &Path) -> Option<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let (a, b) = (std::fs::metadata(a).ok()?, std::fs::metadata(b).ok()?);
        Some(a.dev() == b.dev() && a.ino() == b.ino())
    }
    #[cfg(not(unix))]
    {
        same_file::is_same_file(a, b).ok()
    }
}

/// The nearest existing ancestor of `path` (or `path` itself) and the
/// components below it.
pub(crate) fn split_existing(path: &Path) -> (PathBuf, Vec<std::ffi::OsString>) {
    let mut existing = path;
    let mut tail = vec![];
    while !existing.exists() {
        let (Some(parent), Some(name)) = (existing.parent(), existing.file_name()) else {
            break;
        };
        tail.push(name.to_os_string());
        existing = parent;
    }
    tail.reverse();
    (existing.to_path_buf(), tail)
}

/// Two merge entries for one file that set the same key to different values
/// would each look unapplied after the other ran, so every apply would flip the
/// value back and forth. Refuse that instead of picking a winner. Every entry
/// this run applies is compared with the others it applies and with the
/// config's other entries for the file; entries this run leaves alone are not
/// compared with each other, since nothing here would write them.
fn merge_conflicts(applied: &[RenderedMerge<'_>], unapplied: &[RenderedMerge<'_>]) -> Vec<String> {
    let mut problems = vec![];
    for (i, first) in applied.iter().enumerate() {
        for second in applied[i + 1..].iter().chain(unapplied) {
            problems.extend(merge_conflict(first, second));
        }
    }
    problems
}

fn merge_conflict(
    (first, format, first_content): &RenderedMerge<'_>,
    (second, second_format, second_content): &RenderedMerge<'_>,
) -> Option<String> {
    if !same_target(&first.path, &second.path) || format != second_format {
        return None;
    }
    // a fill-only entry gives way to any value another entry sets
    if first.op.fills_missing_only() || second.op.fills_missing_only() {
        return None;
    }
    // unparseable sources were already reported by desired_content
    let keys = structured_merge::conflicts(*format, first_content, second_content).ok()?;
    (!keys.is_empty()).then(|| {
        format!(
            "  \"{}\": {} and {} set different values for {}",
            first.path_raw,
            first.describe_op(),
            second.describe_op(),
            keys.join(", ")
        )
    })
}

/// Merge entries that reach one file through different extensions (hard links
/// under a .json and a .yml name) cannot be merged consistently as both
/// formats, whatever their sources hold. The format comes from the extension,
/// so this needs no rendering and holds on dry runs and for templates too.
fn format_conflicts(requests: &[EditRequest], siblings: &[EditRequest]) -> Vec<String> {
    fn merges(reqs: &[EditRequest]) -> Vec<(&EditRequest, Format)> {
        reqs.iter()
            .filter_map(|req| match &req.op {
                EditOp::Merge { format, .. } => Some((req, *format)),
                _ => None,
            })
            .collect()
    }
    let applied = merges(requests);
    let others: Vec<_> = merges(siblings)
        .into_iter()
        .filter(|(sibling, _)| {
            !requests
                .iter()
                .any(|req| req.path == sibling.path && req.id == sibling.id)
        })
        .collect();
    let mut problems = vec![];
    for (i, (first, first_format)) in applied.iter().enumerate() {
        let candidates = applied[i + 1..]
            .iter()
            .map(|entry| (entry, false))
            .chain(others.iter().map(|entry| (entry, true)));
        for ((second, second_format), is_sibling) in candidates {
            if first_format == second_format || !same_target(&first.path, &second.path) {
                continue;
            }
            // only now, for a sibling that really shares the file, look at its
            // target: a blocked one (a symlink) cannot be written by that entry,
            // and a target this run never touches is never opened
            if is_sibling && !matches!(precheck(second), Ok(None | Some(EditCheck::State(_)))) {
                continue;
            }
            problems.push(format!(
                "  \"{}\": {} and {} merge into one file as different formats",
                first.path_raw,
                first.describe_op(),
                second.describe_op(),
            ));
        }
    }
    problems
}

/// The merge entries of `siblings` that this run is not applying but that
/// target a file this run merges into, so a conflict with them is caught too.
/// A template sibling is never rendered, since that could run `exec()` for an
/// entry nobody asked to apply. A conflict involving a template is therefore
/// found only when every entry in it is applied in the same run, not when one
/// of them is applied alone through a target filter. Entries whose target is
/// blocked are skipped as well.
fn unapplied_siblings<'a>(
    config: &Config,
    requests: &[EditRequest],
    siblings: &'a [EditRequest],
    merged: &[RenderedMerge<'_>],
) -> Vec<RenderedMerge<'a>> {
    let mut found = vec![];
    for sibling in siblings {
        let EditOp::Merge { format, .. } = &sibling.op else {
            continue;
        };
        if requests
            .iter()
            .any(|req| req.path == sibling.path && req.id == sibling.id)
            || !merged
                .iter()
                .any(|(req, ..)| same_target(&req.path, &sibling.path))
            || sibling.op.is_template()
            || !matches!(precheck(sibling), Ok(None | Some(EditCheck::State(_))))
        {
            continue;
        }
        // a sibling that cannot be rendered is reported when it is applied
        if let Ok(Some(content)) = desired_content(config, sibling) {
            found.push((sibling, *format, content));
        }
    }
    found
}

pub struct ApplyOpts {
    pub dry_run: bool,
    pub verbose: bool,
    pub yes: bool,
    /// bootstrap part these edits belong to, for the generation journal
    pub part: &'static str,
}

/// Apply all edits that aren't already in the desired state. Edits never
/// replace files, so there is no --force here — but corrupted markers and
/// symlink targets are reported as errors rather than guessed at. Returns
/// `false` when the user declines the confirmation prompt. The paths edited
/// are appended to `written` as each entry is applied, so a caller still
/// sees what changed when a later entry fails; nothing is appended on a dry
/// run.
pub fn apply(
    config: &Config,
    requests: &[EditRequest],
    opts: &ApplyOpts,
    secrets: &SecretValues,
    written: &mut Vec<PathBuf>,
) -> Result<bool> {
    let mut todo: Vec<(&EditRequest, Option<String>)> = vec![];
    // fill-only entries that look applied against the file as it is now; another
    // merge applied in this run may still make their defaults needed
    let mut deferred: Vec<(&EditRequest, Option<String>)> = vec![];
    let mut problems = vec![];
    // other merge entries in the config, so applying one entry through a target
    // filter still sees a sibling that sets the same key differently
    let siblings = if requests
        .iter()
        .any(|req| matches!(req.op, EditOp::Merge { .. }))
    {
        match edits_from_config(config) {
            // without the other entries, a key one of them sets could be removed
            Err(err) if requests.iter().any(|req| req.op.prunes()) => return Err(err),
            siblings => siblings.unwrap_or_default(),
        }
    } else {
        vec![]
    };
    // every merge source rendered this run, for the cross-entry conflict check
    let mut merged: Vec<RenderedMerge<'_>> = vec![];
    for req in requests {
        if let Some(p) = req.op.source_file()
            && !p.exists()
        {
            problems.push(format!(
                "  \"{}\" ({}): source does not exist: {}",
                req.path_raw,
                req.describe_op(),
                p.display_user()
            ));
            continue;
        }
        // a render or check failure on one entry must not hide problems
        // with the others — keep evaluating, like status does. Render-free
        // outcomes (symlink target, marker integrity, line presence) are
        // decided first so blocked or already-applied entries never execute
        // template code
        let pre = match precheck(req) {
            Ok(pre) => pre,
            Err(err) => {
                problems.push(format!(
                    "  \"{}\" ({}): {err}",
                    req.path_raw,
                    req.describe_op()
                ));
                continue;
            }
        };
        match &pre {
            Some(EditCheck::Blocked(reason)) => {
                problems.push(format!(
                    "  \"{}\" ({}): {reason}",
                    req.path_raw,
                    req.describe_op()
                ));
                continue;
            }
            Some(EditCheck::State(FileState::Applied)) => continue,
            _ => {}
        }
        // rendering can run exec() — a dry run must not execute anything,
        // so template blocks are listed without computing their content
        // (same policy as template file entries)
        if opts.dry_run && req.op.is_template() {
            todo.push((req, None));
            continue;
        }
        let desired = match desired_content(config, req) {
            Ok(desired) => desired,
            // already carries the entry's context
            Err(err) => {
                problems.push(format!("  {err}"));
                continue;
            }
        };
        if let (EditOp::Merge { format, .. }, Some(content)) = (&req.op, &desired) {
            merged.push((req, *format, content.clone()));
        }
        match pre {
            // markers exist: compare content to see if anything would change
            None => match block_state(req, desired.as_deref()) {
                Ok(FileState::Applied) => {
                    if req.op.fills_missing_only() {
                        deferred.push((req, desired));
                    }
                    continue;
                }
                Ok(_) => todo.push((req, desired)),
                Err(err) => {
                    problems.push(format!(
                        "  \"{}\" ({}): {err}",
                        req.path_raw,
                        req.describe_op()
                    ));
                    continue;
                }
            },
            // missing — needs applying
            Some(_) => todo.push((req, desired)),
        }
    }
    // an enforced merge can replace a value with a table, or recreate a key, so
    // a fill-only entry on the same file is reconsidered after it
    for (req, desired) in deferred {
        if todo.iter().any(|(other, _)| {
            matches!(other.op, EditOp::Merge { .. })
                && !other.op.fills_missing_only()
                && same_target(&other.path, &req.path)
        }) {
            todo.push((req, desired));
        }
    }
    // keys that left the source of a `prune = true` entry. An entry with none
    // to remove, and nothing else to change, still has its record to update
    let mut prunes: Vec<(&EditRequest, Prune, Planned)> = vec![];
    for (req, _, desired) in &merged {
        let prune = Prune::new(
            config,
            req,
            desired,
            &siblings,
            &merged,
            if opts.dry_run { requests } else { &[] },
            opts.dry_run,
        );
        let planned = prune.and_then(|prune| {
            let Some(mut prune) = prune else {
                return Ok(None);
            };
            let text = if req.path.exists() {
                file::read_to_string(&req.path)?
            } else {
                String::new()
            };
            let planned = prune.plan(&apply_to_string(req, Some(desired), None, &text)?)?;
            Ok(Some((prune, planned)))
        });
        match planned {
            Ok(Some((prune, planned))) => {
                if !planned.pruned.removed.is_empty()
                    && !todo.iter().any(|(r, _)| std::ptr::eq(*r, *req))
                {
                    todo.push((req, Some(desired.clone())));
                }
                prunes.push((req, prune, planned));
            }
            Ok(None) => {}
            Err(err) => problems.push(format!(
                "  \"{}\" ({}): {err}",
                req.path_raw,
                req.describe_op()
            )),
        }
    }
    let pruned_by = |req: &EditRequest| {
        prunes
            .iter()
            .find(|(r, ..)| std::ptr::eq(*r, req))
            .map(|(_, prune, planned)| (prune, planned))
    };
    // defaults go in after the values other entries set
    todo.sort_by_key(|(req, _)| req.op.fills_missing_only());
    let unapplied = unapplied_siblings(config, requests, &siblings, &merged);
    problems.extend(merge_conflicts(&merged, &unapplied));
    problems.extend(format_conflicts(requests, &siblings));
    problems.extend(permission_conflicts(requests, &siblings));
    if !problems.is_empty() {
        bail!(
            "edits: cannot apply these entries, fix them manually:\n{}",
            problems.join("\n")
        );
    }
    // the entries this run leaves as they are: their keys are in place, so they
    // are recorded as owned too
    let record_unchanged = || -> Result<()> {
        for (req, _, desired) in &merged {
            if todo.iter().any(|(r, _)| std::ptr::eq(*r, *req)) {
                continue;
            }
            let waiting = match pruned_by(req) {
                Some((prune, planned)) => {
                    prune.report(req, planned);
                    planned.waiting.as_slice()
                }
                None => &[],
            };
            if let Some(record) = stage_record(req, desired, waiting)? {
                record.commit();
            }
        }
        Ok(())
    };
    if todo.is_empty() {
        if !opts.dry_run {
            record_unchanged()?;
        }
        info!("edits: all edits are applied");
        return Ok(true);
    }
    if opts.dry_run {
        for (req, desired) in &todo {
            // template state wasn't computed (no rendering on dry runs), so
            // the entry may already be converged
            let conditional = desired.is_none() && req.op.is_template();
            let suffix = if conditional { " (if changed)" } else { "" };
            miseprintln!(
                "edit {} ({}){suffix}",
                req.path.display_user(),
                req.describe_op()
            );
            if opts.verbose && !conditional {
                miseprintln!("  desired {}", req.describe_op());
            }
            if let Some((prune, planned)) = pruned_by(req) {
                let suffix = if prune.conditional {
                    " (unless another entry sets it)"
                } else {
                    ""
                };
                for key in &planned.pruned.removed {
                    miseprintln!("  remove {key}{suffix}");
                }
            }
        }
        return Ok(true);
    }
    if prompt::should_ask(opts.yes) {
        let list = todo
            .iter()
            .map(|(r, _)| {
                let removes = pruned_by(r)
                    .map(|(_, planned)| &planned.pruned.removed)
                    .filter(|removed| !removed.is_empty())
                    .map(|removed| format!(", removing {}", removed.join(", ")))
                    .unwrap_or_default();
                format!("{} ({}{removes})", r.path_raw, r.describe_op())
            })
            .collect::<Vec<_>>()
            .join(", ");
        if !prompt::confirm(format!("edits: apply {list}?"))?.is_yes() {
            info!("edits: skipped");
            return Ok(false);
        }
    }
    record_unchanged()?;
    let candidates = todo
        .iter()
        .map(|(req, _)| *req)
        .chain(siblings.iter())
        .collect::<Vec<_>>();
    // files this run created owner-only that still wait for their mode: a
    // file gets it with the last merge that writes it, since a read-only mode
    // would stop the next merge, and inside that merge's journal entry, so
    // recovery sees the state it recorded
    let mut waiting: Vec<(PathBuf, u32)> = vec![];
    let applied = (|| -> Result<()> {
        for (i, (req, desired)) in todo.iter().enumerate() {
            // the prompt, templates and earlier entries ran since planning
            // vetted the path; root looks again before it reads the file, and
            // before the journal opens, so a refusal leaves nothing to recover
            crate::managed_files::refuse_untrusted_parent_as_root(&req.path)?;
            // a fill-only template asks for the secrets of the keys it adds, and
            // only those, once the file as earlier entries left it is known.
            // This comes before the journal, so a secret that cannot be read
            // leaves nothing to recover
            let plan = pruned_by(req);
            let prune = plan.map(|(prune, _)| prune);
            // of the keys planned to go, those the file as it is now lets go
            let mut planned = Planned::default();
            let mut before = String::new();
            let with_secrets = match desired.as_deref() {
                Some(desired) => {
                    before = current_text(&req.path)?;
                    if let Some((prune, earlier)) = plan {
                        let merged = apply_to_string(req, Some(desired), None, &before)?;
                        planned = prune.run_all(&merged)?;
                        planned
                            .pruned
                            .changed
                            .extend(earlier.pruned.changed.iter().cloned());
                    }
                    source_with_secrets(config, req, desired, &before, secrets)?
                }
                None => None,
            };
            let desired = with_secrets.as_deref().or(desired.as_deref());
            let record = match desired {
                Some(desired) => stage_record(req, desired, &planned.waiting)?,
                None => None,
            };
            let changed = (|| -> Result<()> {
                let pending =
                    journal::begin_changes_with(opts.part, &req.path_raw, edit_paths(&req.path))?;
                let mode = creation_mode(&candidates, &req.path);
                if apply_one(req, desired, prune, mode, written)?
                    && let Some(mode) = mode
                {
                    waiting.push((req.path.clone(), mode));
                }
                let last = !todo[i + 1..]
                    .iter()
                    .any(|(later, _)| same_target(&later.path, &req.path));
                if last
                    && let Some(at) = waiting
                        .iter()
                        .position(|(path, _)| same_target(path, &req.path))
                {
                    let (path, mode) = waiting.remove(at);
                    set_created_mode(&path, mode)?;
                }
                journal::commit_changes(pending);
                Ok(())
            })();
            if let Err(err) = changed {
                if let Some(record) = record
                    && current_text(&req.path).is_ok_and(|text| text == before)
                {
                    record.restore();
                }
                return Err(err);
            }
            if let Some(prune) = prune {
                prune.report(req, &planned);
            }
            if let Some(record) = record {
                record.commit();
            }
        }
        Ok(())
    })();
    // after a failure, a file left behind is not stuck owner-only; every file
    // is tried, and the apply error is the one reported
    let mut mode_error = None;
    for (path, mode) in &waiting {
        if let Err(err) = set_created_mode(path, *mode) {
            mode_error.get_or_insert(err);
        }
    }
    applied?;
    if let Some(err) = mode_error {
        return Err(err);
    }
    let applied = todo
        .iter()
        .map(|(r, _)| format!("{} ({})", r.path_raw, r.describe_op()))
        .collect::<Vec<_>>()
        .join(", ");
    info!("edits: applied {applied}");
    Ok(true)
}

/// Print unified patches for the changes required to converge edit entries.
/// Template blocks are rendered because an exact diff requires their desired
/// content, matching the trust and execution semantics of dotfiles status.
pub fn print_diffs(config: &Config, requests: &[EditRequest]) -> Result<()> {
    let mut changed = false;
    let mut problems = vec![];
    for req in requests {
        if let Some(path) = req.op.source_file()
            && !path.exists()
        {
            miseprintln!(
                "{} ({}): source missing: {}",
                req.path.display_user(),
                req.describe_op(),
                path.display_user()
            );
            changed = true;
            continue;
        }
        let pre = match precheck(req) {
            Ok(Some(EditCheck::Blocked(reason))) => {
                problems.push(format!(
                    "  \"{}\" ({}): {reason}",
                    req.path_raw,
                    req.describe_op()
                ));
                continue;
            }
            Ok(pre) => pre,
            Err(err) => {
                problems.push(format!(
                    "  \"{}\" ({}): {err}",
                    req.path_raw,
                    req.describe_op()
                ));
                continue;
            }
        };
        if matches!(&pre, Some(EditCheck::State(FileState::Applied))) {
            continue;
        }
        let desired = match desired_content(config, req) {
            Ok(desired) => desired,
            Err(err) => {
                problems.push(format!("  {err}"));
                continue;
            }
        };
        let prune = match desired
            .as_deref()
            .map(|desired| Prune::from_config(config, req, desired, requests))
        {
            Some(Ok(prune)) => prune,
            None => None,
            Some(Err(err)) => {
                problems.push(format!(
                    "  \"{}\" ({}): {err}",
                    req.path_raw,
                    req.describe_op()
                ));
                continue;
            }
        };
        if pre.is_none() && !req.op.fills_missing_only() {
            match block_state(req, desired.as_deref()) {
                // nothing left to compare unless keys may have to go
                Ok(FileState::Applied) if prune.is_none() => continue,
                Ok(_) => {}
                Err(err) => {
                    problems.push(format!(
                        "  \"{}\" ({}): {err}",
                        req.path_raw,
                        req.describe_op()
                    ));
                    continue;
                }
            }
        }
        let current = if req.path.exists() {
            match file::read_to_string(&req.path) {
                Ok(current) => current,
                Err(err) => {
                    problems.push(format!(
                        "  \"{}\" ({}): {err}",
                        req.path_raw,
                        req.describe_op()
                    ));
                    continue;
                }
            }
        } else {
            String::new()
        };
        // a fill-only entry is shown against the file after its other merges
        let current = match projected_text(config, req, &current, requests) {
            Ok(current) => current,
            Err(err) => {
                problems.push(format!(
                    "  \"{}\" ({}): {err}",
                    req.path_raw,
                    req.describe_op()
                ));
                continue;
            }
        };
        let output = match apply_to_string(req, desired.as_deref(), prune.as_ref(), &current) {
            Ok(output) => output,
            Err(err) => {
                problems.push(format!(
                    "  \"{}\" ({}): {err}",
                    req.path_raw,
                    req.describe_op()
                ));
                continue;
            }
        };
        if current == output {
            continue;
        }
        changed = true;
        miseprintln!(
            "edit differs: {} ({})",
            req.path.display_user(),
            req.describe_op()
        );
        let mut opts = diffy::DiffOptions::new();
        opts.set_original_filename(format!("{} (current)", req.path.display_user()))
            .set_modified_filename(format!(
                "{} (desired: {})",
                req.path.display_user(),
                req.describe_op()
            ));
        let current = config.redact(&current);
        let output = config.redact(&output);
        let patch = opts.create_patch(&current, &output);
        miseprint!("{}", diffy::PatchFormatter::new().fmt_patch(&patch))?;
    }
    if !problems.is_empty() {
        bail!(
            "edits: cannot diff these entries, fix them manually:\n{}",
            problems.join("\n")
        );
    }
    if !changed {
        info!("edits: all edits are applied");
    }
    Ok(())
}

pub struct UnapplyOpts {
    pub dry_run: bool,
    pub verbose: bool,
    /// plain line edits have no ownership marker, so removing them requires
    /// explicit confirmation that the configured line should be removed
    pub force: bool,
    pub yes: bool,
}

pub struct UnapplyPlan<'a> {
    req: &'a EditRequest,
    /// Exact target contents observed during planning. Template functions run
    /// before execution, so selected edits must still have this same state.
    text: String,
}

/// Remove marker-delimited blocks and, with `--force`, exact line edits.
/// Block markers are their ownership record. A plain line may have existed
/// before apply, so stateless unapply refuses to guess without `--force`.
pub fn plan_unapply<'a>(
    requests: &'a [EditRequest],
    opts: &UnapplyOpts,
) -> Result<Vec<UnapplyPlan<'a>>> {
    let mut todo = vec![];
    let mut problems = vec![];
    let mut seen_lines = indexmap::IndexSet::new();
    for req in requests {
        // merged keys carry no ownership record and may have been changed by
        // the application since, so they stay put; the target is never read
        if matches!(req.op, EditOp::Merge { .. }) {
            continue;
        }
        // as root, a parent link another user made is never followed
        let blocked = match crate::managed_files::untrusted_parent_as_root(&req.path) {
            Ok(None) if req.path.is_symlink() => Some(SYMLINK_REASON.to_string()),
            Ok(reason) => reason,
            Err(err) => Some(err.to_string()),
        };
        if let Some(reason) = blocked {
            problems.push(format!(
                "  \"{}\" ({}): {reason}",
                req.path_raw,
                req.describe_op()
            ));
            continue;
        }
        if !req.path.exists() {
            continue;
        }
        let text = match file::read_to_string(&req.path) {
            Ok(text) => text,
            Err(err) => {
                problems.push(format!(
                    "  \"{}\" ({}): {err}",
                    req.path_raw,
                    req.describe_op()
                ));
                continue;
            }
        };
        let lines = text
            .strip_prefix('\u{feff}')
            .unwrap_or(&text)
            .lines()
            .collect::<Vec<_>>();
        match &req.op {
            EditOp::Block { comment, .. } => match find_block(&lines, &req.id, comment) {
                Ok(Some(_)) => todo.push(UnapplyPlan { req, text }),
                Ok(None) => {}
                Err(reason) => problems.push(format!(
                    "  \"{}\" ({}): {reason}, fix the file manually",
                    req.path_raw,
                    req.describe_op()
                )),
            },
            EditOp::Line { line, .. } if lines.contains(&line.as_str()) => {
                if !opts.force {
                    problems.push(format!(
                        "  \"{}\" ({}): line edits have no ownership marker; use --force to remove the line",
                        req.path_raw,
                        req.describe_op()
                    ));
                } else if seen_lines.insert((req.path.clone(), line.clone())) {
                    // Two ids with the same line converge to one applied line
                    // and therefore produce one unapply action.
                    todo.push(UnapplyPlan { req, text });
                }
            }
            EditOp::Line { .. } | EditOp::Merge { .. } => {}
        }
    }
    if !problems.is_empty() {
        bail!(
            "edits: cannot unapply these entries:\n{}",
            problems.join("\n")
        );
    }
    Ok(todo)
}

/// Ensure template functions or another concurrent actor did not invalidate
/// any edit ownership checks performed during planning.
pub fn validate_unapply(todo: &[UnapplyPlan<'_>]) -> Result<()> {
    let mut checked = indexmap::IndexSet::new();
    let mut problems = vec![];
    for plan in todo {
        if !checked.insert(plan.req.path.clone()) {
            continue;
        }
        let result = if plan.req.path.is_symlink() {
            Err(jdx_err::err!("{SYMLINK_REASON}"))
        } else {
            file::read_to_string(&plan.req.path).and_then(|text| {
                if text == plan.text {
                    Ok(())
                } else {
                    bail!("target changed after unapply planning")
                }
            })
        };
        if let Err(err) = result {
            problems.push(format!(
                "  \"{}\" ({}): {err}",
                plan.req.path_raw,
                plan.req.describe_op()
            ));
        }
    }
    if !problems.is_empty() {
        bail!(
            "edits: cannot unapply these entries:\n{}",
            problems.join("\n")
        );
    }
    Ok(())
}

pub fn execute_unapply(todo: &[UnapplyPlan<'_>], opts: &UnapplyOpts) -> Result<()> {
    if todo.is_empty() {
        info!("edits: all edits are unapplied");
        return Ok(());
    }
    if opts.dry_run {
        for plan in todo {
            miseprintln!(
                "remove edit {} ({})",
                plan.req.path.display_user(),
                plan.req.describe_op()
            );
            if opts.verbose {
                miseprintln!("  preserve all content outside the managed edit");
            }
        }
        return Ok(());
    }
    if prompt::should_ask(opts.yes) {
        let list = todo
            .iter()
            .map(|plan| format!("{} ({})", plan.req.path_raw, plan.req.describe_op()))
            .collect::<Vec<_>>()
            .join(", ");
        if !prompt::confirm(format!("edits: unapply {list}?"))?.is_yes() {
            info!("edits: skipped");
            return Ok(());
        }
    }
    for plan in todo {
        crate::managed_files::refuse_untrusted_parent_as_root(&plan.req.path)?;
        let pending =
            journal::begin_changes("dotfiles", &plan.req.path_raw, [plan.req.path.clone()])?;
        unapply_one(plan.req)?;
        journal::commit_changes(pending);
    }
    crate::history::journal::note(format!(
        "edits: unapplied {}",
        todo.iter()
            .map(|plan| format!("{} ({})", plan.req.path_raw, plan.req.describe_op()))
            .collect::<Vec<_>>()
            .join(", ")
    ));
    info!(
        "edits: unapplied {}",
        todo.iter()
            .map(|plan| format!("{} ({})", plan.req.path_raw, plan.req.describe_op()))
            .collect::<Vec<_>>()
            .join(", ")
    );
    Ok(())
}

fn unapply_one(req: &EditRequest) -> Result<()> {
    let text = file::read_to_string(&req.path)?;
    let lines = text_lines(&text);
    let remove = match &req.op {
        EditOp::Block { comment, .. } => {
            let refs = lines.iter().map(|line| line.content).collect::<Vec<_>>();
            match find_block(&refs, &req.id, comment) {
                Ok(Some((begin, end))) => lines[begin].start..lines[end].end,
                Ok(None) => return Ok(()),
                Err(reason) => bail!(
                    "edits: \"{}\": {reason}, fix the file manually",
                    req.path_raw
                ),
            }
        }
        EditOp::Merge { .. } => return Ok(()),
        EditOp::Line { line, position } => {
            // Use the occurrence nearest the configured insertion edge as the
            // best stateless approximation of the line mise added.
            let found = match position {
                LinePosition::Prepend => lines.iter().find(|candidate| candidate.content == line),
                LinePosition::Append => lines.iter().rfind(|candidate| candidate.content == line),
            };
            if let Some(found) = found {
                found.start..found.end
            } else {
                return Ok(());
            }
        }
    };
    let mut out = text;
    out.replace_range(remove, "");
    file::write(&req.path, out)?;
    Ok(())
}

struct TextLine<'a> {
    content: &'a str,
    start: usize,
    end: usize,
}

/// Logical lines plus their exact byte spans, including CRLF/LF terminators.
/// Edit removal uses the spans so bytes outside the removed edit are preserved.
fn text_lines(text: &str) -> Vec<TextLine<'_>> {
    let mut offset = 0;
    text.split_inclusive('\n')
        .map(|raw| {
            let mut start = offset;
            offset += raw.len();
            let content = raw.strip_suffix('\n').unwrap_or(raw);
            let mut content = content.strip_suffix('\r').unwrap_or(content);
            if start == 0
                && let Some(without_bom) = content.strip_prefix('\u{feff}')
            {
                start += '\u{feff}'.len_utf8();
                content = without_bom;
            }
            TextLine {
                content,
                start,
                end: offset,
            }
        })
        .collect()
}

/// Simulate applying an edit to in-memory text for bootstrap dry-run config
/// discovery. Template edits are intentionally not rendered during dry-runs
/// because rendering may execute user commands.
pub fn apply_dry_run_to_string(
    config: &Config,
    req: &EditRequest,
    text: &str,
) -> Result<Option<String>> {
    if req.op.is_template() {
        return Ok(None);
    }
    let desired = desired_content(config, req)?;
    let prune = match desired.as_deref() {
        // the template of another entry is not rendered here either
        Some(desired) => Prune::from_config(config, req, desired, &[])?,
        None => None,
    };
    apply_to_string(req, desired.as_deref(), prune.as_ref(), text).map(Some)
}

/// The paths an edit may create or change: the file itself, captured whole,
/// preceded by any ancestors `apply_one` will have to create.
fn edit_paths(path: &Path) -> Vec<(PathBuf, Capture)> {
    let mut paths: Vec<(PathBuf, Capture)> = crate::files::missing_ancestors(path)
        .into_iter()
        .map(|dir| (dir, Capture::Shallow))
        .collect();
    paths.push((path.to_path_buf(), Capture::Full));
    paths
}

/// Write one edit, appending its path to `written` at the point the file is
/// first mutated. An existing file is truncated in place (preserving its
/// permissions), so it is recorded once it has been opened for truncation:
/// an open that fails (a read-only file or filesystem) changes nothing and
/// records nothing, while a write that fails after it still leaves the file
/// changed — the journal preimage is only restored by a later recovery run.
/// A new file is recorded once it exists, even if the write that created it
/// then failed.
fn apply_one(
    req: &EditRequest,
    desired: Option<&str>,
    prune: Option<&Prune>,
    create_mode: Option<u32>,
    written: &mut Vec<PathBuf>,
) -> Result<bool> {
    use std::io::Write;
    debug!("edits: {} ({})", req.path.display_user(), req.describe_op());
    if let Some(parent) = req.path.parent() {
        file::create_dir_all(parent)?;
    }
    // switching from `symlink`: keep what the link points at as a regular file
    // before merging, so trimming the source afterwards loses nothing
    let replaced_link = matches!(req.op, EditOp::Merge { .. })
        && req.path.is_symlink()
        && links_to_merge_source(req);
    if replaced_link {
        // prepare the whole copy beside the link in an exclusively created
        // temp file (std::fs::copy gives it the source's mode), then rename it
        // over the link, so a failure leaves the link in place
        let dir = req.path.parent().unwrap_or(Path::new("."));
        let tmp = tempfile::NamedTempFile::new_in(dir)
            .wrap_err_with(|| format!("failed to replace symlink: {}", req.path.display_user()))?;
        std::fs::copy(&req.path, tmp.path())
            .wrap_err_with(|| format!("failed to replace symlink: {}", req.path.display_user()))?;
        // the copy is the raw source, which a template may leave unparseable;
        // fail before the link is gone rather than after
        apply_to_string(req, desired, prune, &file::read_to_string(tmp.path())?)?;
        // a read-only source (a Nix store file, `chmod -w`) must not leave a
        // copy the merge cannot write
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(tmp.path())?.permissions();
            perms.set_mode(perms.mode() | 0o200);
            std::fs::set_permissions(tmp.path(), perms)?;
        }
        #[cfg(windows)]
        {
            use std::os::windows::{ffi::OsStrExt, fs::MetadataExt};
            use windows_sys::Win32::Storage::FileSystem::{
                FILE_ATTRIBUTE_READONLY, SetFileAttributesW,
            };
            let path = std::fs::canonicalize(tmp.path())?;
            let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
            let attributes = std::fs::metadata(tmp.path())?.file_attributes();
            if unsafe { SetFileAttributesW(wide.as_ptr(), attributes & !FILE_ATTRIBUTE_READONLY) }
                == 0
            {
                return Err(std::io::Error::last_os_error().into());
            }
        }
        tmp.persist(&req.path)
            .map_err(|err| err.error)
            .wrap_err_with(|| format!("failed to replace symlink: {}", req.path.display_user()))?;
    }
    let existed = req.path.exists();
    let text = if existed {
        file::read_to_string(&req.path)?
    } else {
        String::new()
    };
    let out = apply_to_string(req, desired, prune, &text)?;
    // a placeholder must never reach the file as if it were the secret
    if req.op.is_template() && secrets::has_deferred(&out) && !secrets::has_deferred(&text) {
        bail!(
            "[dotfiles].\"{}/{}\": a secret placeholder was left in the merged file, not writing it",
            req.path_raw,
            req.id
        );
    }
    // a fill-only entry reconsidered after another merge may have nothing left to add
    if existed && req.op.fills_missing_only() && out == text {
        // a replaced link still changed the path, which reload commands key on
        if replaced_link {
            written.push(req.path.clone());
        }
        return Ok(false);
    }
    let failed = || format!("failed write: {}", req.path.display_user());
    if existed {
        let mut target = std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&req.path)
            .wrap_err_with(failed)?;
        written.push(req.path.clone());
        target.write_all(out.as_bytes()).wrap_err_with(failed)?;
    } else {
        crate::files::create_recorded(&req.path, written, || {
            // a file that will get a mode starts owner-only, so its content is
            // never readable by others while it is written; `apply` sets the
            // final mode once every merge for the file is done
            #[cfg(unix)]
            if create_mode.is_some() {
                return write_new_private(&req.path, &out);
            }
            file::write(&req.path, &out)
        })?;
    }
    Ok(!existed && create_mode.is_some())
}

/// Give a file this run created its declared `mode` (Unix only).
fn set_created_mode(path: &Path, mode: u32) -> Result<()> {
    #[cfg(unix)]
    crate::files::set_mode(path, mode)?;
    #[cfg(not(unix))]
    let _ = (path, mode);
    Ok(())
}

/// Create `path`, which must not exist, readable and writable by its owner
/// only, and write `text` to it.
#[cfg(unix)]
fn write_new_private(path: &Path, text: &str) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let failed = || format!("failed write: {}", path.display_user());
    let mut target = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .wrap_err_with(failed)?;
    if let Err(err) = target.write_all(text.as_bytes()) {
        // a half-written file would look like an existing target on the next
        // apply and never get its mode
        drop(target);
        let _ = std::fs::remove_file(path);
        return Err(err).wrap_err_with(failed);
    }
    Ok(())
}

/// The mode a merge-created `path` gets: the `permissions` of the merge
/// entries declared for it, which `apply` has already checked agree.
fn creation_mode(candidates: &[&EditRequest], path: &Path) -> Option<u32> {
    candidates.iter().find_map(|req| match &req.op {
        EditOp::Merge { permissions, .. } if same_target(&req.path, path) => *permissions,
        _ => None,
    })
}

/// Merge entries for one file that declare different `permissions`: which
/// one a created file gets would depend on which entries a run applies and in
/// what order. Siblings are checked too, so selecting one entry cannot skip it.
fn permission_conflicts(requests: &[EditRequest], siblings: &[EditRequest]) -> Vec<String> {
    let declared = requests
        .iter()
        .map(|req| (req, true))
        .chain(siblings.iter().map(|req| (req, false)))
        .filter_map(|(req, selected)| match &req.op {
            EditOp::Merge {
                permissions: Some(mode),
                ..
            } => Some((req, *mode, selected)),
            _ => None,
        })
        .collect::<Vec<_>>();
    let mut problems: Vec<String> = vec![];
    for (i, (first, a, first_selected)) in declared.iter().enumerate() {
        for (second, b, second_selected) in &declared[i + 1..] {
            // an entry this run does not select only matters next to one it does
            if (*first_selected || *second_selected)
                && a != b
                && same_target(&first.path, &second.path)
            {
                let problem = format!(
                    "  \"{}\": {} and {} declare different permissions ({a:04o} and {b:04o})",
                    first.path_raw,
                    first.describe_op(),
                    second.describe_op()
                );
                if !problems.contains(&problem) {
                    problems.push(problem);
                }
            }
        }
    }
    problems
}

/// Put `body` between the marker comments for `id` in `text`: replace the
/// block when its markers are there, append it when they are not. `label`
/// names the file in the error for corrupted markers.
pub(crate) fn splice_block(
    text: &str,
    comment: &str,
    id: &str,
    body: &str,
    label: &str,
) -> Result<String> {
    let mut lines: Vec<String> = text.lines().map(|l| l.to_string()).collect();
    let mut block = vec![begin_marker(comment, id)];
    // a body of "" means an empty block, not a blank line
    if !body.is_empty() {
        block.extend(body.lines().map(|l| l.to_string()));
    }
    block.push(end_marker(comment, id));
    match find_block(
        &lines.iter().map(|l| l.as_str()).collect::<Vec<_>>(),
        id,
        comment,
    ) {
        // markers are rewritten too, so a changed comment style or
        // marker wording converges on reapply
        Ok(Some((begin, end))) => {
            lines.splice(begin..=end, block);
        }
        Ok(None) => lines.extend(block),
        Err(reason) => bail!("edits: \"{label}\": {reason}, fix the file manually"),
    }
    // a CRLF file stays CRLF, so lines outside the block are not rewritten
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut out = lines.join(eol);
    out.push_str(eol);
    Ok(out)
}

/// `text` with the edit applied, and with the keys of `prune` taken out after
/// the merge, so a table that gets a new key as it loses its last one stays.
fn apply_to_string(
    req: &EditRequest,
    desired: Option<&str>,
    prune: Option<&Prune>,
    text: &str,
) -> Result<String> {
    match &req.op {
        EditOp::Merge {
            format,
            missing_only,
            ..
        } => {
            let desired = desired.expect("resolved merge content");
            let merged = if *missing_only {
                structured_merge::fill_missing(*format, text, desired)
            } else {
                structured_merge::merge(*format, text, desired)
            };
            merged
                .and_then(|merged| match prune {
                    Some(prune) => Ok(prune.run(&merged)?.text),
                    None => Ok(merged),
                })
                .wrap_err_with(|| format!("merge into \"{}\" failed", req.path.display_user()))
        }
        EditOp::Block { comment, .. } => {
            let desired = desired.expect("resolved block content");
            splice_block(text, comment, &req.id, desired, &req.path_raw)
        }
        EditOp::Line { line, position } => {
            // an earlier entry in the same batch may have just written an
            // identical line (two ids, same text) — stay idempotent against
            // the file's current content, not the state at plan time
            let (bom, body) = text
                .strip_prefix('\u{feff}')
                .map_or(("", text), |body| ("\u{feff}", body));
            if body.lines().any(|candidate| candidate == line) {
                return Ok(text.to_string());
            }
            let newline = body
                .find('\n')
                .filter(|&i| i.checked_sub(1).and_then(|i| body.as_bytes().get(i)) == Some(&b'\r'))
                .map_or("\n", |_| "\r\n");
            let out = match position {
                LinePosition::Prepend if body.is_empty() => format!("{bom}{line}{newline}"),
                LinePosition::Prepend => format!("{bom}{line}{newline}{body}"),
                LinePosition::Append if body.is_empty() => format!("{bom}{line}{newline}"),
                LinePosition::Append if text.ends_with('\n') => format!("{text}{line}{newline}"),
                LinePosition::Append => format!("{text}{newline}{line}{newline}"),
            };
            Ok(out)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn apply_one_records_an_existing_file_only_once_it_is_opened_for_writing() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(".zshrc");
        file::write(&path, "before\n")?;
        let req = EditRequest {
            path_raw: path.to_string_lossy().to_string(),
            path: path.clone(),
            id: "activate".into(),
            op: EditOp::Line {
                line: "eval \"$(mise activate zsh)\"".into(),
                position: LinePosition::Append,
            },
            base: dir.path().to_path_buf(),
            config_path: dir.path().join("mise.toml"),
            origin: ResourceOrigin {
                config: dir.path().join("mise.toml"),
                config_root: dir.path().to_path_buf(),
                environment: vec![],
                source: None,
            },
            group: None,
            requires_tools: false,
            depends: vec![],
        };

        // a writable file is recorded and edited
        let mut written = vec![];
        apply_one(&req, None, None, None, &mut written)?;
        assert_eq!(written, vec![path.clone()]);
        assert!(file::read_to_string(&path)?.contains("mise activate"));

        // a read-only file cannot be opened for truncation: nothing changes
        // and nothing is recorded (root can open it regardless, so the case
        // is skipped there)
        file::write(&path, "before\n")?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444))?;
        if std::fs::OpenOptions::new().write(true).open(&path).is_ok() {
            return Ok(());
        }
        let mut written = vec![];
        assert!(apply_one(&req, None, None, None, &mut written).is_err());
        assert!(written.is_empty());
        assert_eq!(file::read_to_string(&path)?, "before\n");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_merge_that_cannot_read_its_linked_source_keeps_the_link() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("shared.ini");
        // a template whose raw text is not INI, though it renders to INI
        file::write(&source, "[{{ section }}\nk = 1\n")?;
        let path = dir.path().join("app.ini");
        std::os::unix::fs::symlink(&source, &path)?;
        let req = EditRequest {
            path_raw: path.to_string_lossy().to_string(),
            path: path.clone(),
            id: "shared".into(),
            op: EditOp::Merge {
                source: BlockSource::File(source.clone()),
                template: true,
                format: Format::Ini,
                missing_only: false,
                prune: false,
                permissions: None,
            },
            base: dir.path().to_path_buf(),
            config_path: dir.path().join("mise.toml"),
            origin: ResourceOrigin {
                config: dir.path().join("mise.toml"),
                config_root: dir.path().to_path_buf(),
                environment: vec![],
                source: Some(source.clone()),
            },
            group: None,
            requires_tools: false,
            depends: vec![],
        };
        let mut written = vec![];
        let err = apply_one(&req, Some("[app]\nk = 1\n"), None, None, &mut written).unwrap_err();
        assert!(
            format!("{err:?}").contains("failed to parse the INI target"),
            "{err:?}"
        );
        assert!(path.is_symlink());
        assert!(written.is_empty());
        Ok(())
    }

    fn resolve(path: &str, entry: &str) -> Result<EditRequest> {
        let entry: EditTomlEntry = toml::from_str(entry).map_err(|e| jdx_err::err!("{e}"))?;
        resolve_entry(
            path,
            "shared".into(),
            entry,
            Path::new("/cfg"),
            Path::new("/cfg/mise.toml"),
        )
    }

    #[test]
    fn merge_entries_infer_the_format_from_the_target() {
        for (path, format) in [
            ("~/a/config.toml", Format::Toml),
            ("~/a/settings.json", Format::Json),
            ("~/a/config.yml", Format::Yaml),
            ("~/a/config.yaml", Format::Yaml),
            ("~/a/tox.ini", Format::Ini),
        ] {
            let req = resolve(path, "source = \"shared.txt\"\nmerge = true").unwrap();
            assert_eq!(
                req.op,
                EditOp::Merge {
                    source: BlockSource::File(PathBuf::from("/cfg/shared.txt")),
                    template: false,
                    format,
                    missing_only: false,
                    prune: false,
                    permissions: None,
                }
            );
            assert_eq!(req.describe_op(), "merge:shared");
            assert_eq!(req.origin.source, Some(PathBuf::from("/cfg/shared.txt")));
        }
    }

    #[test]
    #[cfg(unix)]
    fn merge_entries_take_permissions_for_a_created_target() {
        let req = resolve(
            "~/a/config.toml",
            "source = \"s.toml\"\nmerge = \"missing\"\npermissions = \"0600\"",
        )
        .unwrap();
        assert!(matches!(
            req.op,
            EditOp::Merge {
                permissions: Some(0o600),
                missing_only: true,
                ..
            }
        ));
        let err = resolve(
            "~/a/config.toml",
            "source = \"s.toml\"\nmerge = true\npermissions = \"rw\"",
        )
        .unwrap_err();
        assert!(err.to_string().contains("octal string"), "{err}");
    }

    #[test]
    fn merge_entries_can_be_templates() {
        let req = resolve(
            "~/a/config.toml",
            "source = \"s.toml.tera\"\nmerge = true\ntemplate = \"tera\"",
        )
        .unwrap();
        assert!(req.op.is_template());
    }

    /// an absolute path outside $HOME on every platform
    const OUTSIDE_HOME: &str = if cfg!(windows) {
        "C:/outside"
    } else {
        "/outside"
    };

    #[test]
    fn an_omitted_merge_source_needs_a_target_under_home() {
        let err = resolve(&format!("{OUTSIDE_HOME}/config.toml"), "merge = true")
            .unwrap_err()
            .to_string();
        assert!(err.contains("source is required"), "{err}");
        // `..` cannot walk a target out of $HOME and still pass for one inside it
        let err = resolve("~/../outside/config.toml", "merge = true")
            .unwrap_err()
            .to_string();
        assert!(err.contains("source is required"), "{err}");
    }

    #[test]
    fn merge_missing_fills_only_absent_keys() {
        let req = resolve("~/a/config.toml", "source = \"s\"\nmerge = \"missing\"").unwrap();
        assert!(req.op.fills_missing_only());
        let err = resolve("~/a/config.toml", "source = \"s\"\nmerge = \"other\"")
            .unwrap_err()
            .to_string();
        assert!(err.contains("true or \"missing\""), "{err}");
    }

    #[test]
    fn a_merge_key_without_an_id_names_the_missing_id() {
        // a name with a space would fail the id check if that ran first, and
        // a format would not fix it, so only a valid id offers one
        for (key, suggestion, offers_format) in [
            (
                "~/.config/app/settings.toml",
                "\"~/.config/app/settings.toml/shared\"",
                true,
            ),
            (
                "~/.config/app/user settings.toml",
                "\"~/.config/app/user settings.toml/shared\"",
                false,
            ),
            // the suggestion is a TOML key, so a quote or a newline is escaped
            (
                "~/.config/app\"data/settings.toml",
                "\"~/.config/app\\\"data/settings.toml/shared\"",
                true,
            ),
            (
                "~/.config/app\nlocal/settings.toml",
                "\"~/.config/app\\nlocal/settings.toml/shared\"",
                true,
            ),
        ] {
            // the key is split at its last `/`, as the parser does
            let (path, id) = split_edit_key(key).unwrap();
            let entry: EditTomlEntry = toml::from_str("source = \"s\"\nmerge = true").unwrap();
            let err = resolve_entry(
                &path,
                id,
                entry,
                Path::new("/cfg"),
                Path::new("/cfg/mise.toml"),
            );
            let err = err.unwrap_err().to_string();
            assert!(err.contains("missing its /<id>"), "{err}");
            assert!(err.contains(suggestion), "{err}");
            assert_eq!(err.contains("set a format"), offers_format, "{err}");
        }
    }

    #[test]
    fn the_missing_id_hint_stays_when_only_the_corrected_key_implies_a_source() {
        // `$HOME/settings.toml` parses as target $HOME, which has no implied
        // source, while `$HOME/settings.toml/shared` does
        let key = format!("{}/settings.toml", mise_util::dirs::HOME.display());
        let (path, id) = split_edit_key(&key).unwrap();
        let entry: EditTomlEntry = toml::from_str("merge = true").unwrap();
        let err = resolve_entry(
            &path,
            id,
            entry,
            Path::new("/cfg"),
            Path::new("/cfg/mise.toml"),
        );
        let err = err.unwrap_err().to_string();
        assert!(err.contains("missing its /<id>"), "{err}");
        // a format cannot give $HOME itself a source
        assert!(!err.contains("set a format"), "{err}");
    }

    #[test]
    fn the_suggested_key_parses_back_to_the_original_path() {
        for path in [
            "~/.config/app",
            "~/.config/app\"data",
            "~/.config/app\nlocal",
            "~/.config/app\u{7f}local",
            "~/.config/app\\local",
            "~/.config/app\tlocal",
        ] {
            let key = suggested_key(path, "settings.toml").unwrap();
            let table: toml::Table = toml::from_str(&format!("{key} = true")).unwrap();
            let keys: Vec<_> = table.keys().cloned().collect();
            assert_eq!(keys, [format!("{path}/settings.toml/shared")], "{key}");
        }
    }

    #[test]
    fn the_suggested_key_escapes_delete() {
        let key = "~/.config/app\u{7f}local/settings.toml";
        let (path, id) = split_edit_key(key).unwrap();
        let entry: EditTomlEntry = toml::from_str("source = \"s\"\nmerge = true").unwrap();
        let err = resolve_entry(
            &path,
            id,
            entry,
            Path::new("/cfg"),
            Path::new("/cfg/mise.toml"),
        );
        let err = err.unwrap_err().to_string();
        assert!(err.contains("app\\u007Flocal"), "{err}");
    }

    #[test]
    fn other_merge_errors_are_reported_before_the_missing_id() {
        for (key, entry, reason) in [
            (
                "~/.config/app/settings.toml".to_string(),
                "source = \"s\"\nmerge = true\nline = \"x\"",
                "block or line",
            ),
            (
                format!("{OUTSIDE_HOME}/app/settings.toml"),
                "merge = true",
                "source is required",
            ),
        ] {
            let (path, id) = split_edit_key(&key).unwrap();
            let entry: EditTomlEntry = toml::from_str(entry).unwrap();
            let err = resolve_entry(
                &path,
                id,
                entry,
                Path::new("/cfg"),
                Path::new("/cfg/mise.toml"),
            );
            let err = err.unwrap_err().to_string();
            assert!(err.contains(reason), "{err}");
        }
    }

    #[test]
    fn an_invalid_merge_setting_is_reported_before_the_missing_id() {
        let (path, id) = split_edit_key("~/.config/app/settings.toml").unwrap();
        let entry: EditTomlEntry = toml::from_str("source = \"s\"\nmerge = false").unwrap();
        let err = resolve_entry(
            &path,
            id,
            entry,
            Path::new("/cfg"),
            Path::new("/cfg/mise.toml"),
        );
        let err = err.unwrap_err().to_string();
        assert!(err.contains("merge must be true"), "{err}");
    }

    #[test]
    fn a_merge_key_with_an_id_that_looks_like_a_file_is_not_refused() {
        // `~/settings.toml/defaults.toml` is a valid key even while
        // `~/settings.toml` is a directory that a whole-file entry replaces
        let dir = tempfile::tempdir().unwrap();
        let target = format!("{}/settings.toml", dir.path().display());
        file::create_dir_all(&target).unwrap();
        let (path, id) = split_edit_key(&format!("{target}/defaults.toml")).unwrap();
        let entry: EditTomlEntry = toml::from_str("source = \"s\"\nmerge = true").unwrap();
        assert!(
            resolve_entry(
                &path,
                id,
                entry,
                Path::new("/cfg"),
                Path::new("/cfg/mise.toml")
            )
            .is_ok()
        );
    }

    #[test]
    fn invalid_merge_entries_are_refused() {
        for (path, entry, reason) in [
            (
                "~/a/notes.txt",
                "source = \"s\"\nmerge = true",
                ".json, .jsonc",
            ),
            (
                "~/a/config.toml",
                "source = \"s\"\nmerge = false",
                "must be true",
            ),
            (
                "~/a/config.toml",
                "block = \"x\"\nmerge = true",
                "block or line",
            ),
            (
                "~/a/config.toml",
                "line = \"x\"\nmerge = true",
                "block or line",
            ),
            (
                "~/a/config.toml",
                "source = \"s\"\nmerge = true\ncomment = \"#\"",
                "do not apply",
            ),
            (
                "~/a/config.toml",
                "source = \"s\"\nmerge = true\ntemplate = \"jinja\"",
                "unknown template engine",
            ),
            (
                "~/a/settings.json",
                "source = \"s\"\nmerge = true\nformat = \"xml\"",
                "unknown format 'xml'",
            ),
            (
                "~/a/settings.json",
                "block = \"x\"\nformat = \"jsonc\"",
                "format is only valid with merge",
            ),
            (
                "~/a/settings.json",
                "source = \"s\"\nmerge = \"missing\"\nprune = true",
                "prune needs merge = true",
            ),
            (
                "~/a/settings.json",
                "line = \"x\"\nprune = true",
                "prune is only valid with merge = true",
            ),
        ] {
            let err = resolve(path, entry).unwrap_err().to_string();
            assert!(err.contains(reason), "{entry}: {err}");
        }
    }

    #[test]
    fn incoming_merge_entries_are_checked_like_the_edit_parser_reads_them() {
        let check = |key: &str, entry: &str| {
            let value: toml::Value = toml::from_str(entry).unwrap();
            validate_incoming_merge(key, &value, Path::new("/cfg/mise.toml"))
        };
        assert!(
            check(
                "~/a/settings.json/shared",
                "source = \"s.json\"\nmerge = true"
            )
            .is_ok()
        );
        for (key, entry, reason) in [
            (
                "~/a/settings.json/shared",
                "source = \"s\"\nmerge = true\nexclude = []",
                "exclude applies to whole-file",
            ),
            (
                "~/a/notes.txt/shared",
                "source = \"s\"\nmerge = true",
                ".json, .jsonc",
            ),
            (
                "~/a/settings.json/shared",
                "source = \"s\"\nmerge = false",
                "must be true",
            ),
        ] {
            let err = check(key, entry).unwrap_err().to_string();
            assert!(err.contains(reason), "{entry}: {err}");
        }
        let err = check(
            &format!("{OUTSIDE_HOME}/settings.json/shared"),
            "merge = true",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("source is required"), "{err}");
    }

    #[test]
    fn a_merge_table_is_an_edit_not_a_whole_file_entry() {
        let value: toml::Value = toml::from_str("source = \"s.toml\"\nmerge = true").unwrap();
        assert!(edit_entry_from_toml("~/a/config.toml/shared", value).is_some());
        let value: toml::Value = toml::from_str("source = \"s.toml\"").unwrap();
        assert!(edit_entry_from_toml("~/a/config.toml", value).is_none());
    }

    #[test]
    fn whole_file_keys_on_a_block_or_line_edit_are_refused() {
        for extra in [
            "variants = [{ profile = \"work\" }]",
            "enabled = false",
            "mode = \"track\"",
            "permissions = \"0600\"",
        ] {
            let value: toml::Value = toml::from_str(&format!("block = \"text\"\n{extra}")).unwrap();
            assert!(
                edit_entry_from_toml("~/a/config.toml/id", value).is_none(),
                "{extra}"
            );
        }
        let value: toml::Value = toml::from_str("block = \"text\"").unwrap();
        assert!(edit_entry_from_toml("~/a/config.toml/id", value).is_some());
    }

    #[test]
    fn a_table_with_one_whole_file_key_is_a_whole_file_entry() {
        for key in ["enabled = false", "requires_tools = true"] {
            let value: toml::Value = toml::from_str(key).unwrap();
            assert!(edit_entry_from_toml("~/.config/foo", value).is_none());
        }
        let value: toml::Value = toml::from_str("line = \"text\"\nrequires_tools = true").unwrap();
        assert!(edit_entry_from_toml("~/a/config/id", value).is_some());
    }

    #[cfg(unix)]
    #[test]
    fn merge_targets_are_the_same_only_when_provably_so() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (a, b) = (dir.path().join("a.toml"), dir.path().join("b.toml"));
        file::write(&a, "x = 1\n")?;
        file::write(&b, "x = 1\n")?;
        assert!(same_target(&a, &a));
        assert!(!same_target(&a, &b));
        // a hard link is the same file
        let link = dir.path().join("link.toml");
        std::fs::hard_link(&a, &link)?;
        assert!(same_target(&a, &link));
        // missing targets: equal paths are the same
        let missing = dir.path().join("m.toml");
        assert!(same_target(&missing, &missing));
        // two spellings of one existing directory, same missing file name
        let real = dir.path().join("real");
        file::create_dir_all(&real)?;
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(&real, &alias)?;
        assert!(same_target(&real.join("new.toml"), &alias.join("new.toml")));
        assert!(!same_target(
            &real.join("new.toml"),
            &alias.join("other.toml")
        ));
        Ok(())
    }

    #[test]
    fn test_infer_comment() {
        assert_eq!(infer_comment(Path::new("/a/.zshrc")), "#");
        assert_eq!(infer_comment(Path::new("/etc/hosts")), "#");
        assert_eq!(infer_comment(Path::new("/a/init.lua")), "--");
        assert_eq!(infer_comment(Path::new("/a/foo.rs")), "//");
        assert_eq!(infer_comment(Path::new("/a/foo.ini")), ";");
    }

    #[test]
    fn test_find_block() {
        let lines = vec![
            "before",
            "# >>> mise:a >>> managed by mise",
            "content",
            "# <<< mise:a <<<",
            "after",
        ];
        assert_eq!(find_block(&lines, "a", "#"), Ok(Some((1, 3))));
        assert_eq!(find_block(&lines, "b", "#"), Ok(None));
        // ids are delimited — "a" must not match "ab"
        let lines = vec!["# >>> mise:ab >>>", "# <<< mise:ab <<<"];
        assert_eq!(find_block(&lines, "a", "#"), Ok(None));
        // content that mentions a marker mid-line is not a marker
        let lines = vec![
            "# >>> mise:a >>>",
            r#"echo "keep the >>> mise:a >>> line intact""#,
            "# <<< mise:a <<<",
        ];
        assert_eq!(find_block(&lines, "a", "#"), Ok(Some((0, 2))));
        // ...but indented comment markers still count
        let lines = vec!["  # >>> mise:a >>>", "  # <<< mise:a <<<"];
        assert_eq!(find_block(&lines, "a", "#"), Ok(Some((0, 1))));
        let lines = vec!["<!-- >>> mise:a >>>", "<!-- <<< mise:a <<<"];
        assert_eq!(find_block(&lines, "a", "#"), Ok(Some((0, 1))));
        let lines = vec!["# >>> mise:a >>>"];
        assert!(find_block(&lines, "a", "#").is_err());
        let lines = vec!["# <<< mise:a <<<", "# >>> mise:a >>>"];
        assert!(find_block(&lines, "a", "#").is_err());
        // an exotic configured comment token (alphanumeric, like batch REM)
        // is always recognized, so written markers can be found again
        let lines = vec!["REM >>> mise:a >>>", "REM <<< mise:a <<<"];
        assert_eq!(find_block(&lines, "a", "REM"), Ok(Some((0, 1))));
        assert_eq!(find_block(&lines, "a", "#"), Ok(None));
    }
}
