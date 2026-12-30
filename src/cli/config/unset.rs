use crate::config::config_file::mise_toml::MiseToml;
use crate::file::display_path;
use jdx_err::{bail, err};
use std::ops::Range;
use std::path::PathBuf;
use toml_edit::{Document, DocumentMut, Item, TableLike, Value};

/// Remove a key from one mise TOML file
///
/// Edits the highest-precedence loaded TOML file by default, like `mise config set`.
/// Use `--file` to select an existing project file, or `--global`/`--system` to edit
/// those config files.
///
/// The key may name a value or a whole table. Tables left empty by the removal are
/// removed too. Comments directly above, or on the same line as, what is removed go
/// with it; the rest of the file is left as it is. It is an error if the file does
/// not have the key.
///
/// To remove one item from a list, use `mise config set --remove`. This edits
/// configuration without uninstalling tools; see `mise unuse` for that.
#[derive(Debug, usage_rs::Args)]
#[usage(
    example("mise config unset tools.python", help = "Stop requesting python"),
    example(
        "mise config unset -f mise.staging.toml env.NODE_ENV",
        help = "Remove a variable from one file"
    ),
    example(
        "mise config unset -g settings.jobs",
        help = "Remove a setting from the global config"
    ),
    verbatim_doc_comment
)]
pub(super) struct ConfigUnset {
    /// Dotted key path to remove, such as `tools.python`
    ///
    /// Quote a key with a dot in its name as TOML does, inside shell quotes:
    /// `'tasks."build.sh"'`. Unquoted, `tasks.build.sh` still finds the task `build.sh` when
    /// there is no key `build` in the way.
    #[usage(complete = complete_key)]
    pub key: String,

    /// Config file to edit, or a directory whose config file to edit
    ///
    /// For a directory, mise edits the TOML config file already there, such as
    /// `.mise.toml`, or `mise.toml` when there is none. Defaults to the
    /// highest-precedence loaded TOML file other than the global override files.
    #[usage(short, long, visible_alias = "path", value_hint = usage_rs::ValueHint::AnyPath)]
    pub file: Option<PathBuf>,

    /// Edit the global config file
    #[usage(long, short = 'g', conflicts = ["file", "system"])]
    pub global: bool,

    /// Edit the global override file, `config.override.toml`
    #[usage(long = "override", conflicts = ["file", "global", "system"])]
    pub override_file: bool,

    /// Edit the system config file
    #[usage(long, conflicts = ["file", "global"])]
    pub system: bool,
}

fn complete_key(
    partial: &<ConfigUnset as usage_rs::spec::CommandArgs>::Partial,
    ctx: &usage_rs::complete::CompleteCtx<'_>,
) -> Vec<usage_rs::complete::Candidate<'static>> {
    super::keys::complete(
        ctx,
        partial.file.as_deref(),
        partial.global,
        partial.system,
        partial.override_file,
    )
}

impl ConfigUnset {
    pub(super) fn run(self) -> jdx_err::Result<()> {
        let file = super::target_file(
            self.file,
            self.global,
            self.system,
            self.override_file,
            false,
        )?;
        let Some(file) = file else {
            bail!("No mise.toml file found");
        };
        if !file.to_string_lossy().ends_with(".toml") {
            bail!(
                "config unset requires a TOML config file, but {} is not TOML",
                display_path(&file)
            );
        }
        let _lock = crate::config::config_file::lock_for_edit(&file)?;
        let Some(raw) = crate::file::read_config_to_string_if_exists(&file)? else {
            bail!("config file not found: {}", display_path(&file));
        };
        let config: toml::Table = toml::from_str(&raw)
            .map_err(|err| crate::config::config_file::diagnostic::hide_in_safe_mode(err, &file))?;
        let path = super::keys::rejoin(super::keys::split_keys(&self.key), |path| {
            get(&config, path).is_some()
        });
        let Some(raw) = remove_key(&raw, &path)? else {
            bail!("Key not found: {} in {}", self.key, display_path(&file));
        };
        MiseToml::from_str(&raw, &file)?;
        let destination = crate::config::config_file::checked_write_destination(&file)?;
        crate::file::write_atomic(&destination, raw)?;
        Ok(())
    }
}

