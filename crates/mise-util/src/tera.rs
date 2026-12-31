use std::collections::{HashMap, HashSet};
use std::iter::once;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use heck::{
    ToKebabCase, ToLowerCamelCase, ToShoutyKebabCase, ToShoutySnakeCase, ToSnakeCase,
    ToUpperCamelCase,
};
use indexmap::IndexSet;
use path_absolutize::Absolutize;
use rand::prelude::*;
use regex::Regex;
use serde_json::{Map as JsonMap, Value as JsonValue, json};
use std::sync::LazyLock as Lazy;
use tera::{Context, Kwargs, State, Tera, TeraResult, Value};
use versions::{Requirement, Versioning};

use crate::cache::CacheManagerBuilder;
use crate::cmd::cmd;
use crate::env_diff::EnvMap;
use crate::file::strip_shims_from_path_in;
use crate::{dirs, duration, env, hash};
use mise_settings::Settings;

mod includes;

pub use includes::{load_includes, refuse_includes_for_oci};

/// Global tracker for files accessed during tera template rendering.
/// Functions like `read_file`, `hash_file`, `file_size`, and `last_modified`
/// push paths here so that hook-env can watch them for changes.
static TERA_ACCESSED_FILES: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

fn track_tera_file(path: &Path) {
    if let Ok(mut files) = TERA_ACCESSED_FILES.lock() {
        files.push(path.to_path_buf());
    }
}

/// Take all tracked files, clearing the global list.
pub fn take_tera_accessed_files() -> Vec<PathBuf> {
    sorted_accessed_files(std::mem::take)
}

/// The files tracked so far, which stay on the list.
pub fn tera_accessed_files() -> Vec<PathBuf> {
    sorted_accessed_files(|files| files.clone())
}

fn sorted_accessed_files(read: impl Fn(&mut Vec<PathBuf>) -> Vec<PathBuf>) -> Vec<PathBuf> {
    let mut files = TERA_ACCESSED_FILES
        .lock()
        .map(|mut files| read(&mut files))
        .unwrap_or_default();
    files.sort();
    files.dedup();
    files
}

/// Fast marker check for Tera 1.x syntax.
///
/// Tera 1.20.1's grammar starts every variable, tag, and comment block with
/// `{{`, `{%`, or `{#` respectively, including whitespace-trimmed forms like
/// `{{-`, `{%-`, and `{#-`.
pub fn contains_template_syntax(input: &str) -> bool {
    input.contains("{{") || input.contains("{%") || input.contains("{#")
}

/// Delimits template code that a first render emits on purpose for a later render (a
/// re-emitted `os()` call, the `{{ version }}` placeholder). It holds a per-process random
/// number, so a value substituted by the first render cannot produce it, and only digits
/// between control characters, so no filter in the first render changes it by accident. A span
/// opens with this stem and `(`, and closes with it, `)`, a check number of the code and the
/// stem's control character. A filter that cuts off one end of a span leaves a marker with no
/// partner, and one that changes the code (an `upper` filter over `{{ version }}`) leaves a
/// check number that no longer fits; [`escape_rendered_data`] refuses both, instead of shifting
/// which parts of the output count as code or passing changed code on.
static DEFERRED_STEM: Lazy<String> = Lazy::new(|| format!("\u{1f}{}", rand::rng().random::<u64>()));
const DEFERRED_OPEN: &str = "(\u{1f}";
const DEFERRED_CLOSE: char = ')';
const DEFERRED_END: char = '\u{1f}';

/// The check number a deferred span carries for its code: FNV-1a, written in digits, which no
/// case or whitespace filter changes.
fn deferred_check(code: &str) -> u64 {
    code.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// Wrap template code a first render emits for a later render, so that
/// [`escape_rendered_data`] keeps it live.
pub fn mark_deferred(code: &str) -> String {
    let stem = &*DEFERRED_STEM;
    let check = deferred_check(code);
    format!("{stem}{DEFERRED_OPEN}{code}{stem}{DEFERRED_CLOSE}{check}{DEFERRED_END}")
}

/// Make the output of a first render safe to render again: the spans marked with
/// [`mark_deferred`] stay template code, and everything else, which is data the first render
/// produced (an environment variable, a directory name, a command's output), renders back to
/// itself instead of being evaluated as template code.
///
/// Fails when a marker has no partner, as when a filter in the first render cut off one end of
/// a span, since the output can then no longer be split into code and data, and when a filter
/// changed the code of a span, as a `{% filter upper %}` around `{{ version }}` does.
pub fn escape_rendered_data(rendered: &str) -> jdx_err::Result<String> {
    let stem = DEFERRED_STEM.as_str();
    let unmatched = || {
        jdx_err::err!(
            "a filter cut into code that mise keeps for the backend's render, such as `os()` or `version`, so that code can no longer be told apart from substituted text"
        )
    };
    let mut out = String::with_capacity(rendered.len());
    let mut rest = rendered;
    while let Some(start) = rest.find(stem) {
        out.push_str(&escape_template_syntax(&rest[..start]));
        let code = rest[start + stem.len()..]
            .strip_prefix(DEFERRED_OPEN)
            .ok_or_else(unmatched)?;
        let end = code.find(stem).ok_or_else(unmatched)?;
        let after = code[end + stem.len()..]
            .strip_prefix(DEFERRED_CLOSE)
            .ok_or_else(unmatched)?;
        let (check, after) = after.split_once(DEFERRED_END).ok_or_else(unmatched)?;
        let code = &code[..end];
        if check != deferred_check(code).to_string() {
            // The changed code is not quoted: a re-emitted `os()` or `arch()` call carries its
            // arguments, which can come from `env` or `vars`, and the filter that changed them
            // can also have changed them past the redaction of secrets.
            jdx_err::bail!(
                "a filter or section changed code that mise keeps for the backend's render, such as `os()`, `arch()` or `version`; move that code out of the filter"
            );
        }
        rest = after;
        out.push_str(code);
    }
    out.push_str(&escape_template_syntax(rest));
    Ok(out)
}

/// Rewrite every `{{`, `{%` and `{#` in `data` as an expression that renders to it, so that a
/// render of the result, by either engine, outputs `data` unchanged. A `{` that ends `data` is
/// rewritten too, since deferred code or other text placed after the result could complete it
/// into an opener.
pub fn escape_template_syntax(data: &str) -> String {
    static OPENER: Lazy<Regex> = Lazy::new(|| Regex::new(r"\{[{%#]|\{$").unwrap());
    if !contains_template_syntax(data) && !data.ends_with('{') {
        return data.to_string();
    }
    OPENER
        .replace_all(data, |caps: &regex::Captures| {
            format!("{{{{ \"{}\" }}}}", &caps[0])
        })
        .into_owned()
}

/// Undo [`escape_template_syntax`]: turn each `{{ "{{" }}`, `{{ "{%" }}`, `{{ "{#" }}` and
/// `{{ "{" }}` back into the text it renders to, and leave the rest alone. This is what a render
/// of an escaped value outputs for those expressions, for a consumer that reads the value as
/// plain text and never renders it. The body of a `{% raw %}` block is the user's own text, which
/// mise never escaped, so it is left as written.
pub fn unescape_template_syntax(text: &str) -> std::borrow::Cow<'_, str> {
    static ESCAPED: Lazy<Regex> = Lazy::new(|| Regex::new(r#"^\{\{ "(\{[{%#]?)" \}\}"#).unwrap());
    if !text.contains("{{ \"{") {
        return text.into();
    }
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut at = 0;
    while let Some(offset) = text[at..].find('{') {
        let start = at + offset;
        let rest = &text[start..];
        if let Some(caps) = ESCAPED.captures(rest) {
            out.push_str(&text[copied..start]);
            out.push_str(&caps[1]);
            at = start + caps[0].len();
            copied = at;
        } else if let Some(end) = raw_block_end(rest) {
            at = start + end;
        } else if let Some((close, _)) = ["}}", "%}", "#}"]
            .into_iter()
            .zip(["{{", "{%", "{#"])
            .find(|(_, open)| rest.starts_with(open))
        {
            // A tag the user wrote, whose string literals can hold what looks like an escape or
            // a `{% raw %}` tag. A tag with no closer runs to the end, as Tera reads it (and
            // rejects it), so the rest is left as it is, and the text is scanned once.
            match template_tag_end(rest, close) {
                Some(end) => at = start + end,
                None => break,
            }
        } else {
            at = start + 1;
        }
    }
    if copied == 0 {
        return text.into();
    }
    out.push_str(&text[copied..]);
    out.into()
}

/// The end of the template tag that `tag` opens (`{{`, `{%` or `{#`), just after its `close`
/// (`}}`, `%}` or `#}`), or `None` when it has none. A closer inside a string literal of a `{{ }}`
/// or `{% %}` tag does not end it. The configured engine's strings are read: Tera 2 lets a `\`
/// escape the quote that would close one, and Tera 1 does not.
pub fn template_tag_end(tag: &str, close: &str) -> Option<usize> {
    tag_end(tag, close, use_tera_v1)
}

/// [`template_tag_end`] for a template that Tera 1 (`tera_v1`) or Tera 2 renders whatever the
/// setting says, such as one that a backend always renders with Tera 2.
pub fn template_tag_end_for(tag: &str, close: &str, tera_v1: bool) -> Option<usize> {
    tag_end(tag, close, || tera_v1)
}

/// [`template_tag_end`], with `tera_v1` read only when a string in the tag has a `\`.
fn tag_end(tag: &str, close: &str, tera_v1: impl Fn() -> bool) -> Option<usize> {
    let bytes = tag.as_bytes();
    let mut escapes = None;
    let mut i = 2;
    while i < bytes.len() {
        if close != "#}" && matches!(bytes[i], b'"' | b'\'' | b'`') {
            let quote = bytes[i];
            i += 1;
            loop {
                match *bytes.get(i)? {
                    b'\\' if *escapes.get_or_insert_with(|| !tera_v1()) => i += 2,
                    b if b == quote => break,
                    _ => i += 1,
                }
            }
        } else if bytes[i..].starts_with(close.as_bytes()) {
            return Some(i + close.len());
        }
        i += 1;
    }
    None
}

/// When `text` starts with a `{% raw %}` tag, `-` markers included, the end of the block: just
/// after the first `{% endraw %}` that follows, or the end of `text` when none does. Tera outputs
/// everything in between as text, so no tag opens there, whatever it looks like.
pub fn raw_block_end(text: &str) -> Option<usize> {
    raw_block(text).map(|block| block.end)
}

/// A `{% raw %}` block at the start of a text ([`raw_block`]), as offsets into that text.
#[derive(Debug, PartialEq)]
pub struct RawBlock {
    /// Between the `{% raw %}` and `{% endraw %}` tags: the text Tera outputs as written.
    pub body: std::ops::Range<usize>,
    /// Just after the `{% endraw %}`, or the end of the text when the block has none.
    pub end: usize,
}

/// The `{% raw %}` block that `text` starts with, if it starts with one ([`raw_block_end`]).
pub fn raw_block(text: &str) -> Option<RawBlock> {
    static RAW_OPEN: Lazy<Regex> = Lazy::new(|| Regex::new(r"^\{%-?\s*raw\s*-?%\}").unwrap());
    static RAW_CLOSE: Lazy<Regex> = Lazy::new(|| Regex::new(r"\{%-?\s*endraw\s*-?%\}").unwrap());
    let open = RAW_OPEN.find(text)?;
    Some(match RAW_CLOSE.find(&text[open.end()..]) {
        Some(close) => RawBlock {
            body: open.end()..open.end() + close.start(),
            end: open.end() + close.end(),
        },
        None => RawBlock {
            body: open.end()..text.len(),
            end: text.len(),
        },
    })
}

pub enum TeraEngine {
    V2(Box<Tera>),
    V1(Box<tera1::Tera>),
}

impl TeraEngine {
    /// Whether this is the Tera 1 engine that the `tera_v1` setting selects.
    pub fn is_v1(&self) -> bool {
        matches!(self, Self::V1(_))
    }

    fn render_str(&mut self, input: &str, context: &Context) -> TeraResult<String> {
        match self {
            Self::V2(tera) => tera
                .render_str(input, context, false)
                .map_err(|err| hide_env_names(err, context)),
            Self::V1(tera) => {
                // the included files, which use variables of their own
                let included = tera
                    .templates
                    .values()
                    .map(|template| format!(" {:?}", template.ast))
                    .collect::<String>();
                let context = tera1_context(&format!("{input}{included}"), context)?;
                // keep the cause (such as a function's own error) as the
                // source, which the message alone leaves out
                tera.render_str(input, &context)
                    .map_err(|e| tera::Error::chain(e.to_string(), e))
            }
        }
    }

    pub fn validate_template_syntax(&mut self, name: &str, input: &str) -> TeraResult<()> {
        match self {
            Self::V2(tera) => tera.add_raw_template(name, input),
            Self::V1(tera) => tera
                .add_raw_template(name, input)
                .map_err(|err| tera_err(err.to_string())),
        }
    }
}

pub fn render_str(tera: &mut TeraEngine, input: &str, context: &Context) -> TeraResult<String> {
    tera.render_str(input, &safe_context(context))
}

/// [`render_str`] for a template in project config. It is rendered without the
/// trust of an enclosing [`with_trusted_templates`] scope, so in safe mode it
/// gets no `env` or `vars` even when the render happens during work for an
/// operator's task or tool, such as an operator task's render building the
/// toolset that reads the project's `[tools]` for the first time.
pub fn render_untrusted_str(
    tera: &mut TeraEngine,
    input: &str,
    context: &Context,
) -> TeraResult<String> {
    TRUSTED_TEMPLATES.sync_scope(false, || render_str(tera, input, context))
}

/// [`render_str`] for a template the operator wrote, in global or system
/// config, which keeps `env` in safe mode.
pub fn render_str_with_env(
    tera: &mut TeraEngine,
    input: &str,
    context: &Context,
) -> TeraResult<String> {
    tera.render_str(input, context)
}

pub fn render_str_v2(tera: &mut Tera, input: &str, context: &Context) -> TeraResult<String> {
    let context = safe_context(context);
    tera.render_str(input, &context, false)
        .map_err(|err| hide_env_names(err, &context))
}

/// Replaces tera's "undefined field" error for `env` with a hint.
///
/// tera lists every field of the object it could not find a field in. For
/// `env` that is the name of every environment variable of the process, which
/// buries the message and puts names such as `*_TOKEN` into logs and bug
/// reports. The user knows which variable they meant, and a missing one is not
/// in the list anyway.
///
/// tera does not say which object the field was looked up on, so the list is
/// compared with the keys of `env` in the context.
fn hide_env_names(err: tera::Error, context: &Context) -> tera::Error {
    const MARKER: &str = " Available fields: ";
    let tera::ErrorKind::RenderingError(report) = err.kind() else {
        return err;
    };
    let Some((head, listed)) = report.message().split_once(MARKER) else {
        return err;
    };
    let Some(field) = head
        .strip_prefix("Field `")
        .and_then(|rest| rest.strip_suffix("` is not defined."))
    else {
        return err;
    };
    let Some(env) = context.get("env").and_then(|env| env.as_map()) else {
        return err;
    };
    // tera lists the keys sorted and de-duplicated
    let mut names: Vec<String> = env.keys().map(|name| name.to_string()).collect();
    names.sort();
    names.dedup();
    if names.join(", ") != listed {
        return err;
    }
    let hint = format!(
        "Field `{field}` is not defined in `env`. For an optional variable use \
         `get_env(name=\"{field}\", default=\"\")` or `env.{field} | default(value=\"\")`."
    );
    // swap the message inside tera's report, which keeps its source line and
    // underline
    let rendered = err.to_string();
    if rendered.contains(report.message()) {
        return tera_err(rendered.replace(report.message(), &hint));
    }
    let span = report.span();
    tera_err(format!(
        "{hint}\n --> {}:{}:{}",
        report.filename(),
        span.start_line,
        span.start_col + 1,
    ))
}

/// Whether safe mode is on. Unlike `Settings::get()` this never loads
/// settings, because `.miserc.toml` and `[settings]` templates render while
/// they load.
fn safe_mode() -> bool {
    match mise_settings::last_cached() {
        Some(settings) => settings.safe,
        None => env::var_is_true("MISE_SAFE"),
    }
}

tokio::task_local! {
    static TRUSTED_TEMPLATES: bool;
}

/// Runs `future` so that [`render_str`] keeps `env` in safe mode. It is for
/// work done for a tool that global or system config declares, whose backends
/// render that config's options (a global `[tool_alias]` such as
/// `http:tool[url=https://files.example/{{ env.CHANNEL }}/tool]`) only when
/// they need them, long after the file was read.
pub async fn with_trusted_templates<T>(future: impl std::future::Future<Output = T>) -> T {
    TRUSTED_TEMPLATES.scope(true, future).await
}

/// Runs `future` with `env` kept ([`with_trusted_templates`]) or explicitly
/// emptied in safe mode, whatever an outer scope said.
pub async fn with_templates_trusted<T>(
    trusted: bool,
    future: impl std::future::Future<Output = T>,
) -> T {
    TRUSTED_TEMPLATES.scope(trusted, future).await
}

tokio::task_local! {
    static EXEC_REFUSED: Option<&'static str>;
}

/// Runs `future` so that the `exec()` template function fails with `why` instead of running
/// its command, in whichever renderer a template reaches it. It is for a command that
/// describes what would run, such as `mise tasks plan`, where the templates of a task render
/// in many places with renderers of their own.
pub async fn without_exec<T>(why: &'static str, future: impl std::future::Future<Output = T>) -> T {
    EXEC_REFUSED.scope(Some(why), future).await
}

/// Runs `future` with `exec()` as it is outside [`without_exec`]. It is for work that has to
/// come out the same for every command, such as loading task definitions, which are cached.
pub async fn with_exec<T>(future: impl std::future::Future<Output = T>) -> T {
    EXEC_REFUSED.scope(None, future).await
}

/// Why `exec()` is refused, inside [`without_exec`].
pub fn exec_refused() -> Option<&'static str> {
    EXEC_REFUSED.try_with(|why| *why).ok().flatten()
}

/// Whether the current task runs inside [`with_trusted_templates`].
pub fn in_trusted_templates() -> bool {
    TRUSTED_TEMPLATES
        .try_with(|trusted| *trusted)
        .unwrap_or(false)
}

/// Empties `env` and `vars` in safe mode. Project config loads without trust
/// there, and what its templates render reaches the URLs mise requests, the
/// lockfile and command output, so they must not see the credentials in the
/// operator's environment. Safe mode drops a project's own `[vars]`, so the
/// `vars` left are the operator's (global and system config, `mise vars`
/// answers) and are withheld for the same reason. This is done on every render
/// rather than where a context is built because backends and tasks render with
/// contexts of their own.
fn safe_context(context: &Context) -> std::borrow::Cow<'_, Context> {
    const WITHHELD: [&str; 2] = ["env", "vars"];
    if !WITHHELD.iter().any(|key| context.contains_key(key))
        || !safe_mode()
        || in_trusted_templates()
    {
        return std::borrow::Cow::Borrowed(context);
    }
    let mut safe = context.clone();
    for key in WITHHELD {
        if context.contains_key(key) {
            safe.insert(key, &EnvMap::new());
        }
    }
    std::borrow::Cow::Owned(safe)
}

