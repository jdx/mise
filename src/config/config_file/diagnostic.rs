use crate::config::{Settings, SettingsExt, miserc};
use crate::dirs;
use crate::file;
use crate::ui::style::display_path_escaped;
use jdx_err::{Diagnostic, Source, Span};
use std::fmt;
use std::path::{Path, PathBuf};
use thiserror::Error;

/// A TOML parsing error with source location information for rich display.
///
/// The message deliberately does not name the file. `src` already does, and the renderer prints it
/// above the snippet, so repeating it here rendered the same path twice in two different forms --
/// raw from `Path::display` in the message, shortened by [`display_path_escaped`] in the snippet
/// header. On Windows the duplicate was also the one that wrapped, mid drive letter. Every caller
/// that shows this error without the snippet names the file itself.
#[derive(Debug, Error, Diagnostic)]
#[error("Invalid TOML in config file")]
#[diagnostic(code(mise::config::parse_error))]
pub(crate) struct TomlParseError {
    #[source_code]
    src: Source,
    #[label("{message}")]
    span: Span,
    pub(crate) message: String,
    /// Rendered as a `help:` line, and only when set. See [`backslash_help`].
    #[help]
    help: Option<String>,
}

/// Advice for the way a Windows path most often breaks a config file.
///
/// A backslash starts an escape inside a TOML basic string, so `"C:\Users\you"` fails with a
/// complaint about unicode digits or an expected escape character -- neither of which mentions the
/// backslash that caused it. `docs/configuration.md` already explains this, but only under the
/// `path:` tool scope, and nothing connects the error to it.
///
/// Two conditions, deliberately: the wording comes from the `toml` crate and could be reworded,
/// while a backslash on the failing line is a fact about the user's file. Requiring both means a
/// reworded message costs the advice rather than misplacing it.
fn backslash_help(source: &str, span: &Span, message: &str) -> Option<String> {
    if !(message.contains("escape") || message.contains("unicode")) {
        return None;
    }
    if !failing_line(source, span.offset)?.contains('\\') {
        return None;
    }
    Some(
        "a backslash starts an escape inside a double-quoted TOML string. \
         Write a Windows path as a literal string -- 'C:\\Users\\you' -- \
         or double the backslashes: \"C:\\\\Users\\\\you\"."
            .to_string(),
    )
}

/// The line `offset` falls on, or `None` if it is not a character boundary.
fn failing_line(source: &str, offset: usize) -> Option<&str> {
    let offset = offset.min(source.len());
    let before = source.get(..offset)?;
    let start = before.rfind('\n').map_or(0, |i| i + 1);
    let end = source
        .get(offset..)?
        .find('\n')
        .map_or(source.len(), |i| offset + i);
    source.get(start..end)
}

/// Whether a diagnostic about `path` may quote the text that was read from it.
///
/// A project can ship any file mise parses as a symlink, and some are parsed
/// with no trust decision behind them: `.miserc.toml`, `mise.lock` and
/// idiomatic version files always, `mise.toml` in safe mode. The text behind
/// such a link is the user's, not the project's (`/proc/self/environ` has no
/// newline, so its failing "line" is the whole environment), while stderr is
/// often a job log the project's author can read. Links inside the global and
/// system config directories are the user's own; those are told apart by
/// directory because the trust lookups need settings, which are still loading
/// while `.miserc.toml` is parsed. A path that names one of those directories
/// and leaves it again through `..`, as a project's task include can, is not in
/// it.
pub(crate) fn may_quote(path: &Path) -> bool {
    may_quote_below(path, path.parent().unwrap_or(path))
}

/// [`may_quote`] for a file found under `root`, such as a task file found in a
/// task directory of the project at `root`: every directory between `root` and
/// the file is checked too, whatever its name.
///
/// Config discovery starts in the working directory and its ancestors, and a
/// configured filename may name any path below them
/// (`override_config_filenames = ["custom/private.toml"]`), so the check also
/// reaches back to the deepest directory the file shares with the working
/// directory. The working directory comes from the OS already resolved, so the
/// directories it shares hold no link the project put there.
///
/// A task include can name a file outside `root` by an absolute path, whose
/// directories a walk down from `root` never reaches, so the walk starts at the
/// deepest directory the file shares with `root`. A file that shares none with
/// it is not quoted.
pub(crate) fn may_quote_below(path: &Path, root: &Path) -> bool {
    if is_in_user_config_dir(path) {
        return true;
    }
    let Some(root) = root.ancestors().find(|dir| path.starts_with(dir)) else {
        return false;
    };
    !reached_through_link(path, &discovery_root(path, root))
}

