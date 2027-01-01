//! `[dotfile_groups]` — named directory trees of dotfiles, and the
//! `[bootstrap] dotfile_groups` selection of which groups a machine applies.
//!
//! ```toml
//! [dotfile_groups.home]
//! root = "home"                          # ~/.dotfiles/home, walked into ~
//! dot_prefix = true
//! exclude = ["README.md"]
//!
//! [dotfile_groups.home.entries]          # whole-file entries, cut out of the walk
//! "~/.config/kitty" = { mode = "symlink" }       # link the directory itself
//! "~/.gitconfig" = { source = "git/config.tmpl", mode = "template" }
//! "~/.config/app/env.toml/defaults" = { merge = "missing" }  # an edit, keyed `<path>/<id>`
//!
//! [bootstrap]
//! dotfile_groups = ["home"]              # unset: every group applies
//! ```
//!
//! An entry without a source finds it under the group root at its path
//! inside the group target, and a relative source starts at the root. An
//! entry may deploy outside the group target, where it has no such path and
//! names its source. A group expands into ordinary [`FileRequest`]s tagged
//! with its name, so apply, status, and unapply treat its files like any
//! other entry. Each apply also records what a group deployed under
//! `$MISE_STATE_DIR/dotfiles/groups/`, so its files can still be found once
//! the group stops deploying them: `mise dot status` reports them as
//! orphaned, `mise dot apply --prune` removes them, and
//! `mise dot unapply --group` removes a group's files whether or not it is
//! still configured.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use jdx_err::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::created_dirs::CreatedDirs;
use crate::edits::{self, EditRequest};
use crate::files::{self, CopyKind, FileMode, FileRequest, FileTomlEntry, FileTomlTable};
use crate::history::journal;
use crate::host::ConfigMap;
use crate::resources::ResourceOrigin;
use mise_util::dirs;
use mise_util::file;
use mise_util::path::PathExt;

pub use mise_config::dotfiles::DotfileGroupsTomlConfig;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct GroupToml {
    /// the group's directory tree, named after the group when omitted;
    /// relative paths resolve against `dotfiles.root`
    #[serde(default)]
    root: Option<String>,
    /// target directory, `~` by default
    #[serde(default)]
    target: Option<String>,
    /// `symlink-each` (default), `copy`, or `symlink`
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    exclude: Vec<String>,
    #[serde(default)]
    dot_prefix: bool,
    #[serde(default)]
    manifest: Option<String>,
    #[serde(default)]
    relative: Option<bool>,
    /// groups and whole-file entries written before this group is read
    #[serde(default)]
    depends: Vec<String>,
    /// `mise bootstrap` applies the group and its entries after it installs `[tools]`
    #[serde(default)]
    requires_tools: bool,
    /// whole-file entries keyed by target, cut out of the tree's walk
    #[serde(default)]
    entries: IndexMap<String, toml::Value>,
}

/// Group names become state file names and CLI arguments.
fn valid_group_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Check a group name given on the command line.
pub fn validate_group_name(name: &str) -> Result<()> {
    if !valid_group_name(name) {
        bail!("invalid dotfile group name {name:?}: use letters, digits, '-', '_', and '.'");
    }
    Ok(())
}

/// The groups `[bootstrap] dotfile_groups` selects, or `None` when no layer
/// sets it and every group applies. `config_files` is ordered local ->
/// global, so the first list found is the most local, which replaces the
/// rest.
pub fn selection(config_files: &ConfigMap) -> Option<Vec<String>> {
    config_files
        .values()
        .find_map(|cf| cf.bootstrap_config().and_then(|b| b.dotfile_groups))
}

/// Whether `req` applies under `selection`. Ungrouped entries always do.
pub(crate) fn is_selected(req: &FileRequest, selection: Option<&[String]>) -> bool {
    group_selected(req.group.as_deref(), selection)
}

/// Whether an entry of `group` applies under `selection`. Ungrouped entries
/// always do.
pub(crate) fn group_selected(group: Option<&str>, selection: Option<&[String]>) -> bool {
    match (group, selection) {
        (Some(group), Some(selected)) => selected.iter().any(|s| s == group),
        _ => true,
    }
}

/// Warn about selected names nothing declares: a typo there would otherwise
/// silently deselect every group. `declared` holds the names the tables
/// declare. A group that could not be expanded has already been reported
/// with the reason, so it is not also reported as unknown.
pub(crate) fn warn_unknown_selection(
    selection: &[String],
    requests: &[FileRequest],
    declared: &HashSet<String>,
) {
    let known = requests
        .iter()
        .filter_map(|req| req.group.as_deref())
        .collect::<HashSet<_>>();
    for name in selection {
        if !known.contains(name.as_str())
            && !declared.contains(name)
            && !unexpanded().contains(name)
        {
            warn_once!(
                "[bootstrap] dotfile_groups selects {name:?}, but no [dotfile_groups] table declares it and {} has no directory of that name",
                file::display_path(files::dotfiles_root())
            );
        }
    }
}

/// Groups declared in config that could not be expanded, such as one
/// with an unknown `mode`. Their recorded files are still the group's, so they
/// are never orphaned and pruned for a configuration mistake.
fn unexpanded() -> std::sync::MutexGuard<'static, HashSet<String>> {
    static UNEXPANDED: std::sync::LazyLock<std::sync::Mutex<HashSet<String>>> =
        std::sync::LazyLock::new(Default::default);
    UNEXPANDED.lock().unwrap_or_else(|err| err.into_inner())
}

/// Whether a declared group could not be expanded, so what it deploys is not known.
pub(crate) fn any_unexpanded() -> bool {
    !unexpanded().is_empty()
}

/// Forget the groups an earlier composition could not expand, before another
/// one decides afresh: a config the apply replaced may no longer declare them.
pub(crate) fn reset_unexpanded() {
    unexpanded().clear();
}

/// Expand every `[dotfile_groups]` table in one config hierarchy into file
/// requests. A more local file's definition of a group replaces the whole
/// definition from a more global one.
pub(crate) fn group_requests(config_files: &ConfigMap) -> Vec<FileRequest> {
    expand_groups(config_files).0
}

/// The block, line, and merge edits the `[dotfile_groups]` tables of one
/// config hierarchy declare, whether or not their group is selected.
pub(crate) fn group_edits(config_files: &ConfigMap) -> Vec<EditRequest> {
    expand_groups(config_files).1
}

fn expand_groups(config_files: &ConfigMap) -> (Vec<FileRequest>, Vec<EditRequest>) {
    let mut groups = IndexMap::new();
    for (path, cf) in config_files.iter().rev() {
        let Some(declared) = cf.dotfile_groups_config() else {
            continue;
        };
        let origin = ResourceOrigin {
            config: path.clone(),
            config_root: cf.config_root(),
            environment: crate::host::environments_for_config_path(path),
            source: None,
        };
        let base = path.parent().unwrap_or(Path::new(".")).to_path_buf();
        let vars = files::path_vars(cf.as_ref(), path);
        for (name, value) in declared.0 {
            groups.shift_remove(&name);
            groups.insert(name, (base.clone(), origin.clone(), vars.clone(), value));
        }
    }
    let mut out = vec![];
    let mut edits = vec![];
    for (name, (base, origin, vars, value)) in groups {
        if !valid_group_name(&name) {
            warn_once!(
                "[dotfile_groups].{name:?}: group names may contain only letters, digits, '-', '_', and '.', ignoring group"
            );
            continue;
        }
        let group = match value.try_into::<GroupToml>() {
            Ok(group) => group,
            Err(err) => {
                unexpanded().insert(name.clone());
                warn_once!("[dotfile_groups].{name}: {err}, ignoring group");
                continue;
            }
        };
        match expand_group(&name, group, &base, &origin, &vars) {
            Ok((requests, group_edits)) => {
                out.extend(requests);
                edits.extend(group_edits);
            }
            Err(err) => {
                unexpanded().insert(name.clone());
                warn_once!("[dotfile_groups].{name}: {err}, ignoring group")
            }
        }
    }
    (out, edits)
}

/// Every name a `[dotfile_groups]` table declares, including tables that
/// fail to expand or expand to nothing.
pub(crate) fn declared_names(config_files: &ConfigMap) -> Vec<String> {
    config_files
        .values()
        .filter_map(|cf| cf.dotfile_groups_config())
        .flat_map(|declared| declared.0.into_keys())
        .collect()
}

/// Groups the selection names that no `[dotfile_groups]` table declares, but
/// that name a directory under `dotfiles.root`: like a Stow package, each
/// deploys that directory into `~` file by file, with no table to write.
/// `declared` holds the names the tables declare; a table always wins, even
/// a broken one, so a typo in it never deploys the directory with defaults.
pub(crate) fn implicit_group_requests(
    config_files: &ConfigMap,
    selection: &[String],
    declared: &HashSet<String>,
) -> Vec<FileRequest> {
    // the file whose list selected them owns the groups they become
    let Some((path, cf)) = config_files.iter().find(|(_, cf)| {
        cf.bootstrap_config()
            .is_some_and(|b| b.dotfile_groups.is_some())
    }) else {
        return vec![];
    };
    let origin = ResourceOrigin {
        config: path.clone(),
        config_root: cf.config_root(),
        environment: crate::host::environments_for_config_path(path),
        source: None,
    };
    let base = path.parent().unwrap_or(Path::new(".")).to_path_buf();
    let mut out = vec![];
    for name in selection {
        if declared.contains(name)
            || !valid_group_name(name)
            || !files::dotfiles_root().join(name).is_dir()
        {
            continue;
        }
        match expand_group(name, GroupToml::default(), &base, &origin, &None) {
            Ok((requests, _)) => out.extend(requests),
            Err(err) => {
                unexpanded().insert(name.clone());
                warn_once!("[bootstrap] dotfile_groups: {name}: {err}, ignoring group")
            }
        }
    }
    out
}

/// The modes a group's `mode` key may name.
pub(crate) const GROUP_MODES: [&str; 3] = ["symlink-each", "copy", "symlink"];

