//! `[dotfiles]` and `[dotfile_groups]`.
//!
//! A config file keeps each entry as TOML ([`DotfilesTomlConfig`]), so a malformed entry warns
//! and is skipped instead of failing the whole file. mise-system reads an entry when it expands
//! the dotfiles, as a whole-file entry or an edit depending on its keys. The declaration types
//! below name every key an entry may hold; `schema/mise.json` is generated from them, and
//! mise-system's tests check that its parsers read the same keys.

pub(crate) mod schema;

use indexmap::IndexMap;
use schemars::JsonSchema;
use serde::Deserialize;

/// `[dotfile_groups]` as written in one config file: group name -> table.
/// Values stay TOML until expansion so a malformed group warns and is
/// skipped instead of failing the whole config file.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct DotfileGroupsTomlConfig(pub IndexMap<String, toml::Value>);

/// `[dotfiles]` as parsed from a single mise.toml.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(transparent)]
pub struct DotfilesTomlConfig(pub IndexMap<String, toml::Value>);

// The doc comments on these types are their descriptions in schema/mise.json, which editors show
// to users. Notes for Rust readers go in plain comments.

// One `[dotfiles]` value.
/// a dotfile: the source path of a whole-file entry, or a table describing a whole-file entry or an edit
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(untagged)]
#[schemars(transform = crate::schema::one_of)]
pub enum DotfileEntryDecl {
    /// source path for a whole-file dotfile entry
    Source(String),
    Table(Box<DotfileTableDecl>),
}