/// The shallower of `root` and the deepest ancestor `path` shares with the
/// working directory.
fn discovery_root(path: &Path, root: &Path) -> PathBuf {
    let Some(cwd) = dirs::CWD.as_deref() else {
        return root.to_path_buf();
    };
    match path.ancestors().find(|dir| cwd.starts_with(dir)) {
        Some(shared) if root.starts_with(shared) => shared.to_path_buf(),
        _ => root.to_path_buf(),
    }
}

/// Whether `path`, a directory between `root` and it, or a config directory
/// mise descended into to find it (`.config`, `.mise`, `mise`, `conf.d` and its
/// folders, task directories), is a symlink. `root` and the directories above
/// it are not checked: the user chose to be there, and macOS keeps `/tmp` and
/// `/var` behind links.
fn reached_through_link(path: &Path, root: &Path) -> bool {
    let is_layout_dir = |dir: &Path| {
        let name = dir.file_name().and_then(|n| n.to_str());
        matches!(
            name,
            Some(".config" | ".mise" | "mise" | "conf.d" | "tasks" | "mise-tasks" | ".mise-tasks")
        ) || dir
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|n| n == "conf.d")
    };
    let below_root = |dir: &Path| dir != root && dir.starts_with(root);
    let mut current = path;
    loop {
        if current.is_symlink() {
            return true;
        }
        match current.parent() {
            Some(parent) if below_root(parent) || is_layout_dir(parent) => current = parent,
            _ => return false,
        }
    }
}

/// Whether a project version file (`.tool-versions`, `.node-version`, ...)
/// is reached through a symlink, as [`may_quote`] decides, to a file of
/// another name. Such a file is not read: a version file links to another
/// version file, while a link to `~/.netrc` or a token file would put that
/// file's text into tool names and versions, which mise prints in warnings,
/// `mise ls` and install errors, and puts into download URLs.
///
/// The target may leave out the leading dot, as `.node-version` linked to
/// `config/node-version` does: that name still says it is a version file.
///
/// The user's own files are exempt: global config such as `~/.tool-versions`,
/// and any version file directly in the home directory, which a dotfiles
/// manager may well link to a file of another name. Unlike [`may_quote`], this
/// runs after settings load, so it can ask which files are global.
pub(crate) fn links_to_another_name(path: &Path) -> bool {
    if may_quote(path)
        || path.parent() == Some(&**dirs::HOME)
        || crate::config::is_global_config(path)
    {
        return false;
    }
    let (Some(name), Ok(target)) = (path.file_name(), path.canonicalize()) else {
        return true;
    };
    let undotted_name = name.to_str().and_then(|name| name.strip_prefix('.'));
    !target.file_name().is_some_and(|target| {
        target == name || undotted_name.is_some_and(|undotted| target == undotted)
    })
}

/// Whether `path` links to a file beside it that `is_version_file` accepts, such
/// as `.nvmrc` linked to the `.node-version` next to it. A link that stays in
/// its own directory and ends at a version file leaves nothing to warn about:
/// mise skips the link, as [`links_to_another_name`] decides, and reads that file
/// under its own name.
pub(crate) fn links_to_sibling_version_file(
    path: &Path,
    is_version_file: impl Fn(&Path) -> bool,
) -> bool {
    let dir = path.parent().and_then(|dir| dir.canonicalize().ok());
    let target = path.canonicalize().ok();
    match (dir, target) {
        (Some(dir), Some(target)) => target.parent() == Some(&*dir) && is_version_file(&target),
        _ => false,
    }
}

/// The warning for a version file [`links_to_another_name`] skips, unless it
/// only points at a version file beside it, see [`links_to_sibling_version_file`].
pub(crate) fn warn_linked_version_file(path: &Path, is_version_file: impl Fn(&Path) -> bool) {
    if links_to_sibling_version_file(path, is_version_file) {
        return;
    }
    warn_once!(
        "not reading {}: it is a symlink to a file of another name, and mise reads a linked version file only when the target has the same name, with or without the leading dot",
        display_path_escaped(path)
    );
}