fn expand_group(
    name: &str,
    group: GroupToml,
    base: &Path,
    origin: &ResourceOrigin,
    vars: &files::PathVars,
) -> Result<(Vec<FileRequest>, Vec<EditRequest>)> {
    let mode = group.mode.as_deref().unwrap_or("symlink-each");
    if !GROUP_MODES.contains(&mode) {
        bail!("mode must be \"symlink-each\", \"copy\", or \"symlink\", not {mode:?}");
    }
    let mode = FileMode::parse(mode).expect("validated group mode");
    if group.depends.iter().any(|dep| dep == name) {
        bail!("depends: a group cannot depend on itself");
    }
    // a table that leaves `root` out deploys the directory named after the
    // group, as a selected name with no table does
    let root = group_root(group.root.as_deref().unwrap_or(name));
    // a template target is rendered as a variant's is, so the tree, its
    // entries, and what the group records all use the rendered directory
    // where this group deploys depends on vars that are not in effect yet
    if group
        .target
        .as_deref()
        .is_some_and(files::unknown_until_in_effect)
    {
        return Ok((vec![], vec![]));
    }
    let target_raw = match group.target {
        Some(target) => files::render_group_target(&target, origin, vars).inspect_err(|err| {
            if mise_util::tera::template_may_read_vars(&target) {
                files::record_template_error(
                    Some(name),
                    format!(
                        "[dotfile_groups.{name}] in {}: {err}",
                        origin.config.display_user()
                    ),
                    err,
                );
            }
        })?,
        None => "~".to_string(),
    };
    let target = files::resolve_target_arg(&target_raw);
    if mode == FileMode::Symlink && !group.entries.is_empty() {
        bail!("entries need a mode that walks the tree (symlink-each or copy)");
    }
    let unanchored_exclude = group
        .exclude
        .iter()
        .filter(|p| !p.contains('/') && !p.contains('\\'))
        .cloned()
        .collect::<Vec<_>>();

    let defaults = EntryDefaults {
        name,
        root: &root,
        target: &target,
        mode,
        manifest: group.manifest.as_deref(),
        dot_prefix: group.dot_prefix,
        relative: group.relative,
        unanchored_exclude: &unanchored_exclude,
    };
    let mut entries = vec![];
    let mut edits = vec![];
    for (key, value) in group.entries {
        files::warn_unknown_entry_keys(&format!("[dotfile_groups.{name}.entries]"), &key, &value);
        let value = render_declared_source(value, origin, vars).map_err(|err| {
            let err = &err;
            files::record_template_error(
                Some(name),
                format!(
                    "[dotfile_groups.{name}.entries].\"{key}\" in {}: {err}",
                    origin.config.display_user()
                ),
                err,
            );
            jdx_err::err!("entries.{key:?}: {err}")
        })?;
        if is_edit_entry(&value) {
            edits.push(group_edit_entry(&defaults, &key, value, &origin.config)?);
        } else {
            entries.push(group_entry(&defaults, &key, value)?);
        }
    }
    // an entry beneath a walking entry is cut out of its walk, as every
    // entry is cut out of the group's tree. Beneath anything else, such as
    // a directory linked whole, both claim the same path, and planning
    // reports the conflict.
    // An edit's file and source are claimed the same way: the walk must not
    // deploy a file the edit changes.
    let claims = entries
        .iter()
        .map(|entry| (entry.target.clone(), entry.source.clone()))
        .chain(
            edits
                .iter()
                .map(|edit| (edit.target.clone(), edit.source.clone())),
        )
        .collect::<Vec<_>>();
    let nested = entries
        .iter()
        .map(|outer| {
            let mut cut = vec![];
            if !outer.walks {
                return cut;
            }
            for (inner_target, inner_source) in
                claims.iter().filter(|(target, _)| *target != outer.target)
            {
                // the nested entry's target, and its source when that lies
                // in this entry's tree, are the nested entry's to deploy
                if let Ok(rel) = inner_target.strip_prefix(&outer.target) {
                    cut.push(format!(
                        "/{}",
                        glob_escape_rel(&source_rel_for(&outer.source, rel, outer.dot_prefix))
                    ));
                }
                if let Ok(rel) = inner_source.strip_prefix(&outer.source)
                    && !rel.as_os_str().is_empty()
                {
                    cut.push(format!("/{}", glob_escape_rel(rel)));
                }
            }
            cut
        })
        .collect::<Vec<_>>();

    // the entries resolve apart from the tree, so that none can take its place
    let mut entry_requests = IndexMap::new();
    for (entry, cut) in entries.into_iter().zip(nested) {
        let key = entry.key.clone();
        let mut table = entry.table;
        if !cut.is_empty() {
            let mut exclude = table
                .get("exclude")
                .and_then(toml::Value::as_array)
                .cloned()
                .unwrap_or_default();
            exclude.extend(cut.into_iter().map(toml::Value::String));
            table.insert("exclude".into(), toml::Value::Array(exclude));
        }
        // the group waits for its dependencies, and so does each of its entries
        if !group.depends.is_empty() {
            let mut depends = table
                .get("depends")
                .and_then(toml::Value::as_array)
                .cloned()
                .unwrap_or_default();
            for dep in &group.depends {
                let dep = toml::Value::String(dep.clone());
                if !depends.contains(&dep) {
                    depends.push(dep);
                }
            }
            table.insert("depends".into(), toml::Value::Array(depends));
        }
        // and it needs the tools for each of them
        if group.requires_tools {
            table.insert("requires_tools".into(), toml::Value::Boolean(true));
        }
        files::merge_group_toml_entry(
            entry.key,
            toml::Value::Table(table),
            &target,
            base,
            origin,
            vars,
            &mut entry_requests,
        )?;
        // the destinations as they deploy: a wildcard is expanded by now and
        // a variant selected, and an earlier entry's were checked with it
        if let Some((deployed, _)) = entry_requests
            .keys()
            .find(|(deployed, _)| target.starts_with(deployed))
        {
            bail!(
                "entries.{key:?}: deploys to {}, which must not be the group's target or a directory that contains it",
                deployed.display()
            );
        }
    }

    // the same cut once more, between the destinations as they deploy: a
    // wildcard's matches and a selected variant's target are not in the keys.
    // An edit is claimed here too, since the entry that walks over its file
    // may be one of those.
    let resolved = entry_requests
        .values()
        .map(|request| (request.target.clone(), request.source.clone()))
        .chain(
            edits
                .iter()
                .map(|edit| (edit.target.clone(), edit.source.clone())),
        )
        .map(|(target, source)| (target, files::lexical_normalize(&source)))
        .collect::<Vec<_>>();
    for outer in entry_requests.values_mut() {
        if !matches!(outer.mode, FileMode::SymlinkEach | FileMode::Copy) || !outer.source.is_dir() {
            continue;
        }
        let outer_source = files::lexical_normalize(&outer.source);
        for (inner_target, inner_source) in resolved
            .iter()
            .filter(|(target, _)| *target != outer.target)
        {
            let mut cuts = vec![];
            if let Ok(rel) = inner_target.strip_prefix(&outer.target) {
                cuts.push(source_rel_for(&outer.source, rel, outer.dot_prefix));
            }
            if let Ok(rel) = inner_source.strip_prefix(&outer_source)
                && !rel.as_os_str().is_empty()
            {
                cuts.push(rel.to_path_buf());
            }
            for cut in cuts {
                if let Ok(cut) = glob::Pattern::new(&format!("/{}", glob_escape_rel(&cut)))
                    && !outer.exclude.contains(&cut)
                {
                    outer.exclude.push(cut);
                }
            }
        }
    }

    let mut merged = IndexMap::new();
    // the tree itself, minus every path an entry describes, and minus a
    // source inside the tree that an entry deploys somewhere else
    let mut exclude = group.exclude.clone();
    // the sources are normalized, so the root they are compared with is too
    let normalized_root = files::lexical_normalize(&root);
    for (entry_target, entry_source) in &claims {
        // an entry outside the target takes no path out of the tree
        if let Ok(rel) = entry_target.strip_prefix(&target) {
            exclude.push(format!(
                "/{}",
                glob_escape_rel(&source_rel_for(&root, rel, group.dot_prefix))
            ));
        }
        if let Ok(source_rel) = entry_source.strip_prefix(&normalized_root)
            && !source_rel.as_os_str().is_empty()
        {
            exclude.push(format!("/{}", glob_escape_rel(source_rel)));
        }
    }
    // a wildcard entry, or a variant's target, deploys somewhere its key does
    // not name, from a source its table does not name. Inside the target and
    // the tree, those paths are the entry's too.
    for ((deployed, _), request) in &entry_requests {
        let mut cuts = vec![];
        if let Ok(rel) = deployed.strip_prefix(&target) {
            cuts.push(source_rel_for(&root, rel, group.dot_prefix));
        }
        if let Ok(source_rel) =
            files::lexical_normalize(&request.source).strip_prefix(&normalized_root)
            && !source_rel.as_os_str().is_empty()
        {
            cuts.push(source_rel.to_path_buf());
        }
        for cut in cuts {
            let cut = format!("/{}", glob_escape_rel(&cut));
            if !exclude.contains(&cut) {
                exclude.push(cut);
            }
        }
    }
    let walks = mode != FileMode::Symlink;
    files::merge_group_entry(
        target_raw.clone(),
        FileTomlEntry::Table(Box::new(FileTomlTable {
            source: Some(root.to_string_lossy().to_string()),
            content: None,
            mode: Some(mode.name().to_string()),
            exclude: (!exclude.is_empty()).then_some(exclude),
            include: None,
            manifest: if walks { group.manifest.clone() } else { None },
            permissions: None,
            autosave: None,
            encrypt: None,
            allow_plaintext: None,
            merge: None,
            variants: None,
            enabled: None,
            remove_empty: None,
            create_if_missing: None,
            dot_prefix: (group.dot_prefix && walks).then_some(true),
            relative: group.relative,
            main_checkout: None,
            group: Some(name.to_string()),
            depends: (!group.depends.is_empty()).then(|| group.depends.clone()),
            requires_tools: group.requires_tools.then_some(true),
        })),
        base,
        origin,
        &mut merged,
    );
    merged.extend(entry_requests);
    Ok((
        merged.into_values().collect(),
        edits
            .into_iter()
            .map(|edit| EditRequest {
                requires_tools: edit.request.requires_tools || group.requires_tools,
                depends: group.depends.clone(),
                ..edit.request
            })
            .collect(),
    ))
}

/// One `[dotfile_groups.<name>.entries]` declaration, completed from its
/// group: a missing source is found under the group root at the entry's
/// path inside the group target, a relative one starts at the group root,
/// and a missing mode deploys like the group does.
struct GroupEntry {
    key: String,
    target: PathBuf,
    source: PathBuf,
    walks: bool,
    dot_prefix: bool,
    table: toml::Table,
}

/// One block, line, or merge entry of `[dotfile_groups.<name>.entries]`,
/// keyed `<path>/<id>` like a `[dotfiles]` edit. Its relative `source` starts
/// at the group root, and a merge without one reads the file at the same
/// place in the tree as it edits in the target.
struct GroupEdit {
    request: EditRequest,
    /// the file being edited
    target: PathBuf,
    /// the file the edit reads, empty when it reads none
    source: PathBuf,
}

/// Render the `source` an entry declares, before anything reads it as a path.
/// An entry that is not deployed here, because of `enabled = false` or its
/// variants, keeps what it wrote when it does not render.
fn render_declared_source(
    mut value: toml::Value,
    origin: &ResourceOrigin,
    vars: &files::PathVars,
) -> Result<toml::Value> {
    let deploys = value.get("enabled").and_then(toml::Value::as_bool) != Some(false)
        && !files::variants_exclude_machine(&value);
    let source = match &mut value {
        toml::Value::String(source) => Some(source),
        toml::Value::Table(table) => match table.get_mut("source") {
            Some(toml::Value::String(source)) => Some(source),
            _ => None,
        },
        _ => None,
    };
    if let Some(source) = source {
        match files::render_source(source, origin, vars) {
            Ok(rendered) => *source = rendered,
            Err(err) if deploys => return Err(err),
            Err(_) => {}
        }
    }
    Ok(value)
}

