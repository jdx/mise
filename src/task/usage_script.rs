//! Reading a usage spec from a task script's `#USAGE` comments or its `usage` field.

use super::file_task::scan_mise_header_entries;
use crate::config::{self, SettingsExt};
use crate::env_diff::EnvMap;
use crate::file;
use eyre::{Result, eyre};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use xx::regex;

/// The script a file task names, read once for its usage spec, so that the text whose trust is
/// checked is the text that is parsed.
pub(crate) struct TaskScript {
    pub(super) path: PathBuf,
    pub(super) text: std::io::Result<String>,
    /// Whether the script was left unread because the run refuses it (see
    /// `Task::read_script_for_inspection`).
    pub(super) refused: bool,
}

impl TaskScript {
    /// `path` comes from config that may not be trusted yet, so it is read like a config
    /// file: only a regular file, and only up to the size limit.
    pub(super) fn read(path: PathBuf) -> Self {
        let text = crate::file::read_config_to_string(&path)
            .map_err(|err| std::io::Error::other(format!("{err:#}")));
        Self {
            path,
            text,
            refused: false,
        }
    }

    /// The script at `path`, not read because the run refuses it: it parses as a script with
    /// no `#USAGE` lines, and nothing it would name is read.
    pub(super) fn refused(path: PathBuf) -> Self {
        Self {
            path,
            text: Ok(String::new()),
            refused: true,
        }
    }
}

#[cfg(test)]
fn parse_task_script_usage(file: &Path) -> usage::Result<usage::Spec> {
    parse_task_script_usage_with_env(file, None, "", true)
}

#[cfg(test)]
fn parse_task_script_usage_with_env(
    file: &Path,
    env: Option<&EnvMap>,
    preamble: &str,
    trusted: bool,
) -> usage::Result<usage::Spec> {
    let script = TaskScript::read(file.to_path_buf());
    parse_task_script_text_usage(&script, env, preamble, trusted)
}

/// `preamble` is the task's `usage` field, which a file task only has from a template it
/// extends: it comes first, ahead of the script's own `#USAGE` lines. `trusted` is whether
/// the spec may name files to read (see [`refuse_usage_file_reads`]).
fn parse_task_script_text_usage(
    script: &TaskScript,
    env: Option<&EnvMap>,
    preamble: &str,
    trusted: bool,
) -> usage::Result<usage::Spec> {
    let file = script.path.as_path();
    let text = match &script.text {
        Ok(text) => text,
        Err(err) => return Err(std::io::Error::new(err.kind(), err.to_string()).into()),
    };
    // Same reason as the `#MISE` header scan: `#USAGE` on line 1 is invisible behind a mark.
    let script_text = crate::file::strip_utf8_bom(text);
    let (mut raw, read) = scan_usage_comments(script_text);
    if !preamble.trim().is_empty() {
        raw = format!("{}\n{raw}", preamble.trim_end());
    }
    // Then the script's `#USAGE` lines are looked for by usage-lib's rules, which are not
    // mise's, in the text already read. An untrusted task's are checked like its own before
    // they are parsed.
    if raw.trim().is_empty() {
        let (raw, read) = usage_lib_script_text(text);
        warn_ignored_usage_line(file, first_ignored_usage_line(script_text, &read));
        if !trusted {
            refuse_usage_file_reads(file, &raw)?;
        }
        return parse_usage_lib_raw(file, &raw);
    }
    warn_ignored_usage_line(file, first_ignored_usage_line(script_text, &read));
    let raw = hoist_root_usage_mounts(&raw).unwrap_or(raw);
    if !trusted {
        refuse_usage_file_reads(file, &raw)?;
    }
    parse_task_usage_raw(file, &raw, env)
}

/// Say that the `#USAGE` line at `line` of `file` is not part of the spec, so a declaration is
/// not dropped in silence.
fn warn_ignored_usage_line(file: &Path, line: Option<usize>) {
    if let Some(line) = line {
        warn_once!(
            "{}:{line}: this #USAGE line is ignored. mise reads one block of #USAGE lines, which ends at the first line that is not a #USAGE line, a #MISE line or an empty comment: move it into the first block.",
            file::display_path(file)
        );
    }
}

