//! `[skills]`: agent skills mise fetches from a repository, optionally with
//! files left out, local patches or frontmatter changes, or links from a local
//! directory or an installed npm package, the latter optionally with frontmatter
//! changes too, keyed by the name each one is linked under.

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use indexmap::IndexMap;
use schemars::JsonSchema;
use serde::de::Error as _;
use serde::{Deserialize, Deserializer};

// The doc comments on these types are their descriptions in schema/mise.json, which editors show
// to users. Notes for Rust readers go in plain comments.

/// A skill directory, in a GitHub, GitHub Enterprise or other git repository, in an npm package the project has installed, or elsewhere on this machine.
#[derive(Clone, Debug, PartialEq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
// Each branch says it is open: tombi's strict mode reads a branch as a table of its own and
// reports every key the branch does not name.
#[schemars(extend(
    "not" = {"required": ["ref", "version"]},
    "if" = {
        "properties": {"source": {"type": "string", "pattern": "^(path|node_modules):"}},
        "required": ["source"],
        "additionalProperties": true
    },
    "then" = {
        "properties": {
            "ref": false,
            "version": false,
            "exclude": {"type": "array", "maxItems": 0},
            "patches": {"type": "array", "maxItems": 0}
        },
        "additionalProperties": true
    },
    "dependentSchemas" = {
        // a `path:` source is the skill's directory itself
        "path": {
            "properties": {"source": {"not": {"type": "string", "pattern": "^path:"}}},
            "additionalProperties": true
        },
        "frontmatter": {"anyOf": [
            {
                "properties": {"frontmatter": {"type": "object", "maxProperties": 0}},
                "additionalProperties": true
            },
            {
                "properties": {"source": {"not": {"type": "string", "pattern": "^path:"}}},
                "additionalProperties": true
            }
        ]},
        "frontmatter_remove": {"anyOf": [
            {
                "properties": {"frontmatter_remove": {"type": "array", "maxItems": 0}},
                "additionalProperties": true
            },
            {
                "properties": {"source": {"not": {"type": "string", "pattern": "^path:"}}},
                "additionalProperties": true
            }
        ]},
        "patches": {"anyOf": [
            {
                "properties": {"patches": {"type": "array", "maxItems": 0}},
                "additionalProperties": true
            },
            {
                "properties": {"path": {"type": "string", "pattern": r"^(?!(.*/)?\*$)"}},
                "additionalProperties": true
            }
        ]},
        // releases are GitHub's, so a `git::` source takes no `version`
        "version": {
            "properties": {"source": {"not": {"type": "string", "pattern": "^git::"}}},
            "additionalProperties": true
        }
    }
))]
pub struct SkillDecl {
    /// the repository that holds the skill, as `github:owner/repo` (`github:host/owner/repo` for a host in `github.enterprise_hosts`), or `git::<url>` for any repository git can clone, such as `git::ssh://git@host/org/repo.git`; the npm package that ships it, as `node_modules:package`, found in the project's `node_modules`; or the skill's directory as `path:dir`, relative to the config root
    #[serde(deserialize_with = "deserialize_source")]
    #[schemars(regex(
        pattern = r"^(github:(?![Gg][Ii][Tt][Hh][Uu][Bb]\.[Cc][Oo][Mm]/)([A-Za-z0-9][A-Za-z0-9-]*(\.[A-Za-z0-9-]+)+/)?(?!\.\.?/)[A-Za-z0-9_.-]+/(?!\.\.?$)[A-Za-z0-9_.-]+|git::(ssh://([^/@:?#\s\x00-\x1f\x7f-\x9f-][^/@:?#\s\x00-\x1f\x7f-\x9f]*@)?[^/@?#\s\x00-\x1f\x7f-\x9f-][^/@?#\s\x00-\x1f\x7f-\x9f]*/|https?://[^/@?#\s\x00-\x1f\x7f-\x9f-][^/@?#\s\x00-\x1f\x7f-\x9f]*/|file:///|([^/@:?#\s\x00-\x1f\x7f-\x9f-][^/@:?#\s\x00-\x1f\x7f-\x9f]*@)?[^/@:?#\s\x00-\x1f\x7f-\x9f-][^/@:?#\s\x00-\x1f\x7f-\x9f]+:(?!:|//))(?!.*//)[^?#\s\x00-\x1f\x7f-\x9f]+|node_modules:(@[A-Za-z0-9_~-][A-Za-z0-9._~-]*/)?[A-Za-z0-9_~-][A-Za-z0-9._~-]*|path:[^\x00-\x1f\x7f-\x9f]+)$"
    ))]
    pub source: String,
    /// the skill's directory in the repository or package, the one that holds SKILL.md, or `.` for its root; `skills/<name>` when omitted. A directory followed by `/*`, such as `skills/*`, declares every skill in it, each linked under its directory's name
    #[serde(default, deserialize_with = "deserialize_path")]
    #[schemars(regex(
        pattern = r"^(\.|\*|(?!.*(^|/)\.{0,2}(/|$))(?!(.*/)?\*/)[^\\:\x00-\x1f\x7f-\x9f]+)$"
    ))]
    pub path: Option<String>,
    /// a branch, tag or commit; the repository's default branch when omitted
    #[serde(default, rename = "ref", deserialize_with = "deserialize_ref")]
    #[schemars(regex(
        pattern = r"^(?!-)(?!HEAD$)(?!.*(^|/)\.{0,2}(/|$))[^\s\x00-\x1f\x7f-\x9f]+$"
    ))]
    pub git_ref: Option<String>,
    /// a release to follow instead of a `ref`: `latest`, or a version or version prefix such as `2`, matched against the repository's GitHub releases as for a `github:` tool
    #[serde(default, deserialize_with = "deserialize_version")]
    #[schemars(regex(pattern = r"^(?!-)(?!system$)[^\s:\x00-\x1f\x7f-\x9f]+$"))]
    pub version: Option<String>,
    /// globs, relative to the skill's directory, of files to leave out of the skill mise links, such as `scripts/**`; a glob that matches a directory leaves out everything in it. `SKILL.md` cannot be left out
    #[serde(default, deserialize_with = "deserialize_exclude")]
    #[schemars(inner(regex(
        pattern = r"^(?!/)(?!.*//)(?!(.*/)?\.\.?(/|$))[^\\\x00-\x1f\x7f-\x9f]+$"
    )))]
    pub exclude: Vec<String>,
    /// patch files to apply, in order, to the skill mise fetched, relative to the config root; each is a unified diff such as `git diff` writes, with its paths relative to the skill's directory
    #[serde(default, deserialize_with = "deserialize_patches")]
    #[schemars(inner(regex(pattern = r"^[^\x00-\x1f\x7f-\x9f]+$")))]
    pub patches: Vec<String>,
    /// keys to set in the YAML frontmatter of the SKILL.md mise links, after `patches`; a table merges into the table of the same name, and any other value replaces upstream's
    #[serde(default)]
    #[schemars(with = "serde_json::Map<String, serde_json::Value>")]
    pub frontmatter: toml::Table,
    /// keys to remove from the YAML frontmatter of the SKILL.md mise links
    #[serde(default, deserialize_with = "deserialize_frontmatter_remove")]
    #[schemars(inner(length(min = 1)))]
    pub frontmatter_remove: Vec<String>,
    /// the directories `mise skills sync` links the skill into, from those of the `skills.dirs` setting (`skills.global_dirs` for a global skill); every one of them when omitted
    #[serde(default, deserialize_with = "deserialize_dirs")]
    #[schemars(length(min = 1), inner(regex(pattern = r"^[^\x00-\x1f\x7f-\x9f]+$")))]
    pub dirs: Vec<String>,
}

