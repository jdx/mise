//! Tool options a backend renders again once the version and platform are known: the template
//! code kept out of the config-load render and put back afterwards.

use jdx_err::err;
use std::fmt::Debug;

use crate::tera::contains_template_syntax;

static VERSION_WORD: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"(^|[^.\w])version\b").unwrap());

static QUOTED_LITERAL: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r#""[^"]*"|'[^']*'|`[^`]*`"#).unwrap());

/// A `{% raw %}` block at the start of the text. Anchored, so trying it at a tag that is no
/// block reads that tag alone and not the rest of the option.
static RAW_BLOCK: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"(?s)^\{%(-?)\s*raw\s*(-?)%\}(.*?)\{%(-?)\s*endraw\s*(-?)%\}").unwrap()
});
/// A `{% raw %}` tag at the start of the text.
static RAW_OPEN: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"^\{%-?\s*raw\s*-?%\}").unwrap());

/// Template code taken out of a tool option for the backend's render, and the marker its
/// placeholders carry. The marker holds a random number drawn for each option, so text an env
/// var or a command puts into the config-load render cannot forge a placeholder and be put back
/// as code.
#[derive(Debug, Default)]
pub(crate) struct Deferred {
    mark: String,
    pub(super) exprs: Vec<String>,
}

impl Deferred {
    /// Keep `expr` for the backend's render and return the placeholder that stands for it.
    fn defer(&mut self, expr: String) -> String {
        if self.mark.is_empty() {
            self.mark = format!(
                "__mise_deferred_version_expression_{}_",
                ::rand::random::<u64>()
            );
        }
        self.exprs.push(expr);
        format!("{}{}__", self.mark, self.exprs.len() - 1)
    }

    /// Put the deferred code back in `rendered`, the escaped output of the config-load render. A
    /// `{` on either side of the seam between code put back and the text next to it is escaped
    /// too: substituted text that ends in `{` would otherwise join the `{{` of the code after it
    /// into `{{{`, and code that ends in `{`, such as a raw block of a single `{`, would join a
    /// substituted `{ x }}` after it into a live `{{ x }}`.
    ///
    /// This is one pass over `rendered` that looks up each placeholder where it finds it, so an
    /// option with many blocks costs no more than its length.
    fn restore(&self, rendered: String) -> String {
        if self.exprs.is_empty() {
            return rendered;
        }
        /// Append `text` to `out`, escaping a `{` that `out` ends with when `text` would complete
        /// it into an opener.
        fn push_after(out: &mut String, text: &str) {
            if out.ends_with('{') && text.starts_with(['{', '%', '#']) {
                out.pop();
                out.push_str("{{ \"{\" }}");
            }
            out.push_str(text);
        }
        let mut out = String::with_capacity(rendered.len());
        let mut rest = rendered.as_str();
        while let Some(at) = rest.find(&self.mark) {
            let after = &rest[at + self.mark.len()..];
            let digits = after.len() - after.trim_start_matches(|c: char| c.is_ascii_digit()).len();
            let number = &after[..digits];
            // the number as `defer` writes it, then the closing `__`
            let expr = number
                .parse::<usize>()
                .ok()
                .filter(|i| i.to_string() == number && after[digits..].starts_with("__"))
                .and_then(|i| self.exprs.get(i));
            let Some(expr) = expr else {
                push_after(&mut out, &rest[..at + self.mark.len()]);
                rest = after;
                continue;
            };
            push_after(&mut out, &rest[..at]);
            if out.ends_with('{') {
                out.pop();
                out.push_str("{{ \"{\" }}");
            }
            out.push_str(expr);
            rest = &after[digits + 2..];
        }
        push_after(&mut out, rest);
        out
    }
}