/// The 1-based line and column of `offset`, for a diagnostic that cannot show
/// the line itself.
fn position(source: &str, offset: usize) -> (usize, usize) {
    let before = source.get(..offset).unwrap_or("");
    let line = before.matches('\n').count() + 1;
    let column = before.rsplit('\n').next().unwrap_or("").chars().count() + 1;
    (line, column)
}

/// [`position`] for any number of offsets in one text. An untrusted config can hold any number
/// of keys to locate, below any number of lines or far into one long line, so each is counted
/// from the nearest place remembered rather than from the start of the text.
pub struct Positions<'a> {
    text: &'a [u8],
    /// The 0-based line and column of every [`Self::STRIDE`]th byte, and of the end of the text.
    every_stride: Vec<(usize, usize)>,
}

impl<'a> Positions<'a> {
    /// Bytes between the places remembered, and so the most that are read to find a position.
    const STRIDE: usize = 256;

    pub fn new(text: &'a str) -> Self {
        let text = text.as_bytes();
        let mut at = (0, 0);
        let mut every_stride = vec![at];
        every_stride.extend(text.chunks(Self::STRIDE).map(|chunk| {
            at = Self::after(at, chunk);
            at
        }));
        Self { text, every_stride }
    }

    /// The 1-based line and column of byte `offset`.
    pub fn line_column(&self, offset: usize) -> (usize, usize) {
        let offset = offset.min(self.text.len());
        let near = offset / Self::STRIDE;
        let rest = &self.text[near * Self::STRIDE..offset];
        let (line, column) = Self::after(self.every_stride[near], rest);
        (line + 1, column + 1)
    }

    /// The 0-based line and column after `text`, which starts at the line and column given.
    fn after((mut line, mut column): (usize, usize), text: &[u8]) -> (usize, usize) {
        for byte in text {
            match byte {
                b'\n' => (line, column) = (line + 1, 0),
                // a UTF-8 continuation byte is part of the character before it
                0x80..=0xBF => {}
                _ => column += 1,
            }
        }
        (line, column)
    }
}

/// For callers that report a `toml::de::Error` as is. Its `Display` quotes the
/// failing line and its message can quote a value, so only the position is kept
/// unless [`may_quote`] allows `path` to be quoted. Not for `.miserc.toml` itself, see
/// [`is_chosen_in_safe_mode`].
pub(crate) fn hide_linked_source(
    err: toml::de::Error,
    source: &str,
    path: &Path,
) -> jdx_err::Report {
    if is_chosen_in_safe_mode(path) {
        return hidden_in_safe_mode(&err, source);
    }
    hide_linked_source_below(err, source, path, path.parent().unwrap_or(path))
}

/// [`hide_linked_source`] for a file found under `root`, see [`may_quote_below`].
pub(crate) fn hide_linked_source_below(
    err: toml::de::Error,
    source: &str,
    path: &Path,
    root: &Path,
) -> jdx_err::Report {
    if may_quote_below(path, root) {
        return err.into();
    }
    let (line, column) = position(source, err.span().map_or(0, |r| r.start));
    // Not the parser's message either: a value error quotes the value
    // (`invalid type: string "…"`).
    jdx_err::err!("TOML parse error at line {line}, column {column}: {LINKED_DETAILS_HIDDEN}")
}

/// [`hide_linked_source_below`] for a TOML task file. A project's `task_config.includes`
/// can name any file, so safe mode quotes none outside the user's own config.
pub(crate) fn task_file_error(
    err: toml::de::Error,
    source: &str,
    path: &Path,
    root: &Path,
) -> jdx_err::Report {
    if Settings::safe_mode() && !is_in_user_config_dir(path) {
        return hidden_in_safe_mode(&err, source);
    }
    hide_linked_source_below(err, source, path, root)
}

/// `err`, which a parser of the config file at `path` gave, or in safe mode for a file that
/// a project's `.miserc.toml` names, only that it did.
pub fn hide_in_safe_mode(err: impl Into<jdx_err::Report>, path: &Path) -> jdx_err::Report {
    if !is_chosen_in_safe_mode(path) {
        return err.into();
    }
    jdx_err::err!(
        "Invalid TOML in config file {}: {SAFE_MODE_DETAILS_HIDDEN}",
        display_path_escaped(path)
    )
}