impl SkillDecl {
    /// The directory a `path:` source names, as written.
    pub fn local_dir(&self) -> Option<&str> {
        self.source.strip_prefix(PATH_PREFIX)
    }

    /// The npm package a `node_modules:` source names.
    pub fn node_package(&self) -> Option<&str> {
        self.source.strip_prefix(NODE_MODULES_PREFIX)
    }

    /// Whether the skill is already on this machine, so that there is nothing to
    /// fetch or pin.
    pub fn is_local(&self) -> bool {
        self.local_dir().is_some() || self.node_package().is_some()
    }

    /// The entry `[skills.<name>]` would hold, checked as parsing it would be.
    /// A `path` that is the default for `name` is left out.
    pub fn new(
        name: &str,
        source: &str,
        path: &str,
        git_ref: Option<&str>,
    ) -> Result<Self, toml::de::Error> {
        let mut entry = toml::Table::new();
        entry.insert("source".into(), source.into());
        entry.insert("path".into(), path.into());
        if let Some(git_ref) = git_ref {
            entry.insert("ref".into(), git_ref.into());
        }
        let mut skills = toml::Table::new();
        skills.insert(name.into(), entry.into());
        let mut skills = deserialize_skills(toml::Value::Table(skills))?;
        let mut decl = skills.swap_remove(name).expect("the entry just inserted");
        if path == format!("skills/{name}") {
            decl.path = None;
        }
        Ok(decl)
    }

    /// Whether the entry links a changed copy of the skill.
    pub fn changes_files(&self) -> bool {
        !self.exclude.is_empty() || !self.patches.is_empty() || self.changes_frontmatter()
    }

    pub fn changes_frontmatter(&self) -> bool {
        !self.frontmatter.is_empty() || !self.frontmatter_remove.is_empty()
    }

    /// The URL of a `git::` source.
    pub fn git_url(&self) -> Option<&str> {
        self.source.strip_prefix(GIT_PREFIX)
    }

    /// The GitHub Enterprise host `source` names, `None` for github.com.
    pub fn host(&self) -> Option<&str> {
        split_host(self.source.strip_prefix(GITHUB_PREFIX)?).0
    }

    /// The repository `source` names: `owner/repo` on GitHub, or the URL of
    /// a `git::` source.
    pub fn repo(&self) -> &str {
        match self.source.strip_prefix(GITHUB_PREFIX) {
            Some(spec) => split_host(spec).1,
            None => self.git_url().unwrap_or(&self.source),
        }
    }

    /// The skill's directory in the repository or package, for the skill
    /// called `name`.
    pub fn path_for(&self, name: &str) -> String {
        self.path
            .clone()
            .unwrap_or_else(|| format!("skills/{name}"))
    }
}

/// The directory of a `path` that declares every skill in it, such as
/// `skills` for `skills/*`, and [`ROOT_PATH`] for `*` alone.
pub fn group_dir(path: &str) -> Option<&str> {
    match path {
        "*" => Some(ROOT_PATH),
        _ => path.strip_suffix("/*"),
    }
}

