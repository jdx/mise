//! Content scan of the history a sync is about to publish.
//!
//! The credential filter in capture looks at file names. A tracked `.bashrc`
//! passes it however many tokens get exported there, and a token removed from
//! the file stays in every earlier saved version. This is the last chance to
//! see that before the versions leave the machine.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use jdx_err::{Result, bail};
use regex::Regex;

use crate::history::shadow::HistoryRepo;

/// Larger files are not shell or app config; scanning them is not worth the time.
const MAX_SCANNED_BYTES: u64 = 1 << 20;

/// How far a templated path value is read: more is not a path.
const MAX_PATH_BYTES: usize = 1024;

/// Long lines in minified JS/CSS/source-map bundles are checked only for
/// high-confidence token formats and private key blocks, not heuristic
/// assignments like `password:e.password`.
const MINIFIED_LINE_BYTES: usize = 2048;

/// Maximum key name length echoed in a refusal message.
const MAX_REPORTED_KEY_CHARS: usize = 64;

/// Provider token formats, which are specific enough to flag anywhere.
static TOKEN_FORMATS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\b(?:gh[pousr]_[A-Za-z0-9]{30,}|github_pat_[A-Za-z0-9_]{20,}|glpat-[A-Za-z0-9_-]{20,}|sk-[A-Za-z0-9_-]{20,}|AKIA[0-9A-Z]{16}|xox[abprs]-[A-Za-z0-9-]{10,})|-----BEGIN [A-Z ]*PRIVATE KEY-----",
    )
    .unwrap()
});

/// `NAME_KEY=value`, `api-token: "value"`, `password = value`. The name has to
/// end in the keyword, so `keybind = ...` is not one, and a value that only
/// refers to another variable is not a secret. A quoted value may hold spaces, and a path or command
/// substitution is not a secret.
static ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)\b(?P<key>[a-z0-9_.-]*[_.-](?:key|token|secret|password|passwd)|token|secret|password|passwd|apikey)["']?\s*[:=]\s*(?:"(?P<dq>[^"$`~/\s][^"]{7,})|'(?P<sq>[^'$`~/\s][^']{7,})|(?P<bare>[^\s"'$`~/#{(<\[;][^\s"';]{7,}|[^\s"'$`~/#{(<\[;][^\s"';]{0,6};[^\s"']{0,256}))"#,
    )
    .unwrap()
});

#[derive(Debug, PartialEq, Eq)]
struct Finding {
    /// Byte offset of the match in the scanned slice.
    offset: usize,
    /// Human-readable description of the rule and key name, never the value.
    reason: String,
    /// Byte length of the matched key name when this is an assignment finding;
    /// verified against the full line before displaying the key name.
    assignment_key_len: Option<usize>,
}

impl Finding {
    fn assignment(offset: usize, key: &str) -> Self {
        let shown = if key.chars().count() > MAX_REPORTED_KEY_CHARS {
            let prefix: String = key.chars().take(MAX_REPORTED_KEY_CHARS).collect();
            format!("{prefix}...")
        } else {
            key.to_string()
        };
        Self {
            offset,
            reason: format!("assignment to `{shown}`"),
            assignment_key_len: Some(key.len()),
        }
    }

    fn token_format(offset: usize, matched: &str) -> Self {
        let label = if matched.starts_with("-----BEGIN ") {
            "private key block"
        } else if matched.starts_with("github_pat_") || matched.starts_with("gh") {
            "GitHub token"
        } else if matched.starts_with("glpat-") {
            "GitLab token"
        } else if matched.starts_with("sk-") {
            "sk- token"
        } else if matched.starts_with("AKIA") {
            "AWS access key"
        } else if matched.starts_with("xox") {
            "Slack token"
        } else {
            "provider token"
        };
        Self {
            offset,
            reason: label.to_string(),
            assignment_key_len: None,
        }
    }

    fn shift(mut self, base: usize) -> Self {
        self.offset += base;
        self
    }
}

/// Whether `key_start..key_end` sits at a structural key position on `line`
/// (outside any enclosing quoted string and after a line, statement, or object
/// boundary), so echoing the key name cannot leak text from inside a credential
/// value such as `DATABASE_URL="postgres://user:secret_password=foo@localhost/db"`
/// or `echo "hunter2_password=abcdefghijkl"`.
fn is_structural_key(line: &str, key_start: usize, key_end: usize) -> bool {
    let mut before = &line[..key_start];
    // Only strip a leading quote when the matching closing quote immediately
    // follows the key name (e.g. `"api_key": ...`), not when the key sits at
    // the start of a quoted value (e.g. `echo "hunter2_password=..."`).
    if let Some(q) = before
        .chars()
        .next_back()
        .filter(|&q| matches!(q, '"' | '\'') && line[key_end..].starts_with(q))
    {
        before = &before[..before.len() - q.len_utf8()];
    }
    let mut in_quote: Option<char> = None;
    let mut escaped = false;
    for c in before.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        match in_quote {
            Some('"' | '`') if c == '\\' => escaped = true,
            Some(q) if c == q => in_quote = None,
            Some(_) => {}
            None if matches!(c, '"' | '\'' | '`') => in_quote = Some(c),
            None => {}
        }
    }
    if in_quote.is_some() {
        return false;
    }
    before
        .chars()
        .next_back()
        .is_none_or(|c| c.is_whitespace() || matches!(c, ';' | '{' | ',' | '('))
}

/// First finding on a line that looks like it holds a secret. `allowed` are
/// values the user vouched for (`history.allow_secret_values`). The line is
/// judged as it is; a finding is set aside only when its whole value, or the
/// whole token, is one of them. A key name, part of a longer value, or
/// anything else on the line still counts.
///
/// When `flag_assignments` is `false` (used for very long minified JS/CSS/map
/// lines), heuristic assignment matches are not flagged, while approved whole
/// values still cover embedded tokens and unapproved provider token formats and
/// private key blocks are still flagged.
///
/// `markdown` is whether backticks on the line are Markdown code spans, which
/// end an approved value. Elsewhere a backtick can be part of a longer secret.
fn find_suspicious(
    line: &str,
    allowed: &[String],
    flag_assignments: bool,
    markdown: bool,
) -> Option<Finding> {
    let mut code_spans = markdown.then(|| CodeSpans::new(line));
    // a shell line is several commands; judge each in turn, without nesting
    let mut offset = 0;
    loop {
        let spans = code_spans.as_mut().map(|spans| (spans, offset));
        match scan(&line[offset..], allowed, flag_assignments, spans) {
            Scan::Flagged(finding) => {
                let mut finding = finding.shift(offset);
                if let Some(key_len) = finding.assignment_key_len
                    && !is_structural_key(line, finding.offset, finding.offset + key_len)
                {
                    finding.reason = "secret-like assignment".to_string();
                }
                return Some(finding);
            }
            Scan::Clean => return None,
            Scan::Next(from) => offset += from,
        }
    }
}

#[cfg(test)]
fn suspicious(line: &str, allowed: &[String]) -> bool {
    find_suspicious(line, allowed, true, false).is_some()
}

#[cfg(test)]
fn suspicious_in_markdown(line: &str, allowed: &[String]) -> bool {
    find_suspicious(line, allowed, true, true).is_some()
}

/// Whether what follows a captured value ends it: nothing, or whitespace.
fn ends_value(rest: &str) -> bool {
    rest.chars().next().is_none_or(char::is_whitespace)
}

/// The Markdown code spans of a line, read from left to right. It is always the
/// whole line: from the middle, a closing backtick would look like an opening one.
struct CodeSpans<'a> {
    line: &'a str,
    /// How far the line was read.
    at: usize,
    /// How many backticks opened the span that is not closed at `at`.
    open: Option<usize>,
}

impl<'a> CodeSpans<'a> {
    fn new(line: &'a str) -> Self {
        Self {
            line,
            at: 0,
            open: None,
        }
    }