/// Keys that make an entry an edit of part of a file instead of a whole file.
/// A bare string is a whole-file entry's source, so an edit is always a table.
const EDIT_KEYS: [&str; 6] = ["block", "line", "template", "comment", "position", "merge"];

fn is_edit_entry(value: &toml::Value) -> bool {
    value
        .as_table()
        .is_some_and(|table| EDIT_KEYS.iter().any(|key| table.contains_key(*key)))
}

fn group_edit_entry(
    defaults: &EntryDefaults,
    key: &str,
    value: toml::Value,
    config_path: &Path,
) -> Result<GroupEdit> {
    let EntryDefaults {
        name,
        root,
        target: group_target,
        dot_prefix,
        ..
    } = *defaults;
    let Some((path_raw, _)) = edits::split_edit_key(key) else {
        bail!("entries.{key:?}: edit entries must end with an id path segment");
    };
    // `..` through a link reaches a file the check below cannot see, and two
    // spellings of one path would key as two edits
    if file::replace_path(&path_raw)
        .components()
        .any(|component| component == std::path::Component::ParentDir)
    {
        bail!("entries.{key:?}: the file being edited must not contain \"..\"");
    }
    let target = files::resolve_target_arg(&path_raw);
    if group_target.starts_with(&target) {
        bail!(
            "entries.{key:?}: the file being edited must not be the group's target or a directory that contains it"
        );
    }
    let mut value = value;
    if let toml::Value::Table(table) = &mut value
        && table.contains_key("merge")
        && !table.contains_key("source")
    {
        // a file outside the group's target has no path in the tree
        let Ok(rel) = target.strip_prefix(group_target) else {
            bail!(
                "entries.{key:?}: needs a source, because the file being edited is outside the group's target and has no path in the tree"
            );
        };
        let source = root.join(source_rel_for(root, rel, dot_prefix));
        table.insert(
            "source".into(),
            toml::Value::String(source.to_string_lossy().to_string()),
        );
    }
    let request = edits::group_edit(name, key, value, root, config_path)
        .map_err(|err| jdx_err::err!("entries.{key:?}: {err}"))?;
    let source = request
        .op
        .source_file()
        .map(files::lexical_normalize)
        .unwrap_or_default();
    Ok(GroupEdit {
        request,
        target,
        source,
    })
}

/// What a group's entries inherit from it.
struct EntryDefaults<'a> {
    name: &'a str,
    root: &'a Path,
    target: &'a Path,
    mode: FileMode,
    manifest: Option<&'a str>,
    dot_prefix: bool,
    relative: Option<bool>,
    /// the group's exclusions that match any path component, which apply
    /// inside an entry's tree too
    unanchored_exclude: &'a [String],
}

fn group_entry(defaults: &EntryDefaults, key: &str, value: toml::Value) -> Result<GroupEntry> {
    let EntryDefaults {
        name,
        root,
        target: group_target,
        mode: group_mode,
        manifest,
        dot_prefix,
        relative,
        unanchored_exclude,
    } = *defaults;
    let mut table = match value {
        toml::Value::String(source) => {
            toml::Table::from_iter([("source".to_string(), toml::Value::String(source))])
        }
        toml::Value::Table(table) => table,
        _ => bail!("entries.{key:?}: expected a string or table"),
    };
    match table.get("group").map(|g| g.as_str()) {
        None => {}
        Some(Some(g)) if g == name => {}
        Some(_) => bail!("entries.{key:?}: belongs to group {name:?} and cannot name another"),
    }
    table.insert("group".into(), toml::Value::String(name.to_string()));
    let target = files::resolve_target_arg(key);
    if group_target.starts_with(&target) {
        bail!("entries.{key:?}: must not be the group's target or a directory that contains it");
    }
    // the entry's place in the tree, when it deploys inside the group's
    // target; an entry anywhere else names its own source
    let rel = target
        .strip_prefix(group_target)
        .ok()
        .map(Path::to_path_buf);
    let mode = table
        .get("mode")
        .and_then(toml::Value::as_str)
        .map(str::to_string);
    let has_source = table.contains_key("source");
    let needs_source = !(has_source
        || table.contains_key("content")
        || matches!(mode.as_deref(), Some("absent" | "fnox" | "track" | "track-local"))
        // `{ permissions = "0600" }` alone manages an existing file's mode
        || mode.is_none() && table.contains_key("permissions"));
    let source = if let Some(source) = table.get("source").and_then(toml::Value::as_str) {
        let source = file::replace_path(source);
        Some(if source.is_relative() {
            root.join(source)
        } else {
            source
        })
    } else if needs_source {
        let Some(rel) = &rel else {
            bail!(
                "entries.{key:?}: needs a source, because it is outside the group's target and has no path in the tree"
            );
        };
        let source = root.join(source_rel_for(root, rel, dot_prefix));
        Some(if mode.as_deref() == Some("template") {
            // the leaf spelled literally in the chosen parent, or every
            // component spelled literally
            let leaf = source.with_file_name(rel.file_name().unwrap_or_default());
            template_source(source, &[leaf, root.join(rel)])
        } else {
            source
        })
    } else {
        None
    };
    let Some(source) = source else {
        return Ok(GroupEntry {
            key: key.to_string(),
            target,
            source: PathBuf::new(),
            walks: false,
            dot_prefix: false,
            table,
        });
    };
    table.insert(
        "source".into(),
        toml::Value::String(source.to_string_lossy().to_string()),
    );
    // before `mise dot add` captures a directory there is only the live one
    let is_dir = source.is_dir() || !source.exists() && target.is_dir();
    let mode = match mode {
        Some(mode) => mode,
        // deploy like the group: a directory the same way, a file as one
        // link (or one copy)
        None => {
            let mode = if is_dir {
                group_mode
            } else if group_mode == FileMode::Copy {
                FileMode::Copy
            } else {
                FileMode::Symlink
            };
            table.insert("mode".into(), toml::Value::String(mode.name().into()));
            mode.name().to_string()
        }
    };
    let walks = matches!(mode.as_str(), "symlink-each" | "copy") && is_dir;
    // a tree inferred from the group's root reads like the group's tree
    let entry_dot_prefix = if walks && !table.contains_key("dot_prefix") && dot_prefix {
        table.insert("dot_prefix".into(), toml::Value::Boolean(true));
        true
    } else {
        table
            .get("dot_prefix")
            .and_then(toml::Value::as_bool)
            .unwrap_or(false)
    };
    if walks {
        if let Some(manifest) = manifest
            && !table.contains_key("manifest")
        {
            table.insert("manifest".into(), toml::Value::String(manifest.to_string()));
        }
        if !table.contains_key("exclude") && !unanchored_exclude.is_empty() {
            table.insert(
                "exclude".into(),
                toml::Value::Array(
                    unanchored_exclude
                        .iter()
                        .cloned()
                        .map(toml::Value::String)
                        .collect(),
                ),
            );
        }
    }
    if let Some(relative) = relative
        && matches!(mode.as_str(), "symlink" | "symlink-each")
        && !table.contains_key("relative")
    {
        table.insert("relative".into(), toml::Value::Boolean(relative));
    }
    Ok(GroupEntry {
        key: key.to_string(),
        target,
        // the walk's exclusions compare paths inside the root, so `..` in a
        // source that leaves and re-enters it must not hide the match
        source: files::lexical_normalize(&source),
        walks,
        dot_prefix: entry_dot_prefix,
        table,
    })
}

/// A template entry's inferred source: the first file among the inferred
/// path and the `others` (literal spellings of a dotfile in a `dot_prefix`
/// tree), then each of them with a `.tera` suffix. When none is a file, the
/// inferred path, so the missing source is reported.
fn template_source(inferred: PathBuf, others: &[PathBuf]) -> PathBuf {
    let suffixed = |path: &Path| {
        let mut tera = path.as_os_str().to_os_string();
        tera.push(".tera");
        PathBuf::from(tera)
    };
    let plain = std::iter::once(&inferred).chain(others);
    let candidates = plain
        .clone()
        .cloned()
        .chain(plain.map(|path| suffixed(path)))
        .collect::<Vec<_>>();
    candidates
        .into_iter()
        .find(|path| path.is_file())
        .unwrap_or(inferred)
}

/// Resolve a group's `root`: relative paths start at `dotfiles.root`.
fn group_root(root: &str) -> PathBuf {
    let root = file::replace_path(root);
    if root.is_relative() {
        files::dotfiles_root().join(root)
    } else {
        root
    }
}

fn glob_escape_rel(rel: &Path) -> String {
    rel.components()
        .map(|c| glob::Pattern::escape(&c.as_os_str().to_string_lossy()))
        .collect::<Vec<_>>()
        .join("/")
}

/// The source path, relative to a group's source, that deploys to the
/// target-relative path `rel`. With `dot_prefix`, a `.name` component is
/// stored as `dot-name`, unless the source tree already has it as `.name`
/// (and not as `dot-name`), since both deploy to the same place.
pub fn source_rel_for(source: &Path, rel: &Path, dot_prefix: bool) -> PathBuf {
    if !dot_prefix {
        return rel.to_path_buf();
    }
    let mut dir = source.to_path_buf();
    let mut out = PathBuf::new();
    for component in rel.components() {
        let name = component.as_os_str().to_string_lossy().to_string();
        let chosen = match name.strip_prefix('.') {
            Some(rest) if !rest.is_empty() && rest != "." => {
                let prefixed = format!("dot-{rest}");
                if dir.join(&name).symlink_metadata().is_ok()
                    && dir.join(&prefixed).symlink_metadata().is_err()
                {
                    name
                } else {
                    prefixed
                }
            }
            _ => name,
        };
        dir.push(&chosen);
        out.push(&chosen);
    }
    out
}

/// The group request a new file at `target` belongs in: the deepest grouped
/// tree whose target contains it and that would deploy it (not excluded).
/// With `group`, only that group is considered. Among groups at the same
/// depth, the one whose source already holds the file wins; otherwise they
/// are ambiguous and need `--group`.
pub fn route_add<'a>(
    requests: &'a [FileRequest],
    target: &Path,
    group: Option<&str>,
) -> Result<Option<&'a FileRequest>> {
    let mut candidates = requests
        .iter()
        .filter(|req| {
            req.group.is_some()
                && group.is_none_or(|g| req.group.as_deref() == Some(g))
                && matches!(req.mode, FileMode::SymlinkEach | FileMode::Copy)
                && (req.source.is_dir() || !req.source.exists())
                && target != req.target
                && target.starts_with(&req.target)
        })
        .filter(|req| {
            let rel = target
                .strip_prefix(&req.target)
                .expect("filtered by prefix");
            let source_rel = source_rel_for(&req.source, rel, req.dot_prefix);
            !files::is_excluded(&source_rel, &req.exclude)
        })
        .collect::<Vec<_>>();
    let Some(depth) = candidates
        .iter()
        .map(|req| req.target.components().count())
        .max()
    else {
        if let Some(group) = group {
            bail!(
                "{}: no tree of dotfile group {group:?} covers this path",
                target.display_user()
            );
        }
        return Ok(None);
    };
    candidates.retain(|req| req.target.components().count() == depth);
    // a file one group's source already holds belongs to that group
    let in_source = |req: &&FileRequest| {
        let rel = target
            .strip_prefix(&req.target)
            .expect("filtered by prefix");
        req.source
            .join(source_rel_for(&req.source, rel, req.dot_prefix))
            .symlink_metadata()
            .is_ok()
    };
    if candidates.len() > 1 && candidates.iter().any(in_source) {
        candidates.retain(in_source);
    }
    if candidates.len() > 1 {
        let names = candidates
            .iter()
            .filter_map(|req| req.group.as_deref())
            .collect::<BTreeSet<_>>();
        bail!(
            "{}: dotfile groups {} all cover this path; choose one with --group",
            target.display_user(),
            names.into_iter().collect::<Vec<_>>().join(", ")
        );
    }
    Ok(candidates.pop())
}