/// The `path` of a skill whose SKILL.md is at the root of its repository.
pub const ROOT_PATH: &str = ".";

/// A skill's `path` as a directory under the repository's root, which is
/// empty for [`ROOT_PATH`]. A URL takes this rather than the `path`, since a
/// `.` segment in one would be collapsed away.
pub fn dir_in_repo(path: &str) -> &str {
    if path == ROOT_PATH { "" } else { path }
}

const GITHUB_PREFIX: &str = "github:";
const PATH_PREFIX: &str = "path:";
const NODE_MODULES_PREFIX: &str = "node_modules:";
const GIT_PREFIX: &str = "git::";

/// Matches the files an `exclude` list leaves out of a skill, by their paths
/// relative to it with `/` between the parts.
#[derive(Debug)]
pub struct Exclude {
    set: GlobSet,
}

impl Exclude {
    pub fn new(globs: &[String]) -> Result<Self, globset::Error> {
        let mut set = GlobSetBuilder::new();
        for glob in globs {
            set.add(exclude_glob(glob)?);
        }
        Ok(Self { set: set.build()? })
    }

    /// The indexes of the globs that match `path` or a directory it is in.
    pub fn matching(&self, path: &str) -> Vec<usize> {
        let ancestors = path.match_indices('/').map(|(i, _)| &path[..i]);
        ancestors
            .chain([path])
            .flat_map(|part| self.set.matches(part))
            .collect()
    }

    pub fn is_excluded(&self, path: &str) -> bool {
        !self.matching(path).is_empty()
    }
}

// A config can be any size. globset recurses once per nested `{…}`, so deep
// nesting overflows the stack, and the regex it generates takes memory in
// proportion to the pattern before its size limit applies. Every `{` is
// counted, as an escaped `}` closes nothing.
const EXCLUDE_MAX_LEN: usize = 4096;
const EXCLUDE_MAX_BRACES: usize = 64;

// `*` stops at a `/`, so `*.md` is the skill's own Markdown files and `**/*.md`
// all of them.
fn exclude_glob(glob: &str) -> Result<globset::Glob, globset::Error> {
    GlobBuilder::new(glob.strip_suffix('/').unwrap_or(glob))
        .literal_separator(true)
        .build()
}

/// A URL git clones over SSH, HTTP or from this machine. Its directory and ref
/// are the entry's `path` and `ref`, and it holds no password, as it is written
/// to config files and lockfiles.
fn is_git_url(url: &str) -> bool {
    if url.contains(['?', '#'])
        || url.contains(|c: char| c.is_whitespace() || c.is_control())
        || url.starts_with('-')
    {
        return false;
    }
    let plain_host = |host: &str| !host.is_empty() && !host.starts_with('-');
    if let Some((scheme, rest)) = url.split_once("://") {
        let Some((authority, path)) = rest.split_once('/') else {
            return false;
        };
        let authority_ok = match scheme {
            "file" => authority.is_empty(),
            "http" | "https" => !authority.contains('@') && plain_host(authority),
            "ssh" => match authority.rsplit_once('@') {
                Some((user, host)) => plain_host(user) && !user.contains(':') && plain_host(host),
                None => plain_host(authority),
            },
            _ => false,
        };
        return authority_ok && !path.is_empty() && !path.contains("//");
    }
    // `[user@]host:path`, where one letter is a Windows drive and `::` names a
    // helper program
    url.split_once(':').is_some_and(|(authority, path)| {
        let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        plain_host(host)
            && host.len() > 1
            && !authority.contains('/')
            && !path.is_empty()
            && !path.starts_with(':')
            && !path.contains("//")
    })
}

/// The names of [`is_skill_name`], for the schema.
pub(crate) const SKILL_NAME_PATTERN: &str = r#"^(?!\.)(?!.*[. ]$)(?!([Cc][Oo][Nn]|[Pp][Rr][Nn]|[Aa][Uu][Xx]|[Nn][Uu][Ll]|([Cc][Oo][Mm]|[Ll][Pp][Tt])[1-9¹²³]) *(\.|$))[^/\\:<>"|?*\x00-\x1f\x7f-\x9f]+$"#;