    /// The number of backticks that close the span `at` is in, if it is in one.
    /// Calls must not go back in the line, so that a long one is read once.
    fn closing_at(&mut self, at: usize) -> Option<usize> {
        let line = self.line;
        while let Some(start) = line
            .get(self.at..at)
            .and_then(|rest| rest.find('`'))
            .map(|start| self.at + start)
        {
            let run = leading_backticks(&line[start..at]);
            self.at = start + run;
            match self.open {
                None => self.open = Some(run),
                // a run of another length is part of what the span holds
                Some(open) if open == run => self.open = None,
                Some(_) => {}
            }
        }
        self.at = self.at.max(at);
        self.open
    }
}

fn leading_backticks(text: &str) -> usize {
    text.len() - text.trim_start_matches('`').len()
}

/// Whether `after`, what follows a value, closes a code span of `backticks`
/// backticks, with only punctuation up to the next space: "`--key=value`, and".
/// More of a word after the backtick can be the rest of a secret.
fn closes_code_span(after: &str, backticks: usize) -> bool {
    leading_backticks(after) == backticks
        && after[backticks..]
            .chars()
            .take_while(|c| !c.is_whitespace())
            .all(|c| matches!(c, ',' | '.' | ';' | ':' | '!' | '?' | ')' | ']' | '|' | '*'))
}

/// Where a quoted value that opens with a template expression followed directly
/// by `/` ends: the offset of its closing `quote` in `from_value`. The value is
/// plain text and `{{ ... }}` expressions, wherever they sit, and the
/// expressions hold no string literals: a literal can carry the secret itself or
/// hide where the value ends, so it is left to `history.allow_secret_values`. A
/// value that merely starts with an expression (`"{{ user }}:secret"`) is not a
/// path, and neither is one with a backslash or a block or comment tag.
fn templated_path_end(from_value: &str, quote: char) -> Option<usize> {
    if !from_value.starts_with("{{") {
        return None;
    }
    // A path is short; reading further would make a line of many unterminated
    // expressions quadratic.
    let mut limit = from_value.len().min(MAX_PATH_BYTES);
    while !from_value.is_char_boundary(limit) {
        limit -= 1;
    }
    let from_value = &from_value[..limit];
    let mut first_expression_end = None;
    let mut in_expression = false;
    let mut at = 0;
    while let Some(rest) = from_value.get(at..).filter(|rest| !rest.is_empty()) {
        let c = rest.chars().next()?;
        if c == '\\' || matches!(c, '"' | '\'' | '`') && (in_expression || c == quote) {
            if !in_expression && c == quote {
                let path_start = first_expression_end?;
                return from_value[path_start..].starts_with('/').then_some(at);
            }
            return None;
        }
        if rest.starts_with("{%") || rest.starts_with("{#") {
            return None;
        }
        if !in_expression && rest.starts_with("{{") {
            in_expression = true;
            at += 2;
            continue;
        }
        if in_expression && rest.starts_with("}}") {
            in_expression = false;
            at += 2;
            first_expression_end.get_or_insert(at);
            continue;
        }
        at += c.len_utf8();
    }
    None
}

/// Whether every `{{` of an approved value is closed, so it is a whole value and
/// not a prefix that stops inside an expression or one of its string literals.
fn expressions_closed(value: &str) -> bool {
    let mut in_expression = false;
    let mut literal: Option<char> = None;
    let mut chars = value.chars().peekable();
    while let Some(c) = chars.next() {
        match (in_expression, literal) {
            (false, _) if c == '{' && chars.peek() == Some(&'{') => {
                chars.next();
                in_expression = true;
            }
            // a backslash in a literal escapes the next character
            (true, Some(_)) if c == '\\' => {
                chars.next();
            }
            (true, Some(open)) if c == open => literal = None,
            (true, None) if matches!(c, '"' | '\'' | '`') => literal = Some(c),
            (true, None) if c == '}' && chars.peek() == Some(&'}') => {
                chars.next();
                in_expression = false;
            }
            _ => {}
        }
    }
    !in_expression
}

/// Whether more of the same word follows a quoted value, given the text from its
/// closing quote on: `"{{ d }}/x"hunter2`, `"{{ d }}/x"#hunter2`. Only whitespace
/// and shell operators and redirects end the value; in structured text a comma or closing
/// bracket does too. Anything else is a continuation.
fn glued_to_value(from_closing_quote: &str, structured: bool) -> bool {
    from_closing_quote
        .get(1..)
        .and_then(|rest| rest.chars().next())
        .is_some_and(|next| {
            !(next.is_whitespace()
                || matches!(next, ';' | '&' | '|' | ')' | '<' | '>')
                || structured && matches!(next, ',' | '}' | ']' | '#'))
        })
}

/// What `scan` found in a line.
enum Scan {
    Flagged(Finding),
    Clean,
    /// Clean up to here; the rest of the line is another shell command.
    Next(usize),
}