/// Refuse the nodes of a usage spec that make its parser read another file: `include`, and
/// the `schema file=` of an `output`.
///
/// This is for a task whose config is not trusted, or any project task in safe mode, whose
/// spec is parsed without a run: to complete `mise run`, for `mise tasks ls --usage`,
/// `mise tasks info`, `mise tasks deps` and `mise tasks validate`. The parser reads those
/// files while it parses, from whatever path the spec names, so unlike the commands of a spec
/// they cannot be taken out of the result. A file that is not a spec is quoted in the error, a
/// schema file is printed as part of the spec, and an include that names itself recurses until
/// the stack overflows.
///
/// The nodes are found with the KDL parser `usage::Spec` uses rather than by searching the
/// text, because a node name can be quoted or escaped. Text that does not parse reads no file,
/// and is left for `usage::Spec` to report.
fn refuse_usage_file_reads(file: &Path, raw: &str) -> usage::Result<()> {
    use usage::kdl::{KdlDocument, KdlNode};
    fn find(doc: &KdlDocument) -> Option<&KdlNode> {
        doc.nodes().iter().find_map(|node| {
            let reads_file = match node.name().value() {
                "include" => true,
                "schema" => node.entry("file").is_some(),
                _ => false,
            };
            match reads_file {
                true => Some(node),
                false => node.children().and_then(find),
            }
        })
    }
    let Ok(doc) = raw.parse::<KdlDocument>() else {
        return Ok(());
    };
    // Safe mode keeps a project task untrusted whatever was trusted, so trust is no advice there.
    let why = match config::Settings::safe_mode() {
        true => "safe mode reads no file a project task's spec names",
        false => "this task's config is not trusted: run `mise trust` to read it",
    };
    match find(&doc) {
        Some(node) => Err(usage::error::UsageErr::InvalidInput(
            format!("`{}` reads a file, and {why}", node.name().value()),
            node.span(),
            usage::miette::NamedSource::new(file.to_string_lossy(), raw.to_string()),
        )),
        None => Ok(()),
    }
}

/// Render a usage spec failure with the detail its `Display` leaves behind.
///
/// `UsageErr::InvalidInput` displays as the bare "Invalid usage config" whatever went wrong:
/// the message naming it, the offending span and the spec text itself all live in the
/// diagnostic, which neither eyre nor a derived `Debug` asks for. Going through the reporter
/// is what turns a spec error back into something that names a line.
///
/// The KDL parser recovers from an error and carries on, so it reports every error it finds,
/// and each is rendered with the whole line it is on. Specs are parsed from config that is not
/// trusted yet to list and complete tasks, and one long line of errors would render to the
/// square of its size, so only the first few errors are rendered and the rest are counted.
pub(crate) fn render_usage_err(mut err: usage::error::UsageErr) -> String {
    const SHOWN: usize = 5;
    let mut more = 0;
    if let usage::error::UsageErr::KdlError(kdl) = &mut err {
        more = kdl.diagnostics.len().saturating_sub(SHOWN);
        kdl.diagnostics.truncate(SHOWN);
    }
    let mut rendered = format!("{:?}", usage::miette::Error::from(err));
    if more > 0 {
        rendered.push_str(&format!("\n\n  ... and {more} more errors"));
    }
    rendered
}

/// Parse a task's `usage` field, naming the task and what was wrong with its spec.
/// `trusted` is whether the spec may name files to read (see [`refuse_usage_file_reads`]).
pub(crate) fn parse_task_usage_field(
    task_name: &str,
    spec: &str,
    trusted: bool,
) -> Result<usage::Spec> {
    let parsed = match trusted {
        true => spec.parse::<usage::Spec>(),
        false => refuse_usage_file_reads(Path::new(""), spec).and_then(|()| spec.parse()),
    };
    parsed.map_err(|err| {
        eyre!(
            "invalid usage spec for task '{task_name}'\n{}",
            render_usage_err(err)
        )
    })
}

/// Parse a task script's usage spec, failing when the spec itself does not parse.
///
/// A script that cannot be read still warns and yields an empty spec: that is not a spec
/// problem, and `mise tasks validate` reports a missing task file on its own.
pub(super) fn parse_task_script_usage_checked(
    script: &TaskScript,
    env: Option<&EnvMap>,
    preamble: &str,
    trusted: bool,
) -> Result<usage::Spec> {
    let file = script.path.as_path();
    match parse_task_script_text_usage(script, env, preamble, trusted) {
        Ok(spec) => Ok(spec),
        // Reading the script is the first thing this does, and a script that was discovered
        // and has since been deleted or made unreadable fails there. Calling that an invalid
        // spec sends the reader to look at lines that are fine.
        Err(usage::error::UsageErr::IO(err)) => {
            warn!(
                "could not read task file {}: {err}",
                file::display_path(file)
            );
            Ok(usage::Spec::default())
        }
        Err(err) => Err(eyre!(
            "invalid usage spec in task file {}\n{}",
            file::display_path(file),
            render_usage_err(err)
        )),
    }
}