/// Render a tool option that a backend renders again once the version and platform are known.
/// `shielded` is the option with the code deferred to the backend swapped for markers (from
/// [`shield_raw_blocks`] or [`shield_version_expressions`]). `render` renders the rest, and
/// everything it substituted (an env var, a directory name, a command's output) is escaped, so
/// in the backend's render only the deferred code and the spans marked with
/// [`crate::tera::mark_deferred`] are template code.
pub(crate) fn render_option_for_backend(
    shield: jdx_err::Result<(String, Deferred)>,
    render: impl FnOnce(&str) -> jdx_err::Result<String>,
) -> jdx_err::Result<String> {
    let (shielded, deferred) = shield?;
    let rendered = crate::tera::escape_rendered_data(&render(&shielded)?)?;
    Ok(deferred.restore(rendered))
}

/// What [`scan_template`] finds in an option. Each item says whether it sits in the body of a
/// `{% filter %}`, `{% macro %}` or block `{% set %}` section. The template changes or moves what
/// such a body renders to before it reaches the option, so code taken out of one for the
/// backend's render could not be put back where it belongs.
#[derive(Default)]
pub(super) struct TemplateScan<'a> {
    /// The `{% raw %}` blocks: each block's start, its regex captures and whether it is in a
    /// section.
    pub(super) blocks: Vec<(usize, regex::Captures<'a>, bool)>,
    /// The `{{ }}` expressions: each one's span and whether it is in a section. An expression
    /// in a comment, a string literal or a raw block is text, not one of these.
    pub(super) exprs: Vec<(std::ops::Range<usize>, bool)>,
}

/// Whether a `{% %}` tag opens a section whose body the template renders somewhere other than
/// in place (`Some(true)`), closes one (`Some(false)`), or neither.
fn section_tag(tag: &str) -> Option<bool> {
    let inner = tag
        .trim_start_matches("{%")
        .trim_end_matches("%}")
        .trim_matches(|c: char| c == '-' || c.is_whitespace());
    let (name, rest) = inner.split_once(char::is_whitespace).unwrap_or((inner, ""));
    match name {
        "filter" | "macro" => Some(true),
        // `{% set x = .. %}` is a statement; `{% set x %}..{% endset %}` captures a body
        "set" | "set_global" => (!rest.contains('=')).then_some(true),
        "endfilter" | "endmacro" | "endset" => Some(false),
        _ => None,
    }
}

/// The `{% raw %}` blocks and `{{ }}` expressions of `input` that are template syntax, not text
/// inside a string literal of a `{{ }}` or `{% %}` tag or inside a comment, each with whether it
/// is in a section. One pass, so the work grows with the length of `input` alone.
pub(super) fn scan_template(input: &str) -> TemplateScan<'_> {
    let mut scan = TemplateScan::default();
    // How many sections are open here. Tera rejects a section left open; until then it runs to
    // the end.
    let mut open_sections = 0usize;
    let mut at = 0;
    while let Some(offset) = input[at..].find('{') {
        let start = at + offset;
        let rest = &input[start..];
        let close = if rest.starts_with("{%") {
            if let Some(caps) = RAW_BLOCK.captures(rest) {
                at = start + caps[0].len();
                scan.blocks.push((start, caps, open_sections > 0));
                continue;
            }
            if RAW_OPEN.is_match(rest) {
                // No `{% endraw %}` follows this tag, so none follows a later one either.
                break;
            }
            "%}"
        } else if rest.starts_with("{{") {
            "}}"
        } else if rest.starts_with("{#") {
            "#}"
        } else {
            at = start + 1;
            continue;
        };
        match crate::tera::template_tag_end(rest, close) {
            Some(end) => {
                match close {
                    "%}" => match section_tag(&rest[..end]) {
                        Some(true) => open_sections += 1,
                        Some(false) => open_sections = open_sections.saturating_sub(1),
                        None => {}
                    },
                    "}}" => scan.exprs.push((start..start + end, open_sections > 0)),
                    _ => {}
                }
                at = start + end;
            }
            // Tera rejects a tag with no closer; nothing after it is a block.
            None => break,
        }
    }
    scan
}