/// A device name Windows keeps for itself, with or without an extension.
fn is_windows_device(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    let stem = stem.to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"))
            // the superscripts count as digits too
            .is_some_and(|n| {
                matches!(
                    n,
                    "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            })
}

/// A name that is safe as one file name in a skills directory on every platform.
fn is_skill_name(name: &str) -> bool {
    !name.is_empty()
        && !is_windows_device(name)
        && !name.starts_with('.')
        && !name.ends_with(['.', ' '])
        && !name.contains(['/', '\\', ':', '<', '>', '"', '|', '?', '*'])
        && !name.chars().any(char::is_control)
}

/// `[host/]owner/repo` as the host, if one is named, and `owner/repo`.
fn split_host(spec: &str) -> (Option<&str>, &str) {
    match spec.split_once('/') {
        Some((host, repo)) if repo.contains('/') => (Some(host), repo),
        _ => (None, spec),
    }
}

/// A host name with a domain, which no GitHub owner can be mistaken for.
/// github.com is left out: `github:owner/repo` is how its repositories are
/// written.
fn is_enterprise_host(host: &str) -> bool {
    !host.eq_ignore_ascii_case("github.com")
        && host.contains('.')
        && host.split('.').all(|label| {
            !label.is_empty() && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
        && !host.starts_with('-')
}

fn is_repo_part(part: &str) -> bool {
    !part.is_empty()
        && part != "."
        && part != ".."
        && part
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

/// `name` or `@scope/name`, as npm names packages. Neither part starts with a
/// `.`, so the package is a directory of its own inside `node_modules`.
fn is_node_package(package: &str) -> bool {
    let is_part = |part: &str| {
        !part.is_empty()
            && !part.starts_with('.')
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~'))
    };
    match package.strip_prefix('@') {
        Some(scoped) => scoped
            .split_once('/')
            .is_some_and(|(scope, name)| is_part(scope) && is_part(name)),
        None => is_part(package),
    }
}

// Both a path and a ref end up in a URL path, where an empty, `.` or `..`
// segment would be collapsed into a request for something else.
fn has_plain_segments(value: &str) -> bool {
    value
        .split('/')
        .all(|segment| !matches!(segment, "" | "." | ".."))
        && !value.chars().any(char::is_control)
}

fn deserialize_source<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let source = String::deserialize(deserializer)?;
    let valid = match source.strip_prefix(PATH_PREFIX) {
        Some(dir) => !dir.is_empty() && !dir.chars().any(char::is_control),
        None if source.starts_with(GIT_PREFIX) => is_git_url(&source[GIT_PREFIX.len()..]),
        None if source.starts_with(NODE_MODULES_PREFIX) => {
            is_node_package(&source[NODE_MODULES_PREFIX.len()..])
        }
        None => source.strip_prefix(GITHUB_PREFIX).is_some_and(|spec| {
            let (host, repo) = split_host(spec);
            host.is_none_or(is_enterprise_host)
                && repo
                    .split_once('/')
                    .is_some_and(|(owner, repo)| is_repo_part(owner) && is_repo_part(repo))
        }),
    };
    if !valid {
        return Err(D::Error::custom(format!(
            "invalid skill source {source:?}: expected github:owner/repo, github:host/owner/repo, git::<url> (with the directory and ref as `path` and `ref`), node_modules:package (with the directory as `path`) or path:dir"
        )));
    }
    Ok(source)
}

fn deserialize_path<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    let path = Option::<String>::deserialize(deserializer)?;
    if let Some(path) = &path
        && path != ROOT_PATH
        && (!has_plain_segments(path)
            || path.contains(['\\', ':'])
            || group_dir(path)
                .unwrap_or(path)
                .split('/')
                .any(|segment| segment == "*"))
    {
        return Err(D::Error::custom(format!(
            "invalid skill path {path:?}: expected a directory relative to the root of the repository or package, with `/` between its parts, or `.` for the root; `*` can only be the last part, for every skill in a directory"
        )));
    }
    Ok(path)
}

fn deserialize_ref<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    let git_ref = Option::<String>::deserialize(deserializer)?;
    if let Some(git_ref) = &git_ref
        && (!has_plain_segments(git_ref)
            || git_ref == "HEAD"
            || git_ref.starts_with('-')
            || git_ref.contains(char::is_whitespace))
    {
        return Err(D::Error::custom(format!(
            "invalid skill ref {git_ref:?}: expected a branch, tag or commit; omit `ref` for the default branch"
        )));
    }
    Ok(git_ref)
}

fn deserialize_version<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    let version = Option::<String>::deserialize(deserializer)?;
    if let Some(version) = &version
        && (version.is_empty()
            || version == "system"
            || version.starts_with('-')
            || version.contains(|c: char| c == ':' || c.is_whitespace() || c.is_control()))
    {
        return Err(D::Error::custom(format!(
            "invalid skill version {version:?}: expected `latest`, a version or a version prefix; use `ref` for a branch, tag or commit"
        )));
    }
    Ok(version)
}

fn deserialize_exclude<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<String>, D::Error> {
    let globs = Vec::<String>::deserialize(deserializer)?;
    for glob in &globs {
        let invalid =
            |why: &str| D::Error::custom(format!("invalid skill exclude {glob:?}: {why}"));
        // a `\` would be an escape on Unix and a separator on Windows
        if !has_plain_segments(glob.strip_suffix('/').unwrap_or(glob)) || glob.contains('\\') {
            return Err(invalid(
                "expected a glob relative to the skill's directory, with `/` between its parts",
            ));
        }
        if glob.len() > EXCLUDE_MAX_LEN || glob.matches('{').count() > EXCLUDE_MAX_BRACES {
            return Err(invalid(&format!(
                "expected at most {EXCLUDE_MAX_LEN} bytes and {EXCLUDE_MAX_BRACES} `{{`"
            )));
        }
        // `Glob::compile_matcher` panics on a regex too large to build, which
        // building a set returns as an error
        let exclude =
            Exclude::new(std::slice::from_ref(glob)).map_err(|err| invalid(&err.to_string()))?;
        if exclude.is_excluded("SKILL.md") {
            return Err(invalid(
                "it matches SKILL.md, which a skill cannot be without",
            ));
        }
    }
    Ok(globs)
}

fn deserialize_patches<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<String>, D::Error> {
    let patches = Vec::<String>::deserialize(deserializer)?;
    if let Some(patch) = patches
        .iter()
        .find(|p| p.is_empty() || p.chars().any(char::is_control))
    {
        return Err(D::Error::custom(format!(
            "invalid skill patch {patch:?}: expected the path of a patch file"
        )));
    }
    Ok(patches)
}

fn deserialize_frontmatter_remove<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<String>, D::Error> {
    let keys = Vec::<String>::deserialize(deserializer)?;
    if keys.iter().any(String::is_empty) {
        return Err(D::Error::custom(
            "invalid skill frontmatter_remove: expected the names of frontmatter keys",
        ));
    }
    Ok(keys)
}

fn deserialize_dirs<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    let dirs = Vec::<String>::deserialize(deserializer)?;
    // An empty list would link the skill nowhere, which omitting it never means.
    if dirs.is_empty()
        || dirs
            .iter()
            .any(|d| d.is_empty() || d.chars().any(char::is_control))
    {
        return Err(D::Error::custom(format!(
            "invalid skill dirs {dirs:?}: expected one or more directories; omit `dirs` to link into every one"
        )));
    }
    Ok(dirs)
}

/// The `[skills]` table, refusing a name that could not be linked.
pub fn deserialize_skills<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<IndexMap<String, SkillDecl>, D::Error> {
    let skills = IndexMap::<String, SkillDecl>::deserialize(deserializer)?;
    if let Some(name) = skills.keys().find(|name| !is_skill_name(name)) {
        return Err(D::Error::custom(format!(
            "invalid skill name {name:?}: it is the name of the link, so it cannot start or end with `.`, end with a space, be a Windows device name such as `CON` or `COM1`, or hold control characters or any of `/ \\ : < > \" | ? *`"
        )));
    }
    if let Some((name, _)) = skills.iter().find(|(_, s)| {
        s.local_dir().is_some()
            && (s.path.is_some() || s.git_ref.is_some() || s.version.is_some() || s.changes_files())
    }) {
        return Err(D::Error::custom(format!(
            "invalid skill {name:?}: a `path:` source is the skill's directory, so it takes no `path`, `ref`, `version`, `exclude`, `patches` or `frontmatter`; edit the directory instead"
        )));
    }
    if let Some((name, _)) = skills.iter().find(|(_, s)| {
        s.node_package().is_some()
            && (s.git_ref.is_some()
                || s.version.is_some()
                || !s.exclude.is_empty()
                || !s.patches.is_empty())
    }) {
        return Err(D::Error::custom(format!(
            "invalid skill {name:?}: a `node_modules:` source is what the package manager installed, so it takes no `ref`, `version`, `exclude` or `patches`"
        )));
    }
    if let Some((name, _)) = skills.iter().find(|(_, decl)| {
        !decl.patches.is_empty() && decl.path.as_deref().and_then(group_dir).is_some()
    }) {
        return Err(D::Error::custom(format!(
            "invalid skills {name:?}: a `path` with `*` declares several skills, so it takes no `patches`; declare the one to patch on its own"
        )));
    }
    if let Some((name, key)) = skills.iter().find_map(|(name, decl)| {
        let key = decl
            .frontmatter_remove
            .iter()
            .find(|key| decl.frontmatter.contains_key(key.as_str()))?;
        Some((name, key))
    }) {
        return Err(D::Error::custom(format!(
            "skill {name:?} both sets and removes the frontmatter key {key:?}"
        )));
    }
    if let Some((name, _)) = skills
        .iter()
        .find(|(_, decl)| decl.git_url().is_some() && decl.version.is_some())
    {
        return Err(D::Error::custom(format!(
            "invalid skill {name:?}: `version` follows GitHub releases, so a `git::` source takes a `ref` instead"
        )));
    }
    if let Some((name, _)) = skills
        .iter()
        .find(|(_, decl)| decl.git_ref.is_some() && decl.version.is_some())
    {
        return Err(D::Error::custom(format!(
            "skill {name:?} sets both `ref` and `version`: keep `ref` to pin it, or `version` to follow releases"
        )));
    }
    Ok(skills)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Deserialize)]
    struct Config {
        #[serde(deserialize_with = "deserialize_skills")]
        skills: IndexMap<String, SkillDecl>,
    }

    fn parse(body: &str) -> Result<IndexMap<String, SkillDecl>, toml::de::Error> {
        toml::from_str::<Config>(body).map(|c| c.skills)
    }

    #[test]
    fn a_skill_defaults_to_the_skills_directory() {
        let skills = parse("[skills.web]\nsource = \"github:o/r\"\n").unwrap();
        assert_eq!(skills["web"].repo(), "o/r");
        assert_eq!(skills["web"].path_for("web"), "skills/web");
        assert_eq!(skills["web"].git_ref, None);
    }

    #[test]
    fn a_skill_names_its_path_and_ref() {
        let skills =
            parse("[skills.web]\nsource = \"github:o/r\"\npath = \"a/b\"\nref = \"release/1.x\"\n")
                .unwrap();
        assert_eq!(skills["web"].path_for("web"), "a/b");
        assert_eq!(skills["web"].git_ref.as_deref(), Some("release/1.x"));
    }

    #[test]
    fn a_skill_can_be_the_root_of_its_repository() {
        let skills = parse("[skills.web]\nsource = \"github:o/r\"\npath = \".\"\n").unwrap();
        assert_eq!(skills["web"].path_for("web"), ROOT_PATH);
        assert_eq!(dir_in_repo(&skills["web"].path_for("web")), "");
        assert_eq!(dir_in_repo("a/b"), "a/b");
        let decl = SkillDecl::new("web", "github:o/r", ".", None).unwrap();
        assert_eq!(decl.path.as_deref(), Some("."));
    }

    #[test]
    fn a_path_may_declare_every_skill_of_a_directory() {
        let skills =
            parse("[skills.web]\nsource = \"github:o/r\"\npath = \"a/skills/*\"\n").unwrap();
        assert_eq!(group_dir(&skills["web"].path_for("web")), Some("a/skills"));
        assert_eq!(group_dir("*"), Some(ROOT_PATH));
        assert_eq!(group_dir("skills/web"), None);
        // a `*` inside a name is a literal
        for path in ["a*b", "a*", "**"] {
            let body = format!("[skills.web]\nsource = \"github:o/r\"\npath = \"{path}\"\n");
            let skills = parse(&body).unwrap();
            assert_eq!(group_dir(&skills["web"].path_for("web")), None, "{path}");
        }
        for path in ["a/*/b", "*/a", "*/*"] {
            let body = format!("[skills.web]\nsource = \"github:o/r\"\npath = \"{path}\"\n");
            assert!(parse(&body).is_err(), "{path}");
        }
        let patched =
            "[skills.web]\nsource = \"github:o/r\"\npath = \"s/*\"\npatches = [\"a.patch\"]\n";
        assert!(parse(patched).is_err());
    }

    #[test]
    fn a_skill_can_be_a_local_directory() {
        let skills = parse("[skills.web]\nsource = \"path:../skills/web\"\n").unwrap();
        assert_eq!(skills["web"].local_dir(), Some("../skills/web"));
    }

    #[test]
    fn a_skill_can_come_from_an_installed_npm_package() {
        let schema = serde_json::to_value(schemars::schema_for!(SkillDecl)).unwrap();
        let validator = jsonschema::validator_for(&schema).unwrap();
        for package in ["foo", "@acme/foo", "foo.js", "_foo", "Foo-1"] {
            let source = format!("node_modules:{package}");
            let skills = parse(&format!("[skills.web]\nsource = \"{source}\"\n")).unwrap();
            assert_eq!(skills["web"].node_package(), Some(package));
            assert_eq!(skills["web"].path_for("web"), "skills/web");
            assert!(skills["web"].is_local());
            assert!(
                validator.is_valid(&serde_json::json!({"source": source, "path": "skills/*"})),
                "{package}"
            );
        }
        for package in [
            "",
            ".",
            "..",
            ".bin",
            "../foo",
            "foo/bar",
            "@acme",
            "@/foo",
            "@acme/",
            "@acme/..",
            "@../foo",
            "@acme/foo/bar",
            "/foo",
            "foo@1",
            "a b",
            "a\\\\b",
        ] {
            let source = format!("node_modules:{package}");
            let body = format!("[skills.web]\nsource = \"{source}\"\n");
            assert!(parse(&body).is_err(), "{package}");
            assert!(
                !validator.is_valid(&serde_json::json!({ "source": source })),
                "{package}"
            );
        }
        for (key, value) in [
            ("ref", serde_json::json!("main")),
            ("version", serde_json::json!("2")),
            ("exclude", serde_json::json!(["a"])),
            ("patches", serde_json::json!(["a.patch"])),
        ] {
            let entry = serde_json::json!({"source": "node_modules:foo", key: value});
            assert!(!validator.is_valid(&entry), "{key}");
            let skills = serde_json::json!({"skills": {"web": entry}});
            assert!(serde_json::from_value::<Config>(skills).is_err(), "{key}");
        }
        // its frontmatter can change, unlike that of a `path:` skill, which can
        // be edited
        for (key, value) in [
            ("frontmatter", serde_json::json!({"model": "m"})),
            ("frontmatter_remove", serde_json::json!(["model"])),
        ] {
            for (source, valid) in [("node_modules:foo", true), ("path:foo", false)] {
                let entry = serde_json::json!({"source": source, key: value});
                assert_eq!(validator.is_valid(&entry), valid, "{source} {key}");
                let skills = serde_json::json!({"skills": {"web": entry}});
                let parsed = serde_json::from_value::<Config>(skills);
                assert_eq!(parsed.is_ok(), valid, "{source} {key}");
            }
        }
    }

    #[test]
    fn a_skill_follows_releases() {
        let skills = parse("[skills.web]\nsource = \"github:o/r\"\nversion = \"2\"\n").unwrap();
        assert_eq!(skills["web"].version.as_deref(), Some("2"));
        assert_eq!(skills["web"].git_ref, None);
    }

    #[test]
    fn a_skill_names_its_patches_in_order() {
        let skills =
            parse("[skills.web]\nsource = \"github:o/r\"\npatches = [\"b.patch\", \"a.patch\"]\n")
                .unwrap();
        assert_eq!(skills["web"].patches, ["b.patch", "a.patch"]);
        let skills = parse("[skills.web]\nsource = \"github:o/r\"\n").unwrap();
        assert!(skills["web"].patches.is_empty());
    }

    #[test]
    fn a_skill_changes_its_frontmatter() {
        let skills = parse(
            "[skills.web]\nsource = \"github:o/r\"\nfrontmatter = { model = \"m\" }\nfrontmatter_remove = [\"allowed-tools\"]\n",
        )
        .unwrap();
        assert!(skills["web"].changes_files());
        assert_eq!(skills["web"].frontmatter["model"].as_str(), Some("m"));
        assert_eq!(skills["web"].frontmatter_remove, ["allowed-tools"]);
        // unlike a patch, every skill of a directory can take the same keys
        let group = "[skills.web]\nsource = \"github:o/r\"\npath = \"s/*\"\nfrontmatter = { model = \"m\" }\n";
        assert!(parse(group).is_ok());
    }

    #[test]
    fn a_skill_leaves_out_files_by_glob() {
        let body = "[skills.web]\nsource = \"github:o/r\"\npath = \"s/*\"\nexclude = [\"scripts/\", \"*.txt\", \"**/*.py\"]\n";
        let exclude = Exclude::new(&parse(body).unwrap()["web"].exclude).unwrap();
        for path in ["scripts/a.sh", "scripts/b/c", "a.txt", "a.py", "x/y/a.py"] {
            assert!(exclude.is_excluded(path), "{path}");
        }
        for path in ["SKILL.md", "scripts.md", "refs/a.txt", "a/scripts/b"] {
            assert!(!exclude.is_excluded(path), "{path}");
        }
        for glob in [
            "SKILL.md", "*", "**", "*.md", "**/*.md", "", "/a", "../a", "a//b", "./a", "a\\b", "a[",
        ] {
            let body = format!("[skills.web]\nsource = \"github:o/r\"\nexclude = ['{glob}']\n");
            assert!(parse(&body).is_err(), "{glob}");
        }
        let local = "[skills.web]\nsource = \"path:x\"\nexclude = [\"a\"]\n";
        assert!(parse(local).is_err());
    }

    #[test]
    fn an_exclude_glob_too_large_to_compile_is_an_error() {
        let nested = format!("{}a{}", "{".repeat(10_000), "}".repeat(10_000));
        for glob in [nested, "a".repeat(10_000), "?".repeat(4096)] {
            let body = format!("[skills.web]\nsource = \"github:o/r\"\nexclude = ['{glob}']\n");
            // the last one may compile, but none may crash
            let parsed = parse(&body);
            assert!(parsed.is_err() || glob.starts_with('?'));
        }
    }

    #[test]
    fn the_exclude_schema_refuses_what_parsing_does() {
        let schema = serde_json::to_value(schemars::schema_for!(SkillDecl)).unwrap();
        let items = &schema["properties"]["exclude"]["items"];
        let validator = jsonschema::validator_for(items).unwrap();
        for glob in ["scripts/", "a/**", "**/*.py", "...", ".env", "a/.b/c"] {
            assert!(validator.is_valid(&glob.into()), "{glob}");
        }
        for glob in [
            ".", "..", "/", "/a", "a/.", "a/..", "a//", "a//b", "../a", "a\\b", "",
        ] {
            assert!(!validator.is_valid(&glob.into()), "{glob}");
        }
    }

    #[test]
    fn a_skill_can_come_from_an_enterprise_host() {
        let skills = parse("[skills.web]\nsource = \"github:ghe.example.com/o/r\"\n").unwrap();
        assert_eq!(skills["web"].host(), Some("ghe.example.com"));
        assert_eq!(skills["web"].repo(), "o/r");
        let skills = parse("[skills.web]\nsource = \"github:o/r\"\n").unwrap();
        assert_eq!(skills["web"].host(), None);
    }

    #[test]
    fn a_skill_can_come_from_any_git_repository() {
        for url in [
            "ssh://git@git.example.com/org/repo.git",
            "ssh://git.example.com:2222/org/repo",
            "git@git.example.com:org/repo.git",
            "https://git.example.com/org/repo.git",
            "file:///tmp/repo",
        ] {
            let body = format!("[skills.web]\nsource = \"git::{url}\"\n");
            let skills = parse(&body).unwrap();
            assert_eq!(skills["web"].git_url(), Some(url));
            assert_eq!(skills["web"].repo(), url);
            assert_eq!(skills["web"].host(), None);
        }
        for source in [
            "git::",
            "git::ext::sh -c id",
            "git::ext::id",
            "git::ssh://git@host/org/repo.git//skills/web",
            "git::ssh://git@host/org/repo.git?ref=main",
            "git::ssh://git:secret@host/org/repo.git",
            "git::https://token@host/org/repo.git",
            "git::ssh://-oProxyCommand=id/repo",
            "git::-oProxyCommand=id:repo",
            "git::git://host/repo",
            "git::C:/repo",
            "git::/srv/repo",
        ] {
            let body = format!("[skills.web]\nsource = \"{source}\"\n");
            assert!(parse(&body).is_err(), "{source}");
        }
        let body = "[skills.web]\nsource = \"git::git@host:o/r\"\nversion = \"1\"\n";
        assert!(parse(body).is_err());
    }

    #[test]
    fn a_new_entry_is_checked_and_omits_the_default_path() {
        let decl = SkillDecl::new("web", "github:o/r", "skills/web", Some("main")).unwrap();
        assert_eq!(decl.source, "github:o/r");
        assert_eq!(decl.path, None);
        assert_eq!(decl.git_ref.as_deref(), Some("main"));
        let decl = SkillDecl::new("web", "github:o/r", "a/web", None).unwrap();
        assert_eq!(decl.path.as_deref(), Some("a/web"));
        assert!(SkillDecl::new("web", "github:o", "a/web", None).is_err());
        assert!(SkillDecl::new("web", "github:o/r", "../web", None).is_err());
        assert!(SkillDecl::new(".web", "github:o/r", "a/.web", None).is_err());
    }

    #[test]
    fn names_close_to_a_device_are_skills() {
        for name in ["console", "com10", "com", "a.con"] {
            let body = format!("[skills.\"{name}\"]\nsource = \"github:o/r\"\n");
            assert!(parse(&body).is_ok(), "{name}");
        }
    }

    #[test]
    fn a_skill_names_its_directories() {
        for source in ["github:o/r", "path:x"] {
            let body =
                format!("[skills.web]\nsource = \"{source}\"\ndirs = [\".claude/skills\"]\n");
            assert_eq!(parse(&body).unwrap()["web"].dirs, [".claude/skills"]);
        }
    }

    #[test]
    fn values_that_would_escape_are_refused() {
        for body in [
            "[skills.web]\nsource = \"o/r\"\n",
            "[skills.web]\nsource = \"path:\"\n",
            "[skills.web]\nsource = \"path:x\"\npath = \"y\"\n",
            "[skills.web]\nsource = \"path:x\"\nref = \"main\"\n",
            "[skills.web]\nsource = \"path:x\"\nversion = \"2\"\n",
            "[skills.web]\nsource = \"path:x\"\npatches = [\"a.patch\"]\n",
            "[skills.web]\nsource = \"github:o/r\"\npatches = \"a.patch\"\n",
            "[skills.web]\nsource = \"github:o/r\"\npatches = [\"\"]\n",
            "[skills.web]\nsource = \"path:x\"\nfrontmatter = { model = \"m\" }\n",
            "[skills.web]\nsource = \"path:x\"\nfrontmatter_remove = [\"model\"]\n",
            "[skills.web]\nsource = \"github:o/r\"\nfrontmatter = \"model\"\n",
            "[skills.web]\nsource = \"github:o/r\"\nfrontmatter_remove = [\"\"]\n",
            "[skills.web]\nsource = \"github:o/r\"\nfrontmatter = { a = 1 }\nfrontmatter_remove = [\"a\"]\n",
            "[skills.web]\nsource = \"github:o\"\n",
            "[skills.web]\nsource = \"github:o/r/s\"\n",
            "[skills.web]\nsource = \"github:github.com/o/r\"\n",
            "[skills.web]\nsource = \"github:GitHub.com/o/r\"\n",
            "[skills.web]\nsource = \"github:a..b/o/r\"\n",
            "[skills.web]\nsource = \"github:ghe.example.com/o/r/s\"\n",
            "[skills.web]\nsource = \"github:../r\"\n",
            "[skills.web]\nsource = \"github:o/r\"\npath = \"../x\"\n",
            "[skills.web]\nsource = \"github:o/r\"\npath = \"/x\"\n",
            "[skills.web]\nsource = \"github:o/r\"\npath = \"a//b\"\n",
            "[skills.web]\nsource = \"github:o/r\"\npath = \"\"\n",
            "[skills.web]\nsource = \"github:o/r\"\npath = \"./a\"\n",
            "[skills.web]\nsource = \"github:o/r\"\npath = \"a/.\"\n",
            "[skills.web]\nsource = \"github:o/r\"\npath = \"..\"\n",
            "[skills.web]\nsource = \"github:o/r\"\npath = 'a\\b'\n",
            "[skills.web]\nsource = \"github:o/r\"\nref = \"HEAD\"\n",
            "[skills.web]\nsource = \"github:o/r\"\nref = \"-x\"\n",
            "[skills.web]\nsource = \"github:o/r\"\nref = \"a/../b\"\n",
            "[skills.\"a/b\"]\nsource = \"github:o/r\"\n",
            "[skills.\".hidden\"]\nsource = \"github:o/r\"\n",
            "[skills.\"web?\"]\nsource = \"github:o/r\"\n",
            "[skills.\"web.\"]\nsource = \"github:o/r\"\n",
            "[skills.CON]\nsource = \"github:o/r\"\n",
            "[skills.\"aux.md\"]\nsource = \"github:o/r\"\n",
            "[skills.lpt1]\nsource = \"github:o/r\"\n",
            "[skills.\"COM¹\"]\nsource = \"github:o/r\"\n",
            "[skills.web]\nsource = \"github:o/r\"\nbranch = \"main\"\n",
            "[skills.web]\nsource = \"github:o/r\"\ndirs = []\n",
            "[skills.web]\nsource = \"github:o/r\"\ndirs = [\"\"]\n",
            "[skills.web]\nsource = \"github:o/r\"\ndirs = \".claude/skills\"\n",
            "[skills.web]\nsource = \"github:o/r\"\nref = \"main\"\nversion = \"2\"\n",
            "[skills.web]\nsource = \"github:o/r\"\nversion = \"\"\n",
            "[skills.web]\nsource = \"github:o/r\"\nversion = \"ref:main\"\n",
        ] {
            assert!(parse(body).is_err(), "{body}");
        }
    }
}