fn get<'a>(table: &'a toml::Table, path: &[String]) -> Option<&'a toml::Value> {
    let (first, rest) = path.split_first()?;
    rest.iter()
        .try_fold(table.get(first)?, |value, key| value.get(key))
}

/// `raw` without the key at `path` and the tables that leaves empty, or `None` when there is
/// no such key.
///
/// The text is cut rather than the document written out again, so that what stays is byte for
/// byte as it was, comments set off from a removed key by a blank line included.
fn remove_key(raw: &str, path: &[String]) -> jdx_err::Result<Option<String>> {
    let doc = Document::parse(raw)?;
    // `tables[i]` is the table that holds `path[i]`.
    let mut tables: Vec<&dyn TableLike> = vec![doc.as_table()];
    for key in &path[..path.len() - 1] {
        let Some(table) = tables[tables.len() - 1]
            .get(key)
            .and_then(Item::as_table_like)
        else {
            return Ok(None);
        };
        tables.push(table);
    }
    let mut depth = path.len() - 1;
    if !tables[depth].contains_key(&path[depth]) {
        return Ok(None);
    }
    while depth > 0 && tables[depth].len() == 1 {
        depth -= 1;
    }

    // An inline table is one value on the page, so it is rewritten rather than cut.
    let inline = (1..=depth).find(|&i| tables[i - 1].get(&path[i - 1]).is_some_and(Item::is_value));
    let edited = match inline {
        Some(i) => {
            let value = tables[i - 1].get(&path[i - 1]).and_then(Item::as_value);
            let value = value.ok_or_else(|| err!("`{}` is not a value", path[..i].join(".")))?;
            let span = value.span().ok_or_else(|| err!("value has no position"))?;
            // only a mutable document keeps how the other members are written
            let owned = raw.parse::<DocumentMut>()?;
            let mut value = path[..i]
                .iter()
                .try_fold(owned.as_item(), |item, key| item.get(key))
                .and_then(Item::as_value)
                .ok_or_else(|| err!("`{}` is not a value", path[..i].join(".")))?
                .clone();
            remove_inline(&mut value, &path[i..=depth]);
            value.decor_mut().clear();
            format!("{}{value}{}", &raw[..span.start], &raw[span.end..])
        }
        None => {
            let mut lines = vec![];
            entry_lines(raw, tables[depth], &path[depth], &mut lines);
            let mut values = vec![];
            value_spans(doc.as_table(), &mut values);
            values.sort_by_key(|v| v.start);
            cut(raw, lines, &values)
        }
    };

    // Never write a file that says anything but the old one without this key.
    let mut expected: toml::Table = toml::from_str(raw)?;
    let mut table = &mut expected;
    for key in &path[..depth] {
        table = table
            .get_mut(key)
            .and_then(toml::Value::as_table_mut)
            .ok_or_else(|| err!("`{key}` is not a table"))?;
    }
    table.remove(&path[depth]);
    if !toml::from_str::<toml::Table>(&edited).is_ok_and(|t| same_table(&t, &expected)) {
        bail!(
            "cannot remove `{}` without changing other keys; edit the file by hand",
            path.join(".")
        );
    }
    Ok(Some(edited))
}

/// Equality, except that `nan` is the same as `nan`: it is what the file still says.
fn same(a: &toml::Value, b: &toml::Value) -> bool {
    use toml::Value::{Array, Float, Table};
    match (a, b) {
        (Float(a), Float(b)) => a == b || (a.is_nan() && b.is_nan()),
        (Array(a), Array(b)) => a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b)),
        (Table(a), Table(b)) => same_table(a, b),
        _ => a == b,
    }
}

fn same_table(a: &toml::Table, b: &toml::Table) -> bool {
    a.len() == b.len() && a.iter().all(|(k, a)| b.get(k).is_some_and(|b| same(a, b)))
}