/// The error for code to keep for the backend's render that sits in a section (see
/// [`TemplateScan`]).
fn deferred_code_in_section(code: &str) -> jdx_err::Report {
    err!(
        "`{code}` is inside a `{{% filter %}}`, `{{% macro %}}` or `{{% set %}}` section, \
         which would change it before the backend renders it; move it out of the section"
    )
}

/// The body of a `{% raw %}` block is written to be rendered by the backend, so it is swapped
/// for a marker and put back as template code after the config-load render. The block's `-`
/// markers trim whitespace as they do when the block is rendered: the inner ones trim the body
/// here, and the outer ones stay on the tags left around the marker, so the render trims the
/// text next to the block. Raw tags inside a string literal or a comment are text, not a block.
///
/// A block in a `{% filter %}`, `{% macro %}` or block `{% set %}` section renders here as
/// the text it holds, so the section acts on it, when that text has no template syntax; one
/// that holds code for the backend is an error, since the section would act on the marker.
pub(crate) fn shield_raw_blocks(input: &str) -> jdx_err::Result<(String, Deferred)> {
    let mut deferred = Deferred::default();
    // Most option values hold no block, and the first use of the regex
    // compiles it, which costs more than everything else a command does here.
    if !input.contains("{%") {
        return Ok((input.to_string(), deferred));
    }
    let scan = scan_template(input);
    let mut shielded = String::with_capacity(input.len());
    let mut copied = 0;
    for (start, caps, in_section) in &scan.blocks {
        let start = *start;
        let mut body = &caps[3];
        if !caps[2].is_empty() {
            body = body.trim_start();
        }
        if !caps[4].is_empty() {
            body = body.trim_end();
        }
        if *in_section {
            if contains_template_syntax(body) {
                return Err(deferred_code_in_section(&caps[0]));
            }
            continue;
        }
        let marker = deferred.defer(body.to_string());
        shielded.push_str(&input[copied..start]);
        shielded.push_str(&format!(
            "{{%{} raw %}}{marker}{{% endraw {}%}}",
            &caps[1], &caps[5]
        ));
        copied = start + caps[0].len();
    }
    shielded.push_str(&input[copied..]);
    Ok((shielded, deferred))
}

/// `version` is not known at config load, so a bare `{{ version }}` renders to itself through a
/// placeholder. A filter or function on it (`{{ version | replace(..) }}`) would instead act on
/// that placeholder text, so every other `{{ }}` expression that reads `version` is swapped for
/// a marker here and put back verbatim afterwards, to be rendered once the version is known.
/// Raw blocks are deferred as [`shield_raw_blocks`] does, and an expression to defer that sits in
/// a section is an error for the same reason. A bare `{{ version }}` in a section is left to the
/// render: it may read a local `version`, and a section that changes the placeholder makes
/// [`crate::tera::escape_rendered_data`] fail.
pub(super) fn shield_version_expressions(input: &str) -> jdx_err::Result<(String, Deferred)> {
    let (input, mut deferred) = shield_raw_blocks(input)?;
    if !input.contains("{{") {
        return Ok((input, deferred));
    }
    let scan = scan_template(&input);
    let mut shielded = String::with_capacity(input.len());
    let mut copied = 0;
    for (span, in_section) in &scan.exprs {
        let expr = &input[span.clone()];
        let inner = expr
            .trim_start_matches("{{")
            .trim_end_matches("}}")
            .trim_matches(['-', ' ']);
        let code = QUOTED_LITERAL.replace_all(inner, "");
        if inner == "version" || !VERSION_WORD.is_match(&code) {
            continue;
        }
        if *in_section {
            return Err(deferred_code_in_section(expr));
        }
        shielded.push_str(&input[copied..span.start]);
        shielded.push_str(&deferred.defer(expr.to_string()));
        copied = span.end;
    }
    shielded.push_str(&input[copied..]);
    Ok((shielded, deferred))
}