/// whole-file dotfile entry or file edit entry
// Whole-file entries and edits share one table: which one it is follows from its keys. The
// rules between keys are written by hand in `schema.rs`.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = schema::tracked_entry_rules)]
pub struct DotfileTableDecl {
    /// encrypt tracked file contents before storing them in Git; the live file remains plaintext
    #[serde(default)]
    pub encrypt: bool,
    /// track modes only: accept that credential-named files are saved in plaintext history and any connected origin. Applies to a directly tracked file, or to the files the "include" list of a directory selects, which are then saved without a warning. A directory without "include" keeps the builtin credential filtering
    #[serde(default)]
    pub allow_plaintext: bool,
    /// source file or directory
    pub source: Option<String>,
    /// literal inline file content; alternative to source
    pub content: Option<String>,
    /// how to apply a whole-file source to the target; omitted uses dotfiles.default_mode. "absent" removes a file or symlink at the target and takes no source. "track" saves the file's history where it is, and "track-local" saves it in this machine's local-only history, which is never shared. "fnox" writes the file fnox stores for the target (`fnox set --file`) with mode 0600 and takes no source
    // A string, so a mode from a newer mise warns and is skipped.
    #[schemars(extend("anyOf" = [
        {"enum": ["symlink", "symlink-each", "copy", "template", "absent", "track", "track-local", "fnox"]},
        {"type": "string"}
    ]))]
    pub mode: Option<String>,
    /// glob patterns to skip when the mode walks a directory (symlink-each, copy with a directory source, or a tracked directory, where they are relative to the tracked path); a pattern without "/" matches any path component, one with "/" is anchored to the root
    pub exclude: Option<Vec<String>>,
    /// history only (mode = "track"): the only paths of the tracked directory that are captured, relative to it and matched like "exclude"; without it the whole tree is captured with the builtin credential filtering, and an explicit "exclude" still wins. A selected file is captured even when it looks like a credential store, in plaintext unless the entry sets encrypt
    pub include: Option<Vec<String>>,
    /// source manifest used to select managed files from a directory
    #[schemars(extend("enum" = ["git"]))]
    pub manifest: Option<String>,
    /// template mode only: remove the target when the template renders empty or whitespace-only; a target that changed since mise last wrote it needs --force
    #[serde(default)]
    pub remove_empty: bool,
    /// copy and template modes, or inline content: write the target only when nothing exists there yet, leaving an existing file's content and permissions alone; a target that was deleted is created again on the next apply. Not for directory sources
    #[serde(default)]
    pub create_if_missing: bool,
    /// symlink-each and directory copy only: deploy each source path component named "dot-<name>" as ".<name>", like GNU Stow's --dotfiles; exclude still matches source names
    #[serde(default)]
    pub dot_prefix: bool,
    /// symlink and symlink-each only: when the source is inside a linked Git worktree, link to the same path in the repository's main checkout instead, so the link keeps working after the worktree is removed; the source must exist there
    pub main_checkout: Option<bool>,
    /// symlink and symlink-each only: link by a path relative to the link's directory instead of an absolute one; overrides the dotfiles.relative_symlinks setting (ignored on Windows)
    pub relative: Option<bool>,
    /// octal permissions for the target, such as "0600"; overrides what copy, template, and inline content entries set, and on its own manages only the permissions of an existing target; on a merge entry it sets the mode only when apply creates the target, never on one that exists (Unix only)
    #[schemars(regex(pattern = r"^(0o)?[0-7]{1,4}$"))]
    pub permissions: Option<String>,
    /// track only: false saves the path only on `mise dotfiles save <path>`
    pub autosave: Option<bool>,
    /// false turns off an entry inherited from another config file
    pub enabled: Option<bool>,
    /// block content, maintained between marker comments
    pub block: Option<String>,
    /// template engine to render block content with; currently only "tera"
    #[schemars(extend("anyOf" = [{"enum": ["tera"]}, {"type": "string"}]))]
    pub template: Option<String>,
    /// exact line to ensure exists
    pub line: Option<String>,
    /// where to insert a missing line
    #[schemars(extend("default" = "append", "anyOf" = [
        {"enum": ["append", "prepend"]},
        {"type": "string"}
    ]))]
    pub position: Option<String>,
    /// comment prefix for edit marker lines; inferred from the file extension when omitted
    pub comment: Option<String>,
    /// tracked file (mode = "track"): "union" keeps both sides' lines when this machine and another changed the same lines, instead of pausing sync on a conflict; for append-only files. edit entry: true sets the keys of source (default: the target's path under dotfiles.root) on a JSON, JSONC, TOML, YAML, or INI target and leaves the target's other keys to the application that also writes it; "missing" sets only the keys the target has no value for; the format comes from the target's extension unless "format" names it
    #[serde(default)]
    #[schemars(schema_with = "schema::merge")]
    pub merge: Option<MergeSetting>,
    /// merge only: the format of the target and source when the target's extension doesn't name it, such as "jsonc" for VS Code's settings.json or "ini" for an extensionless INI file
    #[schemars(extend("anyOf" = [{"enum": ["json", "jsonc", "toml", "yaml", "ini"]}, {"type": "string"}]))]
    pub format: Option<String>,
    /// merge = true only: also remove a key from the target when it leaves the source, if it still holds the value mise last wrote there; a key whose value changed since stays, with a warning. mise records the keys it writes from the first apply with prune = true, so keys that left the source earlier stay
    #[serde(default)]
    pub prune: bool,
    /// OS/profile variants: history streams for track mode, or optional destinations for deployment modes
    pub variants: Option<Vec<DotfileVariantDecl>>,
    /// dotfile groups (by name) and whole-file entries (by target path) mise writes before it renders or reads this entry, so a template, a fnox file or a copy can use files they create. A dependency that fails stops this entry and everything after it; a cycle or a name that is neither is an error. Not for edits or track modes
    pub depends: Option<Vec<String>>,
    /// `mise bootstrap` applies this entry after it installs [tools] instead of before, for a template, a fnox file or an edit that runs one of the tools; `mise dot apply` treats it like any other. What depends on it waits too. Not for track modes
    #[serde(default)]
    pub requires_tools: bool,
}

/// The value of an entry's `merge` key: `true`, or `"missing"` to set only absent keys.
// A string other than "missing" parses, so a newer mode warns instead of failing.
#[derive(Debug, Clone, Eq, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum MergeSetting {
    Bool(bool),
    Mode(String),
}

impl MergeSetting {
    /// How sync merges a tracked file: keeping both sides' conflicting lines.
    pub const UNION: &str = "union";

    /// The mode that sets only the keys the target has no value for.
    pub const MISSING: &str = "missing";
}

// One `variants = [{ … }]` element of a `[dotfiles]` entry.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DotfileVariantDecl {
    /// operating system (linux, macos, windows, or unix), optionally with an architecture such as linux/arm64; a list matches any of its values
    #[serde(default)]
    #[schemars(schema_with = "schema::one_or_many_strings")]
    pub os: Option<Vec<String>>,
    /// mise environment selected with -E or MISE_ENV
    pub profile: Option<String>,
    /// true marks the fallback for machines that match no other variant; takes no os or profile
    pub default: Option<bool>,
    /// track mode only: a separate stream on every machine, never applied on another machine; must be the only variant and cannot be combined with encrypt
    pub machine: Option<bool>,
    /// deployment destination override; requires either an explicit source or a safe relative entry key when every variant has a target, and is not supported in track mode
    pub target: Option<String>,
}