fn tera_err(message: impl ToString) -> tera::Error {
    tera::Error::message(message)
}

fn posix_shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn use_tera_v1() -> bool {
    Settings::try_get().is_ok_and(|settings| settings.tera_v1)
}

fn tera1_err(message: impl ToString) -> tera1::Error {
    tera1::Error::msg(message.to_string())
}

fn json_arg<'a>(args: &'a HashMap<String, JsonValue>, name: &str) -> tera1::Result<&'a JsonValue> {
    args.get(name)
        .ok_or_else(|| tera1_err(format!("missing required argument: {name}")))
}

fn json_str_arg<'a>(args: &'a HashMap<String, JsonValue>, name: &str) -> tera1::Result<&'a str> {
    json_arg(args, name)?
        .as_str()
        .ok_or_else(|| tera1_err(format!("argument `{name}` must be a string")))
}

fn json_path(value: &JsonValue) -> tera1::Result<&str> {
    value
        .as_str()
        .ok_or_else(|| tera1_err("filter input must be a string"))
}

fn insert_tera1_context_value(
    data: &mut JsonMap<String, JsonValue>,
    context: &Context,
    key: &str,
) -> TeraResult<()> {
    if data.contains_key(key) {
        return Ok(());
    }
    if let Some(value) = context.get(key) {
        data.insert(
            key.to_string(),
            serde_json::to_value(value).map_err(|e| tera_err(e.to_string()))?,
        );
    }
    Ok(())
}

fn tera1_context(input: &str, context: &Context) -> TeraResult<tera1::Context> {
    static IDENT_RE: Lazy<Regex> =
        Lazy::new(|| Regex::new(r"[A-Za-z_][A-Za-z0-9_]*").expect("valid ident regex"));
    static RESERVED: Lazy<HashSet<&'static str>> = Lazy::new(|| {
        HashSet::from([
            "and",
            "as",
            "block",
            "break",
            "continue",
            "elif",
            "else",
            "endblock",
            "endfilter",
            "endif",
            "endfor",
            "endmacro",
            "endraw",
            "endset",
            "extends",
            "false",
            "filter",
            "for",
            "if",
            "import",
            "in",
            "include",
            "is",
            "macro",
            "not",
            "or",
            "raw",
            "set",
            "set_global",
            "true",
        ])
    });

    let mut data = JsonMap::new();
    for key in ["env", "vars", "tools"] {
        insert_tera1_context_value(&mut data, context, key)?;
    }
    for m in IDENT_RE.find_iter(input) {
        let key = m.as_str();
        if RESERVED.contains(key) || data.contains_key(key) {
            continue;
        }
        insert_tera1_context_value(&mut data, context, key)?;
    }
    tera1::Context::from_value(JsonValue::Object(data)).map_err(|e| tera_err(e.to_string()))
}

