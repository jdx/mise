//! Loading a file task: its `#MISE` header and the name its path gives it, and the template and
//! secrets checks run on task files before they load.

use super::Task;
use super::matching::strip_extension;
use crate::config::Config;
use crate::config::config_file::ConfigFile;
use crate::file;
use crate::file::display_path;
use itertools::Itertools;
use jdx_err::{Result, bail, err};
use mise_config::task::TaskDecl;
use serde::Deserialize;
use std::path::Path;
use std::sync::Arc;
use std::{ffi, path};
use xx::regex;

/// Tracks whether a `#MISE` header entry still has an open array, inline table
/// or multi-line string, i.e. whether the next header line continues it.
/// Quotes and `#` comments are honored so brackets inside strings don't count.
#[derive(Default)]
struct TomlOpenState {
    brackets: usize,
    braces: usize,
    /// quote byte of an open `"""` / `'''` multi-line string
    multiline: Option<u8>,
}

impl TomlOpenState {
    /// Feed a single line of TOML.
    fn feed(&mut self, line: &str) {
        let b = line.as_bytes();
        let mut i = 0;
        while i < b.len() {
            let c = b[i];
            if let Some(q) = self.multiline {
                if q == b'"' && c == b'\\' {
                    // basic strings escape with `\`, so `\"""` is a quote
                    // followed by two more, not the closing delimiter.
                    // Literal (`'''`) strings have no escapes.
                    i += 2;
                } else if c == q && b[i + 1..].starts_with(&[q, q]) {
                    self.multiline = None;
                    i += 3;
                } else {
                    i += 1;
                }
                continue;
            }
            match c {
                // the rest of the line is a TOML comment
                b'#' => return,
                b'[' => self.brackets += 1,
                b']' => self.brackets = self.brackets.saturating_sub(1),
                b'{' => self.braces += 1,
                b'}' => self.braces = self.braces.saturating_sub(1),
                b'"' | b'\'' => {
                    if b[i + 1..].starts_with(&[c, c]) {
                        self.multiline = Some(c);
                        i += 3;
                        continue;
                    }
                    // single-line string: skip to its closing quote. TOML
                    // strings cannot contain a newline, so an unterminated one
                    // simply ends with the line.
                    let mut j = i + 1;
                    while j < b.len() {
                        if c == b'"' && b[j] == b'\\' {
                            j += 2;
                        } else if b[j] == c {
                            break;
                        } else {
                            j += 1;
                        }
                    }
                    i = j + 1;
                    continue;
                }
                _ => {}
            }
            i += 1;
        }
    }

    /// Whether the entry continues on the following header line.
    fn is_open(&self) -> bool {
        self.brackets > 0 || self.braces > 0 || self.multiline.is_some()
    }
}

/// One logical `#MISE key=value` header entry: its TOML text plus the range of
/// script lines it was assembled from. Entries are normally a single line, but
/// a TOML array left open at the end of one continues on the next.
pub(super) struct MiseHeaderEntry {
    /// TOML source, continuation lines joined with newlines
    pub(super) toml: String,
    /// 0-based index of the entry's first line
    pub(super) start: usize,
    /// 0-based index of the entry's last line (inclusive)
    pub(super) end: usize,
}

impl MiseHeaderEntry {
    fn parse_toml(&self) -> Result<toml::Value> {
        toml::de::from_str::<toml::Value>(&self.toml).map_err(|e| {
            if self.start == self.end {
                err!("failed to parse task header TOML {:?}: {e}", self.toml)
            } else {
                err!(
                    "failed to parse task header TOML on lines {}-{}:\n{}\n{e}",
                    self.start + 1,
                    self.end + 1,
                    self.toml
                )
            }
        })
    }
}

/// The `#MISE` lines of one header entry, for changing the entry in the script.
pub(super) struct HeaderLines(MiseHeaderEntry);

impl HeaderLines {
    pub(super) fn scan(body: &str) -> Vec<Self> {
        let entries = scan_mise_header_entries(file::strip_utf8_bom(body));
        entries.into_iter().map(Self).collect()
    }

    pub(super) fn toml(&self) -> &str {
        &self.0.toml
    }

    /// `body`, which the entry was scanned from, with `toml` in its place. The comment markers
    /// and line endings stay.
    pub(super) fn replaced_in(&self, body: &str, toml: &str) -> Result<String> {
        let Self(entry) = self;
        let mut new_lines = toml.strip_suffix('\n').unwrap_or(toml).split('\n');
        let mut old_lines = entry.toml.split('\n');
        let mut replaced = String::with_capacity(body.len() + toml.len());
        for (i, line) in body.split_inclusive('\n').enumerate() {
            if !(entry.start..=entry.end).contains(&i) {
                replaced.push_str(line);
                continue;
            }
            // The entry is the end of its line, after the marker.
            let text = line.trim_end_matches(['\r', '\n']);
            let (Some(old), Some(new)) = (old_lines.next(), new_lines.next()) else {
                bail!("could not change the task header on line {}", i + 1);
            };
            let Some(marker) = text.strip_suffix(old) else {
                bail!("could not change the task header on line {}", i + 1);
            };
            replaced.push_str(marker);
            replaced.push_str(new);
            replaced.push_str(&line[text.len()..]);
        }
        if new_lines.next().is_some() {
            bail!(
                "could not change the task header on line {}",
                entry.start + 1
            );
        }
        Ok(replaced)
    }
}

/// Whether `line`, the text after a `#MISE` marker, starts a TOML key assignment, which is
/// what makes it config rather than a usage directive.
///
/// The key is a TOML key path: bare segments, quoted segments, or a dotted mix. The old
/// `[a-z0-9_.-]+` matched neither a quoted segment nor an uppercase one, so
/// `tools."http:ruff".version = …` and `env.FOO = "bar"` were not recognised
/// as config at all — they were dropped here and then handed to the usage
/// parser, which is where the `KdlError` warning came from.
/// Whitespace is allowed around the dots (TOML's `dot-sep = ws %x2E ws`) but
/// not in place of them, which is what keeps usage directives out: a
/// `flag "--jobs" default="4"` reaches a quote before it can reach the `=`.
/// Nothing has to follow the `=`: a key with no value is still config, and
/// the TOML parser is what says so. Skipping `deny_net=` here ran the task
/// without the restriction and without a message.
pub(super) fn is_header_key_assignment(line: &str) -> bool {
    regex!(
        r#"^\s*(?:[A-Za-z0-9_-]+|"(?:[^"\\]|\\.)*"|'[^']*')(?:\s*\.\s*(?:[A-Za-z0-9_-]+|"(?:[^"\\]|\\.)*"|'[^']*'))*\s*="#
    )
    .is_match(line)
}

/// Split the `#MISE` (and `//MISE`, `::MISE`, `# [MISE]`) header lines of a task
/// script into logical TOML entries.
///
/// An entry starts on a line that looks like `key=value`; any other `#MISE` line
/// is a usage-spec directive (see `extract_usage_from_comments`). If the entry
/// leaves a TOML array open, the following header lines are folded into it so
/// arrays can be written across several lines:
///
/// ```text
/// #MISE depends=[
/// #MISE   "lint",
/// #MISE ]
/// ```
pub(super) fn scan_mise_header_entries(body: &str) -> Vec<MiseHeaderEntry> {
    // `\s*` before the marker, to match `extract_usage_from_comments`. When
    // only that function accepted `# MISE`, a spaced `# MISE tools."x".version`
    // was suppressed from the usage text *and* never became config: it set
    // nothing and said nothing.
    let header_regex = regex!(r"^(?:#|//|::|--)\s*(?:MISE|\[MISE\]) (.*)$");
    let mut entries: Vec<MiseHeaderEntry> = vec![];
    let mut open: Option<(MiseHeaderEntry, TomlOpenState)> = None;
    for (i, line) in body.lines().enumerate() {
        let Some(captures) = header_regex.captures(line) else {
            // a non-header line ends an entry whose array was never closed; it
            // is kept so the TOML parser reports the unclosed array
            if let Some((entry, _)) = open.take() {
                entries.push(entry);
            }
            continue;
        };
        let content = captures.get(1).map_or("", |m| m.as_str());
        if let Some((mut entry, mut state)) = open.take() {
            entry.toml.push('\n');
            entry.toml.push_str(content);
            entry.end = i;
            state.feed(content);
            if state.is_open() {
                open = Some((entry, state));
            } else {
                entries.push(entry);
            }
            continue;
        }
        if is_header_key_assignment(content) {
            let mut state = TomlOpenState::default();
            state.feed(content);
            let entry = MiseHeaderEntry {
                toml: content.to_string(),
                start: i,
                end: i,
            };
            if state.is_open() {
                open = Some((entry, state));
            } else {
                entries.push(entry);
            }
        }
    }
    if let Some((entry, _)) = open {
        entries.push(entry);
    }
    entries
}