/// Parse a task script's usage spec, warning with the detail and falling back to an empty spec.
///
/// A file task's spec failing must not take the whole task load down, the same way one
/// unrecognised `#MISE` key does not: every task in the project is parsed in one loop.
pub(super) fn parse_task_script_usage_or_warn(
    script: &TaskScript,
    env: Option<&EnvMap>,
    preamble: &str,
    trusted: bool,
) -> usage::Spec {
    parse_task_script_usage_checked(script, env, preamble, trusted).unwrap_or_else(|err| {
        warn!("{err}");
        usage::Spec::default()
    })
}

fn parse_task_usage_raw(
    file: &Path,
    raw: &str,
    env: Option<&EnvMap>,
) -> usage::Result<usage::Spec> {
    let mut spec = match env {
        Some(env) => {
            let env: HashMap<_, _> = env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
            usage::Spec::parse_str_with_path_and_env(raw, file, &env)?
        }
        None => usage::Spec::parse_str_with_path(raw, file)?,
    };
    if spec.bin.is_empty()
        && let Some(name) = file.file_name().and_then(|n| n.to_str())
    {
        spec.bin = name.to_string();
    }
    if spec.name.is_empty() {
        spec.name.clone_from(&spec.bin);
    }
    if let Some(mount_cmd) = spec.cmd.subcommands.shift_remove("__mise_task_root_mounts") {
        spec.cmd.mounts.extend(mount_cmd.mounts);
    }
    Ok(spec)
}

/// What `usage::Spec::parse_script` makes of `text` read from `file`, without reading the file
/// again: the copy of the script that was checked is the one parsed.
///
/// usage-lib does not export the rules it finds `#USAGE` lines by, so they are copied here, and
/// a test compares the two.
#[cfg(test)]
fn parse_usage_lib_script(file: &Path, text: &str) -> usage::Result<usage::Spec> {
    parse_usage_lib_raw(file, &usage_lib_script_text(text).0)
}

/// The usage text usage-lib's rules find in the script `text`: see [`parse_usage_lib_script`].
/// With it, the 0-based lines it was read from.
fn usage_lib_script_text(text: &str) -> (String, Vec<usize>) {
    let usage_regex = regex!(r"^(?:#|//|::)(?:USAGE| ?\[USAGE\])(.*)$");
    let blank_comment_regex = regex!(r"^(?:#|//|::)\s*$");
    let mut usage = vec![];
    let mut read = vec![];
    for (i, line) in text.lines().enumerate() {
        if let Some(captures) = usage_regex.captures(line) {
            usage.push(captures.get(1).map_or("", |m| m.as_str()).trim());
            read.push(i);
        } else if !usage.is_empty() && !blank_comment_regex.is_match(line) {
            break;
        }
    }
    (usage.join("\n"), read)
}

/// The 1-based line of the first `#USAGE` declaration in `text` that is not one of the
/// lines `read`, the 0-based lines the spec was taken from.
///
/// The spec is one block of `#USAGE` lines. A script has nothing that separates its spec from
/// its code, so a `#USAGE` elsewhere may be the text of a heredoc or a string as easily as a
/// declaration; it is not read, and the caller warns about it, because a declaration that is
/// silently dropped is hard to find. Whichever rules found the block, a declaration is a
/// marker in any spelling mise reads, then whitespace, then text: `# USAGE: build.sh
/// <target>` is prose.
fn first_ignored_usage_line(text: &str, read: &[usize]) -> Option<usize> {
    let declaration_regex = regex!(r"^(?:#|//|::|--)\s*(?:USAGE|\[USAGE\])\s+\S");
    text.lines()
        .enumerate()
        .find(|(i, line)| !read.contains(i) && declaration_regex.is_match(line))
        .map(|(i, _)| i + 1)
}

/// The spec usage-lib makes of `raw`, the usage text [`usage_lib_script_text`] found in `file`.
fn parse_usage_lib_raw(file: &Path, raw: &str) -> usage::Result<usage::Spec> {
    let mut spec = usage::Spec::parse_str_with_path(raw, file)?;
    if spec.bin.is_empty() {
        spec.bin = file
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| usage::error::UsageErr::InvalidPath(file.display().to_string()))?
            .to_string();
    }
    if spec.name.is_empty() {
        spec.name.clone_from(&spec.bin);
    }
    Ok(spec)
}

#[cfg(test)]
pub(super) fn extract_usage_from_comments(full: &str) -> String {
    scan_usage_comments(full).0
}