thread_local! {
    /// The config file whose template this thread is rendering, if any.
    static TEMPLATE_SOURCE: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

/// Restores the previous template source when dropped.
pub struct TemplateSourceGuard(Option<PathBuf>);

impl Drop for TemplateSourceGuard {
    fn drop(&mut self) {
        TEMPLATE_SOURCE.with(|source| *source.borrow_mut() = self.0.take());
    }
}

/// Records `path` as the file whose template this thread renders, so a
/// deprecation warning raised meanwhile can name it. Matters for tracked
/// configs of other folders, which nothing else points the user to.
pub fn template_source(path: &Path) -> TemplateSourceGuard {
    TemplateSourceGuard(TEMPLATE_SOURCE.with(|source| source.replace(Some(path.to_path_buf()))))
}

fn template_source_suffix() -> String {
    TEMPLATE_SOURCE.with(|source| match &*source.borrow() {
        Some(path) => format!(" (in {})", crate::file::display_path(path)),
        None => String::new(),
    })
}

fn warn_tera_v1_filter(id: &'static str, name: &str, replacement: &str) {
    let source = template_source_suffix();
    deprecated_at!(
        "2026.10.0",
        "2027.4.0",
        id,
        "Tera v1 template helper `{name}` is deprecated in mise templates{source}. {replacement}"
    );
}

fn tera_v1_slice_index(index: i64, len: usize) -> usize {
    if index < 0 {
        len.saturating_sub(index.unsigned_abs() as usize)
    } else {
        (index as usize).min(len)
    }
}

fn escape_html(s: &str) -> String {
    let mut output = String::with_capacity(s.len() * 2);
    for c in s.chars() {
        match c {
            '&' => output.push_str("&amp;"),
            '<' => output.push_str("&lt;"),
            '>' => output.push_str("&gt;"),
            '"' => output.push_str("&quot;"),
            '\'' => output.push_str("&#x27;"),
            _ => output.push(c),
        }
    }
    output
}

fn tera_v1_truthy(value: &Value) -> bool {
    if value.is_none() {
        false
    } else if let Some(b) = value.as_bool() {
        b
    } else if let Some(s) = value.as_str() {
        !s.is_empty()
    } else if let Some(arr) = value.as_array() {
        !arr.is_empty()
    } else if let Some(map) = value.as_map() {
        !map.is_empty()
    } else if let Some(n) = value.as_number() {
        n.as_integer().is_some_and(|n| n != 0) || value.as_f64().is_some_and(|n| n != 0.0)
    } else {
        true
    }
}

fn tera_v1_int(value: Value, args: Kwargs) -> TeraResult<Value> {
    let default = args.get::<i64>("default")?;
    let base = args.get::<u32>("base")?.unwrap_or(10);
    if !(2..=36).contains(&base) {
        return Err(tera_err(format!(
            "int filter `base` must be between 2 and 36, got {base}"
        )));
    }

    let fallback = || {
        warn_tera_v1_filter(
            "tera-v1-int-default",
            "int(default=...)",
            "Invalid integer conversions should be handled explicitly.",
        );
        Ok(Value::from(default.unwrap_or_default()))
    };

    if let Some(s) = value.as_str() {
        let s = s.trim();
        let s = match base {
            2 => s.trim_start_matches("0b"),
            8 => s.trim_start_matches("0o"),
            16 => s.trim_start_matches("0x"),
            _ => s,
        };
        match i128::from_str_radix(s, base) {
            Ok(v) => Ok(Value::from(v)),
            Err(_) if s.contains('.') => match s.parse::<f64>() {
                Ok(f) => Ok(Value::from(f as i128)),
                Err(_) => fallback(),
            },
            Err(_) => fallback(),
        }
    } else {
        value
            .as_number()
            .and_then(|n| n.as_integer())
            .map(Value::from)
            .ok_or_else(|| tera_err("Filter `int` received an unexpected type"))
    }
}

fn tera_v1_float(value: Value, args: Kwargs) -> TeraResult<Value> {
    let default = args.get::<f64>("default")?;
    if let Some(s) = value.as_str() {
        match s.trim().parse::<f64>() {
            Ok(f) => Ok(Value::from(f)),
            Err(_) => {
                warn_tera_v1_filter(
                    "tera-v1-float-default",
                    "float(default=...)",
                    "Invalid float conversions should be handled explicitly.",
                );
                Ok(Value::from(default.unwrap_or_default()))
            }
        }
    } else {
        value
            .as_f64()
            .map(Value::from)
            .ok_or_else(|| tera_err("Filter `float` received an unexpected type"))
    }
}

pub static BASE_CONTEXT: Lazy<Context> = Lazy::new(|| {
    let mut context = Context::new();
    context.insert("env", &*env::PRISTINE_ENV);
    // `Context::insert` panics when the value does not serialize, which a
    // path that is not valid UTF-8 does not, so paths go in as lossy strings.
    context.insert("mise_bin", &env::MISE_BIN.to_string_lossy());
    context.insert("mise_pid", &*env::MISE_PID);
    let mise_env = env::mise_env();
    if !mise_env.is_empty() {
        context.insert("mise_env", mise_env);
    }
    if let Ok(dir) = env::current_dir() {
        context.insert("cwd", &dir.to_string_lossy());
    }
    context.insert("xdg_cache_home", &env::XDG_CACHE_HOME.to_string_lossy());
    context.insert("xdg_config_home", &env::XDG_CONFIG_HOME.to_string_lossy());
    context.insert("xdg_data_home", &env::XDG_DATA_HOME.to_string_lossy());
    context.insert("xdg_state_home", &env::XDG_STATE_HOME.to_string_lossy());
    context.insert("mise_config_dir", &env::MISE_CONFIG_DIR.to_string_lossy());
    context.insert("system_brew_prefix", &env::system_brew_prefix());
    context
});

static TERA: Lazy<Tera> = Lazy::new(|| {
    let mut tera = Tera::default();
    tera.register_function("get_env", tera_get_env(env::PRISTINE_ENV.clone()));
    tera.register_function(
        "arch",
        move |args: Kwargs, _: &State| -> TeraResult<Value> {
            let arch = if cfg!(target_arch = "x86_64") {
                "x64"
            } else if cfg!(target_arch = "aarch64") {
                "arm64"
            } else {
                env::consts::ARCH
            };
            // Check if there's a remap for this arch
            if let Some(remapped) = args.get::<&str>(arch)? {
                return Ok(Value::from(remapped));
            }
            Ok(Value::from(arch))
        },
    );
    tera.register_function(
        "num_cpus",
        move |_: Kwargs, _: &State| -> TeraResult<Value> {
            let num = num_cpus::get();
            Ok(Value::from(num.to_string()))
        },
    );
    tera.register_function("os", move |args: Kwargs, _: &State| -> TeraResult<Value> {
        let os = env::consts::OS;
        // Check if there's a remap for this OS
        if let Some(remapped) = args.get::<&str>(os)? {
            return Ok(Value::from(remapped));
        }
        Ok(Value::from(os))
    });
    tera.register_function(
        "os_family",
        move |_: Kwargs, _: &State| -> TeraResult<Value> { Ok(Value::from(env::consts::FAMILY)) },
    );
    tera.register_function("libc", tera2_variant_fn(host_libc_name));
    tera.register_function("avx2", tera2_variant_fn(host_avx2_name));
    tera.register_function(
        "choice",
        move |args: Kwargs, _: &State| -> TeraResult<Value> {
            let n = args.must_get::<u64>("n")?;
            let alphabet = args.must_get::<&str>("alphabet")?;
            let alphabet = alphabet.chars().collect::<Vec<char>>();
            if alphabet.is_empty() {
                return Err(tera_err("choice alphabet must not be empty"));
            }
            let mut rng = rand::rng();
            let result: String = (0..n)
                .map(|_| *alphabet.choose(&mut rng).expect("alphabet non-empty"))
                .collect();
            Ok(Value::from(result))
        },
    );
    tera.register_function(
        "haiku",
        move |args: Kwargs, _: &State| -> TeraResult<Value> {
            let words = args.get::<u64>("words")?.unwrap_or(2).max(1) as usize;
            let separator = args.get::<&str>("separator")?.unwrap_or("-");
            let digits = args.get::<u64>("digits")?.unwrap_or(2) as usize;

            let result = xx::rand::haiku(&xx::rand::HaikuOptions {
                words,
                separator,
                digits,
            });

            Ok(Value::from(result))
        },
    );
    tera.register_filter(
        "hash_file",
        move |s: &str, args: Kwargs, _: &State| -> TeraResult<Value> {
            let path = Path::new(s);
            track_tera_file(path);
            let mut hash =
                hash::file_hash_blake3(path, None).map_err(|e| tera_err(e.to_string()))?;
            if let Some(len) = args.get::<u64>("len")? {
                hash = hash.chars().take(len as usize).collect();
            }
            Ok(Value::from(hash))
        },
    );
    tera.register_filter(
        "hash",
        move |s: &str, args: Kwargs, _: &State| -> TeraResult<Value> {
            // Get the algorithm, default to sha256
            let algorithm = args.get::<&str>("algorithm")?.unwrap_or("sha256");

            let mut hash = match algorithm {
                "sha256" => hash::hash_sha256_to_str(s),
                "blake3" => hash::hash_blake3_to_str(s),
                _ => return Err(tera_err(format!("unknown hash algorithm: {algorithm}"))),
            };

            if let Some(len) = args.get::<u64>("len")? {
                hash = hash.chars().take(len as usize).collect();
            }
            Ok(Value::from(hash))
        },
    );
    tera.register_filter(
        "absolute",
        move |s: &str, _: Kwargs, _: &State| -> TeraResult<Value> {
            let p = Path::new(s).absolutize()?;
            Ok(Value::from(p.to_string_lossy().to_string()))
        },
    );
    tera.register_filter(
        "canonicalize",
        move |s: &str, _: Kwargs, _: &State| -> TeraResult<Value> {
            let p = dunce::canonicalize(s)?;
            Ok(Value::from(p.to_string_lossy().to_string()))
        },
    );
    // Helper to create path filters that handle empty strings gracefully
    fn path_filter<F>(input: &str, _name: &'static str, f: F) -> TeraResult<Value>
    where
        F: FnOnce(&Path) -> Option<String>,
    {
        if input.is_empty() {
            Ok(Value::from(String::new()))
        } else {
            Ok(Value::from(f(Path::new(input)).unwrap_or_default()))
        }
    }
    tera.register_filter("dirname", move |input: &str, _: Kwargs, _: &State| {
        path_filter(input, "dirname", |p| {
            p.parent().map(|p| p.to_string_lossy().to_string())
        })
    });
    tera.register_filter("basename", move |input: &str, _: Kwargs, _: &State| {
        path_filter(input, "basename", |p| {
            p.file_name().map(|p| p.to_string_lossy().to_string())
        })
    });
    tera.register_filter("extname", move |input: &str, _: Kwargs, _: &State| {
        path_filter(input, "extname", |p| {
            p.extension().map(|p| p.to_string_lossy().to_string())
        })
    });
    tera.register_filter("file_stem", move |input: &str, _: Kwargs, _: &State| {
        path_filter(input, "file_stem", |p| {
            p.file_stem().map(|p| p.to_string_lossy().to_string())
        })
    });
    tera.register_filter(
        "file_size",
        move |s: &str, _: Kwargs, _: &State| -> TeraResult<Value> {
            let p = Path::new(s);
            track_tera_file(p);
            let metadata = p.metadata()?;
            let size = metadata.len();
            Ok(Value::from(size))
        },
    );
    tera.register_filter(
        "last_modified",
        move |s: &str, _: Kwargs, _: &State| -> TeraResult<Value> {
            let p = Path::new(s);
            track_tera_file(p);
            let metadata = p.metadata()?;
            let modified = metadata.modified()?;
            let modified = modified
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|e| tera_err(e.to_string()))?;
            Ok(Value::from(modified.as_secs()))
        },
    );
    tera.register_filter(
        "join_path",
        move |arr: &[Value], _: Kwargs, _: &State| -> TeraResult<Value> {
            arr.iter()
                .map(Value::as_str)
                .collect::<Option<PathBuf>>()
                .ok_or_else(|| tera_err("join_path input must be an array of strings"))
                .map(|p| Value::from(p.to_string_lossy().to_string()))
        },
    );
    tera.register_filter(
        "worktree_slot",
        move |s: &str, _: Kwargs, _: &State| -> TeraResult<Value> {
            Ok(Value::from(crate::git::worktree_slot(Path::new(s))))
        },
    );
    tera.register_filter(
        "worktree_name",
        move |s: &str, args: Kwargs, _: &State| -> TeraResult<Value> {
            let max_length = args
                .get::<usize>("max_length")?
                .unwrap_or(crate::git::WORKTREE_NAME_MAX_LENGTH);
            crate::git::worktree_name(Path::new(s), max_length)
                .map(Value::from)
                .map_err(tera_err)
        },
    );
    tera.register_filter(
        "quote",
        move |s: &str, _: Kwargs, _: &State| -> TeraResult<Value> {
            Ok(Value::from(posix_shell_quote(s)))
        },
    );
    tera.register_filter("as_str", move |value: Value, _: Kwargs, _: &State| {
        warn_tera_v1_filter("tera-v1-as-str", "as_str", "Use `str` instead.");
        value.to_string()
    });
    tera.register_filter("escape", move |s: &str, _: Kwargs, _: &State| {
        warn_tera_v1_filter("tera-v1-escape", "escape", "Use `escape_html` instead.");
        Value::from(escape_html(s))
    });
    tera.register_filter("linebreaksbr", move |s: &str, _: Kwargs, _: &State| {
        warn_tera_v1_filter(
            "tera-v1-linebreaksbr",
            "linebreaksbr",
            "Use `newlines_to_br` instead.",
        );
        Value::from(s.replace("\r\n", "<br>").replace(['\n', '\r'], "<br>"))
    });
    tera.register_filter("addslashes", move |s: &str, _: Kwargs, _: &State| {
        warn_tera_v1_filter(
            "tera-v1-addslashes",
            "addslashes",
            "Use an explicit string replacement instead.",
        );
        Value::from(
            s.replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('\'', "\\'"),
        )
    });
    tera.register_filter(
        "truncate",
        move |s: &str, args: Kwargs, _: &State| -> TeraResult<Value> {
            let length = match args.get::<usize>("length")? {
                Some(length) => length,
                None => {
                    warn_tera_v1_filter(
                        "tera-v1-truncate-default-length",
                        "truncate without length",
                        "Pass `length=...` explicitly.",
                    );
                    255
                }
            };
            let end = args.get::<&str>("end")?.unwrap_or("…");
            match s.char_indices().nth(length) {
                Some((byte_idx, _)) => Ok(Value::from(s[..byte_idx].to_string() + end)),
                None => Ok(Value::from(s)),
            }
        },
    );
    tera.register_filter(
        "indent",
        move |s: &str, args: Kwargs, _: &State| -> TeraResult<Value> {
            let prefix = match args.get::<&str>("prefix")? {
                Some(prefix) => {
                    warn_tera_v1_filter(
                        "tera-v1-indent-prefix",
                        "indent(prefix=...)",
                        "Use `indent(width=...)` instead.",
                    );
                    prefix.to_string()
                }
                None => " ".repeat(args.get::<usize>("width")?.unwrap_or(4).min(1000)),
            };
            let first = args.get::<bool>("first")?.unwrap_or(false);
            let blank = args.get::<bool>("blank")?.unwrap_or(false);
            let mut out = String::with_capacity(s.len() + prefix.len() * 2);
            let mut first_line = true;
            for line in s.lines() {
                if first_line {
                    if first {
                        out.push_str(&prefix);
                    }
                    first_line = false;
                } else {
                    out.push('\n');
                    if blank || !line.is_empty() {
                        out.push_str(&prefix);
                    }
                }
                out.push_str(line);
            }
            if s.ends_with('\n') {
                out.push('\n');
            }
            Ok(Value::from(out))
        },
    );
    tera.register_filter(
        "int",
        move |value: Value, args: Kwargs, _: &State| -> TeraResult<Value> {
            tera_v1_int(value, args)
        },
    );
    tera.register_filter(
        "float",
        move |value: Value, args: Kwargs, _: &State| -> TeraResult<Value> {
            tera_v1_float(value, args)
        },
    );
    tera.register_filter("first", move |value: Value, _: Kwargs, _: &State| {
        if let Some(arr) = value.as_array() {
            if arr.is_empty() {
                warn_tera_v1_filter(
                    "tera-v1-first-empty-string",
                    "first on an empty array",
                    "Tera 2 returns null for empty arrays.",
                );
                Value::from("")
            } else {
                arr[0].clone()
            }
        } else if let Some(s) = value.as_str() {
            Value::from(s.chars().next().map(String::from).unwrap_or_default())
        } else {
            Value::from("")
        }
    });
    tera.register_filter("last", move |value: Value, _: Kwargs, _: &State| {
        if let Some(arr) = value.as_array() {
            if arr.is_empty() {
                warn_tera_v1_filter(
                    "tera-v1-last-empty-string",
                    "last on an empty array",
                    "Tera 2 returns null for empty arrays.",
                );
                Value::from("")
            } else {
                arr[arr.len() - 1].clone()
            }
        } else if let Some(s) = value.as_str() {
            Value::from(s.chars().next_back().map(String::from).unwrap_or_default())
        } else {
            Value::from("")
        }
    });
    tera.register_filter(
        "nth",
        move |arr: &[Value], args: Kwargs, _: &State| -> TeraResult<Value> {
            let n = args.must_get::<usize>("n")?;
            if let Some(value) = arr.get(n) {
                Ok(value.clone())
            } else {
                warn_tera_v1_filter(
                    "tera-v1-nth-empty-string",
                    "nth outside array bounds",
                    "Tera 2 returns null for missing array elements.",
                );
                Ok(Value::from(""))
            }
        },
    );
    tera.register_filter(
        "unique",
        move |arr: &[Value], args: Kwargs, _: &State| -> TeraResult<Value> {
            let case_sensitive = args.get::<bool>("case_sensitive")?.unwrap_or(false);
            if args.get::<bool>("case_sensitive")?.is_some() {
                warn_tera_v1_filter(
                    "tera-v1-unique-case-sensitive",
                    "unique(case_sensitive=...)",
                    "Tera 2 `unique` no longer accepts arguments.",
                );
            }
            let mut out = Vec::new();
            for value in arr {
                let duplicate = out.iter().any(|existing: &Value| {
                    if case_sensitive {
                        existing == value
                    } else {
                        existing.to_string().to_lowercase() == value.to_string().to_lowercase()
                    }
                });
                if !duplicate {
                    out.push(value.clone());
                }
            }
            Ok(Value::from(out))
        },
    );
    tera.register_filter(
        "trim_start_matches",
        move |s: &str, args: Kwargs, _: &State| -> TeraResult<Value> {
            warn_tera_v1_filter(
                "tera-v1-trim-start-matches",
                "trim_start_matches",
                "Use `trim_start(pat=...)` instead.",
            );
            let pat = args.must_get::<&str>("pat")?;
            Ok(Value::from(s.trim_start_matches(pat)))
        },
    );
    tera.register_filter(
        "trim_end_matches",
        move |s: &str, args: Kwargs, _: &State| -> TeraResult<Value> {
            warn_tera_v1_filter(
                "tera-v1-trim-end-matches",
                "trim_end_matches",
                "Use `trim_end(pat=...)` instead.",
            );
            let pat = args.must_get::<&str>("pat")?;
            Ok(Value::from(s.trim_end_matches(pat)))
        },
    );
    tera.register_filter(
        "slice",
        move |arr: &[Value], args: Kwargs, _: &State| -> TeraResult<Value> {
            warn_tera_v1_filter(
                "tera-v1-slice",
                "slice",
                "Use Tera 2 slice syntax like `array[start:end]` instead.",
            );
            let len = arr.len();
            let start = args
                .get::<i64>("start")?
                .map(|start| tera_v1_slice_index(start, len))
                .unwrap_or_default();
            let end = args
                .get::<i64>("end")?
                .map(|end| tera_v1_slice_index(end, len))
                .unwrap_or(len);

            if start >= end {
                Ok(Value::from(Vec::<Value>::new()))
            } else {
                Ok(Value::from(arr[start..end].to_vec()))
            }
        },
    );
    tera.register_filter(
        "concat",
        move |arr: &[Value], args: Kwargs, _: &State| -> TeraResult<Value> {
            warn_tera_v1_filter(
                "tera-v1-concat",
                "concat",
                "Use Tera 2 spread syntax instead.",
            );
            let mut out = arr.to_vec();
            let value = args.must_get::<Value>("with")?;
            if let Some(values) = value.as_array() {
                out.extend_from_slice(values);
            } else {
                out.push(value);
            }
            Ok(Value::from(out))
        },
    );
    tera.register_filter(
        "map",
        move |arr: &[Value], args: Kwargs, _: &State| -> TeraResult<Value> {
            warn_tera_v1_filter(
                "tera-v1-map",
                "map",
                "Use Tera 2 list comprehension instead.",
            );
            let attribute = args.must_get::<&str>("attribute")?;
            Ok(Value::from(
                arr.iter()
                    .filter_map(|v| v.get_from_path(attribute))
                    .filter(|v| !v.is_none())
                    .cloned()
                    .collect::<Vec<_>>(),
            ))
        },
    );
    tera.register_filter(
        "filter",
        move |arr: &[Value], args: Kwargs, _: &State| -> TeraResult<Value> {
            warn_tera_v1_filter(
                "tera-v1-filter",
                "filter",
                "Use Tera 2 list comprehension instead.",
            );
            let attribute = args.must_get::<&str>("attribute")?;
            let expected = args.get::<Value>("value")?;
            Ok(Value::from(
                arr.iter()
                    .filter(|v| {
                        let Some(actual) = v.get_from_path(attribute) else {
                            return false;
                        };
                        match &expected {
                            Some(expected) => actual == expected,
                            None => tera_v1_truthy(actual),
                        }
                    })
                    .cloned()
                    .collect::<Vec<_>>(),
            ))
        },
    );
    tera.register_filter("kebabcase", move |s: &str, _: Kwargs, _: &State| {
        Value::from(s.to_kebab_case())
    });
    tera.register_filter("lowercamelcase", move |s: &str, _: Kwargs, _: &State| {
        Value::from(s.to_lower_camel_case())
    });
    tera.register_filter("shoutykebabcase", move |s: &str, _: Kwargs, _: &State| {
        Value::from(s.to_shouty_kebab_case())
    });
    tera.register_filter("shoutysnakecase", move |s: &str, _: Kwargs, _: &State| {
        Value::from(s.to_shouty_snake_case())
    });
    tera.register_filter("snakecase", move |s: &str, _: Kwargs, _: &State| {
        Value::from(s.to_snake_case())
    });
    tera.register_filter("uppercamelcase", move |s: &str, _: Kwargs, _: &State| {
        Value::from(s.to_upper_camel_case())
    });
    tera.register_test("dir", move |s: &str, _: Kwargs, _: &State| {
        Path::new(s).is_dir()
    });
    tera.register_test("file", move |s: &str, _: Kwargs, _: &State| {
        Path::new(s).is_file()
    });
    tera.register_test("exists", move |s: &str, _: Kwargs, _: &State| {
        Path::new(s).exists()
    });
    tera.register_test("object", move |value: &Value, _: Kwargs, _: &State| {
        warn_tera_v1_filter("tera-v1-object-test", "object test", "Use `map` instead.");
        value.is_map()
    });
    tera.register_test(
        "divisibleby",
        move |value: Value, args: Kwargs, _: &State| -> TeraResult<bool> {
            warn_tera_v1_filter(
                "tera-v1-divisibleby-test",
                "divisibleby test",
                "Use `divisible_by` instead.",
            );
            let divisor = args.must_get::<i128>("divisor")?;
            if divisor == 0 {
                return Ok(false);
            }
            let value = value
                .as_number()
                .and_then(|n| n.as_integer())
                .ok_or_else(|| tera_err("divisibleby test expects an integer"))?;
            Ok(value.checked_rem_euclid(divisor).is_some_and(|r| r == 0))
        },
    );
    tera.register_test(
        "semver_matching",
        move |version: &str, args: Kwargs, _: &State| -> TeraResult<bool> {
            let requirement = args.must_get::<&str>("requirement")?;
            let requirement = Requirement::new(requirement).ok_or_else(|| {
                tera_err(format!(
                    "semver_matching requirement is invalid: {requirement}"
                ))
            })?;
            let version = Versioning::new(version).ok_or_else(|| {
                tera_err(format!("semver_matching version is invalid: {version}"))
            })?;
            let result = requirement.matches(&version);
            Ok(result)
        },
    );

    // Tera 2 keeps helpers that require additional dependencies in tera-contrib.
    // Register the complete contrib set so all mise templates see the same helpers.
    tera.register_filter("b64_encode", tera_contrib::base64::b64_encode);
    tera.register_filter("b64_decode", tera_contrib::base64::b64_decode);
    tera.register_function("now", tera_contrib::dates::now);
    tera.register_filter("date", tera_contrib::dates::date);
    tera.register_test("before", tera_contrib::dates::is_before);
    tera.register_test("after", tera_contrib::dates::is_after);
    tera.register_filter(
        "filesize_format",
        tera_contrib::filesize_format::filesize_format,
    );
    tera.register_filter(
        "filesizeformat",
        tera_contrib::filesize_format::filesize_format,
    );
    tera.register_filter("format", tera_contrib::format::format);
    tera.register_filter("json_encode", tera_contrib::json::json_encode);
    tera.register_function("get_random", tera_contrib::rand::get_random);
    tera.register_filter("shuffle", tera_contrib::rand::shuffle);
    tera.register_filter("striptags", tera_contrib::regex::striptags);
    tera.register_filter("spaceless", tera_contrib::regex::spaceless);
    tera.register_filter(
        "regex_replace",
        tera_contrib::regex::RegexReplace::default(),
    );
    tera.register_test("matching", tera_contrib::regex::Matching::default());
    tera.register_filter("slug", tera_contrib::slug::slug);
    tera.register_filter("slugify", tera_contrib::slug::slug);
    tera.register_filter("urlencode", tera_contrib::urlencode::urlencode);
    tera.register_filter(
        "urlencode_strict",
        tera_contrib::urlencode::urlencode_strict,
    );

    tera
});

fn tera_get_env(env: EnvMap) -> impl Fn(Kwargs, &State) -> TeraResult<Value> {
    move |args: Kwargs, _: &State| -> TeraResult<Value> {
        let name = args.must_get::<&str>("name")?;
        if let Some(value) = env.get(name) {
            return Ok(Value::from(value.clone()));
        }
        if let Some(default) = args.get::<&str>("default")? {
            return Ok(Value::from(default));
        }
        Err(tera_err(format!("Environment variable `{name}` not found")))
    }
}

static TERA1: Lazy<tera1::Tera> = Lazy::new(|| {
    let mut tera = tera1::Tera::default();
    // Replace Tera v1's built-in get_env(), which reads the live process
    // environment and would leak inherited secrets, with the filtered lookup.
    tera.register_function("get_env", tera1_get_env(env::PRISTINE_ENV.clone()));
    tera.register_function("arch", tera1_host_fn(host_arch_name));
    tera.register_function("os", tera1_host_fn(|| env::consts::OS));
    tera.register_function("libc", tera1_variant_fn(host_libc_name));
    tera.register_function("avx2", tera1_variant_fn(host_avx2_name));
    tera.register_function("os_family", move |_: &HashMap<String, JsonValue>| {
        Ok(json!(env::consts::FAMILY))
    });
    tera.register_function("num_cpus", move |_: &HashMap<String, JsonValue>| {
        Ok(json!(num_cpus::get().to_string()))
    });
    tera.register_function("choice", move |args: &HashMap<String, JsonValue>| {
        let n = json_arg(args, "n")?
            .as_u64()
            .ok_or_else(|| tera1_err("choice n must be an integer"))?;
        let alphabet = json_str_arg(args, "alphabet")?
            .chars()
            .collect::<Vec<char>>();
        if alphabet.is_empty() {
            return Err(tera1_err("choice alphabet must not be empty"));
        }
        let mut rng = rand::rng();
        let result: String = (0..n)
            .map(|_| *alphabet.choose(&mut rng).expect("alphabet non-empty"))
            .collect();
        Ok(json!(result))
    });
    tera.register_function("haiku", move |args: &HashMap<String, JsonValue>| {
        let words = args
            .get("words")
            .and_then(JsonValue::as_u64)
            .unwrap_or(2)
            .max(1) as usize;
        let separator = args
            .get("separator")
            .and_then(JsonValue::as_str)
            .unwrap_or("-");
        let digits = args.get("digits").and_then(JsonValue::as_u64).unwrap_or(2) as usize;
        Ok(json!(xx::rand::haiku(&xx::rand::HaikuOptions {
            words,
            separator,
            digits,
        })))
    });

    tera.register_filter(
        "hash_file",
        move |value: &JsonValue, args: &HashMap<String, JsonValue>| {
            let path = Path::new(json_path(value)?);
            track_tera_file(path);
            let mut hash =
                hash::file_hash_blake3(path, None).map_err(|e| tera1_err(e.to_string()))?;
            if let Some(len) = args.get("len").and_then(JsonValue::as_u64) {
                hash = hash.chars().take(len as usize).collect();
            }
            Ok(json!(hash))
        },
    );
    tera.register_filter(
        "hash",
        move |value: &JsonValue, args: &HashMap<String, JsonValue>| {
            let s = json_path(value)?;
            let algorithm = args
                .get("algorithm")
                .and_then(JsonValue::as_str)
                .unwrap_or("sha256");
            let mut hash = match algorithm {
                "sha256" => hash::hash_sha256_to_str(s),
                "blake3" => hash::hash_blake3_to_str(s),
                _ => return Err(tera1_err(format!("unknown hash algorithm: {algorithm}"))),
            };
            if let Some(len) = args.get("len").and_then(JsonValue::as_u64) {
                hash = hash.chars().take(len as usize).collect();
            }
            Ok(json!(hash))
        },
    );
    tera.register_filter(
        "absolute",
        tera1_path_filter(|p| Ok(p.absolutize()?.to_path_buf())),
    );
    tera.register_filter(
        "canonicalize",
        tera1_path_filter(|p| dunce::canonicalize(p)),
    );
    tera.register_filter(
        "worktree_slot",
        move |value: &JsonValue, _: &HashMap<String, JsonValue>| {
            let p = Path::new(json_path(value)?);
            Ok(json!(crate::git::worktree_slot(p)))
        },
    );
    tera.register_filter(
        "worktree_name",
        move |value: &JsonValue, args: &HashMap<String, JsonValue>| {
            let p = Path::new(json_path(value)?);
            let max_length = match args.get("max_length") {
                Some(length) => length
                    .as_u64()
                    .and_then(|length| usize::try_from(length).ok())
                    .ok_or_else(|| tera1_err("max_length must be a positive integer"))?,
                None => crate::git::WORKTREE_NAME_MAX_LENGTH,
            };
            crate::git::worktree_name(p, max_length)
                .map(|name| json!(name))
                .map_err(tera1_err)
        },
    );
    tera.register_filter(
        "dirname",
        move |value: &JsonValue, _: &HashMap<String, JsonValue>| {
            let p = Path::new(json_path(value)?);
            Ok(json!(
                p.parent()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_default()
            ))
        },
    );
    tera.register_filter(
        "basename",
        move |value: &JsonValue, _: &HashMap<String, JsonValue>| {
            let p = Path::new(json_path(value)?);
            Ok(json!(
                p.file_name()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_default()
            ))
        },
    );
    tera.register_filter(
        "extname",
        move |value: &JsonValue, _: &HashMap<String, JsonValue>| {
            let p = Path::new(json_path(value)?);
            Ok(json!(
                p.extension()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_default()
            ))
        },
    );
    tera.register_filter(
        "file_stem",
        move |value: &JsonValue, _: &HashMap<String, JsonValue>| {
            let p = Path::new(json_path(value)?);
            Ok(json!(
                p.file_stem()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_default()
            ))
        },
    );
    tera.register_filter(
        "file_size",
        move |value: &JsonValue, _: &HashMap<String, JsonValue>| {
            let path = Path::new(json_path(value)?);
            track_tera_file(path);
            Ok(json!(
                path.metadata().map_err(|e| tera1_err(e.to_string()))?.len()
            ))
        },
    );
    // Override v1's builtins, which drop `pat` silently. See tera1_trim_filter.
    tera.register_filter("trim_start", tera1_trim_filter(TrimSide::Start));
    tera.register_filter("trim_end", tera1_trim_filter(TrimSide::End));
    tera.register_filter(
        "last_modified",
        move |value: &JsonValue, _: &HashMap<String, JsonValue>| {
            let path = Path::new(json_path(value)?);
            track_tera_file(path);
            Ok(json!(
                path.metadata()
                    .map_err(|e| tera1_err(e.to_string()))?
                    .modified()
                    .map_err(|e| tera1_err(e.to_string()))?
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_err(|e| tera1_err(e.to_string()))?
                    .as_secs()
            ))
        },
    );
    tera.register_filter(
        "join_path",
        move |value: &JsonValue, _: &HashMap<String, JsonValue>| {
            let arr = value
                .as_array()
                .ok_or_else(|| tera1_err("join_path input must be an array of strings"))?;
            let mut path = PathBuf::new();
            for value in arr {
                path.push(
                    value
                        .as_str()
                        .ok_or_else(|| tera1_err("join_path input must be an array of strings"))?,
                );
            }
            Ok(json!(path.to_string_lossy().to_string()))
        },
    );
    tera.register_filter(
        "quote",
        move |value: &JsonValue, _: &HashMap<String, JsonValue>| {
            Ok(json!(posix_shell_quote(json_path(value)?)))
        },
    );
    tera.register_filter("kebabcase", tera1_string_filter(|s| s.to_kebab_case()));
    tera.register_filter(
        "lowercamelcase",
        tera1_string_filter(|s| s.to_lower_camel_case()),
    );
    tera.register_filter(
        "shoutykebabcase",
        tera1_string_filter(|s| s.to_shouty_kebab_case()),
    );
    tera.register_filter(
        "shoutysnakecase",
        tera1_string_filter(|s| s.to_shouty_snake_case()),
    );
    tera.register_filter("snakecase", tera1_string_filter(|s| s.to_snake_case()));
    tera.register_filter(
        "uppercamelcase",
        tera1_string_filter(|s| s.to_upper_camel_case()),
    );

    tera.register_tester("dir", move |value: Option<&JsonValue>, _: &[JsonValue]| {
        Ok(value
            .and_then(JsonValue::as_str)
            .is_some_and(|s| Path::new(s).is_dir()))
    });
    tera.register_tester("file", move |value: Option<&JsonValue>, _: &[JsonValue]| {
        Ok(value
            .and_then(JsonValue::as_str)
            .is_some_and(|s| Path::new(s).is_file()))
    });
    tera.register_tester(
        "exists",
        move |value: Option<&JsonValue>, _: &[JsonValue]| {
            Ok(value
                .and_then(JsonValue::as_str)
                .is_some_and(|s| Path::new(s).exists()))
        },
    );
    tera.register_tester(
        "semver_matching",
        move |value: Option<&JsonValue>, args: &[JsonValue]| {
            let version = value
                .and_then(JsonValue::as_str)
                .ok_or_else(|| tera1_err("semver_matching value must be a string"))?;
            let requirement = args
                .first()
                .and_then(JsonValue::as_str)
                .ok_or_else(|| tera1_err("semver_matching requirement must be a string"))?;
            let requirement = Requirement::new(requirement).ok_or_else(|| {
                tera1_err(format!(
                    "semver_matching requirement is invalid: {requirement}"
                ))
            })?;
            let version = Versioning::new(version).ok_or_else(|| {
                tera1_err(format!("semver_matching version is invalid: {version}"))
            })?;
            Ok(requirement.matches(&version))
        },
    );

    tera
});

/// The libc of the host as `libc()` reports it: `musl` or `gnu`.
fn host_libc_name() -> String {
    match crate::platform::Platform::current().libc() {
        Some("musl") => "musl",
        _ => "gnu",
    }
    .to_string()
}

/// Whether the host CPU has AVX2, as `avx2()` reports it: `yes` or `no`.
/// Only x86-64 can lack it, so every other CPU reports `yes`.
fn host_avx2_name() -> String {
    let avx2 = crate::platform::host_has_avx2();
    if avx2 { "yes" } else { "no" }.to_string()
}

/// The `libc()` and `avx2()` values of a lock target, from its platform
/// qualifier (`musl`, `baseline`, `musl-baseline`).
fn target_libc_name(qualifier: Option<&str>) -> String {
    let musl = qualifier.is_some_and(|q| q.split('-').any(|part| part == "musl"));
    if musl { "musl" } else { "gnu" }.to_string()
}

fn target_avx2_name(qualifier: Option<&str>) -> String {
    let baseline = qualifier.is_some_and(|q| q.split('-').any(|part| part == "baseline"));
    if baseline { "no" } else { "yes" }.to_string()
}

fn tera2_variant_fn(
    value: impl Fn() -> String + Send + Sync + 'static,
) -> impl Fn(Kwargs, &State) -> TeraResult<Value> + Send + Sync + 'static {
    move |args: Kwargs, _: &State| -> TeraResult<Value> {
        let value = value();
        if let Some(remapped) = args.get::<&str>(&value)? {
            return Ok(Value::from(remapped));
        }
        Ok(Value::from(value))
    }
}