const GROUP_RECORD_VERSION: u8 = 1;

/// What one group deployed, kept under `$MISE_STATE_DIR/dotfiles/groups/`:
/// the ownership evidence that lets mise find and remove the group's files
/// after it leaves the config or the selection.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GroupRecord {
    version: u8,
    pub group: String,
    pub paths: Vec<RecordedPath>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedPath {
    pub target: PathBuf,
    /// the entry target the path was deployed under; emptied directories
    /// are removed up to it, never beyond
    pub root: PathBuf,
    /// for a link: the source it points at
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<PathBuf>,
    /// for a symlink a `copy` group recreated: the text it holds
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_text: Option<PathBuf>,
    /// for a file: the sha256 of what mise wrote
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
}

impl RecordedPath {
    /// Whether the path still holds what the group deployed.
    pub fn is_owned(&self) -> bool {
        if !self.safe_to_remove() {
            return false;
        }
        if let Some(source) = &self.link {
            files::link_points_to(source, &self.target)
        } else if let Some(text) = &self.link_text {
            files::link_holds(&self.target, text)
        } else if let Some(digest) = &self.digest {
            !self.target.is_symlink()
                && self.target.is_file()
                && mise_util::hash::file_hash_sha256(&self.target, None).is_ok_and(|d| &d == digest)
        } else {
            false
        }
    }

    /// Whether both are records of one file, which the older one may spell in
    /// another letter case on Windows.
    pub(crate) fn is_same_file(&self, older: &Self) -> bool {
        self.target == older.target || files::same_path_any_case(&self.target, &older.target)
    }

    /// Whether both say that the path holds the same.
    pub(crate) fn holds_the_same(&self, other: &Self) -> bool {
        self.digest == other.digest && self.link_text == other.link_text
    }

    /// Whether [`remove_paths`] would remove what is there now.
    pub(crate) fn is_removable(&self, opts: &RemoveOpts) -> bool {
        self.exists()
            && self.safe_to_remove()
            && (self.is_owned() || opts.force && self.digest.is_some() && !self.target.is_dir())
    }

    /// Whether a file or a link is there, whoever wrote it.
    pub(crate) fn is_file_or_link(&self) -> bool {
        file::is_symlink_or_junction(&self.target)
            || self
                .target
                .symlink_metadata()
                .is_ok_and(|meta| meta.is_file())
    }

    fn exists(&self) -> bool {
        self.target.symlink_metadata().is_ok() && !self.is_replaced_link()
    }

    /// Whether a real directory has taken the place of the link recorded here.
    /// Apply does that when a file belongs beneath the link. The entry stays
    /// for `mise dot undo`: a link it brings back is still known as mise's, and
    /// the next apply does not write through it. The directory itself is not
    /// what is recorded, so nothing lists or removes it.
    fn is_replaced_link(&self) -> bool {
        self.link_text.is_some()
            && self.target.is_dir()
            && !file::is_symlink_or_junction(&self.target)
    }

    /// Whether removing the path deletes only what sits at it. A symlinked
    /// directory at or above it, up to and including the entry target it
    /// was deployed under, makes the path resolve somewhere else, such as
    /// into a dotfiles source after a tree was folded into one directory
    /// link. A path that physically lies inside `dotfiles.root` is a source
    /// file, whatever it was recorded as. As root, neither is a path reached
    /// through a link another user could have made above the entry target.
    pub(crate) fn safe_to_remove(&self) -> bool {
        !behind_symlink(&self.target, &self.root)
            && !inside_dotfiles_root(&self.target)
            && crate::managed_files::untrusted_parent_as_root(&self.target)
                .is_ok_and(|reason| reason.is_none())
    }
}

fn records_dir() -> PathBuf {
    dirs::STATE.join("dotfiles").join("groups")
}

fn record_path(group: &str) -> PathBuf {
    records_dir().join(format!("{group}.toml"))
}

pub fn load_record(group: &str) -> Option<GroupRecord> {
    let path = record_path(group);
    if !path.exists() {
        return None;
    }
    match file::read_to_string(&path)
        .and_then(|body| toml::from_str::<GroupRecord>(&body).map_err(Into::into))
    {
        Ok(record) if record.version == GROUP_RECORD_VERSION && record.group == group => {
            Some(record)
        }
        Ok(_) => {
            warn!(
                "files: ignoring invalid dotfile group state {}",
                path.display_user()
            );
            None
        }
        Err(err) => {
            warn!(
                "files: failed to read dotfile group state {}: {err}",
                path.display_user()
            );
            None
        }
    }
}

/// Every group with a deployment record.
pub fn load_records() -> Vec<GroupRecord> {
    let Ok(entries) = std::fs::read_dir(records_dir()) else {
        return vec![];
    };
    entries
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            let path = entry.path();
            (path.extension().is_some_and(|e| e == "toml"))
                .then(|| path.file_stem()?.to_str().map(str::to_string))
                .flatten()
        })
        .filter(|name| valid_group_name(name))
        .filter_map(|name| load_record(&name).map(|record| (name, record)))
        .collect::<BTreeMap<_, _>>()
        .into_values()
        .collect()
}

fn save_record(record: &GroupRecord) {
    let path = record_path(&record.group);
    let result = if record.paths.is_empty() {
        if path.exists() {
            file::remove_file(&path)
        } else {
            Ok(())
        }
    } else {
        (|| -> Result<()> {
            file::create_dir_all(records_dir())?;
            file::write_atomic(&path, toml::to_string_pretty(record)?)
        })()
    };
    if let Err(err) = result {
        warn!(
            "files: failed to write dotfile group state {}: {err}",
            path.display_user()
        );
    }
}

/// Paths `req` has deployed and still owns.
pub(crate) fn deployed_paths(req: &FileRequest) -> Vec<RecordedPath> {
    let link = |source: PathBuf, target: PathBuf| {
        files::link_points_to(&source, &target).then(|| RecordedPath {
            target,
            root: req.target.clone(),
            link: Some(source),
            link_text: None,
            digest: None,
        })
    };
    let written = |target: PathBuf| {
        (!target.is_symlink() && target.is_file())
            .then(|| mise_util::hash::file_hash_sha256(&target, None).ok())
            .flatten()
            .map(|digest| RecordedPath {
                target,
                root: req.target.clone(),
                link: None,
                link_text: None,
                digest: Some(digest),
            })
    };
    let walked = || files::directory_source_files(req).unwrap_or_default();
    match req.mode {
        FileMode::Symlink => link(req.source.clone(), req.target.clone())
            .into_iter()
            .collect(),
        FileMode::SymlinkEach => walked()
            .into_iter()
            .filter_map(|(source, target)| link(source, target))
            .collect(),
        FileMode::Copy if req.source.is_dir() => walked()
            .into_iter()
            .filter_map(
                |(source, target)| match files::copy_kind(req, &source).ok()? {
                    CopyKind::Content => written(target),
                    CopyKind::Link(text) => {
                        files::link_holds(&target, &text).then(|| RecordedPath {
                            target,
                            root: req.target.clone(),
                            link: None,
                            link_text: Some(text),
                            digest: None,
                        })
                    }
                },
            )
            .collect(),
        FileMode::Copy | FileMode::Template | FileMode::Content | FileMode::Fnox => {
            written(req.target.clone()).into_iter().collect()
        }
        FileMode::Track | FileMode::Absent | FileMode::Permissions => vec![],
    }
}

/// After an apply, record what each group among `requests` now has on disk.
/// Paths under an applied entry's target are replaced by what it deployed
/// this time; the rest of the record (other entries of a partially applied
/// group) is kept. The links a directory copy made are recorded for every entry,
/// and its files in [`crate::copied_dirs`] for an entry outside of groups.
pub(crate) fn record_applied<'a>(requests: impl IntoIterator<Item = &'a FileRequest>) {
    let mut by_group: IndexMap<&str, Vec<&FileRequest>> = IndexMap::new();
    for req in requests {
        if let Some(group) = &req.group {
            by_group.entry(group).or_default().push(req);
        }
        if let Err(err) = crate::copied_links::record(req) {
            warn!("files: {err:#}");
        }
        crate::copied_dirs::record_applied(req);
    }
    for (group, reqs) in by_group {
        let mut record = load_record(group).unwrap_or_else(|| GroupRecord {
            group: group.to_string(),
            ..Default::default()
        });
        record.version = GROUP_RECORD_VERSION;
        // a narrowed entry says nothing about the paths it left out
        let applied = |path: &RecordedPath| {
            reqs.iter()
                .any(|req| req.target == path.root && req.selects(&path.target))
        };
        // a path reached through a linked directory is not one mise can
        // ever remove safely, so it is neither recorded nor kept
        let deployed = reqs
            .iter()
            .flat_map(|req| deployed_paths(req))
            .filter(RecordedPath::safe_to_remove)
            .collect::<Vec<_>>();
        // a path the group no longer deploys but still owns, such as the
        // copy of a source file since deleted, stays recorded until removed
        record.paths.retain(|path| {
            !deployed.iter().any(|p| p.is_same_file(path))
                && path.safe_to_remove()
                && (!applied(path)
                    || path.is_owned()
                    || path.is_replaced_link()
                    // edited since: `--prune` reports it, and `--force` removes it
                    || path.digest.is_some() && path.is_file_or_link())
        });
        record.paths.extend(deployed);
        save_record(&record);
    }
}

/// After an entry failed partway, record the files of `req` it did write,
/// replacing what the record held for them, and nothing it did not write.
pub(crate) fn record_written(req: &FileRequest, written: &[PathBuf]) {
    let Some(group) = &req.group else {
        crate::copied_dirs::record_written(req, written);
        return;
    };
    let paths = deployed_paths(req)
        .into_iter()
        .filter(|path| written.contains(&path.target) && path.safe_to_remove())
        .collect::<Vec<_>>();
    if paths.is_empty() {
        return;
    }
    let mut record = load_record(group).unwrap_or_else(|| GroupRecord {
        group: group.to_string(),
        ..Default::default()
    });
    record.version = GROUP_RECORD_VERSION;
    record
        .paths
        .retain(|recorded| !paths.iter().any(|p| p.is_same_file(recorded)));
    record.paths.extend(paths);
    save_record(&record);
}