/// Scans `line`. `code_spans` are those of the whole line it is part of, if that is
/// Markdown, and where in it `line` starts.
fn scan(
    line: &str,
    allowed: &[String],
    flag_assignments: bool,
    mut code_spans: Option<(&mut CodeSpans<'_>, usize)>,
) -> Scan {
    let approved = |found: &str| allowed.iter().any(|value| value == found);
    // When assignments are not flagged and nothing is allowlisted, no covered
    // ranges can be produced; skip straight to the high-confidence token scan.
    if !flag_assignments && allowed.is_empty() {
        return match TOKEN_FORMATS.find(line) {
            Some(found) => Scan::Flagged(Finding::token_format(found.start(), found.as_str())),
            None => Scan::Clean,
        };
    }
    // Where approved values sit, so a token format inside one is covered too.
    let mut covered = Vec::new();
    let mut end = line.len();
    let mut next_command = false;
    // Cached `(comment_abs, trimmed_end)` for the next ` #` or `\t#` comment on
    // `line`, advanced monotonically so repeated bare structured assignments
    // avoid rescanning both the comment and any trailing whitespace.
    let mut next_comment: Option<(usize, usize)> = None;
    for found in ASSIGNMENT.captures_iter(line) {
        let Some(value) = ["dq", "sq", "bare"]
            .iter()
            .find_map(|name| found.name(name))
        else {
            continue;
        };
        // inside a scalar that was approved as a whole
        let whole = found.get(0).map_or(0..0, |whole| whole.range());
        let key = found.name("key").map_or("", |key| key.as_str());
        let flag = || Scan::Flagged(Finding::assignment(whole.start, key));
        if covered
            .last()
            .is_some_and(|range: &std::ops::Range<usize>| {
                range.start <= whole.start && whole.end <= range.end
            })
        {
            continue;
        }
        let text = value.as_str();
        if found.name("bare").is_some() && text.chars().count() < 8 {
            // too short to be a secret on its own, as before the pattern spanned `;`
            continue;
        }
        // `"key": "value",` and `{ key = "value" }` are structured text, where a
        // comma or closing bracket ends the value. In shell, `KEY="value",more`
        // is one word, so there only whitespace or `;` does. Spaces or a colon
        // around the separator are the evidence; a quoted name alone is not.
        let before = &line[whole.start..value.start()];
        let before = before.strip_suffix(['"', '\'']).unwrap_or(before);
        let structured = before.contains(|c: char| c == ':' || c.is_whitespace());
        // a word that continues right after the value (`"changeme"-more`,
        // `changeme'more'`) is still part of it. An unquoted value stops at a
        // shell separator (`KEY=value;next`), but in structured text a `;` is
        // part of the value, so the capture is incomplete.
        let bare = found.name("bare").is_some();
        let quote = line[..value.start()].chars().next_back().unwrap_or('"');
        // An approved value stands where it is all that a code span has left. This
        // only approves: what is flagged is still judged with the backtick and all.
        if let Some((spans, offset)) = &mut code_spans
            && let Some(backticks) = spans.closing_at(*offset + whole.start)
        {
            let rest = &line[value.start()..];
            let in_span = allowed.iter().find(|value| {
                rest.strip_prefix(value.as_str())
                    .and_then(|after| match bare {
                        true => Some(after),
                        false => after.strip_prefix(quote),
                    })
                    .is_some_and(|after| closes_code_span(after, backticks))
            });
            if let Some(in_span) = in_span {
                covered.push(value.start()..value.start() + in_span.len());
                continue;
            }
        }
        let continues = if bare {
            let rest = &line[value.end()..];
            let tail = rest.trim_start();
            rest.starts_with(['"', '\''])
                // a plain scalar runs to the end of the line or a comment
                || (structured && !(tail.is_empty() || tail.starts_with('#')))
        } else {
            line[value.end()..]
                .get(1..)
                .and_then(|rest| rest.chars().next())
                .is_some_and(|next| {
                    !next.is_whitespace()
                        && next != ';'
                        && !(structured && matches!(next, ',' | '}' | ']' | ')' | '#'))
                })
        };
        // A templated value approved whole stands, however its inside reads.
        let rest = &line[value.start()..];
        let whole = if bare {
            None
        } else {
            allowed.iter().find(|whole| {
                whole.starts_with("{{")
                    && expressions_closed(whole)
                    && rest.strip_prefix(whole.as_str()).is_some_and(|after| {
                        after.starts_with(quote) && !glued_to_value(after, structured)
                    })
            })
        };
        if let Some(whole) = whole {
            covered.push(value.start()..value.start() + whole.len());
            continue;
        }
        let templated = if bare {
            None
        } else {
            templated_path_end(rest, quote)
                .map(|close| value.start()..value.start() + close)
                .filter(|path| !glued_to_value(&line[path.end..], structured))
        };
        if let Some(path) = templated {
            // `"{{ data_dir }}/ca.key"` is a path, as `"/etc/ca.key"` is. The
            // match may have been cut short, so judge what is inside it.
            if let Some(inner) =
                find_suspicious(&line[path.clone()], allowed, flag_assignments, false)
            {
                return Scan::Flagged(inner.shift(path.start));
            }
            // judged whole, token formats inside included
            covered.push(path);
            continue;
        }
        if !bare && text.starts_with("{{") && !expressions_closed(text) {
            // the capture stopped at a quote inside an expression, so approving
            // it approves a fragment; only the whole value, matched above, counts
            if flag_assignments {
                return flag();
            }
            continue;
        }
        if bare && structured {
            // a plain scalar may hold spaces and `;` and runs to the end of the
            // line or a ` #` comment; approving it takes the whole scalar
            let rest = &line[value.start()..];
            // a comment starts at a `#` after a space or tab; reuse both the
            // comment position and trimmed end so long lines stay O(N).
            let (_, trimmed_end) = match next_comment {
                Some(cached) if cached.0 >= value.start() => cached,
                _ => {
                    let comment_abs = rest
                        .match_indices('#')
                        .find(|(at, _)| rest[..*at].ends_with([' ', '\t']))
                        .map_or(line.len(), |(at, _)| value.start() + at);
                    let trimmed_end = line[..comment_abs].trim_end().len();
                    next_comment = Some((comment_abs, trimmed_end));
                    (comment_abs, trimmed_end)
                }
            };
            let scalar = &line[value.start()..trimmed_end.max(value.start())];
            if approved(scalar) {
                covered.push(value.start()..value.start() + scalar.len());
                continue;
            }
            // the capture may be capped; only the whole scalar can be approved
            if flag_assignments {
                return flag();
            }
            continue;
        }
        // a value approved whole,  and all, is not split
        let whole_approved = approved(text) && !continues && ends_value(&line[value.end()..]);
        // the capture stops before a `;` or holds a short value and the `;`
        let semicolon = text.contains(';') || line[value.end()..].starts_with(';');
        if bare && !structured && semicolon && !whole_approved {
            // shell: `KEY=value;next` is two commands. Judge the value alone,
            // then the rest of the line as its own command, quoted values
            // included, which the capture stopped short of.
            let first = text.split(';').next().unwrap_or_default();
            if approved(first) && !continues {
                covered.push(value.start()..value.start() + first.len());
            } else if first.chars().count() >= 8 && flag_assignments {
                return flag();
            }
            // `password=abc;actual-secret` (ini, `.env`) keeps the `;` in the
            // value: a lone word that ends the command is not a command
            let rest = line.get(value.start() + first.len() + 1..).unwrap_or("");
            // `password=abcdefg;` is an 8 character value in ini and `.env`
            let tail = rest.trim_start();
            if flag_assignments
                && !approved(first)
                && first.chars().count() + 1 >= 8
                && (tail.is_empty() || tail.starts_with('#'))
            {
                return flag();
            }
            let word_end = rest
                .find(|c: char| c == ';' || c.is_whitespace())
                .unwrap_or(rest.len());
            let word = &rest[..word_end];
            if flag_assignments
                && (word_end == rest.len() || rest[word_end..].starts_with(';'))
                && word.chars().count() >= 8
                && !word.contains('=')
            {
                return flag();
            }
            end = value.start() + first.len() + 1;
            next_command = true;
            break;
        } else if approved(text) && !continues {
            covered.push(value.range());
        } else if flag_assignments {
            return flag();
        }
    }
    // both lists are in line order, so one forward cursor covers them
    let mut next = 0;
    let flagged = TOKEN_FORMATS.find_iter(&line[..end]).find(|found| {
        while covered
            .get(next)
            .is_some_and(|range| range.end <= found.start())
        {
            next += 1;
        }
        let inside = covered
            .get(next)
            .is_some_and(|range| range.start <= found.start() && found.end() <= range.end);
        !approved(found.as_str()) && !inside
    });
    if let Some(found) = flagged {
        Scan::Flagged(Finding::token_format(found.start(), found.as_str()))
    } else if next_command {
        Scan::Next(end)
    } else {
        Scan::Clean
    }
}

/// File extensions that commonly appear as minified bundles, where very long
/// lines contain code expressions like `password:e.password` rather than config
/// assignments. High-confidence token formats and private key blocks are still
/// checked on those lines.
fn is_minified_candidate_path(path: &str) -> bool {
    matches!(
        extension(path).as_deref(),
        Some("js" | "mjs" | "cjs" | "css" | "map")
    )
}

/// The lowercase extension of a saved path. A dotfile such as `.map` has none.
fn extension(path: &str) -> Option<String> {
    let file_name = path.rsplit('/').next().unwrap_or(path);
    file_name
        .trim_start_matches('.')
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
}

/// How the lines of a file are read, by its name. Only `Full` flags all that the
/// others do.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ScanMode {
    Full,
    /// Long lines are checked only for tokens and private keys.
    Minified,
    /// A code span ends an approved value.
    Markdown,
}

impl ScanMode {
    fn of(path: &str) -> Self {
        if is_minified_candidate_path(path) {
            Self::Minified
        } else if matches!(extension(path).as_deref(), Some("md" | "markdown")) {
            Self::Markdown
        } else {
            Self::Full
        }
    }
}

/// Which lines of a Markdown file are text, where backticks make code spans. Front
/// matter and fenced code blocks hold config and code, which are read as such.
#[derive(Default)]
struct MarkdownText {
    started: bool,
    front_matter: bool,
    /// The fence that opened the code block.
    fence: Option<Fence>,
}

/// The start of a line that opens a code block, or could close one.
struct Fence {
    marker: char,
    length: usize,
    /// How many quotes it is in.
    quotes: usize,
    /// Its column in the innermost quote.
    column: usize,
}