fn remove_inline(value: &mut Value, path: &[String]) {
    let Some(table) = value.as_inline_table_mut() else {
        return;
    };
    match path {
        [key] => {
            let last = table.iter().last().is_some_and(|(k, _)| k == key);
            // the space before `}` belongs to the last value
            if let Some(removed) = table.remove(key)
                && last
                && let Some(suffix) = removed.decor().suffix().cloned()
                && let Some((_, previous)) = table.iter_mut().last()
            {
                previous.decor_mut().set_suffix(suffix);
            }
        }
        [key, rest @ ..] => {
            if let Some(child) = table.get_mut(key) {
                remove_inline(child, rest);
            }
        }
        [] => {}
    }
}

fn line_start(raw: &str, at: usize) -> usize {
    raw[..at].rfind('\n').map_or(0, |i| i + 1)
}

fn line_end(raw: &str, at: usize) -> usize {
    raw[at..].find('\n').map_or(raw.len(), |i| at + i + 1)
}

/// The lines that make up the entry `name` of `table`: its own, or for a table its header and
/// everything in it, wherever in the file that is.
fn entry_lines(raw: &str, table: &dyn TableLike, name: &str, lines: &mut Vec<Range<usize>>) {
    let Some((key, item)) = table.get_key_value(name) else {
        return;
    };
    match item {
        Item::Value(value) => {
            if let (Some(key), Some(value)) = (key.span(), value.span()) {
                lines.push(line_start(raw, key.start)..line_end(raw, value.end));
            }
        }
        Item::Table(table) => table_lines(raw, table, lines),
        Item::ArrayOfTables(array) => {
            for table in array.iter() {
                table_lines(raw, table, lines);
            }
        }
        Item::None => {}
    }
}

fn table_lines(raw: &str, table: &toml_edit::Table, lines: &mut Vec<Range<usize>>) {
    if !table.is_implicit()
        && !table.is_dotted()
        && let Some(span) = table.span()
    {
        lines.push(line_start(raw, span.start)..line_end(raw, span.start));
    }
    for (name, _) in table.iter() {
        entry_lines(raw, table, name, lines);
    }
}

fn value_spans(table: &toml_edit::Table, spans: &mut Vec<Range<usize>>) {
    for (_, item) in table.iter() {
        match item {
            Item::Value(value) => spans.extend(value.span()),
            Item::Table(table) => value_spans(table, spans),
            Item::ArrayOfTables(array) => {
                for table in array.iter() {
                    value_spans(table, spans);
                }
            }
            Item::None => {}
        }
    }
}

/// `raw` without `lines`, the comments directly above them, and the blank lines that would be
/// left doubled.
fn cut(raw: &str, mut lines: Vec<Range<usize>>, values: &[Range<usize>]) -> String {
    for range in &mut lines {
        while range.start > 0 {
            let start = line_start(raw, range.start - 1);
            let line = raw[start..range.start].trim_start();
            // `#:schema` is about the file, and a `#` inside a string is not a comment
            if !line.starts_with('#')
                || line.starts_with("#:")
                // values do not overlap: only the last to start before can hold it
                || values[..values.partition_point(|v| v.start < start)]
                    .last()
                    .is_some_and(|v| start < v.end)
            {
                break;
            }
            range.start = start;
        }
    }
    lines.sort_by_key(|range| range.start);
    let mut merged: Vec<Range<usize>> = vec![];
    for range in lines {
        match merged.last_mut() {
            Some(last)
                if range.start <= last.end || raw[last.end..range.start].trim().is_empty() =>
            {
                last.end = last.end.max(range.end);
            }
            _ => merged.push(range),
        }
    }

    let blank = |range: Range<usize>| raw[range].trim().is_empty();
    let mut out = String::new();
    let mut copied = 0;
    for mut range in merged {
        if range.start == 0 || blank(line_start(raw, range.start - 1)..range.start) {
            while range.end < raw.len() && blank(range.end..line_end(raw, range.end)) {
                range.end = line_end(raw, range.end);
            }
        }
        if range.end == raw.len() {
            while range.start > copied {
                let start = line_start(raw, range.start - 1);
                if !blank(start..range.start) {
                    break;
                }
                range.start = start;
            }
        }
        out.push_str(&raw[copied..range.start]);
        copied = range.end;
    }
    out.push_str(&raw[copied..]);
    out
}

#[cfg(test)]
mod tests {
    use super::remove_key;