// One `[dotfile_groups.<name>]` table.
/// a directory tree of dotfiles deployed into a target directory
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DotfileGroupDecl {
    /// the directory tree the group deploys, by default the directory named after the group; a relative path resolves against dotfiles.root
    pub root: Option<String>,
    /// target directory, absolute or starting with ~/; a Tera template with the context variant targets get, such as "{{ env.HOME }}"
    #[schemars(extend("default" = "~"))]
    pub target: Option<String>,
    /// dotfile groups (by name) and whole-file entries (by target path) mise writes before it deploys this group and its entries
    pub depends: Option<Vec<String>>,
    /// `mise bootstrap` applies this group and its entries after it installs [tools] instead of before, for files that need one of the tools; `mise dot apply` treats it like any other. What depends on it waits too
    #[serde(default)]
    pub requires_tools: bool,
    /// how the tree is deployed
    #[schemars(extend("enum" = ["symlink-each", "copy", "symlink"], "default" = "symlink-each"))]
    pub mode: Option<String>,
    /// glob patterns of source paths to skip, as for [dotfiles] exclude, in addition to the dotfiles.exclude setting
    pub exclude: Option<Vec<String>>,
    /// deploy each source path component named "dot-<name>" as ".<name>", like GNU Stow's --dotfiles
    #[serde(default)]
    pub dot_prefix: bool,
    /// source manifest used to select managed files from the tree
    #[schemars(extend("enum" = ["git"]))]
    pub manifest: Option<String>,
    /// link by a path relative to the link's directory; overrides the dotfiles.relative_symlinks setting (ignored on Windows)
    pub relative: Option<bool>,
    /// entries for parts of the tree, written like [dotfiles] entries and applied only while the group is selected. A whole-file entry is keyed by its target path and cut out of the walk; a block, line, or merge edit is keyed by the path of the file it edits, then "/" and an id. A missing source is found under the root at the entry's path inside the group's target, and a relative source starts at the root; an entry outside the group's target needs a source
    pub entries: Option<IndexMap<String, DotfileGroupEntryDecl>>,
}

// One `[dotfile_groups.<name>.entries]` value.
/// an entry of a group: a whole-file entry's source path, or a table as in [dotfiles] for a whole-file entry or a block, line, or merge edit
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(untagged)]
#[schemars(transform = crate::schema::one_of)]
pub enum DotfileGroupEntryDecl {
    /// source path, relative to the group root
    Source(String),
    /// whole-file entry or file edit, as in [dotfiles]
    Table(Box<DotfileGroupEntryTableDecl>),
}