impl MarkdownText {
    /// Whether `line`, the next of the file, is text.
    fn next_is_text(&mut self, line: &str) -> bool {
        let first = !std::mem::replace(&mut self.started, true);
        if first && line.trim_end() == "---" {
            self.front_matter = true;
            return false;
        }
        if self.front_matter {
            self.front_matter = !matches!(line.trim_end(), "---" | "...");
            return false;
        }
        // a fence can be in a quote or a list
        let rest = line.trim_start_matches([' ', '\t', '>', '-', '*', '+']);
        let prefix = &line[..line.len() - rest.len()];
        let quotes = prefix.matches('>').count();
        let indent = prefix.rsplit('>').next().unwrap_or_default();
        let column = indent.chars().map(|c| if c == '\t' { 4 } else { 1 }).sum();
        let marker = rest.chars().next().filter(|c| matches!(c, '`' | '~'));
        let length = marker.map_or(0, |c| rest.len() - rest.trim_start_matches(c).len());
        let info = &rest[length..];

        // a block that is not closed ends with the quote it is in
        if self.fence.as_ref().is_some_and(|open| quotes < open.quotes) {
            self.fence = None;
        }
        if let Some(open) = &self.fence {
            // The end is in the same quote, not in a list of its own, and not
            // indented to be code. When in doubt the block goes on: code is
            // checked more strictly than text.
            if marker == Some(open.marker)
                && length >= open.length
                && info.trim().is_empty()
                && quotes == open.quotes
                && indent.trim().is_empty()
                && column <= open.column + 3
            {
                self.fence = None;
            }
            return false;
        }
        match marker {
            // "```code```" is a span, not a fence
            Some(marker) if length >= 3 && !(marker == '`' && info.contains('`')) => {
                self.fence = Some(Fence {
                    marker,
                    length,
                    quotes,
                    column,
                });
                false
            }
            _ => true,
        }
    }
}

struct AllowedPaths {
    branch: Vec<globset::GlobMatcher>,
    home: Vec<globset::GlobMatcher>,
}

impl AllowedPaths {
    fn compile(patterns: &[String]) -> Result<Self> {
        let mut branch = Vec::new();
        let mut home = Vec::new();
        for pattern in patterns {
            if pattern.is_empty() {
                continue;
            }
            if let Some(rest) = pattern.strip_prefix("~/") {
                let glob = globset::GlobBuilder::new(rest)
                    .literal_separator(true)
                    .build()
                    .map_err(|err| {
                        jdx_err::err!(
                            "invalid glob in `history.allow_secret_paths` ({pattern}): {err}"
                        )
                    })?;
                home.push(glob.compile_matcher());
            } else {
                let glob = globset::GlobBuilder::new(pattern)
                    .literal_separator(true)
                    .build()
                    .map_err(|err| {
                        jdx_err::err!(
                            "invalid glob in `history.allow_secret_paths` ({pattern}): {err}"
                        )
                    })?;
                branch.push(glob.compile_matcher());
            }
        }
        Ok(Self { branch, home })
    }

    fn matches(&self, branch_path: &str) -> bool {
        if self.branch.iter().any(|m| m.is_match(branch_path)) {
            return true;
        }
        if let Some(rel) = home_relative(branch_path) {
            return self.home.iter().any(|m| m.is_match(rel));
        }
        false
    }
}

fn home_relative(branch_path: &str) -> Option<&str> {
    let (stem, rest) = branch_path.split_once('/')?;
    if stem == "home" || stem.starts_with("home@") {
        Some(rest)
    } else {
        None
    }
}