fn tera1_variant_fn(
    value: impl Fn() -> String + Send + Sync + 'static,
) -> impl Fn(&HashMap<String, JsonValue>) -> tera1::Result<JsonValue> + Send + Sync + 'static {
    move |args| {
        let value = value();
        Ok(args
            .get(&value)
            .and_then(JsonValue::as_str)
            .map_or_else(|| json!(value), |remapped| json!(remapped)))
    }
}

fn host_arch_name() -> &'static str {
    if cfg!(target_arch = "x86_64") {
        "x64"
    } else if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        env::consts::ARCH
    }
}

fn tera1_host_fn(
    default: fn() -> &'static str,
) -> impl Fn(&HashMap<String, JsonValue>) -> tera1::Result<JsonValue> {
    move |args| {
        let value = default();
        Ok(args
            .get(value)
            .and_then(JsonValue::as_str)
            .map_or_else(|| json!(value), |remapped| json!(remapped)))
    }
}

fn tera1_string_filter(
    f: fn(&str) -> String,
) -> impl Fn(&JsonValue, &HashMap<String, JsonValue>) -> tera1::Result<JsonValue> {
    move |value, _| Ok(json!(f(json_path(value)?)))
}

fn tera1_path_filter(
    f: fn(&Path) -> std::io::Result<PathBuf>,
) -> impl Fn(&JsonValue, &HashMap<String, JsonValue>) -> tera1::Result<JsonValue> {
    move |value, _| {
        let p = f(Path::new(json_path(value)?)).map_err(|e| tera1_err(e.to_string()))?;
        Ok(json!(p.to_string_lossy().to_string()))
    }
}