/// What groups deployed that no active entry deploys now. That is every
/// file of a group deselected by `[bootstrap] dotfile_groups` or no longer
/// declared, and every file a still-active group stopped deploying: one its
/// `exclude` now skips, an entry removed from it, or the copy of a source
/// file since deleted. Each returned record holds only those paths.
///
/// A path an active entry deploys is never orphaned, whichever group
/// recorded it: a declaration moved from one group to another keeps its
/// file. Nor is one that an active edit manages a part of.
pub fn orphaned(active: &[FileRequest], edits: &[EditRequest]) -> Vec<GroupRecord> {
    let records = load_records();
    if records.is_empty() {
        return vec![];
    }
    let claimed = claimed_paths(active).with_edits(edits);
    records
        .into_iter()
        // a declared group that failed to expand still owns its files
        .filter(|record| !unexpanded().contains(&record.group))
        .filter_map(|mut record| {
            record
                .paths
                .retain(|path| !claimed.has(path) && !path.is_replaced_link());
            (!record.paths.is_empty()).then_some(record)
        })
        .collect()
}

/// `record` without the paths an active entry outside its group deploys
/// now: what another group or an ungrouped entry took over is theirs, even
/// when it still matches what this group wrote.
pub fn without_claimed(record: &GroupRecord, active: &[FileRequest]) -> GroupRecord {
    let others = active
        .iter()
        .filter(|req| req.group.as_deref() != Some(record.group.as_str()));
    let claimed = claimed_paths(others);
    GroupRecord {
        paths: record
            .paths
            .iter()
            .filter(|path| !claimed.has(path))
            .cloned()
            .collect(),
        ..record.clone()
    }
}

/// The paths that active entries deploy, see [`claimed_paths`].
pub(crate) struct Claimed {
    paths: HashSet<PathBuf>,
    ids: HashMap<FileId, Vec<PathBuf>>,
}

impl Claimed {
    pub(crate) fn new(paths: HashSet<PathBuf>) -> Self {
        let mut ids: HashMap<_, Vec<_>> = HashMap::new();
        for path in &paths {
            if let Some(id) = file_id(path) {
                ids.entry(id).or_default().push(path.clone());
            }
        }
        Self { paths, ids }
    }

    /// With the files that `edits` manage a part of: one of them may be there
    /// only because the edit found nothing to change in what mise had deployed.
    pub(crate) fn with_edits(mut self, edits: &[EditRequest]) -> Self {
        self.paths
            .extend(edits.iter().map(|edit| edit.path.clone()));
        Self::new(self.paths)
    }

    /// Whether `path` is one of the claimed paths, or a recreated link that one
    /// of them lies beneath: apply puts a directory in its place, and until then
    /// removing the link would take the way to that file along.
    pub(crate) fn has(&self, path: &RecordedPath) -> bool {
        self.paths.contains(&path.target)
            || path.link_text.is_some()
                && self
                    .paths
                    .iter()
                    .any(|target| target.starts_with(&path.target))
            // `Old` and `old` are one file where case is ignored
            || file_id(&path.target)
                .and_then(|id| self.ids.get(&id))
                .is_some_and(|same| {
                    same.iter()
                        .any(|claimed| !is_another_hard_link(&path.target, claimed))
                })
    }
}

#[cfg(unix)]
type FileId = (u64, u64);
#[cfg(windows)]
type FileId = (u32, u64);

/// What tells the file or link at `path` from others, following nothing.
#[cfg(unix)]
fn file_id(path: &Path) -> Option<FileId> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(path).ok()?;
    Some((meta.dev(), meta.ino()))
}

#[cfg(windows)]
fn file_id(path: &Path) -> Option<FileId> {
    file::windows_file_id(path, false)
}

/// Whether `a` and `b`, which are one file, are two hard links to it: removing
/// one leaves the other. False when they may be two spellings of one name, or
/// when that cannot be told.
fn is_another_hard_link(a: &Path, b: &Path) -> bool {
    let dir_id = |path: &Path| file_id(&path.parent()?.canonicalize().ok()?);
    let (Some(dir_a), Some(dir_b)) = (dir_id(a), dir_id(b)) else {
        return false;
    };
    // the directory lists a file once, by the name it was made with
    let is_listed = |path: &Path| {
        path.parent()
            .and_then(|dir| std::fs::read_dir(dir).ok())
            .is_some_and(|entries| {
                entries
                    .flatten()
                    .any(|entry| Some(entry.file_name().as_os_str()) == path.file_name())
            })
    };
    dir_a != dir_b || a.file_name() != b.file_name() && is_listed(a) && is_listed(b)
}

/// Every target path an active entry deploys: its target, and each file of
/// a tree it walks. Tracking only observes a file, a permissions-only entry
/// only adjusts one, and an absent entry removes one, so none of them takes
/// a file over from the group that deployed it.
pub(crate) fn claimed_paths<'a>(active: impl IntoIterator<Item = &'a FileRequest>) -> Claimed {
    let mut paths = HashSet::new();
    for req in active {
        if matches!(
            req.mode,
            FileMode::Track | FileMode::Permissions | FileMode::Absent
        ) {
            continue;
        }
        paths.insert(req.target.clone());
        if matches!(req.mode, FileMode::SymlinkEach | FileMode::Copy) && req.source.is_dir() {
            paths.extend(
                files::directory_source_files(req)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(_, target)| target),
            );
        }
    }
    Claimed::new(paths)
}

/// Whether `target` is reached through a symlinked directory below `root`:
/// removing it would delete a file wherever that link points, such as in a
/// dotfiles source.
fn behind_symlink(target: &Path, root: &Path) -> bool {
    target
        .ancestors()
        .skip(1)
        .take_while(|dir| dir.starts_with(root))
        // a junction redirects a Windows directory the way a symlink does
        .any(file::is_symlink_or_junction)
}

/// Whether `target`'s directory physically lies inside `dotfiles.root`.
fn inside_dotfiles_root(target: &Path) -> bool {
    let (Some(parent), Ok(root)) = (target.parent(), files::dotfiles_root().canonicalize()) else {
        return false;
    };
    parent
        .canonicalize()
        .is_ok_and(|parent| parent.starts_with(root))
}

pub struct RemoveOpts {
    pub dry_run: bool,
    pub force: bool,
    /// The targets that the confirmation prompt listed, if only those may be
    /// removed. One that could not be removed then, such as an edited file, was
    /// not listed, and stays if it can be removed by now.
    pub shown: Option<HashSet<PathBuf>>,
}

impl GroupRecord {
    /// Only the paths that `asked` holds for the same group.
    pub fn among(mut self, asked: &[Self]) -> Self {
        self.paths.retain(|path| {
            asked
                .iter()
                .any(|record| record.group == self.group && record.paths.contains(path))
        });
        self
    }
}

/// Remove what `record` deployed: links still pointing at their source and
/// files still holding what mise wrote (any file with `force`). Anything
/// else is left with a warning, and the record keeps it so a later
/// `--force` can still find it. Directories emptied on the way are removed
/// up to the entry target. Each removed path is added to `written`, also when
/// this fails later.
pub fn remove_recorded(
    record: &GroupRecord,
    opts: &RemoveOpts,
    written: &mut Vec<PathBuf>,
) -> Result<()> {
    let Removal {
        removed,
        kept,
        failed,
    } = remove_paths(&record.paths, Some(&record.group), opts);
    if !opts.dry_run {
        crate::copied_dirs::forget_gone(record.paths.iter().map(|path| path.target.as_path()));
    }
    written.extend(removed);
    // `record` may be only part of what the group deployed (see
    // [`orphaned`]); the rest of the stored record stays
    if !opts.dry_run
        && let Some(mut stored) = load_record(&record.group)
    {
        let handled = record
            .paths
            .iter()
            .filter(|path| !kept.contains(path))
            .map(|path| &path.target)
            .collect::<HashSet<_>>();
        stored.paths.retain(|path| !handled.contains(&path.target));
        save_record(&stored);
    }
    if !opts.dry_run {
        files::forget_group_symlink_each_states(&record.group);
    }
    failed.map_or(Ok(()), Err)
}

/// Whether nothing is at `path`. False when that cannot be told, as in a
/// directory that cannot be read.
pub(crate) fn is_gone(path: &Path) -> bool {
    use std::io::ErrorKind::{NotADirectory, NotFound};
    path.symlink_metadata()
        .is_err_and(|err| matches!(err.kind(), NotFound | NotADirectory))
}

/// What [`remove_paths`] did, also when it stopped early: a path that is gone
/// must leave its record then too, or a later prune would take one the user
/// makes there.
pub(crate) struct Removal {
    pub(crate) removed: Vec<PathBuf>,
    /// left in place, with those it did not get to
    kept: Vec<RecordedPath>,
    /// why it stopped early
    pub(crate) failed: Option<jdx_err::Report>,
}

/// Remove the recorded `paths` for [`remove_recorded`], which describes what
/// stays. `group` names the group they belong to in messages.
pub(crate) fn remove_paths(
    paths: &[RecordedPath],
    group: Option<&str>,
    opts: &RemoveOpts,
) -> Removal {
    let mut removed = vec![];
    let mut kept = vec![];
    let failed = remove_each(paths, group, opts, &mut removed, &mut kept).err();
    if failed.is_some() {
        kept = paths
            .iter()
            .filter(|path| !is_gone(&path.target) && !removed.contains(&path.target))
            .cloned()
            .collect();
    }
    Removal {
        removed,
        kept,
        failed,
    }
}

fn remove_each(
    paths: &[RecordedPath],
    group: Option<&str>,
    opts: &RemoveOpts,
    removed: &mut Vec<PathBuf>,
    kept: &mut Vec<RecordedPath>,
) -> Result<()> {
    let label = group.map_or_else(String::new, |group| format!("group {group}: "));
    let created = crate::created_dirs::CreatedDirs::load();
    for path in paths {
        if !path.exists() {
            // in a directory that cannot be read, it may still be there
            if !is_gone(&path.target) && !path.is_replaced_link() {
                kept.push(path.clone());
            }
            continue;
        }
        if !path.safe_to_remove() {
            warn!(
                "files: {label}{} resolves through a linked directory or into dotfiles.root now, leaving it",
                path.target.display_user()
            );
            kept.push(path.clone());
            continue;
        }
        if !path.is_removable(opts) {
            warn!(
                "files: {label}{} changed since mise deployed it, leaving it{}",
                path.target.display_user(),
                if path.digest.is_some() {
                    " (use --force to remove it)"
                } else {
                    ""
                }
            );
            kept.push(path.clone());
            continue;
        }
        if opts
            .shown
            .as_ref()
            .is_some_and(|shown| !shown.contains(&path.target))
        {
            warn!(
                "files: {label}leaving {}, which changed while mise asked",
                path.target.display_user()
            );
            kept.push(path.clone());
            continue;
        }
        if opts.dry_run {
            miseprintln!("rm {}", path.target.display_user());
            continue;
        }
        let pending = journal::begin_changes(
            "dotfiles",
            &path.target.display_user(),
            [path.target.clone()],
        )?;
        let removal = remove_no_follow(&path.root, &path.target);
        // nothing changed on a failure, which closes the change as well
        journal::commit_changes(pending);
        if let Err(err) = removal {
            // one path that cannot be removed safely does not stop the rest
            warn!("files: {label}{err:#}");
            kept.push(path.clone());
            continue;
        }
        info!(
            "files: removed {}{}",
            path.target.display_user(),
            group.map_or_else(String::new, |group| format!(" (group {group})"))
        );
        removed.push(path.target.clone());
        // a directory that has to stay is no reason to stop
        if let Some(parent) = path.target.parent()
            && let Err(err) = remove_empty_dirs(parent, &path.root, &created)
        {
            warn!("files: {label}{err:#}");
        }
    }
    Ok(())
}