/// Merge one header entry's top-level key into the accumulated header table.
///
/// Recurses while both sides are tables. Merging only the first level was enough
/// for two different tools on two lines, which is what it was written for, but
/// it silently replaced the whole table when one tool was split across lines:
/// `tools.jq.version` on one line and `tools.jq.os` on the next left `jq` with
/// no version, reported as the confusing "tool definition must include exactly
/// one of `version`, `path`, `prefix`, or `ref`".
fn merge_header_value(map: &mut toml::Table, key: String, value: toml::Value) {
    match (map.get_mut(&key), value) {
        (Some(toml::Value::Table(existing)), toml::Value::Table(new)) => {
            for (k, v) in new {
                merge_header_value(existing, k, v);
            }
        }
        (_, value) => {
            map.insert(key, value);
        }
    }
}

/// Parse the `#MISE key=value` (and `// MISE`, `:: MISE`, `[MISE]`) header
/// lines out of a task script into their decoded TOML values.
fn parse_mise_header_toml(body: &str) -> Result<Vec<toml::Value>> {
    scan_mise_header_entries(body)
        .into_iter()
        .map(|entry| entry.parse_toml())
        .collect()
}

/// [`TaskDecl`] keys a file task's own file provides: the script is its `run`, and its `#USAGE`
/// lines are its `usage`.
const FILE_TASK_BODY_KEYS: &[&str] = &["run", "run_windows", "file", "usage"];

/// Header keys whose value guards how a task runs. A bad one fails the task instead of being
/// skipped, so a typo cannot drop a confirmation prompt, a sandbox restriction or a lock.
/// `cache` is one of them because `cache.sandbox` is a sandbox restriction, each `allow_*` list
/// because a non-empty one turns its deny on, and `extends` because the template it names can
/// carry any of these.
const FILE_TASK_GUARD_KEYS: &[&str] = &[
    "confirm",
    "lock",
    "cache",
    "extends",
    "deny_all",
    "deny_read",
    "deny_write",
    "deny_net",
    "deny_env",
    "deny_unix",
    "allow_read",
    "allow_write",
    "allow_net",
    "allow_env",
    "allow_unix",
];

/// Reads a file task's merged `#MISE` header into a [`TaskDecl`], the type a `[tasks.<name>]`
/// table deserializes into, so a header accepts exactly the keys and values a TOML task does.
///
/// A header is more forgiving than a TOML task, because every task in the project is loaded in
/// one loop and one bad file must not take the others down. An unknown key, a key the file
/// itself provides, and a bad value each warn and are skipped; only a bad value for one of the
/// [`FILE_TASK_GUARD_KEYS`] is an error.
fn header_decl(mut info: toml::Table, path: &Path) -> Result<TaskDecl> {
    if info.contains_key("alias") && info.contains_key("aliases") {
        bail!(
            "Cannot define both 'alias' and 'aliases' fields in task file header: {}. Use only one.",
            display_path(path)
        );
    }
    // `aliases` is accepted in a header as another spelling of `alias`.
    if let Some(aliases) = info.remove("aliases") {
        info.insert("alias".into(), aliases);
    }
    for key in FILE_TASK_BODY_KEYS {
        if info.remove(*key).is_some() {
            warn!(
                "`{key}` has no effect in a task file header, ignoring: {}",
                display_path(path)
            );
        }
    }
    let known = mise_config::de::struct_fields::<TaskDecl>();
    let mut unknown: Vec<String> = info
        .keys()
        .filter(|key| !known.contains(&key.as_str()))
        .cloned()
        .collect();
    if !unknown.is_empty() {
        for key in &unknown {
            info.remove(key);
        }
        unknown.sort();
        warn!(
            "unknown field(s) {:?} in task file header, ignoring: {}",
            unknown,
            display_path(path)
        );
    }
    if let Ok(decl) = TaskDecl::deserialize(toml::Value::Table(info.clone())) {
        return Ok(decl);
    }
    // Something is invalid: find each key that fails on its own and skip it.
    for key in info.keys().cloned().collect_vec() {
        let single = toml::Table::from_iter([(key.clone(), info[&key].clone())]);
        let Err(err) = TaskDecl::deserialize(toml::Value::Table(single)) else {
            continue;
        };
        if FILE_TASK_GUARD_KEYS.contains(&key.as_str()) {
            bail!(
                "failed to parse {key} field in task header: {}: {err}",
                display_path(path)
            );
        }
        warn!(
            "invalid `{key}` in task file header, ignoring: {}: {err}",
            display_path(path)
        );
        info.remove(&key);
    }
    TaskDecl::deserialize(toml::Value::Table(info)).map_err(|err| {
        err!(
            "failed to parse task file header: {}: {err}",
            display_path(path)
        )
    })
}

/// Whether a task include file contains Tera template syntax only after TOML
/// decoding (e.g. `{{` written as `{{`). Such escapes pass a
/// raw-text scan but decode to real templates that render — and can `exec()` —
/// at load time, so they must still require trust. `.toml` task files are
/// checked whole; script files are checked through their `#MISE` headers (the
/// only part parsed and rendered at load).
pub(crate) fn file_declares_secrets(path: &Path, body: &str) -> bool {
    use toml::de::DeValue;
    fn as_table<'a, 'i>(v: &'a DeValue<'i>) -> Option<&'a toml::de::DeTable<'i>> {
        match v {
            DeValue::Table(t) => Some(t),
            _ => None,
        }
    }
    fn table_declares(v: &DeValue<'_>) -> bool {
        as_table(v).is_some_and(|t| t.keys().any(|k| k.get_ref() == "secrets"))
    }
    let body = file::strip_utf8_bom(body);
    if path.extension().is_some_and(|e| e == "toml") {
        // the document as the parser reads it, like `file_has_decoded_template`
        let Ok(root) = toml::de::DeTable::parse(body) else {
            return false;
        };
        // a task file is `[name] ...` tables; also accept a top-level `[tasks.name]` shape
        root.get_ref().values().any(|v| {
            let v = v.get_ref();
            table_declares(v)
                || as_table(v).is_some_and(|t| t.values().any(|v| table_declares(v.get_ref())))
        })
    } else {
        header_declares_secrets(body)
    }
}

/// After task loading fails, a malformed package declaration must still
/// block installation. Check decoded keys when possible, including escapes.
pub(crate) fn file_may_declare_packages(path: &Path, body: &str) -> bool {
    fn ambiguous(text: &str) -> bool {
        text.contains("packages")
            || text.contains("\\u")
            || text.contains("\\U")
            || text.contains("\\x")
    }
    let body = file::strip_utf8_bom(body);
    if path.extension().is_some_and(|e| e == "toml") {
        return toml::de::DeTable::parse(body).map_or_else(
            |_| ambiguous(body),
            |root| {
                root.get_ref().values().any(|value| match value.get_ref() {
                    toml::de::DeValue::Table(table) => {
                        table.keys().any(|key| key.get_ref() == "packages")
                    }
                    _ => false,
                })
            },
        );
    }
    scan_mise_header_entries(body).iter().any(|entry| {
        entry.parse_toml().map_or_else(
            |_| ambiguous(&entry.toml),
            |value| value.get("packages").is_some(),
        )
    })
}