#[derive(Clone, Copy)]
enum TrimSide {
    Start,
    End,
}

/// Tera v2 accepts an optional `pat` on `trim_start`/`trim_end`, and that is the
/// spelling mise recommends — `trim_start_matches`/`trim_end_matches` are only
/// registered on v2 as deprecated aliases pointing at it. v1's builtins take no
/// `pat` and ignore it silently, so a template written the recommended way
/// becomes a no-op under `tera_v1` rather than failing loudly. Registry entries
/// depend on it (azd, clickhouse, magika).
///
/// Without `pat` this keeps v1's existing whitespace-trimming behavior.
fn tera1_trim_filter(
    side: TrimSide,
) -> impl Fn(&JsonValue, &HashMap<String, JsonValue>) -> tera1::Result<JsonValue> {
    move |value, args| {
        let s = value
            .as_str()
            .ok_or_else(|| tera1_err("trim filters expect a string"))?;
        let trimmed = match (args.get("pat").and_then(JsonValue::as_str), side) {
            (Some(pat), TrimSide::Start) => s.trim_start_matches(pat),
            (Some(pat), TrimSide::End) => s.trim_end_matches(pat),
            (None, TrimSide::Start) => s.trim_start(),
            (None, TrimSide::End) => s.trim_end(),
        };
        Ok(json!(trimmed))
    }
}

pub fn get_tera_v2(dir: Option<&Path>) -> Tera {
    let mut tera = TERA.clone();
    let dir = dir.map(PathBuf::from);
    if Settings::get().safe {
        disable_in_safe_mode(&mut tera);
    } else {
        tera.register_function("exec", tera_exec(dir.clone(), env::PRISTINE_ENV.clone()));
        tera.register_function("read_file", tera_read_file(dir.clone()));
        for (name, format) in STRUCTURED_FORMATS {
            tera.register_function(name, tera_read_structured(name, format, dir.clone()));
        }
    }
    tera
}