/// Remove `target` without following a symlink on the way from `root`: each
/// directory is opened from the one above it with `O_NOFOLLOW`, and the file
/// is unlinked from the last, so a directory swapped for a link after the
/// safety check fails the removal instead of redirecting it into a source
/// tree.
#[cfg(unix)]
fn remove_no_follow(root: &Path, target: &Path) -> Result<()> {
    use jdx_err::WrapErr;
    use nix::fcntl::{OFlag, open, openat};
    use nix::sys::stat::Mode;
    use nix::unistd::{UnlinkatFlags, unlinkat};

    let failed = || format!("failed to remove {}", target.display_user());
    // a single-file entry's target is its own root: start from its parent
    let start = if target == root {
        root.parent().unwrap_or(root)
    } else {
        root
    };
    let rel = target.strip_prefix(start).wrap_err_with(failed)?;
    let mut components = rel.components().collect::<Vec<_>>();
    let Some(name) = components.pop() else {
        bail!("{}: nothing to remove", target.display_user());
    };
    let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    // only directories at or below the root are never followed; the parent
    // of a single-file root, such as a symlinked ~/.config, may be a link
    let start_flags = if start == root {
        flags
    } else {
        flags - OFlag::O_NOFOLLOW
    };
    let mut dir = open(start, start_flags, Mode::empty()).wrap_err_with(failed)?;
    for component in components {
        dir = openat(&dir, component.as_os_str(), flags, Mode::empty()).wrap_err_with(failed)?;
    }
    unlinkat(&dir, name.as_os_str(), UnlinkatFlags::NoRemoveDir).wrap_err_with(failed)?;
    Ok(())
}

/// Windows has no descriptor-relative unlink to pin the directories down,
/// so the safety checks run again right before the removal: a directory
/// swapped for a link or junction since planning is refused, and only the
/// moment between this check and the removal remains.
#[cfg(not(unix))]
fn remove_no_follow(root: &Path, target: &Path) -> Result<()> {
    if behind_symlink(target, root) || inside_dotfiles_root(target) {
        bail!(
            "{} now resolves through a linked directory or into dotfiles.root",
            target.display_user()
        );
    }
    // on Windows, a directory link is not removed as a file
    if file::is_symlink_or_junction(target) {
        return file::remove_symlink_or_junction(target);
    }
    file::remove_file(target)
}