/// The usage spec text of a task script: one block of `#USAGE` lines, which ends at the
/// first line of anything else. With it, the 0-based lines it was read from.
fn scan_usage_comments(full: &str) -> (String, Vec<usize>) {
    let usage_regex = regex!(r"^(?:#|//|::|--)\s*(?:(USAGE|MISE)|\[(USAGE|MISE)\])(.*)$");
    let blank_comment_regex = regex!(r"^(?:#|//|::|--)\s*$");
    // The same key path `scan_mise_header_entries` looks for. Both markers now
    // allow whitespace after the comment character, so the entry ranges below
    // already cover the ordinary shapes; this stays as the backstop for lines
    // that only the marker here matches (it does not require a space after
    // `MISE`), so such a line is dropped rather than handed to the usage
    // parser. Keep the two key-path patterns identical.
    let mise_header_regex = regex!(
        r#"^\s*(?:[A-Za-z0-9_-]+|"(?:[^"\\]|\\.)*"|'[^']*')(?:\s*\.\s*(?:[A-Za-z0-9_-]+|"(?:[^"\\]|\\.)*"|'[^']*'))*\s*="#
    );
    // Continuation lines of a multi-line `#MISE key=[...]` entry are config, not
    // usage text, even though they don't look like `key=value` on their own.
    let header_entries = scan_mise_header_entries(full);
    let mut next_entry = 0;
    let mut usage = vec![];
    let mut found = false;
    let mut read = vec![];
    for (i, line) in full.lines().enumerate() {
        while header_entries.get(next_entry).is_some_and(|e| e.end < i) {
            next_entry += 1;
        }
        if header_entries.get(next_entry).is_some_and(|e| e.start <= i) {
            continue;
        }
        if let Some(captures) = usage_regex.captures(line) {
            let marker = captures
                .get(1)
                .or_else(|| captures.get(2))
                .map_or("", |m| m.as_str());
            let content = captures.get(3).map_or("", |m| m.as_str());
            if marker == "MISE" && mise_header_regex.is_match(content.trim()) {
                continue;
            }
            usage.push(content.trim());
            read.push(i);
            found = true;
        } else if found {
            if blank_comment_regex.is_match(line) {
                continue;
            }
            break;
        }
    }
    (usage.join("\n"), read)
}

fn hoist_root_usage_mounts(raw: &str) -> Option<String> {
    let mut output = vec![];
    let mut mounts = vec![];
    let mut depth = 0_i32;
    let lines = raw.lines().collect::<Vec<_>>();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim_start();
        if depth == 0 && is_mount_node(trimmed) {
            let (mount, next) = collect_mount_node(&lines, i);
            mounts.push(mount);
            i = next;
            continue;
        } else {
            output.push(line.to_string());
        }
        depth = (depth + structural_brace_delta(line)).max(0);
        i += 1;
    }
    if mounts.is_empty() {
        return None;
    }
    output.push("cmd \"__mise_task_root_mounts\" {".to_string());
    for mount in mounts {
        output.extend(mount.lines().map(|line| format!("    {line}")));
    }
    output.push("}".to_string());
    Some(output.join("\n"))
}

fn collect_mount_node(lines: &[&str], start: usize) -> (String, usize) {
    let mut node = vec![normalize_root_mount_node(lines[start].trim_start())];
    let mut depth = structural_brace_delta(lines[start]).max(0);
    let mut next = start + 1;
    while depth > 0 && next < lines.len() {
        node.push(lines[next].trim_start().to_string());
        depth = (depth + structural_brace_delta(lines[next])).max(0);
        next += 1;
    }
    (node.join("\n"), next)
}

fn structural_brace_delta(line: &str) -> i32 {
    let mut delta = 0;
    let mut chars = line.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;
    while let Some(ch) = chars.next() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '/' if chars.peek() == Some(&'/') => break,
            '{' => delta += 1,
            '}' => delta -= 1,
            _ => {}
        }
    }
    delta
}

fn is_mount_node(line: &str) -> bool {
    line.strip_prefix("mount")
        .is_some_and(|rest| match rest.chars().next() {
            None => true,
            Some(c) => c.is_whitespace() || c == '{',
        })
}

fn normalize_root_mount_node(line: &str) -> String {
    let Some(rest) = line.strip_prefix("mount") else {
        return line.to_string();
    };
    let rest = rest.trim_start();
    if rest.starts_with('"') || rest.starts_with("r#") {
        format!("mount run={rest}")
    } else {
        line.to_string()
    }
}