fn get_tera_v1(dir: Option<&Path>) -> tera1::Tera {
    let mut tera = TERA1.clone();
    let dir = dir.map(PathBuf::from);
    if Settings::get().safe {
        disable_in_safe_mode_v1(&mut tera);
    } else {
        tera.register_function("exec", tera1_exec(dir.clone(), env::PRISTINE_ENV.clone()));
        tera.register_function("read_file", tera1_read_file(dir.clone()));
        for (name, format) in STRUCTURED_FORMATS {
            tera.register_function(name, tera1_read_structured(name, format, dir.clone()));
        }
    }
    tera
}

/// What safe mode takes away from templates: running commands, and reading the
/// operator's environment (see also [`safe_context`]) or files. The filters only
/// reveal a file's digest, size or age, or whether a directory is in a linked
/// worktree, but that is enough to confirm a guess about a path outside the
/// project, and reading `/dev/zero` never ends.
const SAFE_DISABLED_FUNCTIONS: [&str; 3] = ["exec", "read_file", "get_env"];
const SAFE_DISABLED_FILTERS: [&str; 6] = [
    "hash_file",
    "file_size",
    "last_modified",
    "canonicalize",
    "worktree_slot",
    "worktree_name",
];
/// The tests that ask whether a path exists, which would let a template probe
/// files outside the project.
const SAFE_DISABLED_TESTS: [&str; 3] = ["dir", "file", "exists"];

fn disable_in_safe_mode(tera: &mut Tera) {
    let structured = STRUCTURED_FORMATS.iter().map(|(name, _)| *name);
    for name in SAFE_DISABLED_FUNCTIONS.into_iter().chain(structured) {
        tera.register_function(name, safe_disabled_fn(name));
    }
    for name in SAFE_DISABLED_FILTERS {
        tera.register_filter(name, safe_disabled_filter(name));
    }
    for name in SAFE_DISABLED_TESTS {
        tera.register_test(name, safe_disabled_test(name));
    }
}

fn disable_in_safe_mode_v1(tera: &mut tera1::Tera) {
    let structured = STRUCTURED_FORMATS.iter().map(|(name, _)| *name);
    for name in SAFE_DISABLED_FUNCTIONS.into_iter().chain(structured) {
        tera.register_function(name, safe_disabled_fn_v1(name));
    }
    for name in SAFE_DISABLED_FILTERS {
        tera.register_filter(name, safe_disabled_filter_v1(name));
    }
    for name in SAFE_DISABLED_TESTS {
        tera.register_tester(name, safe_disabled_test_v1(name));
    }
}

fn safe_disabled_test(name: &'static str) -> impl Fn(Value, Kwargs, &State) -> TeraResult<bool> {
    move |_: Value, _: Kwargs, _: &State| -> TeraResult<bool> {
        Err(tera_err(format!(
            "the {name} test is disabled in safe mode (MISE_SAFE=1)"
        )))
    }
}

fn safe_disabled_test_v1(
    name: &'static str,
) -> impl Fn(Option<&JsonValue>, &[JsonValue]) -> tera1::Result<bool> {
    move |_: Option<&JsonValue>, _: &[JsonValue]| -> tera1::Result<bool> {
        Err(tera1_err(format!(
            "the {name} test is disabled in safe mode (MISE_SAFE=1)"
        )))
    }
}

fn safe_disabled_filter(name: &'static str) -> impl Fn(Value, Kwargs, &State) -> TeraResult<Value> {
    move |_: Value, _: Kwargs, _: &State| -> TeraResult<Value> {
        Err(tera_err(format!(
            "the {name} filter is disabled in safe mode (MISE_SAFE=1)"
        )))
    }
}

fn safe_disabled_filter_v1(
    name: &'static str,
) -> impl Fn(&JsonValue, &HashMap<String, JsonValue>) -> tera1::Result<JsonValue> {
    move |_: &JsonValue, _: &HashMap<String, JsonValue>| -> tera1::Result<JsonValue> {
        Err(tera1_err(format!(
            "the {name} filter is disabled in safe mode (MISE_SAFE=1)"
        )))
    }
}

/// Replacement for template functions that must not run in safe mode. Kept
/// registered (rather than absent) so templates fail with a safe-mode error
/// instead of a confusing "function not found".
fn safe_disabled_fn(name: &'static str) -> impl Fn(Kwargs, &State) -> TeraResult<Value> {
    move |_args: Kwargs, _: &State| -> TeraResult<Value> {
        Err(tera_err(format!(
            "{name}() is disabled in safe mode (MISE_SAFE=1)"
        )))
    }
}

fn safe_disabled_fn_v1(
    name: &'static str,
) -> impl Fn(&HashMap<String, JsonValue>) -> tera1::Result<JsonValue> {
    move |_args: &HashMap<String, JsonValue>| -> tera1::Result<JsonValue> {
        Err(tera1_err(format!(
            "{name}() is disabled in safe mode (MISE_SAFE=1)"
        )))
    }
}

/// Returns a Tera instance for use during early initialization (miserc loading).
/// This is a plain clone of the global `TERA` static. `exec` and `read_file` are absent
/// because they are only registered in [`get_tera`], not in `TERA` itself — so they
/// cannot accidentally become available here if `TERA` changes in the future. This also
/// intentionally ignores `tera_v1`, since Settings are not fully loaded at this stage.
/// In safe mode it also refuses what [`get_tera`] refuses there, such as `get_env()`.
pub fn get_miserc_tera() -> TeraEngine {
    let mut tera = TERA.clone();
    if safe_mode() {
        disable_in_safe_mode(&mut tera);
    }
    TeraEngine::V2(Box::new(tera))
}

/// Returns a renderer without mise's custom template functions or filters.
/// Unlike [`get_miserc_tera`], this respects the configured Tera version.
pub fn get_empty_tera() -> TeraEngine {
    if use_tera_v1() {
        TeraEngine::V1(Box::default())
    } else {
        TeraEngine::V2(Box::default())
    }
}

pub fn get_tera(dir: Option<&Path>) -> TeraEngine {
    if use_tera_v1() {
        TeraEngine::V1(Box::new(get_tera_v1(dir)))
    } else {
        TeraEngine::V2(Box::new(get_tera_v2(dir)))
    }
}

/// Why a template of [`get_tera_for_oci`] cannot read files.
const OCI_FILE_MESSAGE: &str = "host file access is disabled for OCI dotfile templates";

/// Returns the normal mise renderer without access to the host environment or
/// command execution. OCI dotfile templates use this to avoid persisting
/// ambient credentials in publishable image layers.
pub fn get_tera_for_oci(dir: Option<&Path>) -> TeraEngine {
    const ENV_MESSAGE: &str = "environment access is disabled for OCI dotfile templates";
    if use_tera_v1() {
        let mut tera = get_tera_v1(dir);
        tera.register_function("get_env", move |_: &HashMap<String, JsonValue>| {
            Err(tera1_err(ENV_MESSAGE))
        });
        tera.register_function("exec", move |_: &HashMap<String, JsonValue>| {
            Err(tera1_err(ENV_MESSAGE))
        });
        tera.register_function("read_file", move |_: &HashMap<String, JsonValue>| {
            Err(tera1_err(OCI_FILE_MESSAGE))
        });
        for (name, _) in STRUCTURED_FORMATS {
            tera.register_function(name, move |_: &HashMap<String, JsonValue>| {
                Err(tera1_err(OCI_FILE_MESSAGE))
            });
        }
        TeraEngine::V1(Box::new(tera))
    } else {
        let mut tera = get_tera_v2(dir);
        tera.register_function(
            "get_env",
            move |_: Kwargs, _: &State| -> TeraResult<Value> { Err(tera_err(ENV_MESSAGE)) },
        );
        tera.register_function("exec", move |_: Kwargs, _: &State| -> TeraResult<Value> {
            Err(tera_err(ENV_MESSAGE))
        });
        tera.register_function(
            "read_file",
            move |_: Kwargs, _: &State| -> TeraResult<Value> { Err(tera_err(OCI_FILE_MESSAGE)) },
        );
        for (name, _) in STRUCTURED_FORMATS {
            tera.register_function(name, move |_: Kwargs, _: &State| -> TeraResult<Value> {
                Err(tera_err(OCI_FILE_MESSAGE))
            });
        }
        TeraEngine::V2(Box::new(tera))
    }
}

/// Returns the normal mise renderer with command execution disabled, for values
/// that must render the same however they are reached.
///
/// `[bootstrap]` resource values use this: `status`, `plan`, `apply --dry-run`,
/// and `apply` all render the same declaration, so letting one of them shell
/// out would either give a read-only command side effects or make the preview
/// disagree with what is written.
pub fn get_tera_without_exec(dir: Option<&Path>) -> TeraEngine {
    renderer_without_exec(
        dir,
        "exec() is not available in [bootstrap] resource values",
    )
}

/// Upgrade discovery can print commands before a pull request is prepared.
/// Neither get_env nor child processes should have access to the original environment.
pub fn get_tera_for_deps_upgrade(dir: Option<&Path>, env: EnvMap) -> TeraEngine {
    let mut engine = renderer_without_exec(
        dir,
        "exec() is not available in dependency upgrade templates",
    );
    match &mut engine {
        TeraEngine::V1(tera) => tera.register_function("get_env", tera1_get_env(env)),
        TeraEngine::V2(tera) => tera.register_function("get_env", tera_get_env(env)),
    }
    engine
}

fn renderer_without_exec(dir: Option<&Path>, message: &'static str) -> TeraEngine {
    if use_tera_v1() {
        let mut tera = get_tera_v1(dir);
        tera.register_function("exec", move |_: &HashMap<String, JsonValue>| {
            Err(tera1_err(message))
        });
        TeraEngine::V1(Box::new(tera))
    } else {
        let mut tera = get_tera_v2(dir);
        tera.register_function("exec", move |_: Kwargs, _: &State| -> TeraResult<Value> {
            Err(tera_err(message))
        });
        TeraEngine::V2(Box::new(tera))
    }
}

/// Returns the normal mise renderer for a command cmd.exe will read, whose
/// `quote` filter quotes for cmd rather than a POSIX shell.
pub fn get_tera_for_cmd(dir: Option<&Path>) -> TeraEngine {
    if use_tera_v1() {
        quote_for_cmd(TeraEngine::V1(Box::new(get_tera_v1(dir))))
    } else {
        quote_for_cmd(TeraEngine::V2(Box::new(get_tera_v2(dir))))
    }
}

fn quote_for_cmd(mut engine: TeraEngine) -> TeraEngine {
    match &mut engine {
        TeraEngine::V1(tera) => tera.register_filter(
            "quote",
            move |value: &JsonValue, _: &HashMap<String, JsonValue>| {
                Ok(json!(crate::path::escape_arg_for_cmd_line(json_path(
                    value
                )?)))
            },
        ),
        TeraEngine::V2(tera) => tera.register_filter(
            "quote",
            move |s: &str, _: Kwargs, _: &State| -> TeraResult<Value> {
                Ok(Value::from(crate::path::escape_arg_for_cmd_line(s)))
            },
        ),
    }
    engine
}

/// What a dry run makes of a template. See [`render_for_dry_run`].
#[derive(Debug)]
pub enum DryRunRender {
    /// The template rendered with the values the dry run could compute.
    Rendered(String),
    /// The template failed to render, and the failure may come from what a
    /// dry run leaves out: it called `exec()`, or a var was left unresolved.
    /// A real run decides; the dry run shows the template as written.
    Unrendered(tera::Error),
    /// The template failed to render with nothing unresolved and no `exec()`
    /// call, so a real run fails the same way.
    Failed(tera::Error),
}