    fn unset(raw: &str, key: &str) -> Option<String> {
        let path: Vec<String> = key.split('.').map(String::from).collect();
        remove_key(raw, &path).unwrap()
    }

    #[test]
    fn keeps_the_rest_of_the_file_as_written() {
        let raw = "# header\n\n[env]\nA = 1 # about A\n# about B\nB   = 2 # also B\nC = 3\n";
        assert_eq!(
            unset(raw, "env.B").unwrap(),
            "# header\n\n[env]\nA = 1 # about A\nC = 3\n"
        );
    }

    #[test]
    fn removes_tables_the_removal_leaves_empty() {
        let raw = "[a.b.c]\nx = 1\n\n[d]\ny = 2\n";
        assert_eq!(unset(raw, "a.b.c.x").unwrap(), "[d]\ny = 2\n");
        let raw = "[d]\ny = 2\n\n[a.b.c]\nx = 1\n";
        assert_eq!(unset(raw, "a.b.c.x").unwrap(), "[d]\ny = 2\n");
        assert_eq!(unset("a.b = 1\nc = 2\n", "a.b").unwrap(), "c = 2\n");
    }

    #[test]
    fn keeps_comments_set_off_by_a_blank_line() {
        let raw = "#:schema s\n# file\n\n[a]\nx = 1\n\n# section\n\n[b]\ny = 2\n\n[c]\nz = 3\n";
        assert_eq!(
            unset(raw, "a.x").unwrap(),
            "#:schema s\n# file\n\n# section\n\n[b]\ny = 2\n\n[c]\nz = 3\n"
        );
        assert_eq!(
            unset(raw, "b.y").unwrap(),
            "#:schema s\n# file\n\n[a]\nx = 1\n\n# section\n\n[c]\nz = 3\n"
        );
    }

    #[test]
    fn removes_a_table_with_everything_in_it() {
        let raw = "[a]\nx = [\n  1,\n]\n\n[b]\ny = 1\n\n[a.c]\nz = \"\"\"\n# text\"\"\"\n\n[[a.d]]\nw = 1\n";
        assert_eq!(unset(raw, "a").unwrap(), "[b]\ny = 1\n");
    }

    #[test]
    fn a_hash_in_a_string_is_not_a_comment() {
        let raw = "[a]\nx = \"\"\"\n# text\"\"\"\ny = 1\n";
        assert_eq!(
            unset(raw, "a.y").unwrap(),
            "[a]\nx = \"\"\"\n# text\"\"\"\n"
        );
    }

    #[test]
    fn edits_inline_tables() {
        let raw = "t = { a = 1, b = 2 } # c\n";
        assert_eq!(unset(raw, "t.a").unwrap(), "t = { b = 2 } # c\n");
        assert_eq!(unset(raw, "t.b").unwrap(), "t = { a = 1 } # c\n");
        assert_eq!(unset("t = { a = 1 }\nu = 2\n", "t.a").unwrap(), "u = 2\n");
    }

    #[test]
    fn keeps_how_an_inline_table_is_written() {
        let raw = "t = { a = '2', b   = '1', c = [\n  0x1f, # one\n] }\n";
        assert_eq!(
            unset(raw, "t.a").unwrap(),
            "t = { b   = '1', c = [\n  0x1f, # one\n] }\n"
        );
    }

    #[test]
    fn keeps_crlf_line_endings() {
        assert_eq!(
            unset("[a]\r\nx = 1\r\ny = 2\r\n", "a.x").unwrap(),
            "[a]\r\ny = 2\r\n"
        );
    }

    #[test]
    fn a_nan_elsewhere_does_not_block_a_removal() {
        let raw = "[a]\nx = nan\ny = [{ z = -nan }]\nw = 1\n";
        assert_eq!(
            unset(raw, "a.w").unwrap(),
            "[a]\nx = nan\ny = [{ z = -nan }]\n"
        );
    }

    #[test]
    fn a_missing_key_is_none() {
        assert_eq!(unset("[a]\nx = 1\n", "a.y"), None);
        assert_eq!(unset("[a]\nx = 1\n", "a.x.y"), None);
        assert_eq!(unset("[a]\nx = 1\n", "b.x"), None);
    }
}