/// Where `err` is in `source`, without what the parser says about it.
pub(crate) fn hidden_in_safe_mode(err: &toml::de::Error, source: &str) -> jdx_err::Report {
    let (line, column) = position(source, err.span().map_or(0, |r| r.start));
    jdx_err::err!("TOML parse error at line {line}, column {column}: {SAFE_MODE_DETAILS_HIDDEN}")
}

/// Whether safe mode reads `path` as config because `.miserc.toml` names it. A project's
/// can name any file, so its text is not quoted. This loads `.miserc.toml`, so nothing
/// that reads that file may call it.
pub(crate) fn is_chosen_in_safe_mode(path: &Path) -> bool {
    Settings::safe_mode()
        && !is_in_user_config_dir(path)
        && miserc::get_override_config_filenames()
            .is_some_and(|names| names.iter().any(|name| path.ends_with(name)))
}

fn is_in_user_config_dir(path: &Path) -> bool {
    file::path_stays_within(path, *dirs::CONFIG)
        || file::path_stays_within(path, *dirs::SYSTEM_CONFIG)
}

/// What a parse error says in safe mode about a file that the project chose. It may be
/// one a job wrote a secret into, and the project's author may see this output.
const SAFE_MODE_DETAILS_HIDDEN: &str =
    "details hidden in safe mode; run mise without it to see them";

/// What a parse error about a linked file says in place of the parser's
/// message, which can quote the file's text.
pub(crate) const LINKED_DETAILS_HIDDEN: &str =
    "details hidden because the file is reached through a link out of the project";

/// For callers that report what a JSON or YAML parser says about `path`. Such
/// a message can quote a value (`invalid type: string "…"`), and a text with no
/// `key: value` line is one YAML string, so [`LINKED_DETAILS_HIDDEN`] takes its
/// place unless [`may_quote`] allows `path` to be quoted.
///
/// `path` was found under `root`: every directory between them is checked too, see
/// [`may_quote_below`].
pub(crate) fn hide_linked_details_below(
    error: impl fmt::Display,
    path: &Path,
    root: &Path,
) -> String {
    if may_quote_below(path, root) {
        error.to_string()
    } else {
        LINKED_DETAILS_HIDDEN.to_string()
    }
}

/// The most a parse error shows of a config file, in bytes, and of the parser's
/// message, in characters. Some config files are parsed with no trust decision
/// behind them (see [`may_quote`]), and `hook-env` reports a broken one at every
/// prompt, so the file must not decide how much that prints.
const EXCERPT_MAX: usize = 4096;

/// The most lines a parse error shows of the value it marks, and of the
/// parser's message. miette prints each line of either on a line of its own.
const EXCERPT_MAX_LINES: usize = 20;

/// The parser's span, cut at the end of the line it starts on when it covers
/// more than [`EXCERPT_MAX_LINES`] lines. The span of a value of the wrong type
/// is the whole value, which can be most of the file, and miette prints every
/// line a label covers and formats the label again for each of them.
fn bounded_span(source: &str, span: std::ops::Range<usize>) -> Span {
    let start = span.start;
    let value = source.get(span).unwrap_or_default();
    let len = match value.lines().nth(EXCERPT_MAX_LINES) {
        Some(_) => value.lines().next().map_or(0, str::len),
        None => value.len(),
    };
    Span::new(start, len)
}

/// The size of what the snippet quotes for `span`: the lines it covers and the line
/// on either side of them.
fn excerpt_len(source: &str, span: &Span) -> usize {
    let source = source.as_bytes();
    let start = span.offset.min(source.len());
    let end = (start + span.len).min(source.len());
    let before = source[..start].rsplit(|b| *b == b'\n').take(2);
    let after = source[end..].split(|b| *b == b'\n').take(2);
    before.chain(after).map(<[u8]>::len).sum::<usize>() + span.len
}