/// Renders `input` for a dry run.
///
/// This never calls exec() and never substitutes made-up values. The config a
/// dry run starts from is loaded as for any other command, exec() in its
/// `[vars]` and `[env]` included, so those vars are in `context`. Hooks, and
/// vars of config the dry run only simulates, are rendered with the values it
/// could compute; simulated vars that need exec() (directly or through another
/// var) are left undefined. If that render succeeds, the preview shows it. If
/// it fails and the dry run left any var unresolved or the template called
/// exec(), the hook is shown unrendered with a note that includes the render error, and
/// the dry run continues. If it fails with nothing unresolved and no exec()
/// call, it is an error, as in a real run. While any var is unresolved, a
/// template that uses the `vars` map as a whole rather than one entry at a
/// time (`vars | json_encode`, `{% for k, v in vars %}`, `{% set v = vars %}`)
/// is also shown unrendered, since it would render without the vars the dry
/// run could not compute.
///
/// `context` holds the values the dry run computed, and `unresolved` names
/// the vars it left out. Known limitation: a template that tolerates an
/// undefined var (`default`, `is defined`) renders its fallback in the
/// preview.
pub fn render_for_dry_run(
    dir: Option<&Path>,
    input: &str,
    context: &Context,
    unresolved: &IndexSet<String>,
) -> DryRunRender {
    if !unresolved.is_empty() && reads_whole_vars_map(input) {
        let names = unresolved.iter().map(String::as_str).collect::<Vec<_>>();
        return DryRunRender::Unrendered(tera_err(format!(
            "the template reads the whole vars map, which leaves out vars the dry run could not compute: {}",
            names.join(", ")
        )));
    }
    let reached_exec = Arc::new(AtomicBool::new(false));
    let mut tera = dry_run_tera(dir, reached_exec.clone());
    match render_str(&mut tera, input, context) {
        Ok(out) => DryRunRender::Rendered(out),
        Err(err) if reached_exec.load(Ordering::Relaxed) || !unresolved.is_empty() => {
            DryRunRender::Unrendered(err)
        }
        Err(err) => DryRunRender::Failed(err),
    }
}

/// Whether `input` may use the `vars` map as a whole: pass it to a filter or
/// function, iterate, spread, assign or test it, rather than read one entry
/// with `vars.NAME` or `vars[...]`.
///
/// This deliberately does not parse the template. Any `vars` identifier that is
/// not followed by `.` or `[` counts, wherever it appears: in a tag, a string,
/// a comment, a `{% raw %}` block or plain text. Skipping any of those would
/// need Tera's own parser to get right, and a miss renders a preview without
/// the unresolved vars, while a false positive only shows it unrendered.
fn reads_whole_vars_map(input: &str) -> bool {
    vars_identifiers(input).any(|rest| !rest.trim_start().starts_with(['.', '[']))
}

/// What follows each `vars` identifier in `code`, other than an attribute such
/// as `x.vars`.
fn vars_identifiers(code: &str) -> impl Iterator<Item = &str> {
    let is_ident = |c: char| c.is_ascii_alphanumeric() || c == '_';
    code.match_indices("vars").filter_map(move |(start, name)| {
        let (before, after) = (&code[..start], &code[start + name.len()..]);
        // `...vars` spreads the whole map
        let attribute = before.ends_with('.') && !before.ends_with("...");
        let part = before.ends_with(is_ident) || after.starts_with(is_ident);
        (!attribute && !part).then_some(after)
    })
}

/// Whether a `{{ }}` or `{% %}` tag of `template` may read `vars`. Plain text,
/// comments and `{% raw %}` blocks are not code. A `vars` in a string literal of
/// a tag counts too: a false positive only makes a caller stricter.
pub fn template_may_read_vars(template: &str) -> bool {
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        rest = &rest[start..];
        if let Some(end) = raw_block_end(rest) {
            rest = &rest[end..];
            continue;
        }
        let close = match rest.as_bytes().get(1) {
            Some(b'{') => "}}",
            Some(b'%') => "%}",
            Some(b'#') => "#}",
            _ => {
                rest = &rest[1..];
                continue;
            }
        };
        // a tag with no closer runs to the end
        let end = template_tag_end(rest, close).unwrap_or(rest.len());
        if close != "#}" && vars_identifiers(&rest[..end]).next().is_some() {
            return true;
        }
        rest = &rest[end..];
    }
    false
}

/// The messages of `err` and its sources joined with `: `, since a Tera
/// error's `Display` leaves out the sources that say what went wrong.
pub fn error_chain(err: &tera::Error) -> String {
    let mut chain = vec![err.to_string()];
    let mut source = std::error::Error::source(err);
    while let Some(err) = source {
        chain.push(err.to_string());
        source = err.source();
    }
    chain.dedup();
    chain.join(": ")
}

/// The normal mise renderer with command execution disabled. A call to
/// `exec()` fails and sets `reached_exec`.
fn dry_run_tera(dir: Option<&Path>, reached_exec: Arc<AtomicBool>) -> TeraEngine {
    if use_tera_v1() {
        let mut tera = get_tera_v1(dir);
        tera.register_function("exec", dry_run_disabled_fn_v1("exec", reached_exec));
        TeraEngine::V1(Box::new(tera))
    } else {
        let mut tera = get_tera_v2(dir);
        tera.register_function("exec", dry_run_disabled_fn("exec", reached_exec));
        TeraEngine::V2(Box::new(tera))
    }
}

fn dry_run_disabled_fn(
    name: &'static str,
    reached: Arc<AtomicBool>,
) -> impl Fn(Kwargs, &State) -> TeraResult<Value> {
    move |_args: Kwargs, _: &State| -> TeraResult<Value> {
        reached.store(true, Ordering::Relaxed);
        Err(tera_err(format!("{name}() is disabled during dry run")))
    }
}

fn dry_run_disabled_fn_v1(
    name: &'static str,
    reached: Arc<AtomicBool>,
) -> impl Fn(&HashMap<String, JsonValue>) -> tera1::Result<JsonValue> {
    move |_args: &HashMap<String, JsonValue>| -> tera1::Result<JsonValue> {
        reached.store(true, Ordering::Relaxed);
        Err(tera1_err(format!("{name}() is disabled during dry run")))
    }
}

/// Like [`get_tera`] but with `os()` and `arch()` bound to an explicit target
/// platform instead of the current host. Used by cross-platform `mise lock` to
/// render URL/checksum templates for platforms other than the one mise runs on.
///
/// `os` should be a platform os name (e.g. "macos", "linux", "windows") and
/// `arch` a platform arch name (e.g. "x64", "arm64"), matching the values
/// returned by the host-bound functions. Remap arguments such as
/// `os(macos="darwin")` and `arch(x64="amd64")` keep the same semantics.
pub fn get_tera_for_target(
    dir: Option<&Path>,
    os: &str,
    arch: &str,
    qualifier: Option<&str>,
) -> TeraEngine {
    tera_for_target(dir, os, arch, qualifier, false)
}

/// [`get_tera_for_target`] with what safe mode disables (commands, file and
/// environment reads) failing instead, for a render that must have no effects.
pub fn get_tera_for_target_without_exec(
    dir: Option<&Path>,
    os: &str,
    arch: &str,
    qualifier: Option<&str>,
) -> TeraEngine {
    tera_for_target(dir, os, arch, qualifier, true)
}

fn tera_for_target(
    dir: Option<&Path>,
    os: &str,
    arch: &str,
    qualifier: Option<&str>,
    without_exec: bool,
) -> TeraEngine {
    // os_family() must follow the target too, not the host.
    let family = if os == "windows" { "windows" } else { "unix" };
    if use_tera_v1() {
        let mut tera = get_tera_v1(dir);
        let os = os.to_string();
        tera.register_function("os", move |args: &HashMap<String, JsonValue>| {
            Ok(args
                .get(&os)
                .and_then(JsonValue::as_str)
                .map_or_else(|| json!(os), |remapped| json!(remapped)))
        });
        let arch = arch.to_string();
        tera.register_function("arch", move |args: &HashMap<String, JsonValue>| {
            Ok(args
                .get(&arch)
                .and_then(JsonValue::as_str)
                .map_or_else(|| json!(arch), |remapped| json!(remapped)))
        });
        tera.register_function("os_family", move |_: &HashMap<String, JsonValue>| {
            Ok(json!(family))
        });
        let libc = target_libc_name(qualifier);
        tera.register_function("libc", tera1_variant_fn(move || libc.clone()));
        let avx2 = target_avx2_name(qualifier);
        tera.register_function("avx2", tera1_variant_fn(move || avx2.clone()));
        if without_exec {
            disable_in_safe_mode_v1(&mut tera);
        }
        TeraEngine::V1(Box::new(tera))
    } else {
        let mut tera = get_tera_v2(dir);
        let os = os.to_string();
        tera.register_function("os", move |args: Kwargs, _: &State| -> TeraResult<Value> {
            if let Some(remapped) = args.get::<&str>(&os)? {
                return Ok(Value::from(remapped));
            }
            Ok(Value::from(os.clone()))
        });

        let arch = arch.to_string();
        tera.register_function(
            "arch",
            move |args: Kwargs, _: &State| -> TeraResult<Value> {
                if let Some(remapped) = args.get::<&str>(&arch)? {
                    return Ok(Value::from(remapped));
                }
                Ok(Value::from(arch.clone()))
            },
        );

        tera.register_function(
            "os_family",
            move |_: Kwargs, _: &State| -> TeraResult<Value> { Ok(Value::from(family)) },
        );

        let libc = target_libc_name(qualifier);
        tera.register_function("libc", tera2_variant_fn(move || libc.clone()));
        let avx2 = target_avx2_name(qualifier);
        tera.register_function("avx2", tera2_variant_fn(move || avx2.clone()));
        if without_exec {
            disable_in_safe_mode(&mut tera);
        }

        TeraEngine::V2(Box::new(tera))
    }
}

/// Like [`get_tera`] but with `os()` and `arch()` rewritten to re-emit
/// themselves as template fragments (e.g. `os(macos="darwin")` renders back to
/// the literal `{{ os(macos="darwin") }}`).
///
/// Used when rendering tool option templates at config-load time: env/vars are
/// resolved, but `os()`/`arch()` are deferred so the backend can re-render them
/// for the host at install time or for an arbitrary target during cross-platform
/// `mise lock`. Mirrors how `{{ version }}` is preserved via a placeholder.
pub fn get_tera_preserving_os_arch(dir: Option<&Path>) -> TeraEngine {
    if use_tera_v1() {
        let mut tera = get_tera_v1(dir);
        tera.register_function("os", reemit_template_fn_v1("os"));
        tera.register_function("arch", reemit_template_fn_v1("arch"));
        tera.register_function("os_family", reemit_template_fn_v1("os_family"));
        tera.register_function("libc", reemit_template_fn_v1("libc"));
        tera.register_function("avx2", reemit_template_fn_v1("avx2"));
        TeraEngine::V1(Box::new(tera))
    } else {
        let mut tera = get_tera_v2(dir);
        tera.register_function("os", reemit_template_fn("os"));
        tera.register_function("arch", reemit_template_fn("arch"));
        // os_family() must be deferred too: it derives from the target OS, so
        // resolving it against the host here would bake e.g. "unix" into a template
        // that is later rendered for a windows target.
        tera.register_function("os_family", reemit_template_fn("os_family"));
        tera.register_function("libc", reemit_template_fn("libc"));
        tera.register_function("avx2", reemit_template_fn("avx2"));
        TeraEngine::V2(Box::new(tera))
    }
}

fn reemit_template_fn_v1(
    name: &'static str,
) -> impl Fn(&HashMap<String, JsonValue>) -> tera1::Result<JsonValue> {
    move |args| {
        let parts = args
            .iter()
            .filter_map(|(k, v)| reemit_arg_literal_v1(v).map(|lit| format!("{k}={lit}")));
        Ok(json!(reemit_call(name, parts)))
    }
}

fn tera1_get_env(env: EnvMap) -> impl Fn(&HashMap<String, JsonValue>) -> tera1::Result<JsonValue> {
    move |args: &HashMap<String, JsonValue>| -> tera1::Result<JsonValue> {
        let name = json_str_arg(args, "name")?;
        if let Some(value) = env.get(name) {
            return Ok(json!(value));
        }
        match args.get("default") {
            Some(default) => Ok(default.clone()),
            None => Err(tera1_err(format!(
                "Environment variable `{name}` not found"
            ))),
        }
    }
}