pub fn usage_command_for_args<'a>(
    spec: &'a usage::Spec,
    args: &[String],
) -> &'a usage::SpecCommand {
    let mut cmd = &spec.cmd;
    let mut idx = 0;
    let mut used_default_subcommand = false;

    while idx < args.len() {
        let arg = &args[idx];
        if arg == "-h" || arg == "--help" {
            break;
        }
        if let Some(subcommand) = cmd.find_subcommand(arg) {
            cmd = subcommand;
            idx += 1;
            continue;
        }
        if arg.starts_with('-') {
            let flag_takes_value =
                usage_flag_takes_value(&spec.cmd, arg) || usage_flag_takes_value(cmd, arg);
            if !flag_takes_value
                && !used_default_subcommand
                && let Some(default_name) = &spec.default_subcommand
                && let Some(subcommand) = cmd.find_subcommand(default_name)
            {
                cmd = subcommand;
                used_default_subcommand = true;
                continue;
            }
            if !arg.contains('=') && flag_takes_value {
                idx += 1;
            }
            idx += 1;
            continue;
        }
        if !used_default_subcommand
            && let Some(default_name) = &spec.default_subcommand
            && let Some(subcommand) = cmd.find_subcommand(default_name)
        {
            cmd = subcommand;
            used_default_subcommand = true;
            continue;
        }
        break;
    }

    cmd
}