/// The parser's message, cut to [`EXCERPT_MAX`] characters and
/// [`EXCERPT_MAX_LINES`] lines. It quotes a value of the wrong type in full,
/// and a message from a `Deserialize` impl can hold the value's line breaks.
fn truncate_message(message: &str) -> String {
    let end = message
        .char_indices()
        .nth(EXCERPT_MAX)
        .map_or(message.len(), |(i, _)| i);
    let end = message[..end]
        .match_indices('\n')
        .nth(EXCERPT_MAX_LINES - 1)
        .map_or(end, |(i, _)| i);
    if end == message.len() {
        return message.to_string();
    }
    format!("{}…", &message[..end])
}

/// Create a `jdx_err::Report` from a `toml::de::Error` with rich source context.
pub(crate) fn toml_parse_error(
    err: &toml::de::Error,
    source: &str,
    path: &Path,
) -> jdx_err::Report {
    let message = truncate_message(err.message());

    // Get the byte span from toml error
    let span = err
        .span()
        .map(|r| bounded_span(source, r))
        .unwrap_or_else(|| Span::new(0, 0));

    if !may_quote(path) {
        let (line, column) = position(source, span.offset);
        return jdx_err::err!(
            "Invalid TOML in config file {}:{line}:{column}: {LINKED_DETAILS_HIDDEN}",
            display_path_escaped(path)
        );
    }

    // Lines too long to read are not quoted either.
    if excerpt_len(source, &span) > EXCERPT_MAX {
        let (line, column) = position(source, span.offset);
        return jdx_err::err!(
            "Invalid TOML in config file {}:{line}:{column}: {message}",
            display_path_escaped(path)
        );
    }

    let help = backslash_help(source, &span, &message);
    let diagnostic = TomlParseError {
        src: Source::new(display_path_escaped(path), source),
        span,
        message,
        help,
    };

    jdx_err::Report::diagnostic(diagnostic)
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    const BODY: &str = "[env]\ntoken s3cr3t\n";

    /// Everything the two reports would print about `BODY` read through `path`.
    fn reports(path: &Path) -> String {
        let err = toml::from_str::<toml::Value>(BODY).unwrap_err();
        let rich = toml_parse_error(&err, BODY, path);
        let rich = jdx_err::Renderer::new()
            .color(jdx_err::ColorChoice::Never)
            .render(&rich);
        format!("{rich}\n{:?}", hide_linked_source(err, BODY, path))
    }

    /// A control character in the config's path is escaped in the report, which names the file
    /// above the snippet.
    #[test]
    fn escapes_the_path_it_names() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap().join("a\x1b[2Jb");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("mise.toml");
        std::fs::write(&path, BODY).unwrap();
        let report = reports(&path);
        assert!(!report.contains('\x1b'), "{report:?}");
        assert!(report.contains("a\\u{1b}[2Jb"), "{report}");
    }

    /// The path is escaped too when the excerpt is too long to quote and the
    /// error names the file in its message instead.
    #[test]
    fn escapes_the_path_of_an_error_too_long_to_quote() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap().join("a\x1b[2Jb");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("mise.toml");
        let source = format!("# {}\ntoken s3cr3t\n", "1,".repeat(EXCERPT_MAX));
        std::fs::write(&path, &source).unwrap();
        let err = toml::from_str::<toml::Value>(&source).unwrap_err();
        let report = format!("{:?}", toml_parse_error(&err, &source, &path));
        assert!(report.contains("Invalid TOML in config file"), "{report}");
        assert!(!report.contains('\x1b'), "{report:?}");
        assert!(report.contains("a\\u{1b}[2Jb"), "{report}");
    }

    /// A value error quotes the value, so a linked file's parser message is
    /// withheld too, not only its source excerpt.
    #[test]
    fn hides_the_value_a_linked_file_s_error_would_quote() {
        const VALUE: &str = "silent = \"s3cr3t\"\n";
        let tmp = tempfile::tempdir().unwrap();
        let tmp = tmp.path().canonicalize().unwrap();
        let (home, project) = (tmp.join("home"), tmp.join("project"));
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(home.join("private.toml"), VALUE).unwrap();
        symlink(home.join("private.toml"), project.join("mise.toml")).unwrap();
        let path = project.join("mise.toml");

        let err = toml::from_str::<std::collections::HashMap<String, bool>>(VALUE).unwrap_err();
        assert!(err.message().contains("s3cr3t"), "{}", err.message());
        let rich = format!("{:?}", toml_parse_error(&err, VALUE, &path));
        let plain = format!("{:?}", hide_linked_source(err, VALUE, &path));
        for report in [rich, plain] {
            assert!(!report.contains("s3cr3t"), "{report}");
            assert!(report.contains(LINKED_DETAILS_HIDDEN), "{report}");
        }
    }

    /// A task include can name a file outside the project by an absolute path:
    /// the directories it shares with the project are where the check starts.
    #[test]
    fn a_file_outside_the_root_is_checked_from_what_it_shares_with_it() {
        let tmp = tempfile::tempdir().unwrap();
        let tmp = tmp.path().canonicalize().unwrap();
        let (home, project, shared) = (tmp.join("home"), tmp.join("project"), tmp.join("shared"));
        for dir in [&home, &project, &shared] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(shared.join("tasks.toml"), BODY).unwrap();
        symlink(&home, shared.join("linked")).unwrap();

        assert!(may_quote_below(&shared.join("tasks.toml"), &project));
        assert!(!may_quote_below(
            &shared.join("linked/tasks.toml"),
            &project
        ));
        // no directory in common, so where the file comes from is unknown
        assert!(!may_quote_below(Path::new("tasks.toml"), &project));
    }

    /// What `main` prints for the parse error in `source`, read as a file with
    /// one setting, a list of strings. A plain report is formatted with `{:#}`,
    /// its message and causes: `{:?}` also prints the backtrace eyre captures
    /// when `RUST_BACKTRACE` is set, which the file has no part in.
    fn rendered(source: &str) -> String {
        let err =
            toml::from_str::<std::collections::HashMap<String, Vec<String>>>(source).unwrap_err();
        let report = toml_parse_error(&err, source, Path::new("/project/.miserc.toml"));
        if report.labels().is_empty() {
            format!("{report:#}")
        } else {
            jdx_err::Renderer::new()
                .color(jdx_err::ColorChoice::Never)
                .render(&report)
        }
    }

    /// The span of a value of the wrong type is the whole value, and miette
    /// prints every line of a span: twenty bytes for an empty one.
    #[test]
    fn a_value_over_many_lines_is_marked_on_its_first() {
        for newline in ["\n", "\r\n"] {
            let source = format!("env = [[{}]]\n", newline.repeat(10_000));
            let report = rendered(&source);
            assert!(report.contains("env = [[\n"), "{report}");
            assert!(report.contains("invalid type: sequence"), "{report}");
            assert!(report.len() < 1000, "{} bytes", report.len());

            // one of a few lines is still quoted whole
            let few = newline.repeat(EXCERPT_MAX_LINES - 1);
            let report = rendered(&format!("env = [[{few}]]\n"));
            assert!(report.contains("]]\n"), "{report}");
            let report = rendered(&format!("env = [[{newline}{few}]]\n"));
            assert!(!report.contains("]]\n"), "{report}");
        }
    }

    #[test]
    fn a_long_line_is_not_quoted() {
        // the excerpt is the failing line and the one on either side of it
        let long = "1,".repeat(EXCERPT_MAX);
        for source in [
            format!("env = [[{long}]]\n"),
            format!("# {long}\nenv = [[]]\n"),
            format!("env = [[]]\n# {long}\n"),
        ] {
            let report = rendered(&source);
            assert!(report.contains(".miserc.toml:"), "{report}");
            assert!(report.contains("invalid type: sequence"), "{report}");
            assert!(report.len() < 1000, "{} bytes", report.len());
        }
        // a line further away is not part of it
        for source in [
            format!("# {long}\n\nenv = [[]]\n"),
            format!("env = [[]]\n\n# {long}\n"),
        ] {
            let report = rendered(&source);
            assert!(report.contains("env = [[]]\n"), "{report}");
            assert!(report.len() < 1000, "{} bytes", report.len());
        }
        // a line inside the value is
        let report = rendered(&format!("env = [[\n{long}\n]]\n"));
        assert!(
            report.contains(".miserc.toml:1:8: invalid type"),
            "{report}"
        );
        assert!(report.len() < 1000, "{} bytes", report.len());
    }

    #[test]
    fn a_long_message_is_cut() {
        // `invalid type: string "…"` quotes the value, here one of short lines
        let value = "é\n".repeat(EXCERPT_MAX);
        let report = rendered(&format!("env = \"\"\"\n{value}\"\"\"\n"));
        assert!(report.contains("env = \"\"\"\n"), "{report}");
        assert!(report.contains("invalid type: string"), "{report}");
        assert!(report.contains('…'), "{report}");
        assert!(report.len() < 8 * EXCERPT_MAX, "{} bytes", report.len());

        // a `Deserialize` impl can put the value into its message as it is
        let message = format!("Illegal Versioning: {value}");
        let cut = truncate_message(&message);
        assert_eq!(cut.lines().count(), EXCERPT_MAX_LINES);
        assert!(cut.ends_with("é…"), "{cut}");

        let short = "invalid type: string \"é\", expected a sequence";
        assert_eq!(truncate_message(short), short);
    }

    #[test]
    fn quotes_a_file_but_not_what_a_link_leads_to() {
        let tmp = tempfile::tempdir().unwrap();
        // resolved, as the working directory mise starts from is: macOS keeps
        // its temp dirs behind a link
        let tmp = tmp.path().canonicalize().unwrap();
        let tmp = tmp.as_path();
        let (home, project) = (tmp.join("home"), tmp.join("project"));
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(home.join("mise.toml"), BODY).unwrap();

        assert_eq!(
            reports(&home.join("mise.toml")).matches("s3cr3t").count(),
            2
        );

        symlink(home.join("mise.toml"), project.join("mise.toml")).unwrap();
        let linked_file = reports(&project.join("mise.toml"));
        assert!(!linked_file.contains("s3cr3t"), "{linked_file}");
        assert!(linked_file.contains("mise.toml:2:7: "), "{linked_file}");
        assert!(linked_file.contains("line 2, column 7: "), "{linked_file}");

        symlink(&home, project.join(".config")).unwrap();
        let linked_dir = reports(&project.join(".config/mise.toml"));
        assert!(!linked_dir.contains("s3cr3t"), "{linked_dir}");

        // The directory discovery starts from, and those above it, are not
        // checked: a project reached through a link of the user's own is
        // still quoted.
        let via = tmp.join("via");
        symlink(&home, &via).unwrap();
        assert!(!reached_through_link(&via.join("mise.toml"), &via));

        // Below a known root every directory counts, whatever its name, but the
        // root itself may sit behind a link.
        let tasks = project.join("mise-tasks");
        std::fs::create_dir_all(&tasks).unwrap();
        symlink(&home, tasks.join("group")).unwrap();
        assert!(!may_quote_below(&tasks.join("group/mise.toml"), &project));

        // A configured filename can name a path below the discovery directory
        // (`custom/private.toml`), whose directories count too.
        symlink(&home, project.join("custom")).unwrap();
        let custom = project.join("custom/mise.toml");
        assert!(reached_through_link(&custom, &project));
        // Even when the caller only knows the file's own directory, the check
        // reaches back to the directory the file shares with the working one.
        assert!(!may_quote_below(&custom, &project.join("custom")));
        assert!(!may_quote(&custom));
    }

    /// The config directories are exempt by prefix, and a prefix says nothing
    /// about a path that climbs back out of it.
    #[test]
    fn a_path_that_leaves_the_config_dir_through_dot_dot_is_not_the_users_own() {
        let tmp = tempfile::tempdir().unwrap();
        let tmp = tmp.path().canonicalize().unwrap();
        let (home, project) = (tmp.join("home"), tmp.join("project"));
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(home.join("private.toml"), BODY).unwrap();
        let linked = project.join("tasks.toml");
        symlink(home.join("private.toml"), &linked).unwrap();

        // Enough `..` to reach the root from the config directory, wherever
        // it really is: `..` at the root stays there.
        let to_root: PathBuf = (0..dirs::CONFIG.components().count() + 16)
            .map(|_| "..")
            .collect();
        let path = dirs::CONFIG
            .join(to_root)
            .join(linked.strip_prefix("/").unwrap());
        assert!(path.starts_with(*dirs::CONFIG) && path.is_symlink());

        assert!(may_quote(&dirs::CONFIG.join("tasks.toml")));
        assert!(!may_quote(&path));
        assert!(!may_quote_below(&path, &project));
        let report = reports(&path);
        assert!(!report.contains("s3cr3t"), "{report}");
    }

    #[test]
    fn a_version_file_linked_to_another_name_is_not_read() {
        let tmp = tempfile::tempdir().unwrap();
        let tmp = tmp.path();
        std::fs::write(tmp.join("netrc"), "password s3cr3t\n").unwrap();
        std::fs::create_dir(tmp.join("shared")).unwrap();
        std::fs::write(tmp.join("shared/.tool-versions"), "node 22\n").unwrap();
        let project = tmp.join("project");
        std::fs::create_dir(&project).unwrap();
        std::fs::write(project.join(".node-version"), "22\n").unwrap();
        symlink(tmp.join("netrc"), project.join(".tool-versions")).unwrap();
        symlink(tmp.join("shared/.tool-versions"), project.join("ok")).unwrap();
        std::fs::create_dir(project.join("sub")).unwrap();
        symlink(
            tmp.join("shared/.tool-versions"),
            project.join("sub/.tool-versions"),
        )
        .unwrap();

        assert!(links_to_another_name(&project.join(".tool-versions")));
        assert!(links_to_another_name(&project.join("ok")));
        assert!(!links_to_another_name(&project.join("sub/.tool-versions")));
        assert!(!links_to_another_name(&project.join(".node-version")));
    }

    /// `.node-version` may link to `config/node-version`: only the leading dot
    /// may differ, and only the target may lack it.
    #[test]
    fn a_version_file_may_link_to_its_name_without_the_dot() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().canonicalize().unwrap();
        let config = project.join("config");
        std::fs::create_dir(&config).unwrap();
        for name in ["node-version", "node-version.bak", ".versions"] {
            std::fs::write(config.join(name), "22\n").unwrap();
        }
        symlink("config/node-version", project.join(".node-version")).unwrap();
        symlink("config/node-version", project.join(".nvmrc")).unwrap();
        symlink("config/node-version.bak", project.join(".ruby-version")).unwrap();
        symlink("config/.versions", project.join("versions")).unwrap();
        symlink("config/missing", project.join(".python-version")).unwrap();

        assert!(!links_to_another_name(&project.join(".node-version")));
        for name in [".nvmrc", ".ruby-version", "versions", ".python-version"] {
            assert!(links_to_another_name(&project.join(name)), "{name}");
        }
    }

    #[test]
    fn positions_are_those_counted_from_the_start() {
        // Lines longer and shorter than a stride, with characters of several bytes across it.
        let long = "é😀x".repeat(Positions::STRIDE);
        let short = "=".repeat(Positions::STRIDE - 1);
        let text = format!("{long}\n\n{short}\r\nk = 1\n");
        let positions = Positions::new(&text);
        for (offset, _) in text.char_indices().chain([(text.len(), ' ')]) {
            assert_eq!(positions.line_column(offset), position(&text, offset));
        }
        assert_eq!(Positions::new("").line_column(0), (1, 1));
        assert_eq!(
            Positions::new(&short).line_column(usize::MAX),
            position(&short, short.len())
        );
        assert_eq!(
            Positions::new(&long).line_column(long.len()),
            position(&long, long.len())
        );
    }

    #[test]
    fn a_link_to_a_sibling_version_file_is_told_apart_from_other_links() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        std::fs::create_dir_all(project.join("sub")).unwrap();
        std::fs::write(project.join(".node-version"), "22\n").unwrap();
        std::fs::write(project.join(".env"), "NODE_AUTH_TOKEN=s3cr3t\n").unwrap();
        std::fs::write(project.join("sub/.node-version"), "20\n").unwrap();
        symlink(".node-version", project.join(".nvmrc")).unwrap();
        symlink(".env", project.join(".nvmrc-env")).unwrap();
        symlink("sub/.node-version", project.join(".nvmrc-sub")).unwrap();
        let is_node_version = |p: &Path| p.ends_with(".node-version");

        assert!(links_to_sibling_version_file(
            &project.join(".nvmrc"),
            is_node_version
        ));
        assert!(!links_to_sibling_version_file(
            &project.join(".nvmrc-env"),
            is_node_version
        ));
        assert!(!links_to_sibling_version_file(
            &project.join(".nvmrc-sub"),
            is_node_version
        ));
    }
}