/// Fail when a version that is not yet on the origin looks like it holds a
/// secret. `upstream` is the origin's head; with none, every version counts.
/// Anything the origin already has is not rescanned, so a leak that was
/// published cannot block every later sync. Values are never printed.
/// `allowed_values` lists values that are known to be harmless, such as a placeholder.
/// `allowed_paths` lists path globs skipped by the content scan.
pub(crate) fn audit_unpublished(
    repo: &HistoryRepo,
    head: &str,
    upstream: Option<&str>,
    allowed_values: &[String],
    allowed_paths: &[String],
) -> Result<()> {
    let exempt_paths = AllowedPaths::compile(allowed_paths)?;
    let commits = match upstream {
        Some(upstream) => repo.rev_list_after(head, upstream)?,
        None => repo.rev_list(head, usize::MAX)?,
    };
    if commits.is_empty() {
        return Ok(());
    }
    // Contents the origin has anywhere in its history are already out, even
    // when they were removed and later saved again unchanged.
    let published: BTreeSet<String> = match upstream {
        Some(upstream) => repo.reachable_objects(upstream)?,
        None => BTreeSet::new(),
    };
    // Track local scans by (blob OID, mode) so a minified-mode scan on a `.js`
    // copy, or a Markdown one on a `.md` copy, never suppresses a full scan on a
    // `.json` copy with identical content.
    let mut scanned: BTreeSet<(String, ScanMode)> = BTreeSet::new();
    // Oldest first, so the report names the commit that introduced the secret.
    for commit in commits.iter().rev() {
        for entry in repo.ls_tree(commit)? {
            if !matches!(entry.mode.as_str(), "100644" | "100755")
                || entry.path.starts_with(".mise-history/")
                || entry.size.is_some_and(|size| size > MAX_SCANNED_BYTES)
                || exempt_paths.matches(&entry.path)
                || published.contains(&entry.oid)
            {
                continue;
            }
            let mode = ScanMode::of(&entry.path);
            if scanned.contains(&(entry.oid.clone(), ScanMode::Full))
                || !scanned.insert((entry.oid.clone(), mode))
            {
                continue;
            }
            let bytes = repo.cat_object(&entry.oid)?;
            if bytes.contains(&0) {
                continue;
            }
            let text = String::from_utf8_lossy(&bytes);
            let mut markdown = MarkdownText::default();
            if let Some((line_idx, column, reason)) =
                text.lines().enumerate().find_map(|(i, line)| {
                    let flag_assignments =
                        !(mode == ScanMode::Minified && line.len() > MINIFIED_LINE_BYTES);
                    let spans = mode == ScanMode::Markdown && markdown.next_is_text(line);
                    find_suspicious(line, allowed_values, flag_assignments, spans).map(|finding| {
                        let column = line[..finding.offset].chars().count() + 1;
                        (i, column, finding.reason)
                    })
                })
            {
                bail!(
                    "cannot publish: line {} of {} in saved version {} looks like a secret (column {}, {}). Removing it from the file does not remove it from saved versions. Rotate the secret and remove that history (see https://mise.jdx.dev/dotfiles/encryption.html#remove-plaintext-from-history), then set `encrypt = true` on the file so later saves are protected, run `mise dot sync --allow-plaintext-history` to publish it anyway, list a harmless value in `history.allow_secret_values`, or exempt the path in `history.allow_secret_paths`",
                    line_idx + 1,
                    entry.path,
                    &commit[..commit.len().min(12)],
                    column,
                    reason,
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::shadow::Overlay;

    #[test]
    fn flags_secrets_and_not_ordinary_config() {
        for line in [
            "export GITHUB_TOKEN=ghp_abcdefghijklmnopqrstuvwxyz0123456789",
            "export OPENAI_API_KEY=\"abcd1234efgh\"",
            "password: hunter2hunter2",
            "password: abc;defghijkl",
            "password: ab;cdefghijklmnop",
            "password: ab;cdefg",
            "password: abcdefg;",
            "password=abc;actual-secret",
            "DB_PASSWORD=ab;cdefghijklmn",
            r#"API_KEY=test;DEPLOY_TOKEN="abcdefghijkl1234""#,
            "API_KEY=test;DEPLOY_TOKEN=abcdefghijkl1234",
            "password: abcdefg; # note",
            "AWS=AKIAABCDEFGHIJKLMNOP",
            "-----BEGIN OPENSSH PRIVATE KEY-----",
            "secret = 'abcdefgh'",
            "DB_PASSWORD=\"correct horse battery staple\"",
            "token: 'two words here'",
            r#"password: "{{ user }}:hunter2hunter2""#,
            r#"ca_key: "{{ a }}x/abcdefgh""#,
            r#"ca_key: "{{ d }}/x password: hunter2hunter2""#,
            r#"ca_key: "{{ d }}/x"hunter2hunter2"#,
            r#"ca_key: "{{ d }}/x"'hunter2hunter2'"#,
            r##"API_KEY="{{ d }}/x"#hunter2hunter2"##,
            r#"API_KEY="{{ d }}/x",hunter2hunter2"#,
            r#"ca_key: "{{ d }}/x"=hunter2hunter2"#,
            r#"password: "{{ d }}/{{ e | f(a="b") }}"hunter2hunter2"#,
            r#"password: "{{ d | f(a=`x" hunter2hunter2 `) }}/y""#,
            r#"password: "{{ d | default(value="hunter2hunter2") }}/y""#,
            r##"password: "{{ d | f(a="{# hunter2 #}") }}/y""##,
            r#"password: "{{ d | f(a="{% hunter2 %}") }}/y""#,
            r#"ca_key: "{{ 'hunter2' ~ 'hunter2' }}/x""#,
            r#"ca_key: "{{ d | f(a='/hunter2hunter2') }}/x""#,
            r#"password: "{{ d | f(a=`}}`) }}:hunter2hunter2""#,
            r#"API_KEY="{{ d }}/x\" hunter2hunter2"#,
            r#"password: '{{ "}}" }}/x'hunter2hunter2"#,
            r#"ca_key: "{{ d }}/x"/hunter2hunter2"#,
            r#"ca_key: "{{ d }}/password=example-value""#,
        ] {
            assert!(suspicious(line, &[]), "{line}");
        }
        for line in [
            "keybind = ctrl+shift+c=copy_to_clipboard",
            "export EDITOR=nvim",
            r#"  ca_key: "{{ data_dir }}/ca.key""#,
            r#"CA_KEY="{{ d }}/{{ e | upper }}/ca.key""#,
            "ssl_key: '{{ data_dir }}/ca.key'",
            r#"export CA_KEY="{{ d }}/ca.key"&& run"#,
            r#"export CA_KEY="{{ d }}/ca.key">/dev/null"#,
            r#"x=$(f "ca_key={{ d }}/ca.key")"#,
            r#"{"ca_key":"{{ d }}/ca.key"}"#,
            "export GITHUB_TOKEN=$(gh auth token)",
            "export API_KEY=$API_KEY_FILE",
            "export API_KEY=",
            "bind = SUPER, K, exec, toggle-key",
            "alias tokens='wc -w'",
            "export DB_PASSWORD=\"$(pass show db)\"",
            "export DB_PASSWORD=`pass show db`",
            "password_file = ~/.config/app/password.txt",
            "secret = \"/run/secrets/app-secret\"",
            "export DB_PASSWORD=\"$DB_PASSWORD_FILE contents\"",
        ] {
            assert!(!suspicious(line, &[]), "{line}");
        }
    }

    fn commit(repo: &HistoryRepo, parent: Option<&str>, body: &[u8]) -> String {
        commit_path(repo, parent, "home/.bashrc", body)
    }

    fn commit_path(repo: &HistoryRepo, parent: Option<&str>, path: &str, body: &[u8]) -> String {
        let tree = repo
            .compose(
                &repo.empty_object("tree").unwrap(),
                &[Overlay {
                    path: path.into(),
                    object: Some(("100644".into(), repo.hash_blob(body).unwrap())),
                }],
            )
            .unwrap();
        repo.commit_tree(&tree, parent.into_iter().collect(), "save")
            .unwrap()
    }

    #[test]
    fn an_approved_token_inside_a_templated_path_is_covered() {
        let line = r#"ca_key: "{{ d }}/x token=ghp_abcdefghijklmnopqrstuvwxyz0123456789""#;
        assert!(suspicious(line, &[]));
        let token = "ghp_abcdefghijklmnopqrstuvwxyz0123456789".to_string();
        assert!(!suspicious(line, &[token]));
    }

    #[test]
    fn an_approved_template_with_literals_is_accepted() {
        for value in [
            r#"{{ d }}/{{ p | default(value="production") }}/ca.key"#,
            r#"{{ d }}/{{ p | default(value="{# harmless #}") }}/ca.key"#,
            r#"{{ d | f(a=`x}}y`) }}/ca.key"#,
            r#"{{ d | default(value="a\"b}}") }}/ca.key"#,
        ] {
            let line = format!(r#"ca_key: "{value}""#);
            assert!(suspicious(&line, &[]), "{line}");
            assert!(!suspicious(&line, &[value.to_string()]), "{line}");
            let glued = format!(r#"ca_key: "{value}"hunter2hunter2"#);
            assert!(suspicious(&glued, &[value.to_string()]), "{glued}");
        }
    }

    #[test]
    fn an_approved_prefix_that_stops_inside_an_expression_approves_nothing_longer() {
        let prefix = "{{ p | f(a=".to_string();
        let line = r#"ca_key: "{{ p | f(a=" ; hunter2hunter2 ") }}/x""#;
        assert!(suspicious(line, &[prefix]));
        let whole = r#"{{ p | f(a=" ; hunter2hunter2 ") }}/x"#.to_string();
        assert!(!suspicious(line, &[whole]));
    }

    #[test]
    fn a_shorter_approved_prefix_does_not_hide_the_complete_entry() {
        let token = "ghp_000000000000000000000000000000";
        let value = format!("{{{{ d }}}}/{token}");
        let line = format!(r#"ca_key: "{value}""#);
        assert!(!suspicious(&line, &["{{ d }}".to_string(), value]));
    }

    #[test]
    fn an_approved_templated_path_is_not_scanned_inside() {
        let line = r#"ca_key: "{{ data_dir }}/password=example-value""#;
        assert!(suspicious(line, &[]));
        assert!(!suspicious(
            line,
            &["{{ data_dir }}/password=example-value".to_string()]
        ));
    }

    #[test]
    fn a_removed_secret_still_blocks_until_published() {
        let temporary = tempfile::tempdir().unwrap();
        let repo = HistoryRepo::open_or_init_in(temporary.path())
            .unwrap()
            .unwrap();
        let leaked = commit(&repo, None, b"export MY_TOKEN=abcdefghijkl\n");
        let removed = commit(&repo, Some(&leaked), b"alias ll=ls\n");

        let err = audit_unpublished(&repo, &removed, None, &[], &[]).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("line 1 of home/.bashrc"), "{message}");
        assert!(
            message.contains("(column 8, assignment to `MY_TOKEN`)"),
            "{message}"
        );
        assert!(!message.contains("abcdefghijkl"), "{message}");

        // once the origin has the leaking version it no longer blocks
        audit_unpublished(&repo, &removed, Some(&removed), &[], &[]).unwrap();
        audit_unpublished(&repo, &removed, Some(&leaked), &[], &[]).unwrap();
    }

    #[test]
    fn contents_published_earlier_do_not_block_when_saved_again() {
        let temporary = tempfile::tempdir().unwrap();
        let repo = HistoryRepo::open_or_init_in(temporary.path())
            .unwrap()
            .unwrap();
        let leaked = commit(&repo, None, b"export MY_TOKEN=abcdefghijkl\n");
        let removed = commit(&repo, Some(&leaked), b"alias ll=ls\n");
        let published = commit(&repo, Some(&removed), b"alias la=ls\n");
        let resaved = commit(&repo, Some(&published), b"export MY_TOKEN=abcdefghijkl\n");
        // the origin has the leaking contents in an earlier commit, not its newest tree
        audit_unpublished(&repo, &resaved, Some(&published), &[], &[]).unwrap();
    }

    #[test]
    fn clean_history_and_binary_files_pass() {
        let temporary = tempfile::tempdir().unwrap();
        let repo = HistoryRepo::open_or_init_in(temporary.path())
            .unwrap()
            .unwrap();
        let clean = commit(&repo, None, b"alias ll=ls\n");
        audit_unpublished(&repo, &clean, None, &[], &[]).unwrap();
        let binary = commit(&repo, Some(&clean), b"\0export MY_TOKEN=abcdefghijkl\n");
        audit_unpublished(&repo, &binary, Some(&clean), &[], &[]).unwrap();
    }

    #[test]
    fn an_allowed_value_is_blanked_and_nothing_else() {
        let allowed = vec!["ctx7_api_key".to_string()];
        let placeholder = "\"CONTEXT7_API_KEY\" = \"ctx7_api_key\"";
        assert!(suspicious(placeholder, &[]));
        assert!(!suspicious(placeholder, &allowed));
        // the same name with another value, and another secret on the line, still count
        assert!(suspicious(
            "\"CONTEXT7_API_KEY\" = \"ctx7_other_key\"",
            &allowed
        ));
        assert!(suspicious(
            "A_KEY=ctx7_api_key B_TOKEN=abcdefghijkl",
            &allowed
        ));
        assert!(!suspicious(
            placeholder,
            &["".to_string(), "ctx7_api_key".to_string()]
        ));
        // an approved string as a key name, or inside a different value, hides nothing
        for line in [
            "\"ctx7_api_key\" = \"abcdefghijkl\"",
            "ctx7_api_key_token = \"abcdefghijkl\"",
            "API_KEY = \"xctx7_api_key\"",
            "API_KEY = \"ctx7_api_key-abcdefghij\"",
            "API_KEY=ctx7_api_key=abcdefghijkl",
            "password: ctx7_api_key,",
            "API_KEY=\"ctx7_api_key\"-actual-secret",
            "API_KEY='ctx7_api_key'extra",
            "API_KEY=\"ctx7_api_key\",actual-secret",
            "API_KEY=ctx7_api_key;B_TOKEN=abcdefghijkl",
            "API_KEY=ctx7_api_key;X=ghp_111111111111111111111111111111",
            "API_KEY=\"ctx7_api_key\"#actual-secret",
            "API_KEY=ctx7_api_key;DEPLOY_TOKEN=abcdefghijkl1234",
            "API_KEY=ctx7_api_key;DEPLOY_TOKEN=\"abcdefghijkl1234\"",
            "password: ctx7_api_key;sample-tail",
            "password=ctx7_api_key;actual-secret",
            "API_KEY=ctx7_api_key;actual-secret",
            "password: ctx7_api_key extra words here",
            "API_KEY=ctx7_api_key;DEPLOY_TOKEN=abcdefghijkl1234x",
            "export \"API_KEY\"=\"ctx7_api_key\",sample-tail",
            "API_KEY=ctx7_api_key'additional'",
            "API_KEY=\"ctx7_api_key abcdefghijkl\"",
            "export API_KEY=ctx7_api_key B_TOKEN=abcdefghijkl",
        ] {
            assert!(suspicious(line, &allowed), "{line}");
        }
        // a token format inside an approved whole value is covered, one outside is not
        let bearer = vec!["Bearer ghp_000000000000000000000000000000".to_string()];
        assert!(!suspicious(
            "API_TOKEN=\"Bearer ghp_000000000000000000000000000000\"",
            &bearer
        ));
        assert!(suspicious(
            "API_TOKEN=\"Bearer ghp_000000000000000000000000000000\" X=ghp_111111111111111111111111111111",
            &bearer
        ));
        // a neighbouring benign assignment is not read as the approved key's value
        for line in [
            "export API_KEY=ctx7_api_key # note",
            "export API_KEY=ctx7_api_key EDITOR=vim",
            "export API_KEY=ctx7_api_key; echo ready",
            "API_KEY='ctx7_api_key'",
            "export API_KEY=ctx7_api_key;echo ready",
            "API_KEY=ctx7_api_key;EDITOR=vimvimvim",
            "password: ctx7_api_key # note",
            "API_KEY=\"ctx7_api_key\"; echo ready",
            "\"API_KEY\": \"ctx7_api_key\",",
            "API_KEY = \"ctx7_api_key\"#comment",
            "{ \"API_KEY\": \"ctx7_api_key\" }",
            "{\"API_KEY\":\"ctx7_api_key\"}",
        ] {
            assert!(!suspicious(line, &allowed), "{line}");
        }
        assert!(!suspicious("API_KEY=test;echo ready", &[]));
        // `password=abcdefg;` is an 8 character value in ini and `.env`
        assert!(suspicious("password=abcdefg;", &[]));
        assert!(suspicious("password=abcdefg; # note", &[]));
        // many commands on one line neither nest calls nor hide a later secret
        let long = "API_KEY=a;".repeat(20_000);
        assert!(!suspicious(&long, &[]));
        assert!(suspicious(
            &format!("{long}DEPLOY_TOKEN=abcdefghijkl1234"),
            &[]
        ));
        let both = vec!["samplevalue api_key=another-example".to_string()];
        assert!(!suspicious(
            "password: samplevalue api_key=another-example",
            &both
        ));
        // a literal value holding `;` is approved as a whole, in ini or shell
        let literal = vec!["abc;actual-secret".to_string()];
        assert!(!suspicious("password=abc;actual-secret", &literal));
        // an approved whole value is not split or scanned for what it holds
        let holding = vec!["a;DEPLOY_TOKEN=abcdefghijkl1234".to_string()];
        assert!(!suspicious(
            "API_KEY=a;DEPLOY_TOKEN=abcdefghijkl1234",
            &holding
        ));
        assert!(suspicious("API_KEY=a;DEPLOY_TOKEN=abcdefghijkl1234", &[]));
        assert!(suspicious("password=abc;actual-secret-more", &literal));
        assert!(suspicious(r#"password=abc;actual-secret"more""#, &literal));
        // a tab before the comment ends the scalar like a space does
        assert!(!suspicious(
            "password: ctx7_api_key\t# note",
            &["ctx7_api_key".to_string()]
        ));
        // a value past the capture cap is not approved by its prefix
        let prefix = format!("ab;{}", "x".repeat(256));
        assert!(suspicious(
            &format!("password: {prefix}#actual-secret"),
            std::slice::from_ref(&prefix)
        ));
        assert!(!suspicious(&format!("password: {prefix}"), &[prefix]));
        // a plain scalar is approved as a whole, up to a comment
        let scalar = vec!["ctx7_api_key extra words here".to_string()];
        assert!(!suspicious(
            "password: ctx7_api_key extra words here",
            &scalar
        ));
        assert!(!suspicious(
            "password: ctx7_api_key extra words here # note",
            &scalar
        ));
        assert!(suspicious("password: ctx7_api_key extra words", &scalar));
    }

    #[test]
    fn an_allowed_value_in_a_code_span_ends_at_its_backtick() {
        let line = "sealed with `systemd-creds --user --with-key=host+tpm2`, and a drop-in";
        assert!(suspicious_in_markdown(line, &[]));
        let allowed = vec!["host+tpm2".to_string()];
        for line in [
            line,
            "`--with-key=host+tpm2`",
            "(see `--with-key=host+tpm2`).",
            "| `--with-key=host+tpm2` | note |",
            "``--with-key=host+tpm2``, and",
            "a `code` span, then `--with-key=host+tpm2`: note",
            "`with-key: host+tpm2`, and a drop-in",
            "`WITH_KEY=\"host+tpm2\"`, and a drop-in",
            "`WITH_KEY='host+tpm2'`, and a drop-in",
            "`--with-key=host+tpm2`; and `--other-key=host+tpm2`.",
            // the span goes on after the `;` that splits two commands
            "`API_KEY=a;systemd-creds --with-key=host+tpm2`",
        ] {
            assert!(!suspicious_in_markdown(line, &allowed), "{line}");
        }
        // what a config already allows, the backtick and comma included, still works
        assert!(!suspicious_in_markdown(line, &["host+tpm2`,".to_string()]));
        // the value is only part of the word, or there is no span for the backtick to end
        for line in [
            "--with-key=host+tpm2`, and a drop-in",
            "WITH_KEY=host+tpm2`actual-secret`",
            "with-key: host+tpm2`, actual-secret",
            "a `code` span, then --with-key=host+tpm2`, and",
            "`--with-key=host+tpm2`actual-secret",
            "`--with-key=host+tpm2`,actual-secret",
            "`--with-key=host+tpm2-actual-secret`, and",
            "`--with-key=host+tpm2,actual-secret`, and",
            "`--with-key=actual-secret`, and host+tpm2",
            "``--with-key=host+tpm2`actual-secret``, and",
            "`WITH_KEY=\"host+tpm2\"actual-secret`, and",
            "`WITH_KEY=\"host+tpm2`actual-secret\"`, and",
            "`with-key: host+tpm2 actual-secret`, and",
        ] {
            assert!(suspicious_in_markdown(line, &allowed), "{line}");
        }
        // an approved span hides nothing else on its line
        for line in [
            "`--with-key=host+tpm2`, then `DB_PASSWORD=hunter2hunter2`",
            "`--with-key=host+tpm2`; DB_PASSWORD=hunter2hunter2",
            "`DB_PASSWORD=hunter2hunter2`, then `--with-key=host+tpm2`",
            "`--with-key=host+tpm2`, `ghp_abcdefghijklmnopqrstuvwxyz0123456789`",
            "`with-key: host+tpm2`, password: hunter2hunter2",
            // the span is closed by the time the second command starts
            "`API_KEY=test;echo ready` DB_PASSWORD=host+tpm2`!!!",
        ] {
            assert!(suspicious_in_markdown(line, &allowed), "{line}");
        }
    }

    #[test]
    fn secrets_in_and_around_backticks_are_flagged() {
        for line in [
            "run `export DB_PASSWORD=hunter2hunter2`, then",
            "run `export DB_PASSWORD=\"hunter2hunter2\"`, then",
            "`password: hunter2hunter2`",
            "``API_KEY=abcdefghijkl``",
            "password: hunter2`hunter2",
            "password: abc`defghijkl",
            "`x` password=abc`defghijkl",
            "`password=abc`defghijkl",
            "`password=abc`,defghijkl",
            "`x password=hunter2hunter2",
            "`ghp_abcdefghijklmnopqrstuvwxyz0123456789`",
            "`API_KEY=a;DEPLOY_TOKEN=abcdefghijkl1234`",
        ] {
            assert!(suspicious(line, &[]), "{line}");
            assert!(suspicious_in_markdown(line, &[]), "{line}");
        }
    }

    #[test]
    fn a_backtick_ends_an_allowed_value_only_in_markdown_text() {
        let allowed = ["host+tpm2".to_string()];
        let temporary = tempfile::tempdir().unwrap();
        let repo = HistoryRepo::open_or_init_in(temporary.path())
            .unwrap()
            .unwrap();
        let audit = |path: &str, body: &str| {
            let saved = commit_path(&repo, None, path, body.as_bytes());
            audit_unpublished(&repo, &saved, None, &allowed, &[])
        };
        let note = "sealed with `--with-key=host+tpm2`, and\n";
        let yaml = "{note: '`', password: host+tpm2` actual-secret}\n";
        audit("home/notes.md", note).unwrap();
        audit("home/NOTES.MD", note).unwrap();
        audit("home/notes.md", &format!("---\na: b\n---\n{note}")).unwrap();
        audit("home/notes.md", &format!("```sh\nls\n```\n{note}")).unwrap();
        audit("home/notes.md", &format!("```inline``` code\n{note}")).unwrap();
        // a fence ends with the quote it is in
        audit("home/notes.md", &format!("> ```sh\n> ls\n\n{note}")).unwrap();
        audit("home/notes.md", &format!("> > ```sh\n> > ls\n> {note}")).unwrap();
        // in a config file a backtick is part of the value
        for path in ["home/app.yaml", "home/.bashrc", "home/.md"] {
            assert!(audit(path, note).is_err(), "{path}");
            assert!(audit(path, yaml).is_err(), "{path}");
        }
        // and in the config a Markdown file holds
        for body in [
            format!("---\n{yaml}---\n"),
            format!("```yaml\n{yaml}```\n"),
            format!("````\n```\n{yaml}````\n"),
            format!("- ~~~\n  {yaml}  ~~~\n"),
            format!("> ```\n> {yaml}> ```\n"),
            // these look like the end of the block, and are part of it
            format!("```\n> ```\n{yaml}```\n"),
            format!("```\n- ```\n{yaml}```\n"),
            format!("```\n    ```\n{yaml}```\n"),
            format!("```\n\t```\n{yaml}```\n"),
            format!("> ```\n> > ```\n> {yaml}> ```\n"),
        ] {
            assert!(audit("home/notes.md", &body).is_err(), "{body}");
        }

        // a copy of a note under another name is still read in full
        let oid = repo.hash_blob(note.as_bytes()).unwrap();
        let file = |path: &str| Overlay {
            path: path.into(),
            object: Some(("100644".into(), oid.clone())),
        };
        let tree = repo
            .compose(
                &repo.empty_object("tree").unwrap(),
                &[file("home/a.md"), file("home/b.yaml")],
            )
            .unwrap();
        let copies = repo.commit_tree(&tree, vec![], "save").unwrap();
        let err = audit_unpublished(&repo, &copies, None, &allowed, &[]).unwrap_err();
        assert!(err.to_string().contains("home/b.yaml"), "{err}");
    }

    #[test]
    fn an_allowed_value_unblocks_the_audit() {
        let temporary = tempfile::tempdir().unwrap();
        let repo = HistoryRepo::open_or_init_in(temporary.path())
            .unwrap()
            .unwrap();
        let saved = commit(&repo, None, b"KEY_X_TOKEN = \"placeholder-1\"\n");
        assert!(audit_unpublished(&repo, &saved, None, &[], &[]).is_err());
        audit_unpublished(&repo, &saved, None, &["placeholder-1".to_string()], &[]).unwrap();
    }

    #[test]
    fn refusal_reports_column_and_rule_without_leaking_value() {
        let cases = [
            (
                "API_KEY=test;DEPLOY_TOKEN=abcdefghijkl1234",
                14,
                "assignment to `DEPLOY_TOKEN`",
                "abcdefghijkl1234",
            ),
            (
                "echo café; password=hunter2hunter2",
                12,
                "assignment to `password`",
                "hunter2hunter2",
            ),
            (
                r#"ca_key: "{{ d }}/password=example-value""#,
                18,
                "secret-like assignment",
                "example-value",
            ),
            (
                r#"DATABASE_URL="postgres://user:hunter2_password=foo@localhost/db""#,
                31,
                "secret-like assignment",
                "hunter2_password",
            ),
            (
                "DATABASE_URL=postgres://user:hunter2_password=foo@localhost/db",
                30,
                "secret-like assignment",
                "hunter2_password",
            ),
            (
                r#"echo "hunter2_password=abcdefghijkl""#,
                7,
                "secret-like assignment",
                "hunter2_password",
            ),
            (
                r#"foo("hunter2_password=abcdefghijkl")"#,
                6,
                "secret-like assignment",
                "hunter2_password",
            ),
            (
                "const s = `pw hunter2_password=abcdefghijkl`;",
                15,
                "secret-like assignment",
                "hunter2_password",
            ),
            (
                "x=`password=abcdefghijkl`",
                4,
                "secret-like assignment",
                "abcdefghijkl",
            ),
            (
                "val = ghp_abcdefghijklmnopqrstuvwxyz0123456789",
                7,
                "GitHub token",
                "ghp_abcdefghijklmnopqrstuvwxyz0123456789",
            ),
            (
                "val = github_pat_1234567890abcdefghij",
                7,
                "GitHub token",
                "github_pat_1234567890abcdefghij",
            ),
            (
                "val = glpat-1234567890abcdefghij",
                7,
                "GitLab token",
                "glpat-1234567890abcdefghij",
            ),
            (
                "val = sk-1234567890abcdefghij",
                7,
                "sk- token",
                "sk-1234567890abcdefghij",
            ),
            (
                "AWS=AKIAABCDEFGHIJKLMNOP",
                5,
                "AWS access key",
                "AKIAABCDEFGHIJKLMNOP",
            ),
            (
                "slack = xoxb-1234567890-abcdef",
                9,
                "Slack token",
                "xoxb-1234567890-abcdef",
            ),
            (
                "-----BEGIN OPENSSH PRIVATE KEY-----",
                1,
                "private key block",
                "OPENSSH",
            ),
        ];
        for (line, expected_col, expected_reason, secret) in cases {
            let finding =
                find_suspicious(line, &[], true, false).unwrap_or_else(|| panic!("{line}"));
            let col = line[..finding.offset].chars().count() + 1;
            assert_eq!(col, expected_col, "{line}");
            assert_eq!(finding.reason, expected_reason, "{line}");
            assert!(!finding.reason.contains(secret), "{line}");
        }
    }

    #[test]
    fn minified_js_long_lines_preserve_approved_whole_values_and_dedup_by_mode() {
        let temporary = tempfile::tempdir().unwrap();
        let repo = HistoryRepo::open_or_init_in(temporary.path())
            .unwrap()
            .unwrap();
        let pad = "a=1;".repeat(600); // > MINIFIED_LINE_BYTES
        let bearer = "Bearer ghp_000000000000000000000000000000";

        // Approved whole value covering an embedded token passes on a long .js line.
        let approved_js = format!(r#"{pad}API_TOKEN="{bearer}";"#);
        let saved = commit_path(
            &repo,
            None,
            "home/.config/app/bundle.js",
            approved_js.as_bytes(),
        );
        audit_unpublished(&repo, &saved, None, &[bearer.to_string()], &[]).unwrap();

        // An unapproved token outside the approved whole value on the same line still fails.
        let mixed_js =
            format!(r#"{pad}API_TOKEN="{bearer}";const x="ghp_111111111111111111111111111111";"#);
        let leaked = commit_path(
            &repo,
            None,
            "home/.config/app/bundle.js",
            mixed_js.as_bytes(),
        );
        let err = audit_unpublished(&repo, &leaked, None, &[bearer.to_string()], &[]).unwrap_err();
        assert!(err.to_string().contains("GitHub token"), "{err}");

        // Identical >2048-byte JSON blob at both home/a.js and home/b.json must still
        // fail on home/b.json even though home/a.js is visited first in sorted tree order.
        let long_json = format!(
            "{{\"pad\":\"{}\",\"password\":\"hunter2hunter2\"}}\n",
            "x".repeat(MINIFIED_LINE_BYTES)
        );
        let oid = repo.hash_blob(long_json.as_bytes()).unwrap();
        let tree = repo
            .compose(
                &repo.empty_object("tree").unwrap(),
                &[
                    Overlay {
                        path: "home/a.js".into(),
                        object: Some(("100644".into(), oid.clone())),
                    },
                    Overlay {
                        path: "home/b.json".into(),
                        object: Some(("100644".into(), oid)),
                    },
                ],
            )
            .unwrap();
        let dup_commit = repo.commit_tree(&tree, vec![], "save").unwrap();
        let err = audit_unpublished(&repo, &dup_commit, None, &[], &[]).unwrap_err();
        assert!(err.to_string().contains("home/b.json"), "{err}");
    }

    #[test]
    fn minified_js_long_lines_skip_assignments_but_flag_tokens() {
        let temporary = tempfile::tempdir().unwrap();
        let repo = HistoryRepo::open_or_init_in(temporary.path())
            .unwrap()
            .unwrap();
        let pad = "a=1;".repeat(600); // > MINIFIED_LINE_BYTES
        let minified_clean = format!("// header\n{pad}password:e.password,username:e.username;\n");
        let saved = commit_path(
            &repo,
            None,
            "home/.config/doom/debug-adapters/js-debug/src/bootloader.js",
            minified_clean.as_bytes(),
        );
        audit_unpublished(&repo, &saved, None, &[], &[]).unwrap();

        // Normal-length line in a .js file is still scanned for assignments.
        let short_js = commit_path(
            &repo,
            None,
            "home/.config/app/config.js",
            b"const api_key = \"hunter2hunter2\";\n",
        );
        let err = audit_unpublished(&repo, &short_js, None, &[], &[]).unwrap_err();
        assert!(err.to_string().contains("assignment to `api_key`"), "{err}");

        // A provider token inside a minified .js long line is still caught.
        let minified_token = format!("{pad}const t='ghp_abcdefghijklmnopqrstuvwxyz0123456789';\n");
        let leaked_js = commit_path(
            &repo,
            None,
            "home/.config/doom/debug-adapters/js-debug/src/bootloader.js",
            minified_token.as_bytes(),
        );
        let err = audit_unpublished(&repo, &leaked_js, None, &[], &[]).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("GitHub token"), "{msg}");
        assert!(
            !msg.contains("ghp_abcdefghijklmnopqrstuvwxyz0123456789"),
            "{msg}"
        );

        // Long lines in non-minified config files (e.g. single-line JSON) are still scanned.
        let long_json = format!(
            "{{\"pad\":\"{}\",\"api_key\":\"hunter2hunter2\"}}\n",
            "x".repeat(MINIFIED_LINE_BYTES)
        );
        let leaked_json = commit_path(
            &repo,
            None,
            "home/.config/app/settings.json",
            long_json.as_bytes(),
        );
        let err = audit_unpublished(&repo, &leaked_json, None, &[], &[]).unwrap_err();
        assert!(err.to_string().contains("assignment to `api_key`"), "{err}");
    }

    #[test]
    fn allowed_paths_exempt_matching_files_only() {
        let temporary = tempfile::tempdir().unwrap();
        let repo = HistoryRepo::open_or_init_in(temporary.path())
            .unwrap()
            .unwrap();
        let body = b"export MY_TOKEN=abcdefghijkl\n";
        let path = "home/.config/doom/debug-adapters/js-debug/src/bootloader.js";
        let saved = commit_path(&repo, None, path, body);

        // Exact branch path exempts it.
        audit_unpublished(&repo, &saved, None, &[], &[path.to_string()]).unwrap();
        // Glob branch path exempts it.
        audit_unpublished(
            &repo,
            &saved,
            None,
            &[],
            &["home/.config/doom/debug-adapters/js-debug/**".to_string()],
        )
        .unwrap();
        // Tilde glob exempts both home/ and home@variant/.
        audit_unpublished(
            &repo,
            &saved,
            None,
            &[],
            &["~/.config/doom/debug-adapters/js-debug/**".to_string()],
        )
        .unwrap();
        let variant = commit_path(
            &repo,
            None,
            "home@macos/.config/doom/debug-adapters/js-debug/src/bootloader.js",
            body,
        );
        audit_unpublished(
            &repo,
            &variant,
            None,
            &[],
            &["~/.config/doom/debug-adapters/js-debug/**".to_string()],
        )
        .unwrap();

        // A non-matching path is still refused.
        let other = commit_path(&repo, None, "home/.bashrc", body);
        assert!(
            audit_unpublished(
                &repo,
                &other,
                None,
                &[],
                &["~/.config/doom/debug-adapters/js-debug/**".to_string()],
            )
            .is_err()
        );

        // An invalid glob fails clearly.
        let err =
            audit_unpublished(&repo, &saved, None, &[], &["[unclosed".to_string()]).unwrap_err();
        assert!(
            err.to_string()
                .contains("invalid glob in `history.allow_secret_paths`"),
            "{err}"
        );
    }
}