/// whole-file entry or file edit entry of a dotfile group
// The keys of `DotfileTableDecl`. An edit takes the same keys in a group as in [dotfiles]; its
// relative source starts at the group root.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = schema::entry_rules)]
pub struct DotfileGroupEntryTableDecl {
    /// encrypt tracked file contents before storing them in Git; the live file remains plaintext
    #[serde(default)]
    pub encrypt: bool,
    /// track modes only: accept that credential-named files are saved in plaintext history and any connected origin. Applies to a directly tracked file, or to the files the "include" list of a directory selects, which are then saved without a warning. A directory without "include" keeps the builtin credential filtering
    #[serde(default)]
    pub allow_plaintext: bool,
    /// source file or directory
    pub source: Option<String>,
    /// literal inline file content; alternative to source
    pub content: Option<String>,
    /// how to apply a whole-file source to the target; omitted uses the group's mode. "absent" removes a file or symlink at the target and takes no source. "track" saves the file's history where it is, and "track-local" saves it in this machine's local-only history, which is never shared. "fnox" writes the file fnox stores for the target (`fnox set --file`) with mode 0600 and takes no source
    // A string, so a mode from a newer mise warns and is skipped.
    #[schemars(extend("anyOf" = [
        {"enum": ["symlink", "symlink-each", "copy", "template", "absent", "track", "track-local", "fnox"]},
        {"type": "string"}
    ]))]
    pub mode: Option<String>,
    /// glob patterns to skip when the mode walks a directory (symlink-each, copy with a directory source, or a tracked directory, where they are relative to the tracked path); a pattern without "/" matches any path component, one with "/" is anchored to the root
    pub exclude: Option<Vec<String>>,
    /// history only (mode = "track"): the only paths of the tracked directory that are captured, relative to it and matched like "exclude"; without it the whole tree is captured with the builtin credential filtering, and an explicit "exclude" still wins. A selected file is captured even when it looks like a credential store, in plaintext unless the entry sets encrypt
    pub include: Option<Vec<String>>,
    /// source manifest used to select managed files from a directory
    #[schemars(extend("enum" = ["git"]))]
    pub manifest: Option<String>,
    /// template mode only: remove the target when the template renders empty or whitespace-only; a target that changed since mise last wrote it needs --force
    #[serde(default)]
    pub remove_empty: bool,
    /// copy and template modes, or inline content: write the target only when nothing exists there yet, leaving an existing file's content and permissions alone; a target that was deleted is created again on the next apply. Not for directory sources
    #[serde(default)]
    pub create_if_missing: bool,
    /// symlink-each and directory copy only: deploy each source path component named "dot-<name>" as ".<name>", like GNU Stow's --dotfiles; exclude still matches source names
    #[serde(default)]
    pub dot_prefix: bool,
    /// symlink and symlink-each only: when the source is inside a linked Git worktree, link to the same path in the repository's main checkout instead, so the link keeps working after the worktree is removed; the source must exist there
    pub main_checkout: Option<bool>,
    /// symlink and symlink-each only: link by a path relative to the link's directory instead of an absolute one; overrides the dotfiles.relative_symlinks setting (ignored on Windows)
    pub relative: Option<bool>,
    /// octal permissions for the target, such as "0600"; overrides what copy, template, and inline content entries set, and on its own manages only the permissions of an existing target; on a merge entry it sets the mode only when apply creates the target, never on one that exists (Unix only)
    #[schemars(regex(pattern = r"^(0o)?[0-7]{1,4}$"))]
    pub permissions: Option<String>,
    /// track only: false saves the path only on `mise dotfiles save <path>`
    pub autosave: Option<bool>,
    /// false turns off an entry inherited from another config file
    pub enabled: Option<bool>,
    /// OS/profile variants: history streams for track mode, or optional destinations for deployment modes
    pub variants: Option<Vec<DotfileVariantDecl>>,
    /// dotfile groups (by name) and whole-file entries (by target path) mise writes before it renders or reads this entry, in addition to the group's own. Not for edits or track modes
    pub depends: Option<Vec<String>>,
    /// `mise bootstrap` applies this entry after it installs [tools] instead of before, for a template, a fnox file or an edit that runs one of the tools; `mise dot apply` treats it like any other. What depends on it waits too. Always true in a group that sets it
    #[serde(default)]
    pub requires_tools: bool,
    /// edit entry: block content, maintained between marker comments
    pub block: Option<String>,
    /// template engine to render block content with; currently only "tera"
    #[schemars(extend("anyOf" = [{"enum": ["tera"]}, {"type": "string"}]))]
    pub template: Option<String>,
    /// edit entry: exact line to ensure exists
    pub line: Option<String>,
    /// where to insert a missing line
    #[schemars(extend("default" = "append", "anyOf" = [
        {"enum": ["append", "prepend"]},
        {"type": "string"}
    ]))]
    pub position: Option<String>,
    /// comment prefix for edit marker lines; inferred from the file extension when omitted
    pub comment: Option<String>,
    /// edit entry: true sets the keys of source (default: the file's path under the group root) on a JSON, JSONC, TOML, YAML, or INI target and leaves the target's other keys to the application that also writes it; "missing" sets only the keys the target has no value for; the format comes from the target's extension unless "format" names it
    #[serde(default)]
    #[schemars(schema_with = "schema::group_merge")]
    pub merge: Option<MergeSetting>,
    /// merge only: the format of the target and source when the target's extension doesn't name it, such as "jsonc" for VS Code's settings.json or "ini" for an extensionless INI file
    #[schemars(extend("anyOf" = [{"enum": ["json", "jsonc", "toml", "yaml", "ini"]}, {"type": "string"}]))]
    pub format: Option<String>,
    /// merge = true only: also remove a key from the target when it leaves the source, if it still holds the value mise last wrote there; a key whose value changed since stays, with a warning. mise records the keys it writes from the first apply with prune = true, so keys that left the source earlier stay
    #[serde(default)]
    pub prune: bool,
}