/// Remove empty directories from `dir` up to, but not including, `root`,
/// and never the home directory (`~` or the user's own). Under a root that records the directories
/// mise created there, only those go: an empty one of the user's stays.
fn remove_empty_dirs(dir: &Path, root: &Path, created: &CreatedDirs) -> Result<()> {
    let mut removed = vec![];
    let mut dir = Some(dir);
    while let Some(d) = dir {
        if d == root
            || !d.starts_with(root)
            || d == *dirs::TILDE_HOME
            || d == *dirs::HOME
            || !created.may_remove(root, d)
            || !d.is_dir()
            || d.read_dir()?.next().is_some()
        {
            break;
        }
        file::remove_dir(d)?;
        removed.push(d.to_path_buf());
        dir = d.parent();
    }
    crate::created_dirs::forget(&removed);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `schema/mise.json` describes a group from `mise_config::dotfiles::DotfileGroupDecl`, so
    /// the keys this parser reads must be exactly the ones it declares.
    #[test]
    fn group_keys_match_the_declaration() {
        use mise_config::de::struct_fields;
        use mise_config::dotfiles::DotfileGroupDecl;
        let parsed: std::collections::BTreeSet<_> = struct_fields::<GroupToml>().iter().collect();
        let declared: std::collections::BTreeSet<_> =
            struct_fields::<DotfileGroupDecl>().iter().collect();
        assert_eq!(parsed, declared);
    }

    fn expand(dir: &Path, entries: &str) -> Result<(Vec<FileRequest>, Vec<EditRequest>)> {
        let root = dir.join("root");
        file::create_dir_all(&root)?;
        let group: GroupToml = toml::from_str(&format!(
            "root = {root:?}\ntarget = {target:?}\nmode = \"copy\"\n[entries]\n{entries}",
            target = dir.join("home"),
        ))?;
        let origin = ResourceOrigin {
            config: dir.join("mise.toml"),
            config_root: dir.to_path_buf(),
            environment: vec![],
            source: None,
        };
        expand_group("common", group, dir, &origin, &None)
    }

    #[test]
    fn a_group_without_a_root_deploys_the_directory_named_after_it() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let group: GroupToml = toml::from_str(&format!(
            "target = {:?}\nexclude = [\"*.md\"]",
            dir.path().join("home")
        ))?;
        let origin = ResourceOrigin {
            config: dir.path().join("mise.toml"),
            config_root: dir.path().to_path_buf(),
            environment: vec![],
            source: None,
        };
        let (files, _) = expand_group("pkg", group, dir.path(), &origin, &None)?;
        let [tree] = files.as_slice() else {
            panic!("expected the tree only, got {files:?}");
        };
        assert_eq!(tree.group.as_deref(), Some("pkg"));
        assert_eq!(tree.source, group_root("pkg"));
        assert!(tree.exclude.iter().any(|p| p.as_str() == "*.md"));
        Ok(())
    }

    #[test]
    fn a_capture_judges_each_path_by_the_entry_that_deploys_it() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let live = dir.path().join("home/app");
        for file in [
            "a.conf",
            "b.bak",
            "edit.toml",
            "edited.toml",
            "notes",
            "own.bak",
            "rc",
            "sub/c",
            "sub/local",
        ] {
            file::create_dir_all(live.join(file).parent().unwrap())?;
            file::write(live.join(file), file)?;
        }
        // `own.bak` matches an exclusion, but has an entry that deploys it.
        // Nothing would bring these back from the source: `notes`, which an
        // entry deploys somewhere else, `rc`, which one deploys from another
        // file, `edited.toml`, which an edit changes in place, and `edit.toml`,
        // the source of that edit.
        file::create_dir_all(dir.path().join("root/templates"))?;
        file::write(dir.path().join("root/templates/rc"), "old")?;
        let group: GroupToml = toml::from_str(&format!(
            "root = {root:?}\ntarget = {target:?}\nexclude = [\"*.bak\"]\n[entries]\n{notes:?} = {{ source = \"app/notes\", mode = \"copy\" }}\n{own:?} = {{ source = \"app/../app/own.bak\", mode = \"copy\" }}\n{sub:?} = {{ exclude = [\"local\"] }}\n{rc:?} = {{ source = \"templates/rc\", mode = \"copy\" }}\n{edited:?} = {{ source = \"app/edit.toml\", merge = true }}",
            root = dir.path().join("root"),
            target = dir.path().join("home"),
            notes = dir.path().join("elsewhere/notes"),
            own = live.join("own.bak"),
            sub = live.join("sub"),
            rc = live.join("rc"),
            edited = live.join("edited.toml/defaults"),
        ))?;
        let origin = ResourceOrigin {
            config: dir.path().join("mise.toml"),
            config_root: dir.path().to_path_buf(),
            environment: vec![],
            source: None,
        };
        let (files, _) = expand_group("common", group, dir.path(), &origin, &None)?;
        let stored = dir.path().join("root/app");
        let capture = files::DirectoryCapture::new(&files[0], &files, &live, &stored);
        assert!(!capture.holds_only_excluded()?);
        let deployed = capture.deployed_entries();
        let mut deployed: Vec<_> = deployed.iter().map(|entry| &entry.target).collect();
        deployed.sort();
        assert_eq!(deployed, [&live.join("own.bak"), &live.join("sub")]);
        assert!(capture.respelled().is_empty());
        file::rename(&live, &stored)?;
        let excluded = capture.excluded_from_capture()?;
        let expected = [
            "b.bak",
            "edit.toml",
            "edited.toml",
            "notes",
            "rc",
            "sub/local",
        ]
        .map(PathBuf::from);
        assert_eq!(excluded, expected);
        Ok(())
    }

    #[test]
    fn a_capture_names_paths_as_the_entry_around_them_does() -> Result<()> {
        // an entry's own `dot_prefix` applies beneath it, not the group's
        for (group_dotted, name) in [(true, "dot-nvim"), (false, ".nvim")] {
            let dir = tempfile::tempdir()?;
            let live = dir.path().join("home/app");
            let init = live.join("sub").join(name).join("init.lua");
            // an entry may deploy from and to a literal `dot-` name
            let literal = live.join("dot-literal/rc");
            let plain = live.join("dot-plain/new.conf");
            for file in [&init, &literal, &plain] {
                file::create_dir_all(file.parent().unwrap())?;
                file::write(file, "live")?;
            }
            let group: GroupToml = toml::from_str(&format!(
                "root = {root:?}\ntarget = {target:?}\ndot_prefix = {group_dotted}\nexclude = [\"dot-literal\"]\n[entries]\n{sub:?} = {{ dot_prefix = {sub_dotted}, exclude = [\"local\"] }}\n{init:?} = {{ source = \"app/sub/dot-nvim/init.lua\", mode = \"copy\" }}\n{literal:?} = {{ source = \"app/dot-literal/rc\", mode = \"copy\" }}\n{plain:?} = {{ source = \"app/dot-plain\", dot_prefix = false, exclude = [\"README.md\"] }}",
                plain = live.join("dot-plain"),
                root = dir.path().join("root"),
                target = dir.path().join("home"),
                sub = live.join("sub"),
                sub_dotted = !group_dotted,
            ))?;
            let origin = ResourceOrigin {
                config: dir.path().join("mise.toml"),
                config_root: dir.path().to_path_buf(),
                environment: vec![],
                source: None,
            };
            let stored = dir.path().join("root/app");
            file::create_dir_all(stored.join("sub/dot-nvim"))?;
            file::write(stored.join("sub/dot-nvim/init.lua"), "old")?;
            file::write(stored.join("sub/dot-nvim/local"), "local")?;
            for file in ["dot-literal/other", "dot-literal/rc", "dot-plain/README.md"] {
                file::create_dir_all(stored.join(file).parent().unwrap())?;
                file::write(stored.join(file), "old")?;
            }
            let (files, _) = expand_group("common", group, dir.path(), &origin, &None)?;
            let capture = files::DirectoryCapture::new(&files[0], &files, &live, &stored);
            assert_eq!(capture.deployed_entries().len(), 4, "{name}");
            assert_eq!(
                capture.excluded_in_source()?,
                [
                    "dot-literal/other",
                    "dot-plain/README.md",
                    "sub/dot-nvim/local"
                ]
                .map(PathBuf::from),
                "{name}"
            );
            assert_eq!(
                capture.live_path(Path::new("sub/dot-nvim/local")),
                init.with_file_name("local")
            );
            let renames = (!group_dotted).then(|| {
                let sub = stored.join("sub");
                (sub.join(".nvim"), sub.join("dot-nvim"))
            });
            assert_eq!(capture.respelled(), renames.as_slice(), "{name}");
            file::remove_all(&stored)?;
            file::rename(&live, &stored)?;
            assert_eq!(
                capture.excluded_from_capture()?,
                Vec::<PathBuf>::new(),
                "{name}"
            );
            for kept in ["dot-literal/other", "dot-plain/README.md"] {
                assert_eq!(capture.restored_path(Path::new(kept))?, Path::new(kept));
            }
        }
        Ok(())
    }

    #[test]
    fn a_capture_renames_what_an_entry_deploys_from_a_dot_name() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let live = dir.path().join("home/app");
        file::create_dir_all(live.join(".sub"))?;
        file::write(live.join(".rc"), "rc")?;
        file::write(live.join(".sub/.inner"), "inner")?;
        file::create_dir_all(live.join(".foo"))?;
        file::write(live.join(".foo/foo"), "foo")?;
        // `.mid` has no entry, but what is in it does
        file::create_dir_all(live.join(".mid"))?;
        for name in ["a", "b", "c", "skipped"] {
            file::write(live.join(".mid").join(name), name)?;
        }
        let group: GroupToml = toml::from_str(&format!(
            "root = {root:?}\ntarget = {target:?}\ndot_prefix = true\nexclude = [\"*.bak\", \"/app/dot-foo/anchored\", \"/app/dot-mid/skipped\"]\n[entries]\n{rc:?} = {{ mode = \"copy\" }}\n{sub:?} = {{ exclude = [\"local\"] }}\n{inner:?} = {{ mode = \"copy\" }}\n{a:?} = {{ source = \"app/.mid/a\", mode = \"copy\" }}\n{b:?} = {{ mode = \"copy\" }}",
            a = live.join(".mid/a"),
            b = live.join(".mid/b"),
            root = dir.path().join("root"),
            target = dir.path().join("home"),
            rc = live.join(".rc"),
            sub = live.join(".sub"),
            inner = live.join(".sub/.inner"),
        ))?;
        let origin = ResourceOrigin {
            config: dir.path().join("mise.toml"),
            config_root: dir.path().to_path_buf(),
            environment: vec![],
            source: None,
        };
        let (files, _) = expand_group("common", group, dir.path(), &origin, &None)?;
        let stored = dir.path().join("root/app");
        let capture = files::DirectoryCapture::new(&files[0], &files, &live, &stored);
        assert_eq!(capture.deployed_entries().len(), 5);
        let mut respelled = capture.respelled().to_vec();
        respelled.sort();
        let mut expected = vec![
            (stored.join(".mid"), stored.join("dot-mid")),
            // its entry, the first in there, keeps the directory's live name
            (stored.join("dot-mid/a"), stored.join(".mid/a")),
            (stored.join(".rc"), stored.join("dot-rc")),
            (stored.join(".sub"), stored.join("dot-sub")),
            (
                stored.join("dot-sub/.inner"),
                stored.join("dot-sub/dot-inner"),
            ),
        ];
        expected.sort();
        assert_eq!(respelled, expected);
        // what an earlier capture stored is judged by the same entries
        file::create_dir_all(stored.join("dot-sub"))?;
        file::write(stored.join("dot-sub/local"), "local")?;
        file::write(stored.join("dot-sub/old"), "old")?;
        file::write(stored.join("dot-rc"), "old")?;
        assert_eq!(
            capture.excluded_in_source()?,
            [PathBuf::from("dot-sub/local")]
        );
        file::remove_all(&stored)?;
        file::rename(&live, &stored)?;
        assert_eq!(
            capture.excluded_from_capture()?,
            [PathBuf::from(".mid/skipped")]
        );
        // an excluded file goes where its directory is now, unless only the
        // old spelling is excluded
        let restored = |rel: &str| capture.restored_path(Path::new(rel));
        assert_eq!(restored("dot-foo/a.bak")?, Path::new(".foo/a.bak"));
        assert_eq!(restored("dot-foo/anchored")?, Path::new("dot-foo/anchored"));
        assert_eq!(restored("dot-gone/a.bak")?, Path::new("dot-gone/a.bak"));
        Ok(())
    }

    #[test]
    fn an_entry_outside_the_target_deploys_its_own_source() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let elsewhere = dir.path().join("elsewhere");
        let (files, edits) = expand(
            dir.path(),
            &format!(
                "{:?} = {{ source = \"app\", mode = \"symlink\" }}\n{:?} = {{ source = \"env.toml\", merge = true }}",
                elsewhere.join(".app"),
                elsewhere.join("env.toml/defaults"),
            ),
        )?;
        let [tree, entry] = files.as_slice() else {
            panic!("expected the tree and one entry, got {files:?}");
        };
        assert_eq!(entry.target, elsewhere.join(".app"));
        assert_eq!(entry.source, dir.path().join("root/app"));
        assert_eq!(entry.group.as_deref(), Some("common"));
        let [edit] = edits.as_slice() else {
            panic!("expected one edit, got {edits:?}");
        };
        assert_eq!(edit.path, elsewhere.join("env.toml"));
        // the walk skips the sources deployed elsewhere, and nothing else
        let mut skipped = tree.exclude.iter().map(|p| p.as_str()).collect::<Vec<_>>();
        skipped.sort();
        assert_eq!(skipped, ["/app", "/env.toml"]);
        Ok(())
    }

    #[test]
    fn a_wildcard_entry_takes_its_matches_out_of_the_tree() -> Result<()> {
        let dir = tempfile::tempdir()?;
        file::create_dir_all(dir.path().join("root/extras"))?;
        file::write(dir.path().join("root/extras/home"), "")?;
        file::write(dir.path().join("root/config"), "")?;
        // the key names no path in the target, and its one match deploys there
        let (files, _) = expand(
            dir.path(),
            &format!(
                "{:?} = {{ source = \"extras/*\", mode = \"copy\" }}",
                dir.path().join("*/config")
            ),
        )?;
        let [tree, entry] = files.as_slice() else {
            panic!("expected the tree and one entry, got {files:?}");
        };
        assert_eq!(entry.target, dir.path().join("home/config"));
        // the walk skips where the match deploys and where it comes from
        for cut in ["/config", "/extras/home"] {
            assert!(tree.exclude.iter().any(|p| p.as_str() == cut), "{tree:?}");
        }
        Ok(())
    }

    #[test]
    fn a_wildcard_entry_takes_its_matches_out_of_a_walking_entry() -> Result<()> {
        let dir = tempfile::tempdir()?;
        file::create_dir_all(dir.path().join("root/app"))?;
        file::write(dir.path().join("root/app/settings"), "")?;
        file::create_dir_all(dir.path().join("root/extras"))?;
        file::write(dir.path().join("root/extras/app"), "")?;
        // the wildcard's one match deploys inside the directory `app` walks
        let (files, _) = expand(
            dir.path(),
            &format!(
                "{:?} = {{ source = \"app\", mode = \"copy\" }}\n{:?} = {{ source = \"extras/*\", mode = \"copy\" }}",
                dir.path().join("app"),
                dir.path().join("*/settings"),
            ),
        )?;
        let [_tree, app, settings] = files.as_slice() else {
            panic!("expected the tree and two entries, got {files:?}");
        };
        assert_eq!(settings.target, dir.path().join("app/settings"));
        assert!(
            app.exclude.iter().any(|p| p.as_str() == "/settings"),
            "{app:?}"
        );
        assert!(settings.exclude.is_empty(), "{settings:?}");
        Ok(())
    }

    #[test]
    fn an_edit_is_cut_out_of_a_wildcard_entry_that_walks_over_it() -> Result<()> {
        let dir = tempfile::tempdir()?;
        file::create_dir_all(dir.path().join("root/extras/app"))?;
        file::write(dir.path().join("root/extras/app/rc"), "")?;
        // the key of the entry that walks `apps/app` does not name it
        let (files, edits) = expand(
            dir.path(),
            &format!(
                "{:?} = {{ source = \"extras/*\", mode = \"copy\" }}\n{:?} = {{ line = \"x\" }}",
                dir.path().join("apps/*"),
                dir.path().join("apps/app/rc/x"),
            ),
        )?;
        let [_tree, app] = files.as_slice() else {
            panic!("expected the tree and one entry, got {files:?}");
        };
        assert_eq!(app.target, dir.path().join("apps/app"));
        assert_eq!(edits.len(), 1);
        assert!(app.exclude.iter().any(|p| p.as_str() == "/rc"), "{app:?}");
        Ok(())
    }

    #[test]
    fn an_entry_outside_the_target_needs_its_own_source() {
        let dir = tempfile::tempdir().unwrap();
        for (entry, expected) in [
            // no path in the tree to find a source at
            (
                format!(
                    "{:?} = {{ mode = \"symlink\" }}",
                    dir.path().join("elsewhere")
                ),
                "needs a source",
            ),
            // the group's target, and a directory that contains it
            (
                format!("{:?} = \"app\"", dir.path().join("home")),
                "must not be the group's target",
            ),
            (
                format!("{:?} = \"app\"", dir.path()),
                "must not be the group's target",
            ),
        ] {
            let err = expand(dir.path(), &entry).unwrap_err().to_string();
            assert!(err.contains(expected), "{err}");
        }
        // a variant target is compared as it deploys, after rendering
        for variant_target in [
            dir.path().join("home").to_string_lossy().to_string(),
            "{{ config_root }}/home".to_string(),
            "{{ config_root }}".to_string(),
        ] {
            let entry = format!(
                "{:?} = {{ source = \"app\", variants = [{{ default = true, target = {variant_target:?} }}] }}",
                dir.path().join("home/app"),
            );
            let err = expand(dir.path(), &entry).unwrap_err().to_string();
            assert!(err.contains("must not be the group's target"), "{err}");
        }
        // a wildcard is compared as it deploys too, match by match
        file::create_dir_all(dir.path().join("root/extras")).unwrap();
        file::write(dir.path().join("root/extras/other"), "").unwrap();
        let wildcard = format!(
            "{:?} = {{ source = \"extras/*\", mode = \"copy\" }}",
            dir.path().join("*")
        );
        assert!(expand(dir.path(), &wildcard).is_ok());
        file::write(dir.path().join("root/extras/home"), "").unwrap();
        let err = expand(dir.path(), &wildcard).unwrap_err().to_string();
        assert!(err.contains("must not be the group's target"), "{err}");
        // an entry that takes no source needs none
        let absent = format!(
            "{:?} = {{ mode = \"absent\" }}",
            dir.path().join("elsewhere")
        );
        assert!(expand(dir.path(), &absent).is_ok());
    }

    #[test]
    fn a_group_edit_reads_its_source_from_the_group_root() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let home = dir.path().join("home");
        let key = home.join(".config/app/env.toml");
        let (files, edits) = expand(
            dir.path(),
            &format!(
                "{:?} = {{ source = \"../templates/env.toml\", merge = \"missing\", permissions = \"0600\" }}",
                format!("{}/defaults", key.display())
            ),
        )?;
        let [edit] = edits.as_slice() else {
            panic!("expected one edit, got {edits:?}");
        };
        assert_eq!(edit.group.as_deref(), Some("common"));
        assert_eq!(edit.path, key);
        assert_eq!(edit.id, "defaults");
        assert_eq!(edit.base, dir.path().join("root"));
        assert_eq!(
            edit.op.source_file(),
            Some(dir.path().join("root/../templates/env.toml").as_path())
        );
        // the walk of the tree skips the file the edit changes
        let [tree] = files.as_slice() else {
            panic!("expected the tree only, got {files:?}");
        };
        assert!(
            tree.exclude
                .iter()
                .any(|p| p.as_str() == "/.config/app/env.toml")
        );
        Ok(())
    }

    #[test]
    fn a_source_that_leaves_and_reenters_the_root_is_still_skipped_by_the_walk() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let key = dir.path().join("home/settings.json");
        let (files, _) = expand(
            dir.path(),
            &format!(
                "{:?} = {{ source = \"../root/templates/defaults.json\", merge = true }}",
                format!("{}/owned", key.display())
            ),
        )?;
        assert!(
            files[0]
                .exclude
                .iter()
                .any(|p| p.as_str() == "/templates/defaults.json")
        );
        Ok(())
    }

    #[test]
    fn a_root_with_dot_dot_still_skips_the_sources_inside_it() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("root/../root");
        let group: GroupToml = toml::from_str(&format!(
            "root = {root:?}\ntarget = {target:?}\nmode = \"copy\"\n[entries]\n{key:?} = {{ source = \"templates/defaults.json\", merge = true }}",
            target = dir.path().join("home"),
            key = format!("{}/owned", dir.path().join("home/settings.json").display()),
        ))?;
        let origin = ResourceOrigin {
            config: dir.path().join("mise.toml"),
            config_root: dir.path().to_path_buf(),
            environment: vec![],
            source: None,
        };
        let (files, _) = expand_group("common", group, dir.path(), &origin, &None)?;
        assert!(
            files[0]
                .exclude
                .iter()
                .any(|p| p.as_str() == "/templates/defaults.json")
        );
        Ok(())
    }

    #[test]
    fn a_group_merge_without_a_source_reads_the_same_path_in_the_root() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let key = dir.path().join("home/settings.json");
        let (files, edits) = expand(
            dir.path(),
            &format!(
                "{:?} = {{ merge = true }}",
                format!("{}/owned", key.display())
            ),
        )?;
        assert_eq!(
            edits[0].op.source_file(),
            Some(dir.path().join("root/settings.json").as_path())
        );
        // the source is the edit's, not a file to deploy as well
        assert!(
            files[0]
                .exclude
                .iter()
                .any(|p| p.as_str() == "/settings.json")
        );
        Ok(())
    }

    #[test]
    fn a_group_edit_is_refused_when_it_is_not_an_edit_of_a_file_in_the_target() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let home = dir.path().join("home");
        for (entries, expected) in [
            (
                format!(
                    "{:?} = {{ merge = true }}",
                    format!("{}/outside.toml/x", dir.path().display())
                ),
                "needs a source",
            ),
            (
                format!("{:?} = {{ line = \"x\" }}", format!("{}/x", home.display())),
                "must not be the group's target",
            ),
            (
                format!(
                    "{:?} = {{ line = \"x\" }}",
                    format!("{}/link/../.rc/x", home.display())
                ),
                "must not contain",
            ),
            (
                format!(
                    "{:?} = {{ line = \"x\", mode = \"copy\" }}",
                    format!("{}/.rc/x", home.display())
                ),
                "mode applies to whole-file entries",
            ),
            (
                format!(
                    "{:?} = {{ line = \"x\", permissions = \"0600\" }}",
                    format!("{}/.rc/x", home.display())
                ),
                "permissions applies to whole-file entries",
            ),
        ] {
            let err = expand(dir.path(), &entries).unwrap_err().to_string();
            assert!(err.contains(expected), "{err}");
        }
        Ok(())
    }

    #[test]
    fn group_edits_follow_the_selection() {
        let selected = ["common".to_string()];
        assert!(group_selected(None, Some(&selected)));
        assert!(group_selected(Some("common"), None));
        assert!(group_selected(Some("common"), Some(&selected)));
        assert!(!group_selected(Some("work"), Some(&selected)));
    }

    #[test]
    fn group_names_are_path_safe() {
        for name in ["home", "work-laptop", "zsh_2", "a.b"] {
            assert!(valid_group_name(name), "{name}");
        }
        for name in ["", ".", "..", "a/b", "a b", "a\\b"] {
            assert!(!valid_group_name(name), "{name}");
        }
    }

    #[test]
    fn source_names_follow_dot_prefix_and_existing_spelling() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path();
        let rel = Path::new(".config/kitty/kitty.conf");
        assert_eq!(source_rel_for(source, rel, false), rel);
        assert_eq!(
            source_rel_for(source, rel, true),
            PathBuf::from("dot-config/kitty/kitty.conf")
        );
        // a tree that already keeps `.config` as written stays that way
        file::create_dir_all(source.join(".config")).unwrap();
        assert_eq!(
            source_rel_for(source, rel, true),
            PathBuf::from(".config/kitty/kitty.conf")
        );
        // the prefixed spelling wins when both exist
        file::create_dir_all(source.join("dot-config")).unwrap();
        assert_eq!(
            source_rel_for(source, rel, true),
            PathBuf::from("dot-config/kitty/kitty.conf")
        );
    }

    #[test]
    fn template_sources_fall_back_to_a_tera_suffix() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let exact = root.join("config");
        // none exists: the inferred path, so the missing source is reported
        assert_eq!(template_source(exact.clone(), &[]), exact);
        file::write(root.join("config.tera"), "x").unwrap();
        assert_eq!(
            template_source(exact.clone(), &[]),
            root.join("config.tera")
        );
        // a directory at the exact path is not a template
        file::create_dir_all(&exact).unwrap();
        assert_eq!(
            template_source(exact.clone(), &[]),
            root.join("config.tera")
        );
        std::fs::remove_dir(&exact).unwrap();
        // the exact path wins when both exist
        file::write(&exact, "x").unwrap();
        assert_eq!(template_source(exact.clone(), &[]), exact);
        // in a prefixed parent, only the leaf is spelled literally
        file::create_dir_all(root.join("dot-config")).unwrap();
        file::write(root.join("dot-config/.rc.tera"), "x").unwrap();
        assert_eq!(
            template_source(
                root.join("dot-config/dot-rc"),
                &[root.join("dot-config/.rc")]
            ),
            root.join("dot-config/.rc.tera")
        );
        // a fully literal path in a tree that also keeps a prefixed directory
        file::create_dir_all(root.join(".config/git")).unwrap();
        file::write(root.join(".config/git/config.tera"), "x").unwrap();
        assert_eq!(
            template_source(
                root.join("dot-config/git/config"),
                &[
                    root.join("dot-config/git/config"),
                    root.join(".config/git/config")
                ]
            ),
            root.join(".config/git/config.tera")
        );
        // a literal dotfile in a dot_prefix tree is found with its suffix
        file::write(root.join(".gitconfig.tera"), "x").unwrap();
        assert_eq!(
            template_source(root.join("dot-gitconfig"), &[root.join(".gitconfig")]),
            root.join(".gitconfig.tera")
        );
    }

    #[test]
    fn escaped_exclusions_match_literal_names() {
        let pattern = glob::Pattern::new(&format!(
            "/{}",
            glob_escape_rel(Path::new("dot-config/k[1]"))
        ))
        .unwrap();
        assert!(files::is_excluded(
            Path::new("dot-config/k[1]/x"),
            std::slice::from_ref(&pattern)
        ));
        assert!(!files::is_excluded(Path::new("dot-config/k1"), &[pattern]));
    }

    /// A source renamed only in case is deployed to the file that is already there on a file
    /// system that ignores case, so removing the old name would remove the new copy. Another hard
    /// link is a file of its own to remove.
    #[test]
    fn another_name_of_a_deployed_file_is_claimed() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path().join("dir");
        std::fs::create_dir(&dir)?;
        let deployed = dir.join("name");
        std::fs::write(&deployed, "x")?;
        std::fs::write(dir.join("other"), "x")?;
        let claimed = Claimed::new(HashSet::from([deployed.clone()]));
        let has = |target: PathBuf| {
            claimed.has(&RecordedPath {
                target,
                root: tmp.path().to_path_buf(),
                link: None,
                link_text: None,
                digest: None,
            })
        };
        assert!(has(deployed.clone()));
        assert!(!has(dir.join("other")));
        assert!(!has(dir.join("missing")));
        // only where case is ignored is this a file at all
        assert_eq!(has(dir.join("NAME")), dir.join("NAME").exists());

        std::fs::hard_link(&deployed, dir.join("hard"))?;
        std::fs::hard_link(&deployed, tmp.path().join("name"))?;
        assert!(!has(dir.join("hard")));
        assert!(!has(tmp.path().join("name")));

        #[cfg(unix)]
        {
            // the same file through a linked directory
            std::os::unix::fs::symlink(&dir, tmp.path().join("alias"))?;
            assert!(has(tmp.path().join("alias/name")));
            // a link is told from what it leads to, so a retired link to a live copy can go
            std::os::unix::fs::symlink(&deployed, dir.join("link"))?;
            assert!(!has(dir.join("link")));
        }
        Ok(())
    }

    /// A leftover in a directory that cannot be read stays recorded, so a prune finds it once the
    /// directory can be read again.
    #[cfg(unix)]
    #[test]
    fn a_path_that_cannot_be_read_is_kept() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path().join("locked");
        std::fs::create_dir(&dir)?;
        std::fs::write(dir.join("old"), "x")?;
        let recorded = |target: PathBuf| RecordedPath {
            target,
            root: tmp.path().to_path_buf(),
            link: None,
            link_text: None,
            digest: None,
        };
        let paths = [recorded(dir.join("old")), recorded(tmp.path().join("gone"))];
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000))?;
        let is_root = dir.join("old").symlink_metadata().is_ok();
        let opts = RemoveOpts {
            dry_run: false,
            force: false,
            shown: None,
        };
        let removal = (!is_root).then(|| remove_paths(&paths, None, &opts));
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        if let Some(removal) = removal {
            assert!(removal.failed.is_none());
            assert!(removal.removed.is_empty());
            assert_eq!(removal.kept, paths[..1]);
        }
        Ok(())
    }
}