pub fn tera1_exec(
    dir: Option<PathBuf>,
    env: EnvMap,
) -> impl Fn(&HashMap<String, JsonValue>) -> tera1::Result<JsonValue> {
    move |args: &HashMap<String, JsonValue>| -> tera1::Result<JsonValue> {
        if let Some(why) = exec_refused() {
            return Err(tera1_err(why));
        }
        let command = json_str_arg(args, "command")?;
        let shell = crate::shells::default_inline_shell(&Settings::get())
            .map_err(|e| tera1_err(e.to_string()))?;
        let shell_args = shell
            .iter()
            .skip(1)
            .chain(once(&command.to_string()))
            .cloned()
            .collect::<Vec<String>>();
        let mut env_no_shims = env.clone();
        if let Some(path_val) = env_no_shims.get(&*env::PATH_KEY).cloned() {
            env_no_shims.insert(
                env::PATH_KEY.to_string(),
                strip_shims_from_path_in(&path_val, dir.as_deref().unwrap_or(Path::new("."))),
            );
        }
        let run_once = || -> jdx_err::Result<String> {
            #[cfg(windows)]
            {
                if let Some(mut c) =
                    crate::path::cmd_verbatim_command(&shell[0], &shell[1..], command)
                {
                    c.env_clear();
                    c.envs(env_no_shims.iter());
                    if let Some(dir) = &dir {
                        c.current_dir(dir);
                    }
                    let out = c.output()?;
                    if !out.status.success() {
                        jdx_err::bail!(
                            "exec command failed: {}",
                            String::from_utf8_lossy(&out.stderr)
                        );
                    }
                    let mut s = String::from_utf8(out.stdout)?;
                    while s.ends_with('\n') || s.ends_with('\r') {
                        s.pop();
                    }
                    return Ok(s);
                }
            }
            let mut expr: duct::Expression = cmd(&shell[0], &shell_args).full_env(&env_no_shims);
            if let Some(dir) = &dir {
                expr = expr.dir(dir);
            }
            Ok(crate::inline_command::optimize_expression(
                expr,
                command,
                &env_no_shims,
                dir.as_deref(),
                crate::shells::implicit_inline_shell(),
            )
            .read()?)
        };
        Ok(json!(
            run_once().map_err(|e| tera1_err(format!("exec command: {e}")))?
        ))
    }
}

pub fn tera1_read_file(
    dir: Option<PathBuf>,
) -> impl Fn(&HashMap<String, JsonValue>) -> tera1::Result<JsonValue> {
    move |args: &HashMap<String, JsonValue>| -> tera1::Result<JsonValue> {
        let path_str = json_str_arg(args, "path")?;
        let path = if let Some(ref base_dir) = dir {
            base_dir.join(path_str)
        } else {
            PathBuf::from(path_str)
        };
        track_tera_file(&path);
        Ok(json!(std::fs::read_to_string(&path).map_err(|e| {
            tera1_err(format!("read_file({}): {e}", path.display()))
        })?))
    }
}

fn reemit_template_fn(name: &'static str) -> impl Fn(Kwargs, &State) -> TeraResult<Value> {
    move |args: Kwargs, _: &State| {
        let args = args.deserialize::<std::collections::BTreeMap<String, serde_json::Value>>()?;
        let parts = args
            .iter()
            .filter_map(|(k, v)| reemit_arg_literal(v).map(|lit| format!("{k}={lit}")));
        Ok(Value::from(reemit_call(name, parts)))
    }
}

/// The call `name(parts)` as template code, marked as deferred so that
/// [`escape_rendered_data`] keeps it live.
fn reemit_call(name: &str, parts: impl Iterator<Item = String>) -> String {
    let mut parts: Vec<String> = parts.collect();
    parts.sort();
    mark_deferred(&format!("{{{{ {name}({}) }}}}", parts.join(", ")))
}

/// Render a Tera 2 function argument value back into its template literal form so
/// it round-trips through re-emission. Tera 2 decodes escape sequences in string
/// literals, so `\` and `"` are escaped; numbers/bools render natively; other types
/// are dropped (os()/arch() ignore non-string remaps).
fn reemit_arg_literal(v: &serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::String(s) => Some(format!(
            "\"{}\"",
            s.replace('\\', "\\\\").replace('"', "\\\"")
        )),
        serde_json::Value::Number(n) => Some(n.to_string()),
        serde_json::Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// Tera 1 string literals have no escape sequences, so a string holding `"` is written as
/// quoted pieces joined with `~` around a `'"'` literal.
fn reemit_arg_literal_v1(v: &serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::String(s) => Some(
            s.split('"')
                .map(|piece| format!("\"{piece}\""))
                .collect::<Vec<_>>()
                .join(" ~ '\"' ~ "),
        ),
        _ => reemit_arg_literal(v),
    }
}

pub fn tera_exec(
    dir: Option<PathBuf>,
    env: EnvMap,
) -> impl Fn(Kwargs, &State) -> TeraResult<Value> {
    tera_exec_scoped(dir, env, String::new())
}

/// `exec()` whose cached output is used again only under the same `cache_scope`. The cache does
/// not look at `env`, so the scope names what in it can change the output.
pub fn tera_exec_scoped(
    dir: Option<PathBuf>,
    env: EnvMap,
    cache_scope: String,
) -> impl Fn(Kwargs, &State) -> TeraResult<Value> {
    move |args: Kwargs, _: &State| -> TeraResult<Value> {
        if let Some(why) = exec_refused() {
            return Err(tera_err(why));
        }
        let cache = args.get::<String>("cache_key")?;
        let cache_duration = match args.get::<String>("cache_duration")? {
            Some(duration) => match duration::parse_duration(&duration) {
                Ok(duration) => Some(duration),
                Err(e) => return Err(tera_err(format!("exec cache_duration: {e}"))),
            },
            None => None,
        };
        match args.get::<String>("command")? {
            Some(command) => {
                let shell = crate::shells::default_inline_shell(&Settings::get())
                    .map_err(|e| tera_err(e.to_string()))?;
                let args = shell
                    .iter()
                    .skip(1)
                    .chain(once(&command))
                    .collect::<Vec<&String>>();
                // Strip mise shims from PATH to prevent infinite recursion
                // when the command (e.g. `gh auth token`) is a mise-managed
                // tool. Without this, the shim re-enters mise, which may
                // evaluate the same template again indefinitely.
                let mut env_no_shims = env.clone();
                if let Some(path_val) = env_no_shims.get(&*env::PATH_KEY).cloned() {
                    env_no_shims.insert(
                        env::PATH_KEY.to_string(),
                        strip_shims_from_path_in(
                            &path_val,
                            dir.as_deref().unwrap_or(Path::new(".")),
                        ),
                    );
                }
                // Run the command capturing stdout (duct `.read()` trims one
                // trailing newline). On Windows a `cmd /c` command is passed
                // verbatim so inner double quotes survive (#9355); non-cmd shells
                // and Unix keep the duct path. Returns jdx_err::Result so it can feed
                // the cache's get_or_try_init directly.
                let run_once = || -> jdx_err::Result<String> {
                    #[cfg(windows)]
                    {
                        if let Some(mut c) =
                            crate::path::cmd_verbatim_command(&shell[0], &shell[1..], &command)
                        {
                            c.env_clear();
                            c.envs(env_no_shims.iter());
                            if let Some(dir) = &dir {
                                c.current_dir(dir);
                            }
                            let out = c.output()?;
                            if !out.status.success() {
                                jdx_err::bail!(
                                    "exec command failed: {}",
                                    String::from_utf8_lossy(&out.stderr)
                                );
                            }
                            // Strict UTF-8 like duct's `.read()` (which uses
                            // read_to_string and errors on invalid UTF-8 rather
                            // than substituting U+FFFD replacement characters).
                            let mut s = String::from_utf8(out.stdout)?;
                            // Match duct's `.read()`: strip *all* trailing \r and
                            // \n, so the cmd path returns byte-identical output to
                            // the non-cmd (duct) path on the same machine.
                            while s.ends_with('\n') || s.ends_with('\r') {
                                s.pop();
                            }
                            return Ok(s);
                        }
                    }
                    let mut expr: duct::Expression = cmd(&shell[0], args).full_env(&env_no_shims);
                    if let Some(dir) = &dir {
                        expr = expr.dir(dir);
                    }
                    Ok(crate::inline_command::optimize_expression(
                        expr,
                        &command,
                        &env_no_shims,
                        dir.as_deref(),
                        crate::shells::implicit_inline_shell(),
                    )
                    .read()?)
                };
                let result = if cache.is_some() || cache_duration.is_some() {
                    let cachehash = hash::hash_blake3_to_str(
                        &(dir
                            .as_ref()
                            .map(|d| d.to_string_lossy().to_string())
                            .unwrap_or_default()
                            + &command
                            + &cache_scope),
                    )[..8]
                        .to_string();
                    // The output may be a secret, such as a token a credential helper prints.
                    // Whether it is redacted is up to the entry the template is in, which this
                    // function cannot see.
                    let mut cacheman =
                        CacheManagerBuilder::new(dirs::CACHE.join("exec").join(cachehash))
                            .private();
                    if let Some(cache) = cache {
                        cacheman = cacheman.with_cache_key(cache);
                    }
                    if let Some(cache_duration) = cache_duration {
                        cacheman = cacheman.with_fresh_duration(Some(cache_duration));
                    }
                    let cache = cacheman.build();
                    match cache.get_or_try_init(run_once) {
                        Ok(result) => result.clone(),
                        Err(e) => return Err(tera_err(format!("exec command: {e}"))),
                    }
                } else {
                    run_once().map_err(|e| tera_err(format!("exec command: {e}")))?
                };
                Ok(Value::from(result))
            }
            _ => Err(tera_err("exec command must be a string")),
        }
    }
}

pub fn tera_read_file(dir: Option<PathBuf>) -> impl Fn(Kwargs, &State) -> TeraResult<Value> {
    move |args: Kwargs, _: &State| -> TeraResult<Value> {
        match args.get::<String>("path")? {
            Some(path_str) => {
                let path = if let Some(ref base_dir) = dir {
                    // Resolve relative to config directory
                    base_dir.join(&path_str)
                } else {
                    // Use path as-is if no directory context
                    PathBuf::from(&path_str)
                };

                track_tera_file(&path);
                match std::fs::read_to_string(&path) {
                    Ok(contents) => Ok(Value::from(contents)),
                    Err(e) => Err(tera_err(format!(
                        "Failed to read file '{}': {}",
                        path.display(),
                        e
                    ))),
                }
            }
            _ => Err(tera_err("read_file path must be a string")),
        }
    }
}

#[derive(Clone, Copy)]
enum StructuredFormat {
    Json,
    Yaml,
    Toml,
}

/// The template functions that read a file and parse it, with the format each parses.
const STRUCTURED_FORMATS: [(&str, StructuredFormat); 3] = [
    ("read_json", StructuredFormat::Json),
    ("read_yaml", StructuredFormat::Yaml),
    ("read_toml", StructuredFormat::Toml),
];

/// Reads and parses `path` for `read_json`, `read_yaml` and `read_toml`. The result is a plain
/// value, so a template reaches into it with `.key`, `["key"]` and `[0]`.
fn read_structured(
    name: &str,
    format: StructuredFormat,
    dir: Option<&Path>,
    path_str: &str,
) -> Result<JsonValue, String> {
    let path = match dir {
        Some(base_dir) => base_dir.join(path_str),
        None => PathBuf::from(path_str),
    };
    track_tera_file(&path);
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("{name}({}): failed to read file: {e}", path.display()))?;
    let parsed = match format {
        StructuredFormat::Json => serde_json::from_str(&text).map_err(|e| e.to_string()),
        StructuredFormat::Yaml => crate::yaml::from_str(&text).map_err(|e| e.to_string()),
        StructuredFormat::Toml => toml::from_str::<toml::Value>(&text)
            .map(toml_to_json)
            .map_err(|e| e.to_string()),
    };
    parsed.map_err(|e| format!("{name}({}): failed to parse file: {e}", path.display()))
}

/// TOML dates and times become strings: serializing a `toml::Value` to JSON would wrap them in
/// an internal marker table.
fn toml_to_json(value: toml::Value) -> JsonValue {
    match value {
        toml::Value::String(s) => json!(s),
        toml::Value::Integer(i) => json!(i),
        toml::Value::Float(f) => json!(f),
        toml::Value::Boolean(b) => json!(b),
        toml::Value::Datetime(d) => json!(d.to_string()),
        toml::Value::Array(a) => JsonValue::Array(a.into_iter().map(toml_to_json).collect()),
        toml::Value::Table(t) => {
            JsonValue::Object(t.into_iter().map(|(k, v)| (k, toml_to_json(v))).collect())
        }
    }
}

fn tera_read_structured(
    name: &'static str,
    format: StructuredFormat,
    dir: Option<PathBuf>,
) -> impl Fn(Kwargs, &State) -> TeraResult<Value> {
    move |args: Kwargs, _: &State| -> TeraResult<Value> {
        let Some(path_str) = args.get::<String>("path")? else {
            return Err(tera_err(format!("{name} path must be a string")));
        };
        let value = read_structured(name, format, dir.as_deref(), &path_str).map_err(tera_err)?;
        Ok(Value::from_serializable(&value))
    }
}

fn tera1_read_structured(
    name: &'static str,
    format: StructuredFormat,
    dir: Option<PathBuf>,
) -> impl Fn(&HashMap<String, JsonValue>) -> tera1::Result<JsonValue> {
    move |args: &HashMap<String, JsonValue>| -> tera1::Result<JsonValue> {
        let path_str = json_str_arg(args, "path")?;
        read_structured(name, format, dir.as_deref(), path_str).map_err(tera1_err)
    }
}

#[cfg(test)]
mod tests;