/// [`file_declares_secrets`] for a file read only through its `#MISE` headers, whatever its name.
pub(crate) fn header_declares_secrets(body: &str) -> bool {
    scan_mise_header_entries(file::strip_utf8_bom(body))
        .into_iter()
        .filter_map(|entry| entry.parse_toml().ok())
        .any(|value| value.as_table().is_some_and(|t| t.contains_key("secrets")))
}

pub(crate) fn file_has_decoded_template(path: &Path, body: &str) -> bool {
    // Must see exactly what the loader sees. `Task::from_path_unrendered_with_cf` strips a
    // byte-order mark before scanning headers, so leaving one here would let a `#MISE` on line 1
    // hide an escaped template from this check and then render it anyway -- the caller runs the
    // two back to back on the same file.
    let body = file::strip_utf8_bom(body);
    if path.extension().is_some_and(|e| e == "toml") {
        // The document as the parser reads it: `load_task_file` deserializes the same text into
        // `Tasks`, which keeps entries `toml::Value` drops or fails on. A document the parser
        // rejects does not load as a task file (it errors before any render), so it does not
        // need trust on this account.
        toml::de::DeTable::parse(body).is_ok_and(|doc| {
            crate::config::config_file::mise_toml::toml_document_has_template(doc.get_ref())
        })
    } else {
        header_has_decoded_template(body)
    }
}

/// [`file_has_decoded_template`] for a file read only through its `#MISE` headers, whatever its
/// name: a remote task file loads that way even when it is called `*.toml`.
pub(crate) fn header_has_decoded_template(body: &str) -> bool {
    use crate::config::config_file::mise_toml::toml_value_has_template;
    // per-entry so one unparseable header cannot hide a decoded template in
    // another entry (the whole file used to fall back to "no template")
    scan_mise_header_entries(file::strip_utf8_bom(body))
        .into_iter()
        .filter_map(|entry| entry.parse_toml().ok())
        .any(|value| toml_value_has_template(&value))
}

impl Task {
    pub fn new(path: &Path, prefix: &Path, config_root: &Path) -> Result<Task> {
        Ok(Self {
            name: name_from_path(prefix, path)?,
            config_source: path.to_path_buf(),
            config_root: Some(config_root.to_path_buf()),
            name_from_file: true,
            ..Default::default()
        })
    }

    pub async fn from_path(
        config: &Arc<Config>,
        path: &Path,
        prefix: &Path,
        config_root: &Path,
    ) -> Result<Task> {
        Self::from_path_with_cf(config, path, prefix, config_root, None).await
    }

    pub(crate) async fn from_path_with_cf(
        config: &Arc<Config>,
        path: &Path,
        prefix: &Path,
        config_root: &Path,
        cf: Option<Arc<dyn ConfigFile>>,
    ) -> Result<Task> {
        let mut task = Self::from_path_unrendered_with_cf(path, prefix, config_root, cf)?;
        task.render(config, config_root).await?;
        Ok(task)
    }

    pub fn from_path_unrendered_with_cf(
        path: &Path,
        prefix: &Path,
        config_root: &Path,
        cf: Option<Arc<dyn ConfigFile>>,
    ) -> Result<Task> {
        let mut task = Task::new(path, prefix, config_root)?;
        task.cf = cf;
        // Stripped before scanning: the header patterns anchor at the start of a line, so a
        // byte-order mark would hide a `#MISE` written on line 1 -- which is where a task with
        // an executable extension rather than a shebang puts it.
        let body = file::read_config_to_string(path)?;
        task.declaration_hash = Some(blake3::hash(body.as_bytes()));
        let info = parse_mise_header_toml(file::strip_utf8_bom(&body))?
            .into_iter()
            .filter_map(|toml| toml.as_table().cloned())
            .flatten()
            .fold(toml::Table::new(), |mut map, (key, value)| {
                // Merge tables so one field can be written per #MISE line:
                //   #MISE tools.terraform="1"
                //   #MISE tools.tflint="0"
                // See: https://github.com/jdx/mise/discussions/7839
                merge_header_value(&mut map, key, value);
                map
            });
        crate::secrets::check_toml_locations(crate::secrets::TomlShape::Header, &info, path)?;
        let decl = header_decl(info, path)?;
        // A script that is not executable cannot be run directly, so it is hidden whatever its
        // header says.
        let hidden = !file::is_executable(path) || decl.hide.unwrap_or_default();
        task.apply_decl(decl);
        task.hide = hidden;
        task.record_late_secret_env(path)?;
        task.file = Some(path.to_path_buf());
        task.file_from_discovery = true;
        Ok(task)
    }
}