fn usage_flag_takes_value(cmd: &usage::SpecCommand, flag: &str) -> bool {
    let flag = flag.split_once('=').map(|(flag, _)| flag).unwrap_or(flag);
    if let Some(long) = flag.strip_prefix("--") {
        cmd.flags
            .iter()
            .any(|f| f.arg.is_some() && f.long.iter().any(|f| f == long))
    } else if let Some(short) = flag.strip_prefix('-').and_then(|f| f.chars().next()) {
        cmd.flags
            .iter()
            .any(|f| f.arg.is_some() && f.short.contains(&short))
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::path::Path;

    use pretty_assertions::assert_eq;

    #[test]
    fn test_parse_task_script_usage_hoists_root_mount() {
        use std::io::Write;

        for marker in ["#USAGE", "# USAGE"] {
            let mut tmp = tempfile::NamedTempFile::new().unwrap();
            tmp.write_all(
                format!(
                    r#"#!/usr/bin/env bash
{marker} flag "--verbose" help="Show extra output"
{marker} mount "shapeme --usage-spec"
exec shapeme "$@"
"#
                )
                .as_bytes(),
            )
            .unwrap();

            let spec = super::parse_task_script_usage(tmp.path()).unwrap();

            assert_eq!(spec.cmd.flags.len(), 1);
            assert_eq!(spec.cmd.mounts.len(), 1);
            assert_eq!(spec.cmd.mounts[0].run, "shapeme --usage-spec");
            assert!(!spec.cmd.subcommands.contains_key("__mise_task_root_mounts"));
        }
    }

    /// A `#USAGE` on line 1 is the case a byte-order mark hides: the extractor anchors at the
    /// start of a line, and `str::trim` does not remove U+FEFF. Without the mark stripped the
    /// flag never reaches the spec, so `mise run task -- -f` leaves `usage_force` unset.
    #[test]
    fn test_parse_task_script_usage_reads_a_marked_first_line() {
        use std::io::Write;

        let directives = "#USAGE flag \"-f --force\" help=\"force it\"\nexec tool \"$@\"\n";
        for (label, body) in [
            ("marked", format!("\u{feff}{directives}")),
            ("unmarked", directives.to_string()),
        ] {
            let mut tmp = tempfile::NamedTempFile::new().unwrap();
            tmp.write_all(body.as_bytes()).unwrap();

            let spec = super::parse_task_script_usage(tmp.path()).unwrap();
            assert_eq!(spec.cmd.flags.len(), 1, "{label}");
            assert_eq!(&spec.cmd.flags[0].name, "force", "{label}");
        }
    }

    /// A task `file` from config may name a device or a pipe, which would be
    /// read without end, so only regular files are read for a usage spec.
    #[cfg(unix)]
    #[test]
    fn test_parse_task_script_usage_rejects_a_device() {
        let err = super::parse_task_script_usage(Path::new("/dev/null")).unwrap_err();
        assert!(err.to_string().contains("not a regular file"), "{err}");
    }

    /// A task `file` from untrusted config is read for its usage spec by
    /// `mise tasks ls` and completion, so it stops at the config size limit.
    #[test]
    fn test_parse_task_script_usage_refuses_an_oversized_file() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), "#!/bin/sh\n#USAGE flag \"--verbose\"\n").unwrap();
        // Sparse padding past the limit after a valid header.
        std::fs::OpenOptions::new()
            .write(true)
            .open(tmp.path())
            .unwrap()
            .set_len(crate::file::CONFIG_FILE_LIMIT + 1)
            .unwrap();
        let err = super::parse_task_script_usage(tmp.path()).unwrap_err();
        assert!(err.to_string().contains("larger than 16 MiB"), "{err}");
    }

    /// Each error the parser recovers from quotes its whole line, so a spec that is one line
    /// of errors renders only the first few of them.
    #[test]
    fn test_usage_spec_error_renders_only_the_first_few() {
        let spec = "a=;".repeat(1000);
        let err = super::parse_task_usage_field("build", &spec, true).unwrap_err();
        let rendered = err.to_string();
        assert!(rendered.contains("invalid usage spec for task 'build'"));
        assert_eq!(rendered.matches(&spec).count(), 5, "{}", rendered.len());
        assert!(
            rendered.contains("and 1995 more errors"),
            "{}",
            rendered.len()
        );

        // A spec with a single error is reported as before.
        let err = super::parse_task_usage_field("build", "a=", true).unwrap_err();
        assert!(!err.to_string().contains("more errors"), "{err}");
    }

    #[test]
    fn test_parse_task_script_usage_resolves_relative_includes() {
        let dir = tempfile::tempdir().unwrap();
        let included = dir.path().join("shared.usage.kdl");
        let task = dir.path().join("build");
        std::fs::write(&included, "flagset \"shared\" {\n  flag \"--release\"\n}\n").unwrap();
        std::fs::write(
            &task,
            "#!/usr/bin/env bash\n#USAGE include file=\"./shared.usage.kdl\"\n#USAGE use \"shared\"\n",
        )
        .unwrap();

        let spec = super::parse_task_script_usage(&task).unwrap();

        assert_eq!(spec.cmd.flags.len(), 1);
        assert_eq!(spec.cmd.flags[0].long, ["release"]);
    }

    /// An untrusted task's spec is parsed to list and complete it, and the usage parser
    /// reads the files a spec names while it parses: a file that is not a spec is quoted in
    /// the error, and one that includes itself never returns.
    #[test]
    fn test_untrusted_usage_spec_reads_no_files() {
        let dir = tempfile::tempdir().unwrap();
        let secret = dir.path().join("netrc");
        let looping = dir.path().join("loop.usage.kdl");
        std::fs::write(&secret, "machine example.com password hunter2\n").unwrap();
        std::fs::write(&looping, "include file=\"loop.usage.kdl\"\n").unwrap();
        let specs = [
            format!("include file={secret:?}"),
            format!("include file={looping:?}"),
            // a node name can be written as a string, with escapes
            format!("\"incl\\u{{75}}de\" file={secret:?}"),
            format!("output \"json\" {{\n  schema file={secret:?}\n}}"),
            format!("cmd \"sub\" {{\n  output \"json\" {{\n    schema file={secret:?}\n  }}\n}}"),
        ];
        for spec in &specs {
            let err = super::parse_task_usage_field("build", spec, false).unwrap_err();
            let err = format!("{err:?}");
            assert!(err.contains("mise trust"), "{spec}: {err}");
            assert!(!err.contains("hunter2"), "{spec}: {err}");

            let task = dir.path().join("build");
            let lines: String = spec.lines().map(|l| format!("#USAGE {l}\n")).collect();
            std::fs::write(&task, format!("#!/usr/bin/env bash\n{lines}")).unwrap();
            let err = super::parse_task_script_usage_with_env(&task, None, "", false).unwrap_err();
            let err = super::render_usage_err(err);
            assert!(err.contains("mise trust"), "{spec}: {err}");
            assert!(!err.contains("hunter2"), "{spec}: {err}");
        }
        // the same specs are read for a trusted task, and one with nothing to read is fine
        assert!(super::parse_task_usage_field("build", &specs[3], true).is_ok());
        let spec = super::parse_task_usage_field("build", "flag \"--release\"", false).unwrap();
        assert_eq!(spec.cmd.flags[0].long, ["release"]);
    }

    /// When mise finds no usage text, usage-lib is asked to look by its own rules. A bare
    /// `#MISE` line is (empty) usage text to mise, which stops at the code after it, while
    /// usage-lib reads on to the `#USAGE` line. What it finds is checked like mise's own: an
    /// untrusted task keeps its flags, but not a file the spec names.
    #[test]
    fn test_untrusted_usage_spec_is_not_left_to_usage_lib() {
        let dir = tempfile::tempdir().unwrap();
        let secret = dir.path().join("netrc");
        let task = dir.path().join("build");
        std::fs::write(&secret, "machine example.com password hunter2\n").unwrap();
        std::fs::write(
            &task,
            format!("#!/usr/bin/env bash\n#MISE\ntrue\n#USAGE include file={secret:?}\n"),
        )
        .unwrap();

        let err = super::parse_task_script_usage_with_env(&task, None, "", true).unwrap_err();
        assert!(super::render_usage_err(err).contains("hunter2"));
        let err = super::parse_task_script_usage_with_env(&task, None, "", false).unwrap_err();
        let err = super::render_usage_err(err);
        assert!(!err.contains("hunter2"), "{err}");

        std::fs::write(
            &task,
            "#!/usr/bin/env bash\n#MISE\ntrue\n#USAGE flag \"--late\"\n",
        )
        .unwrap();
        let spec = super::parse_task_script_usage_with_env(&task, None, "", false).unwrap();
        assert_eq!(spec.bin, "build");
        assert_eq!(spec.cmd.flags[0].long, ["late"]);
    }

    #[test]
    fn test_usage_lib_script_rules_are_usage_libs() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("build");
        for text in [
            "#!/usr/bin/env bash\n#MISE\ntrue\n#USAGE flag \"--late\"\n",
            "#!/usr/bin/env bash\n#USAGE flag \"--a\"\n#\n#USAGE flag \"--b\"\necho\n#USAGE flag \"--c\"\n",
            "#!/usr/bin/env node\n//USAGE arg \"<x>\"\n// [USAGE] flag \"--y\"\n",
            ":: [USAGE] bin \"other\"\n::USAGE name \"n\"\n",
            "#USAGE\n#USAGE flag \"--empty-first\"\n",
            "#!/bin/sh\necho no usage here\n",
            "",
        ] {
            std::fs::write(&script, text).unwrap();
            let theirs = usage::Spec::parse_script(&script).unwrap();
            let ours = super::parse_usage_lib_script(&script, text).unwrap();
            assert_eq!(ours.to_string(), theirs.to_string(), "{text:?}");
            assert_eq!((ours.bin, ours.name), (theirs.bin, theirs.name), "{text:?}");
        }
    }

    #[test]
    fn test_parse_task_script_usage_hoists_mise_root_mount() {
        use std::io::Write;

        for marker in ["#MISE", "# MISE"] {
            let mut tmp = tempfile::NamedTempFile::new().unwrap();
            tmp.write_all(
                format!(
                    r#"#!/usr/bin/env bash
#USAGE flag "--verbose" help="Show extra output"
{marker} flag "--mise" help="MISE flag"
{marker} description="Run the mounted CLI"
{marker} mount "shapeme --usage-spec"
exec shapeme "$@"
"#
                )
                .as_bytes(),
            )
            .unwrap();

            let spec = super::parse_task_script_usage(tmp.path()).unwrap();

            assert_eq!(spec.cmd.flags.len(), 2);
            assert_eq!(spec.cmd.mounts.len(), 1);
            assert_eq!(spec.cmd.mounts[0].run, "shapeme --usage-spec");
        }
    }

    #[test]
    fn test_parse_task_script_usage_hoists_root_mount_block() {
        use std::io::Write;

        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(
            r#"#!/usr/bin/env bash
#USAGE flag "--template <template>" help="Use {name} template"
#USAGE mount {
#USAGE   run "first --usage-spec"
#USAGE }
#USAGE mount "second --usage-spec"
exec shapeme "$@"
"#
            .as_bytes(),
        )
        .unwrap();

        let spec = super::parse_task_script_usage(tmp.path()).unwrap();

        assert_eq!(spec.cmd.flags.len(), 1);
        assert_eq!(spec.cmd.mounts.len(), 2);
        assert_eq!(spec.cmd.mounts[0].run, "first --usage-spec");
        assert_eq!(spec.cmd.mounts[1].run, "second --usage-spec");
    }

    #[test]
    fn test_task_usage_comment_extraction_accepts_lua_comments() {
        let script = "#!/usr/bin/env lua\n--MISE description=\"Say hello\"\n--USAGE arg \"<name>\"\n--USAGE flag \"--loud\"\n\nprint(\"hi\")\n";
        let raw = super::extract_usage_from_comments(script);
        assert_eq!(raw, "arg \"<name>\"\nflag \"--loud\"");
        let entries = crate::task::file_task::scan_mise_header_entries(script);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].toml, "description=\"Say hello\"");
    }

    #[test]
    fn test_task_usage_comment_extraction_matches_usage_lib() {
        use std::io::Write;

        let script = r#"#!/usr/bin/env bash
#USAGE flag "--verbose" help="Show extra output"
#USAGE arg "<file>" help="Input file"
exec tool "$@"
"#;
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(script.as_bytes()).unwrap();

        let parsed_by_usage_lib = usage::Spec::parse_script(tmp.path()).unwrap();
        let raw = super::extract_usage_from_comments(script);
        let parsed_by_fallback: usage::Spec = raw.parse().unwrap();

        assert_eq!(
            parsed_by_usage_lib.cmd.flags.len(),
            parsed_by_fallback.cmd.flags.len()
        );
        assert_eq!(
            parsed_by_usage_lib.cmd.args.len(),
            parsed_by_fallback.cmd.args.len()
        );
        assert_eq!(
            parsed_by_usage_lib.cmd.flags[0].usage(),
            parsed_by_fallback.cmd.flags[0].usage()
        );
        assert_eq!(
            parsed_by_usage_lib.cmd.args[0].usage,
            parsed_by_fallback.cmd.args[0].usage
        );
    }

    #[test]
    fn test_parse_task_script_usage_preserves_nested_mount() {
        use std::io::Write;

        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(
            r#"#!/usr/bin/env bash
#USAGE cmd "proxy" {
#USAGE   mount run="proxy --usage-spec"
#USAGE }
exec proxy "$@"
"#
            .as_bytes(),
        )
        .unwrap();

        let spec = super::parse_task_script_usage(tmp.path()).unwrap();

        assert!(spec.cmd.mounts.is_empty());
        assert_eq!(
            spec.cmd.subcommands["proxy"].mounts[0].run,
            "proxy --usage-spec"
        );
    }

    #[test]
    fn test_extract_usage_skips_multi_line_headers() {
        // continuation lines are config, not usage spec text
        let script = r#"#!/usr/bin/env bash
#MISE depends=[
#MISE   "lint",
#MISE ]
#USAGE flag "--verbose" help="Show extra output"
echo hi
"#;
        assert_eq!(
            super::extract_usage_from_comments(script),
            r#"flag "--verbose" help="Show extra output""#
        );
    }

    #[test]
    fn test_first_ignored_usage_line_is_the_first_declaration_not_read() {
        // (script, whether usage-lib's rules read it, the text read, the line warned about)
        let cases = [
            (
                "#!/usr/bin/env bash\n#USAGE flag \"--a\"\n#\n#USAGE flag \"--b\"\necho\n# USAGE: build.sh <target>\n#USAGE\n# MISE runs this\n#USAGE cmd \"late\"\n#USAGE cmd \"later\"\n",
                false,
                "flag \"--a\"\nflag \"--b\"",
                Some(9),
            ),
            // one block, wherever it starts, has nothing after it
            (
                "#!/usr/bin/env bash\n#MISE description=\"x\"\nset -e\n\n#USAGE flag \"--a\"\necho\n",
                false,
                "flag \"--a\"",
                None,
            ),
            // usage-lib's rules read a script mise finds no usage text in
            ("#USAGE\ntrue\n#USAGE flag \"--late\"\n", true, "", Some(3)),
            (
                "--USAGE\nprint(1)\n--USAGE flag \"--late\"\n",
                true,
                "",
                Some(3),
            ),
            (
                "#MISE\ntrue\n#USAGE flag \"--late\"\n",
                true,
                "flag \"--late\"",
                None,
            ),
            (
                "#MISE\ntrue\n#USAGE flag \"--kept\"\ntrue\n# USAGE flag \"--lost\"\n",
                true,
                "flag \"--kept\"",
                Some(5),
            ),
            (
                "#MISE\ntrue\n#USAGE flag \"--kept\"\n# USAGE flag \"--lost\"\n",
                true,
                "flag \"--kept\"",
                Some(4),
            ),
            (
                "#MISE\ntrue\n# USAGE flag \"--lost\"\n#USAGE flag \"--kept\"\ntrue\n# USAGE flag \"--later\"\n",
                true,
                "flag \"--kept\"",
                Some(3),
            ),
            (
                "# USAGE\ntrue\n# USAGE flag \"--a\"\n#USAGE\ntrue\n#USAGE flag \"--b\"\n",
                true,
                "",
                Some(3),
            ),
        ];
        for (script, usage_lib, text, line) in cases {
            let (ours, read) = super::scan_usage_comments(script);
            // the fallback is taken exactly when mise's own scan finds no text
            assert_eq!(ours.trim().is_empty(), usage_lib, "{script:?}");
            let (found, read) = match usage_lib {
                true => super::usage_lib_script_text(script),
                false => (ours, read),
            };
            assert_eq!(found, text, "{script:?}");
            assert_eq!(
                super::first_ignored_usage_line(script, &read),
                line,
                "{script:?}"
            );
        }
    }
}