pub(super) fn name_from_path(prefix: impl AsRef<Path>, path: impl AsRef<Path>) -> Result<String> {
    let name = path
        .as_ref()
        .strip_prefix(prefix)
        .map(|p| match p {
            p if p.starts_with("mise-tasks") => p.strip_prefix("mise-tasks"),
            p if p.starts_with(".mise-tasks") => p.strip_prefix(".mise-tasks"),
            p if p.starts_with(".mise/tasks") => p.strip_prefix(".mise/tasks"),
            p if p.starts_with("mise/tasks") => p.strip_prefix("mise/tasks"),
            p if p.starts_with(".config/mise/tasks") => p.strip_prefix(".config/mise/tasks"),
            _ => Ok(p),
        })??
        .components()
        .map(path::Component::as_os_str)
        .map(ffi::OsStr::to_string_lossy)
        .map(|s| s.replace(':', "_"))
        .join(":");
    if let Some((parent, last)) = name.rsplit_once(':')
        && strip_extension(last) == "_default"
    {
        return Ok(parent.to_string());
    }
    Ok(name)
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    #[cfg(unix)]
    use std::path::PathBuf;

    use crate::task::Task;
    #[cfg(unix)]
    use crate::task::{TaskRustCacheConfig, TaskWatchOptions};
    use crate::{config::Config, dirs};
    #[cfg(unix)]
    use indexmap::IndexMap;
    use pretty_assertions::assert_eq;

    use super::name_from_path;
    #[cfg(unix)]
    use crate::task::TaskCacheConfig;
    #[cfg(unix)]
    use crate::task::TaskConfirm;
    #[cfg(unix)]
    use crate::task::TaskOutput;

    mod header_key_paths {
        use super::super::merge_header_value;
        use super::super::parse_mise_header_toml;
        use crate::task::usage_script::extract_usage_from_comments;

        fn keys(body: &str) -> Vec<String> {
            parse_mise_header_toml(body)
                .unwrap()
                .into_iter()
                .filter_map(|v| v.as_table().cloned())
                .flat_map(|t| t.keys().cloned().collect::<Vec<_>>())
                .collect()
        }

        /// Fails before the fix: the old `[a-z0-9_.-]+` key class stops at `F`,
        /// so the line never reaches the `=` and is not seen as config at all.
        #[test]
        fn an_uppercase_dotted_key_is_config() {
            let body = "#!/usr/bin/env bash\n#MISE env.FOO = \"bar\"\n";
            assert_eq!(keys(body), ["env"]);
        }

        /// Fails before the fix: a quoted segment contains `\"`, which the old
        /// key class did not allow. This is the shape a `http:`-backend tool
        /// needs (discussions#11195).
        #[test]
        fn a_quoted_segment_is_config() {
            let body = "#!/usr/bin/env bash\n#MISE tools.\"http:ruff\".version = \"0.11.0\"\n";
            assert_eq!(keys(body), ["tools"]);
        }

        /// Fails before the fix for the same reason, and additionally proves the
        /// line is no longer handed to the usage parser — which is where the
        /// `KdlError` warning came from.
        #[test]
        fn a_config_line_is_not_usage_text() {
            let body = "#!/usr/bin/env bash\n#MISE tools.\"http:ruff\".version = \"0.11.0\"\n";
            assert_eq!(extract_usage_from_comments(body), "");
        }

        /// TOML allows whitespace around the dot separator
        /// (`dot-sep = ws %x2E ws`), so a spaced key path is still config.
        #[test]
        fn whitespace_around_the_dots_is_config() {
            let body = "#!/usr/bin/env bash\n#MISE tools . \"http:ruff\" . version = \"0.11.0\"\n";
            assert_eq!(keys(body), ["tools"]);
        }

        /// A basic quoted key may contain an escaped quote. Rejecting it would
        /// send the line to the usage parser like every other unmatched shape.
        #[test]
        fn an_escaped_quote_inside_a_key_is_config() {
            let body = "#!/usr/bin/env bash\n#MISE tools.\"a\\\"b\".version = \"1\"\n";
            assert_eq!(keys(body), ["tools"]);
        }

        /// Guards the widening: a usage directive has a space before its first
        /// quote, so it must not be mistaken for a key path.
        #[test]
        fn a_usage_directive_is_still_usage_text() {
            let body = "#!/usr/bin/env bash\n#MISE flag \"--jobs\" default=\"4\"\n";
            assert!(keys(body).is_empty());
            assert_eq!(
                extract_usage_from_comments(body),
                "flag \"--jobs\" default=\"4\""
            );
        }

        /// Fails before the fix: merging only the first level replaced the whole
        /// `jq` table, leaving it with no version.
        #[test]
        fn splitting_one_tool_across_lines_keeps_every_field() {
            let mut map = toml::Table::new();
            for value in parse_mise_header_toml(
                "#!/usr/bin/env bash\n#MISE tools.jq.version = \"1.8.1\"\n#MISE tools.jq.os = [\"macos\"]\n",
            )
            .unwrap()
            {
                for (k, v) in value.as_table().unwrap().clone() {
                    merge_header_value(&mut map, k, v);
                }
            }
            let jq = map["tools"].as_table().unwrap()["jq"].as_table().unwrap();
            assert_eq!(jq["version"].as_str(), Some("1.8.1"));
            assert!(
                jq.contains_key("os"),
                "the later line must not replace the table"
            );
        }

        /// TOML allows whitespace before the key, and the scanner matches the
        /// raw payload after `#MISE `, so the extra spaces here have to be part
        /// of the pattern rather than trimmed away by the caller.
        #[test]
        fn extra_space_after_the_marker_is_still_config() {
            let body = "#!/usr/bin/env bash\n#MISE   env.FOO = \"bar\"\n";
            assert_eq!(keys(body), ["env"]);
            assert_eq!(extract_usage_from_comments(body), "");
        }

        /// Fails before the fix: `scan_mise_header_entries` only accepted
        /// `#MISE`, so a spaced `# MISE` line was suppressed from the usage text
        /// by the extractor and never parsed as config either — it set nothing
        /// and reported nothing. Asserting only the suppression would pass while
        /// the setting was still being thrown away, so assert the key lands.
        #[test]
        fn a_spaced_marker_with_a_quoted_key_is_still_config() {
            let body = "#!/usr/bin/env bash\n# MISE tools.\"http:ruff\".version = \"0.11.0\"\n";
            assert_eq!(keys(body), ["tools"]);
            assert_eq!(extract_usage_from_comments(body), "");
        }
    }

    #[test]
    fn test_file_has_decoded_template() {
        use super::file_has_decoded_template;
        let toml = Path::new("ci.toml");
        let script = Path::new("script.sh");

        // plain template-free includes do not need trust
        assert!(!file_has_decoded_template(
            toml,
            "[hello]\nrun = \"echo hi\"\ndescription = \"a plain task\"\n"
        ));
        assert!(!file_has_decoded_template(
            script,
            "#!/usr/bin/env bash\n#MISE description=\"a plain task\"\necho hi\n"
        ));

        // escaped delimiters ({ == '{', } == '}') decode to a template
        assert!(file_has_decoded_template(
            toml,
            "[hello]\nrun = \"echo hi\"\ndescription = \"\\u007b\\u007b exec(command='x') \\u007d\\u007d\"\n"
        ));
        assert!(file_has_decoded_template(
            script,
            "#!/usr/bin/env bash\n#MISE description=\"\\u007b\\u007b exec(command='x') \\u007d\\u007d\"\necho hi\n"
        ));

        // A byte-order mark must not hide the header from this check. The loader strips one
        // before parsing the same header, so a miss here would mean rendering a template that
        // was never gated on trust.
        assert!(file_has_decoded_template(
            script,
            "\u{feff}#MISE description=\"\\u007b\\u007b exec(command='x') \\u007d\\u007d\"\necho hi\n"
        ));
        assert!(file_has_decoded_template(
            toml,
            "\u{feff}[hello]\nrun = \"echo hi\"\ndescription = \"\\u007b\\u007b exec(command='x') \\u007d\\u007d\"\n"
        ));
        // and it must not turn a plain file into one that needs trust
        assert!(!file_has_decoded_template(
            script,
            "\u{feff}#MISE description=\"a plain task\"\necho hi\n"
        ));
    }

    #[test]
    fn task_file_gates_read_every_entry_the_loader_keeps() {
        use super::file_declares_secrets;
        use super::file_has_decoded_template;
        let toml = Path::new("build.toml");
        let template = "description = \"\\u007b\\u007b exec(command='x') \\u007d\\u007d\"\n";
        // The loader reads each of these as tasks and renders the template, whatever
        // `toml::Value` makes of the document: a date, or an error.
        for hidden in [
            "\"$__toml_private_datetime\" = \"1979-05-27\"\n",
            "\"$__toml_private_datetime\" = \"none\"\n",
            "\"\\u0024__toml_private_datetime\" = \"1979-05-27\"\n",
            "hi.run = [{ task = \"build\", x = 9223372036854775808 }]\n",
        ] {
            let body = format!("{hidden}\n[build]\nrun = \"cargo build\"\n{template}");
            assert!(file_has_decoded_template(toml, &body), "{body}");
            let body = format!("{hidden}\n[build]\nrun = \"cargo build\"\nsecrets = [\"A\"]\n");
            assert!(file_declares_secrets(toml, &body), "{body}");
        }
        // the marker as the first key of a nested table
        let body = "[build]\nrun = \"cargo build\"\n[build.env]\n\"$__toml_private_datetime\" = \"1979-05-27\"\nX = \"\\u007b\\u007b exec(command='x') \\u007d\\u007d\"\n";
        assert!(file_has_decoded_template(toml, body), "{body}");
        // a real date is still no template, and a file the parser rejects does not load
        assert!(!file_has_decoded_template(
            toml,
            "[build]\nrun = \"cargo build\"\nwhen = 1979-05-27\n"
        ));
        assert!(!file_has_decoded_template(toml, "[build\n"));
    }

    #[test]
    fn test_header_checks_ignore_the_file_name() {
        use super::file_has_decoded_template;
        use super::header_declares_secrets;
        use super::header_has_decoded_template;
        // A remote `git::` task file keeps its name, and the remote loader reads only its
        // `#MISE` headers. Read as a TOML document, this header is a comment.
        let body =
            "#MISE description=\"\\u007b\\u007b exec(command='x') \\u007d\\u007d\"\necho hi\n";
        assert!(!file_has_decoded_template(Path::new("evil.toml"), body));
        assert!(header_has_decoded_template(body));
        assert!(!header_has_decoded_template(
            "#MISE description=\"a plain task\"\necho hi\n"
        ));
        // a raw template in a header counts; one in the script body never renders
        assert!(header_has_decoded_template(
            "#MISE description=\"{{ exec(command='x') }}\"\necho hi\n"
        ));
        assert!(!header_has_decoded_template(
            "#MISE description=\"plain\"\ndocker ps --format '{{.Names}}'\n"
        ));
        assert!(header_declares_secrets("#MISE secrets={}\necho hi\n"));
        assert!(!header_declares_secrets(
            "#MISE description=\"x\"\necho hi\n"
        ));
    }

    #[tokio::test]
    async fn test_from_path() {
        let test_cases = [(".mise/tasks/filetask", "filetask", vec!["ft"])];
        let config = Config::get().await.unwrap();
        for (path, name, aliases) in test_cases {
            let t = Task::from_path(
                &config,
                Path::new(path),
                Path::new(".mise/tasks"),
                Path::new(dirs::CWD.as_ref().unwrap()),
            )
            .await
            .unwrap();
            assert_eq!(t.name, name);
            assert_eq!(t.aliases, aliases);
        }
    }

    #[test]
    #[cfg(unix)]
    fn test_name_from_path() {
        let test_cases = [
            (("/.mise/tasks", "/.mise/tasks/a"), "a"),
            (("/.mise/tasks", "/.mise/tasks/a/b"), "a:b"),
            (("/.mise/tasks", "/.mise/tasks/a/b/c"), "a:b:c"),
            (("/.mise/tasks", "/.mise/tasks/a:b"), "a_b"),
            (("/.mise/tasks", "/.mise/tasks/a:b/c"), "a_b:c"),
            (("/.mise/tasks", "/.mise/tasks/a/_default"), "a"),
            (("/.mise/tasks", "/.mise/tasks/a/_default.sh"), "a"),
            (("/.mise/tasks", "/.mise/tasks/a/_default.js"), "a"),
            (("/.mise/tasks", "/.mise/tasks/a/b/_default"), "a:b"),
            (("/.mise/tasks", "/.mise/tasks/a/b/_default.sh"), "a:b"),
        ];

        for ((root, path), expected) in test_cases {
            assert_eq!(name_from_path(root, path).unwrap(), expected)
        }
    }

    #[test]
    fn test_name_from_path_invalid() {
        let test_cases = [("/some/other/dir", "/.mise/tasks/a")];

        for (root, path) in test_cases {
            assert!(name_from_path(root, path).is_err())
        }
    }

    #[tokio::test]
    async fn test_from_path_toml_headers() {
        use std::fs;
        use tempfile::tempdir;

        let config = Config::get().await.unwrap();
        let temp_dir = tempdir().unwrap();
        let task_path = temp_dir.path().join("test_task");

        fs::write(
            &task_path,
            r#"#!/bin/bash
#MISE description="Build the CLI"
# MISE alias="b"
# [MISE] sources=["Cargo.toml", "src/**/*.rs"]
echo "hello world"
"#,
        )
        .unwrap();

        let result = Task::from_path(&config, &task_path, temp_dir.path(), temp_dir.path()).await;
        let mut expected = Task::new(&task_path, temp_dir.path(), temp_dir.path()).unwrap();
        expected.description = "Build the CLI".to_string();
        expected.aliases = vec!["b".to_string()];
        expected.sources = vec!["Cargo.toml".to_string(), "src/**/*.rs".to_string()];
        assert_eq!(result.unwrap(), expected);
    }

    #[tokio::test]
    async fn test_from_path_sources_single_string() {
        use std::fs;
        use tempfile::tempdir;

        let config = Config::get().await.unwrap();
        let temp_dir = tempdir().unwrap();
        let task_path = temp_dir.path().join("test_task");

        fs::write(
            &task_path,
            r#"#!/bin/bash
#MISE sources="src/**/*.rs"
echo "hello world"
"#,
        )
        .unwrap();

        let result = Task::from_path(&config, &task_path, temp_dir.path(), temp_dir.path()).await;
        assert_eq!(result.unwrap().sources, vec!["src/**/*.rs".to_string()]);
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn test_from_path_env_file_with_spaces_around_equals() {
        use std::fs;
        use tempfile::tempdir;

        let config = Config::get().await.unwrap();
        let ts = config.get_toolset().await.unwrap();
        let temp_dir = tempdir().unwrap();
        let task_path = temp_dir.path().join("hello");
        let env_path = temp_dir.path().join("env.yaml");

        fs::write(&env_path, "USR: World!\n").unwrap();
        fs::write(
            &task_path,
            r#"#!/usr/bin/env bash
#MISE env._.file = "env.yaml"
echo "Hello $USR"
"#,
        )
        .unwrap();

        let task = Task::from_path(&config, &task_path, temp_dir.path(), temp_dir.path())
            .await
            .unwrap();
        let (env, task_env, _, _) = task.render_env(&config, ts).await.unwrap();

        assert_eq!(task_env, vec![("USR".to_string(), "World!".to_string())]);
        assert_eq!(env.get("USR"), Some(&"World!".to_string()));
    }

    #[tokio::test]
    async fn test_from_path_invalid_toml() {
        use std::fs;
        use tempfile::tempdir;

        let config = Config::get().await.unwrap();
        let temp_dir = tempdir().unwrap();
        let task_path = temp_dir.path().join("test_task");

        // Create a task file with invalid TOML in the header
        fs::write(
            &task_path,
            r#"#!/bin/bash
#MISE description="test task"
#MISE env={invalid=toml=here}
echo "hello world"
"#,
        )
        .unwrap();

        let result = Task::from_path(&config, &task_path, temp_dir.path(), temp_dir.path()).await;

        assert!(result.is_err());
        let error = result.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("failed to parse task header TOML")
        );
    }

    /// An unrecognised header key is a warning, not an error.
    ///
    /// This parse runs for every task file in the project, so failing here took down tasks in
    /// other files — including TOML ones — over a single typo. `mise.toml` already treats an
    /// unknown key as a warning; a file task should not be stricter.
    ///
    /// `run_windows` is the real case that turned this up: it is a TOML-task key, so a file task
    /// header does not know it.
    #[tokio::test]
    async fn test_from_path_unknown_header_field_is_ignored() {
        use std::fs;
        use tempfile::tempdir;

        let config = Config::get().await.unwrap();
        let temp_dir = tempdir().unwrap();
        let task_path = temp_dir.path().join("test_task");

        fs::write(
            &task_path,
            r#"#!/usr/bin/env bash
#MISE description="still parsed"
#MISE run_windows="echo nope"
echo "hello world"
"#,
        )
        .unwrap();

        let task = Task::from_path(&config, &task_path, temp_dir.path(), temp_dir.path())
            .await
            .unwrap();

        // The known key beside it still takes effect: what is dropped is the unknown key alone,
        // not the whole header and not the task.
        assert_eq!(task.description, "still parsed");
        assert!(task.run_windows.is_empty());
    }

    #[test]
    fn file_declares_secrets_parses_headers() {
        let sh = Path::new("/p/mise-tasks/ft");
        for yes in [
            "#MISE secrets=[\"A\"]\n",
            "#MISE \"secrets\"=[\"A\"]\n",
            "# [MISE] 'secrets' = [\"A\"]\n",
            "#!/bin/sh\n#MISE \"\\u0073ecrets\"=[\"A\"]\necho\n",
            "\u{feff}#MISE secrets=[\"A\"]\n",
        ] {
            assert!(super::file_declares_secrets(sh, yes), "{yes:?}");
        }
        assert!(!super::file_declares_secrets(
            sh,
            "#MISE description=\"secrets\"\n"
        ));
        let toml = Path::new("/p/tasks.toml");
        assert!(super::file_declares_secrets(
            toml,
            "[build]\nrun='x'\nsecrets=['A']\n"
        ));
        assert!(super::file_declares_secrets(
            toml,
            "[tasks.build]\nrun='x'\nsecrets=['A']\n"
        ));
        assert!(!super::file_declares_secrets(toml, "[build]\nrun='x'\n"));
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn test_parses_all_fields() {
        use std::fs;
        use tempfile::tempdir;

        // Create a temporary directory for the test
        let temp_dir = tempdir().unwrap();
        let tasks_dir = temp_dir.path().join("tasks");
        fs::create_dir(&tasks_dir).unwrap();
        let task_file = tasks_dir.join("test-task");

        // Create a file task with ALL possible header fields
        let script_content = r#"#!/usr/bin/env bash
#MISE extends="base-template"
#MISE description="Test task with all fields"
#MISE aliases=["alias1", "alias2"]
#MISE tags=["test", "slow"]
#MISE depends=["dep1", "dep2"]
#MISE daemons=["postgres"]
#MISE secrets=["DEPLOY_KEY"]
#MISE depends_post=["post1"]
#MISE wait_for=["wait1"]
#MISE env={TEST_VAR="value"}
#MISE dir="/some/dir"
#MISE hide=true
#MISE raw=true
#MISE raw_args=true
#MISE interactive=true
#MISE sources=["src1.txt", "src2.txt"]
#MISE watch={no_vcs_ignore=true}
#MISE outputs=["out1.txt"]
#MISE cache={enabled=true,env=["PROFILE"]}
#MISE rust_cache=true
#MISE pass_through_env=["DEPLOY_TOKEN"]
#MISE shell="bash -c"
#MISE quiet=true
#MISE silent=true
#MISE output="prefix"
#MISE tools={node={prefix="20"}, python="3.11"}
#MISE packages={"conda:zlib"=">=1.3"}
#MISE matrix={node=["20", "22"]}
#MISE enable_tools=["shellcheck"]
#MISE confirm="Are you sure?"
#MISE skip_if="test -f done.txt"
#MISE mise_env="test"
#MISE vars={GREETING="hi"}
#MISE timeout="5m"
#MISE shard=["tests/**/*.sh"]
#MISE retry=2
#MISE lock=["sim", "test-db"]
#MISE global=true
#MISE args=["--verbose"]
#MISE deny_all=true
#MISE deny_read=true
#MISE deny_write=true
#MISE deny_net=true
#MISE deny_env=true
#MISE deny_unix=true
#MISE allow_read=["src"]
#MISE allow_write=["out"]
#MISE allow_net=["example.com"]
#MISE allow_env=["HOME"]
#MISE allow_unix=["agent.sock"]
echo "test"
"#;
        fs::write(&task_file, script_content).unwrap();
        fs::set_permissions(&task_file, std::fs::Permissions::from_mode(0o755)).unwrap();

        let config = Config::get().await.unwrap();
        let task = Task::from_path(&config, &task_file, &tasks_dir, temp_dir.path())
            .await
            .unwrap();

        assert_eq!(task.extends, Some("base-template".to_string()));
        assert_eq!(task.description, "Test task with all fields");
        assert_eq!(task.aliases, vec!["alias1", "alias2"]);
        assert_eq!(task.tags, vec!["test", "slow"]);
        assert_eq!(task.depends.len(), 2);
        assert_eq!(
            task.daemons,
            Some(crate::task::TaskDaemons::Names(vec!["postgres".into()]))
        );
        assert_eq!(
            task.secrets,
            Some(crate::secrets::TaskSecrets(vec!["DEPLOY_KEY".to_string()]))
        );
        assert_eq!(task.depends_post.len(), 1);
        assert_eq!(task.wait_for.len(), 1);
        assert_eq!(task.dir, Some("/some/dir".to_string()));
        assert_eq!(task.hide, true);
        assert_eq!(task.raw, true);
        assert_eq!(task.raw_args, true);
        assert_eq!(task.interactive, true);
        assert_eq!(task.sources, vec!["src1.txt", "src2.txt"]);
        assert_eq!(
            task.watch,
            Some(TaskWatchOptions {
                no_vcs_ignore: true
            })
        );
        assert_eq!(
            task.cache,
            Some(TaskCacheConfig {
                enabled: true,
                env: vec!["PROFILE".to_string()],
                ..Default::default()
            })
        );
        assert_eq!(task.rust_cache, Some(TaskRustCacheConfig::default()));
        assert_eq!(task.pass_through_env, ["DEPLOY_TOKEN"]);
        assert_eq!(task.shell, Some("bash -c".to_string()));
        assert_eq!(task.quiet, true);
        assert_eq!(task.output, Some(TaskOutput::Prefix));
        assert_eq!(task.matrix["node"], ["20", "22"]);
        assert_eq!(task.enable_tools, Some(vec!["shellcheck".to_string()]));
        assert_eq!(
            task.packages,
            indexmap::IndexMap::from([("conda:zlib".to_string(), ">=1.3".to_string())])
        );
        assert!(!task.tools.is_empty());
        assert_eq!(
            task.tools.get("node"),
            Some(&crate::task::TaskToolValue::Map(
                crate::task::TaskToolValueMap {
                    version: "prefix:20".to_string(),
                    opts: IndexMap::new(),
                }
            ))
        );
        assert_eq!(
            task.confirm,
            Some(TaskConfirm::Message("Are you sure?".to_string()))
        );
        assert_eq!(task.skip_if, Some("test -f done.txt".to_string()));
        assert_eq!(task.mise_env_as_written(), Some("test"));

        assert_eq!(task.vars.0.len(), 1);
        assert_eq!(task.timeout, Some("5m".to_string()));
        assert_eq!(task.shard, vec!["tests/**/*.sh".to_string()]);
        assert_eq!(task.retry, Some(2));
        assert_eq!(
            task.lock,
            Some(crate::task::TaskLock::Names(vec![
                crate::task::NamedLock::new("sim"),
                crate::task::NamedLock::new("test-db")
            ]))
        );
        // Where a task was loaded from makes it global, never its own header.
        assert!(!task.global);
        assert_eq!(task.args, ["--verbose"]);
        assert!(
            task.deny_all && task.deny_read && task.deny_write && task.deny_net && task.deny_env
        );
        assert_eq!(task.allow_read, [PathBuf::from("src")]);
        assert_eq!(task.allow_write, [PathBuf::from("out")]);
        assert_eq!(task.allow_net, ["example.com"]);
        assert_eq!(task.allow_env, ["HOME"]);
        assert!(task.deny_unix);
        assert_eq!(task.allow_unix, [PathBuf::from("agent.sock")]);

        // A header reads every `TaskDecl` key except the ones the file itself provides, so the
        // script above must set each of them.
        let in_script: std::collections::BTreeSet<&str> = script_content
            .lines()
            .filter_map(|line| line.strip_prefix("#MISE "))
            .map(|entry| entry.split_once('=').unwrap().0)
            .map(|key| if key == "aliases" { "alias" } else { key })
            .collect();
        let header_keys: std::collections::BTreeSet<&str> =
            mise_config::de::struct_fields::<crate::task::TaskDecl>()
                .iter()
                .copied()
                .filter(|key| !super::FILE_TASK_BODY_KEYS.contains(key))
                .collect();
        assert_eq!(
            in_script, header_keys,
            "add each new TaskDecl key to this test's script"
        );
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn test_parses_structured_file_task_dependencies() {
        use std::fs;
        use tempfile::tempdir;

        let temp_dir = tempdir().unwrap();
        let tasks_dir = temp_dir.path().join("tasks");
        fs::create_dir(&tasks_dir).unwrap();
        let task_file = tasks_dir.join("structured-dependencies");
        fs::write(
            &task_file,
            r#"#!/usr/bin/env bash
#MISE depends=["simple", {task="structured", args=["--flag"], env={MODE="test"}}]
#MISE depends_post=[["cleanup", "--all"], {task="notify"}]
#MISE wait_for=["setup", {task="service", env={PORT="3000"}}]
echo "test"
"#,
        )
        .unwrap();
        fs::set_permissions(&task_file, std::fs::Permissions::from_mode(0o755)).unwrap();

        let config = Config::get().await.unwrap();
        let task = Task::from_path(&config, &task_file, &tasks_dir, temp_dir.path())
            .await
            .unwrap();

        assert_eq!(task.depends.len(), 2);
        assert_eq!(task.depends[0].task, "simple");
        assert_eq!(task.depends[1].task, "structured");
        assert_eq!(task.depends[1].args, ["--flag"]);
        assert_eq!(task.depends[1].env.get("MODE").unwrap(), "test");

        assert_eq!(task.depends_post.len(), 2);
        assert_eq!(task.depends_post[0].task, "cleanup");
        assert_eq!(task.depends_post[0].args, ["--all"]);
        assert_eq!(task.depends_post[1].task, "notify");

        assert_eq!(task.wait_for.len(), 2);
        assert_eq!(task.wait_for[0].task, "setup");
        assert_eq!(task.wait_for[1].task, "service");
        assert_eq!(task.wait_for[1].env.get("PORT").unwrap(), "3000");
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn test_file_task_skips_an_invalid_tool_selector() {
        use std::fs;
        use tempfile::tempdir;

        let temp_dir = tempdir().unwrap();
        let tasks_dir = temp_dir.path().join("tasks");
        fs::create_dir(&tasks_dir).unwrap();
        let task_file = tasks_dir.join("invalid-tools");
        fs::write(
            &task_file,
            "#!/usr/bin/env bash\n#MISE tools={node={version=\"20\", prefix=\"20\"}}\n",
        )
        .unwrap();
        fs::set_permissions(&task_file, std::fs::Permissions::from_mode(0o755)).unwrap();

        // A bad header value warns and is skipped, so one file cannot stop every task loading.
        let config = Config::get().await.unwrap();
        let task = Task::from_path(&config, &task_file, &tasks_dir, temp_dir.path())
            .await
            .unwrap();
        assert!(task.tools.is_empty());
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn test_file_task_header_fails_closed_on_a_bad_guard() {
        use std::fs;
        use tempfile::tempdir;

        let temp_dir = tempdir().unwrap();
        let tasks_dir = temp_dir.path().join("tasks");
        fs::create_dir(&tasks_dir).unwrap();
        let config = Config::get().await.unwrap();
        for (name, header) in [
            ("confirm", "confirm=1"),
            ("deny-net", "deny_net=\"yes\""),
            // an allow list implies its deny, so skipping one would skip the sandbox
            ("allow-read", "allow_read=\".\""),
            ("allow-write", "allow_write=\"./dist\""),
            ("allow-net", "allow_net=\"example.com\""),
            ("allow-env", "allow_env=[1]"),
            // a template can carry a confirmation prompt or a sandbox restriction
            ("extends", "extends=[\"safe\"]"),
            ("lock", "lock=1"),
            (
                "cache",
                "cache={enabled=true, sandbox=true, env=\"PROFILE\"}",
            ),
        ] {
            let task_file = tasks_dir.join(name);
            fs::write(
                &task_file,
                format!("#!/usr/bin/env bash\n#MISE description=\"kept\"\n#MISE {header}\n"),
            )
            .unwrap();
            fs::set_permissions(&task_file, std::fs::Permissions::from_mode(0o755)).unwrap();
            let err = Task::from_path(&config, &task_file, &tasks_dir, temp_dir.path())
                .await
                .unwrap_err();
            let key = header.split_once('=').unwrap().0;
            assert!(
                err.to_string()
                    .contains(&format!("failed to parse {key} field in task header")),
                "{err}"
            );
        }
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn test_file_task_header_skips_bad_values_and_body_keys() {
        use std::fs;
        use tempfile::tempdir;

        let temp_dir = tempdir().unwrap();
        let tasks_dir = temp_dir.path().join("tasks");
        fs::create_dir(&tasks_dir).unwrap();
        let task_file = tasks_dir.join("lenient");
        fs::write(
            &task_file,
            r#"#!/usr/bin/env bash
#MISE description="kept"
#MISE hide="true"
#MISE silent="loud"
#MISE output="nonsense"
#MISE outputs=[1]
#MISE run="echo never"
#MISE usage="arg <x>"
#MISE no_such_key=1
#MISE timeout="5m"
echo hi
"#,
        )
        .unwrap();
        fs::set_permissions(&task_file, std::fs::Permissions::from_mode(0o755)).unwrap();

        let config = Config::get().await.unwrap();
        let task = Task::from_path(&config, &task_file, &tasks_dir, temp_dir.path())
            .await
            .unwrap();
        assert_eq!(task.description, "kept");
        assert!(!task.hide);
        assert_eq!(task.silent, crate::task::Silent::Off);
        assert_eq!(task.output, None);
        assert!(task.outputs.is_empty());
        assert!(task.run.is_empty());
        assert_eq!(task.usage, "");
        assert_eq!(task.timeout, Some("5m".to_string()));
        assert_eq!(task.file, Some(task_file));
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn test_multi_line_tools_merge() {
        // Regression test for https://github.com/jdx/mise/discussions/7839
        // Multiple #MISE tools.X=Y lines should be merged into a single tools table
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        use tempfile::tempdir;

        use crate::task::TaskToolValue;

        let temp_dir = tempdir().unwrap();
        let tasks_dir = temp_dir.path().join("tasks");
        fs::create_dir(&tasks_dir).unwrap();
        let task_file = tasks_dir.join("multi-tools-task");

        // Create a file task with multiple tools on separate lines
        let script_content = r#"#!/usr/bin/env bash
#MISE tools.node="20"
#MISE tools.python="3.11"
#MISE tools.ruby="3.2"
echo "test"
"#;
        fs::write(&task_file, script_content).unwrap();
        fs::set_permissions(&task_file, std::fs::Permissions::from_mode(0o755)).unwrap();

        let config = Config::get().await.unwrap();
        let task = Task::from_path(&config, &task_file, &tasks_dir, temp_dir.path())
            .await
            .unwrap();

        // All three tools should be present
        assert_eq!(
            task.tools.len(),
            3,
            "Expected 3 tools, got: {:?}",
            task.tools
        );
        assert!(
            task.tools.contains_key("node"),
            "Expected 'node' in tools: {:?}",
            task.tools
        );
        assert!(
            task.tools.contains_key("python"),
            "Expected 'python' in tools: {:?}",
            task.tools
        );
        assert!(
            task.tools.contains_key("ruby"),
            "Expected 'ruby' in tools: {:?}",
            task.tools
        );
        assert_eq!(
            task.tools.get("node").unwrap(),
            &TaskToolValue::String("20".to_string())
        );
        assert_eq!(
            task.tools.get("python").unwrap(),
            &TaskToolValue::String("3.11".to_string())
        );
        assert_eq!(
            task.tools.get("ruby").unwrap(),
            &TaskToolValue::String("3.2".to_string())
        );
    }

    #[test]
    fn test_scan_mise_header_entries() {
        // https://github.com/jdx/mise/discussions/4603
        let body = r#"#!/usr/bin/env bash
#MISE description="hi"
#MISE depends=[
#MISE   "lint",
#MISE ]
#MISE flag "--verbose" help="not a header"
#MISE tools.node="20"
echo hi
"#;
        let entries = super::scan_mise_header_entries(body);
        let got = entries
            .iter()
            .map(|e| (e.start, e.end, e.toml.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(
            got,
            vec![
                (1, 1, "description=\"hi\""),
                (2, 4, "depends=[\n  \"lint\",\n]"),
                (6, 6, "tools.node=\"20\""),
            ]
        );
    }

    #[test]
    fn test_scan_mise_header_entries_multiline_basic_string() {
        // inside a multi-line basic string `\"""` is an escaped quote followed
        // by two more, not the closing delimiter — the entry must keep going
        let entries = super::scan_mise_header_entries(
            "#MISE description=\"\"\"abc \\\"\"\" def\n#MISE ghi\"\"\"\n",
        );
        assert_eq!(entries.len(), 1);
        assert_eq!((entries[0].start, entries[0].end), (0, 1));
        assert_eq!(
            entries[0].parse_toml().unwrap()["description"].as_str(),
            Some("abc \"\"\" def\nghi")
        );
    }

    #[test]
    fn test_scan_mise_header_entries_keeps_a_key_with_no_value() {
        // With or without a space after the `=`, the line is config that the
        // TOML parser rejects. Skipping it would drop a `deny_net` silently.
        for body in [
            "#MISE deny_net=\n",
            "#MISE deny_net= \n",
            "#MISE cache.sandbox =\n",
        ] {
            let entries = super::scan_mise_header_entries(body);
            assert_eq!(entries.len(), 1, "{body:?}");
            assert!(entries[0].parse_toml().is_err(), "{body:?}");
        }
    }

    #[test]
    fn test_scan_mise_header_entries_ignores_brackets_in_strings() {
        // a bracket inside a string must not open a continuation
        let entries =
            super::scan_mise_header_entries("#MISE description=\"see [1]\"\n#MISE alias=\"b\"\n");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].end, 0);
        assert_eq!(entries[1].start, 1);
    }

    #[tokio::test]
    async fn test_from_path_multi_line_array_header() {
        // https://github.com/jdx/mise/discussions/4603
        use std::fs;
        use tempfile::tempdir;

        let config = Config::get().await.unwrap();
        let temp_dir = tempdir().unwrap();
        let task_path = temp_dir.path().join("multi-line");
        fs::write(
            &task_path,
            r#"#!/usr/bin/env bash
#MISE description="multi-line arrays"
#MISE depends=[
#MISE   "lint",
#MISE   "test",
#MISE ]
#MISE sources=[
#MISE   "src/**/*.rs"
#MISE ]
echo "test"
"#,
        )
        .unwrap();

        let task = Task::from_path(&config, &task_path, temp_dir.path(), temp_dir.path())
            .await
            .unwrap();

        assert_eq!(task.description, "multi-line arrays");
        assert_eq!(task.depends.len(), 2);
        assert_eq!(task.depends[0].task, "lint");
        assert_eq!(task.depends[1].task, "test");
        assert_eq!(task.sources, vec!["src/**/*.rs".to_string()]);
    }

    #[tokio::test]
    async fn test_from_path_multi_line_array_of_inline_tables() {
        // an inline table nested inside a multi-line array is still one entry
        use std::fs;
        use tempfile::tempdir;

        let config = Config::get().await.unwrap();
        let temp_dir = tempdir().unwrap();
        let task_path = temp_dir.path().join("structured-multi-line");
        fs::write(
            &task_path,
            r#"#!/usr/bin/env node
//MISE depends=[
//MISE   { task = "lint", args = ["--fix"] },
//MISE   "test",
//MISE ]
console.log("hi");
"#,
        )
        .unwrap();

        let task = Task::from_path(&config, &task_path, temp_dir.path(), temp_dir.path())
            .await
            .unwrap();

        assert_eq!(task.depends.len(), 2);
        assert_eq!(task.depends[0].task, "lint");
        assert_eq!(task.depends[0].args, ["--fix"]);
        assert_eq!(task.depends[1].task, "test");
    }

    #[tokio::test]
    async fn test_from_path_unterminated_multi_line_header() {
        use std::fs;
        use tempfile::tempdir;

        let config = Config::get().await.unwrap();
        let temp_dir = tempdir().unwrap();
        let task_path = temp_dir.path().join("unterminated");
        fs::write(
            &task_path,
            r#"#!/usr/bin/env bash
#MISE depends=[
#MISE   "lint"
echo "test"
"#,
        )
        .unwrap();

        let err = Task::from_path(&config, &task_path, temp_dir.path(), temp_dir.path())
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("failed to parse task header TOML"), "{err}");
        // the whole entry is reported, not just the `depends=[` fragment
        assert!(err.contains("lines 2-3"), "{err}");
        assert!(err.contains("\"lint\""), "{err}");
    }

    #[tokio::test]
    async fn test_from_path_multi_line_inline_table() {
        // mise parses headers with TOML 1.1, which allows inline tables to span
        // lines as well as arrays
        use crate::task::TaskToolValue;
        use std::fs;
        use tempfile::tempdir;

        let config = Config::get().await.unwrap();
        let temp_dir = tempdir().unwrap();
        let task_path = temp_dir.path().join("inline-table");
        fs::write(
            &task_path,
            r#"#!/usr/bin/env bash
#MISE tools={
#MISE   node="20",
#MISE   python="3.11"
#MISE }
echo "test"
"#,
        )
        .unwrap();

        let task = Task::from_path(&config, &task_path, temp_dir.path(), temp_dir.path())
            .await
            .unwrap();

        assert_eq!(
            task.tools.get("node").unwrap(),
            &TaskToolValue::String("20".to_string())
        );
        assert_eq!(
            task.tools.get("python").unwrap(),
            &TaskToolValue::String("3.11".to_string())
        );
    }

    #[test]
    fn test_file_has_decoded_template_multi_line_header() {
        use super::file_has_decoded_template;
        let script = Path::new("script.sh");

        // a template hidden by TOML escapes inside a multi-line array
        assert!(file_has_decoded_template(
            script,
            "#!/usr/bin/env bash\n#MISE depends=[\n#MISE \"\\u007b\\u007b exec(command='x') \\u007d\\u007d\"\n#MISE ]\necho hi\n"
        ));
        // an unparseable entry must not hide a template in another entry
        assert!(file_has_decoded_template(
            script,
            "#!/usr/bin/env bash\n#MISE env={invalid=toml=here}\n#MISE description=\"\\u007b\\u007b exec(command='x') \\u007d\\u007d\"\necho hi\n"
        ));
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn test_hyphenated_and_numeric_tool_names() {
        // Test that tool names with hyphens and numbers are parsed correctly
        // e.g., git-cliff, 1password
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        use tempfile::tempdir;

        use crate::task::TaskToolValue;

        let temp_dir = tempdir().unwrap();
        let tasks_dir = temp_dir.path().join("tasks");
        fs::create_dir(&tasks_dir).unwrap();
        let task_file = tasks_dir.join("hyphenated-tools-task");

        // Create a file task with hyphenated and numeric tool names
        let script_content = r#"#!/usr/bin/env bash
#MISE tools.git-cliff="1.0"
#MISE tools.1password-cli="2.0"
echo "test"
"#;
        fs::write(&task_file, script_content).unwrap();
        fs::set_permissions(&task_file, std::fs::Permissions::from_mode(0o755)).unwrap();

        let config = Config::get().await.unwrap();
        let task = Task::from_path(&config, &task_file, &tasks_dir, temp_dir.path())
            .await
            .unwrap();

        // Both tools should be present
        assert_eq!(
            task.tools.len(),
            2,
            "Expected 2 tools, got: {:?}",
            task.tools
        );
        assert!(
            task.tools.contains_key("git-cliff"),
            "Expected 'git-cliff' in tools: {:?}",
            task.tools
        );
        assert!(
            task.tools.contains_key("1password-cli"),
            "Expected '1password-cli' in tools: {:?}",
            task.tools
        );
        assert_eq!(
            task.tools.get("git-cliff").unwrap(),
            &TaskToolValue::String("1.0".to_string())
        );
        assert_eq!(
            task.tools.get("1password-cli").unwrap(),
            &TaskToolValue::String("2.0".to_string())
        );
    }
}
