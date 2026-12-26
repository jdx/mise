//! Turns one VitePress page into Markdown that reads the same without the
//! site: no frontmatter, scripts or Vue components, containers as block quotes,
//! code fences with a plain language, and links that work from a file.

use std::sync::LazyLock;

use regex::{Captures, Regex};

use super::links::Links;
use super::settings::{Attrs, Settings};

pub(crate) struct Context<'a> {
    pub(crate) links: &'a Links,
    pub(crate) settings: &'a Settings,
}

macro_rules! regex {
    ($name:ident, $re:literal) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($re).unwrap());
    };
}

regex!(FRONTMATTER, r"\A---\r?\n(?s:.*?)\r?\n---\r?\n");
regex!(SCRIPT, r"(?m)^<script\b[^>]*>(?s:.*?)</script>[ \t]*\r?\n?");
// Block quote markers and indentation, then the fence and its info string.
regex!(FENCE, r"^((?:[ \t]*>)*[ \t]*)(`{3,}|~{3,})(.*)$");
regex!(FENCE_TITLE, r"\[([^\]]+)\]");
regex!(CONTAINER, r"^([ \t]*):{3,}[ \t]*([A-Za-z-]+)[ \t]*(.*)$");
regex!(CONTAINER_END, r"^[ \t]*:{3,}[ \t]*$");
regex!(TAB, r"^[ \t]*==[ \t]+(.+)$");
// A heading, its text and the id the page gives it, if any.
regex!(
    HEADING,
    r"^(#{1,6})[ \t]+(.*?)(?:[ \t]*\{#([^}]+)\})?[ \t]*$"
);
regex!(TAG, r"</?[A-Za-z][^>]*>");
// An empty element that only names a place in the page.
regex!(ANCHOR, r#"^<(?:a|span) id="([^"]+)">[ \t]*</(?:a|span)>$"#);
regex!(LINK_TARGET, r"\]\([^)]*\)");
// `_text_` and `__text__` that begin and end at the edge of a word. An
// underscore inside a word, as in `snake_case`, is a letter of it.
regex!(
    EMPHASIS,
    r"(^|[^A-Za-z0-9_])_{1,2}([^_\s](?:[^_]*[^_\s])?)_{1,2}($|[^A-Za-z0-9_])"
);
regex!(SPAN_V_PRE, r"<span v-pre>(.*?)</span>");
regex!(DIV, r"<div[\s>]");
regex!(BADGE, r#"<Badge\b[^>]*\btext="([^"]*)"[^>]*/>"#);
regex!(COMPONENT, r"</?([A-Z][A-Za-z]*[a-z][A-Za-z]*)\b[^>]*>");
regex!(
    COMPONENT_LINE,
    r"^[ \t]*<([A-Z][A-Za-z]*[a-z][A-Za-z]*)\b([^>]*?)/?>[ \t]*$"
);
regex!(ATTR, r#"(:?)([a-z]+)(?:="([^"]*)")?"#);
// `](url)` and `](url "title")`. The label is left alone, so a label that
// holds code or brackets needs no parsing.
regex!(LINK, r#"\]\(<?([^()\s<>]+)>?((?:\s+"[^"]*")?)\)"#);
regex!(LINK_DEFINITION, r"^(\[[^\]]+\]:[ \t]+)(\S+)(.*)$");
regex!(HTML_LINK, r#"\b(href|src)="([^"]+)""#);
regex!(AUTOLINK, r"<(https://mise\.jdx\.dev[^<>\s]*)>");
regex!(MEMBER_LIST, r"(?s)const\s+(\w+)\s*=\s*\[(.*?)\n\]");

/// A `:::` container that is open.
enum Container {
    /// Written as a block quote, whose marker goes after this indentation.
    Quote(String),
    /// Only its content is written.
    Plain,
    Tabs,
}

struct Fence {
    marker: char,
    len: usize,
    prefix: String,
}

struct Writer {
    lines: Vec<String>,
    containers: Vec<Container>,
    /// The id each heading so far has on the site, which links name.
    site_ids: Ids,
    /// The id a Markdown reader gives each heading so far.
    markdown_ids: Ids,
}

/// The ids of one page's headings. A second heading with the same text gets
/// `-1` after its id, the next `-2`: the site and Markdown readers agree on that.
#[derive(Default)]
struct Ids(std::collections::BTreeSet<String>);

impl Ids {
    fn unique(&mut self, slug: String) -> String {
        let mut id = slug.clone();
        let mut n = 0;
        while !self.0.insert(id.clone()) {
            n += 1;
            id = format!("{slug}-{n}");
        }
        id
    }
}

/// What a reader sees of a heading: code without its backticks, a link as its
/// label, and no tags or emphasis marks. The asterisks of emphasis need no
/// care here: both slugs drop an asterisk wherever it is.
fn heading_text(heading: &str) -> String {
    text_spans(heading)
        .map(|(text, code)| {
            if code {
                return text.trim_matches('`').trim().to_string();
            }
            let text = TAG.replace_all(text, "");
            let text = LINK_TARGET.replace_all(&text, "");
            if text.contains('_') {
                EMPHASIS.replace_all(&text, "$1$2$3").into_owned()
            } else {
                text.into_owned()
            }
        })
        .collect()
}

/// The id VitePress gives a heading with this text and no id of its own: every
/// run of spaces and punctuation is one hyphen.
fn site_slug(text: &str) -> String {
    let mut slug = String::new();
    for c in text.chars() {
        if c.is_whitespace() || "~`!@#$%^&*()-_+=[]{}|\\;:\"'“”‘’<>,.?/".contains(c) {
            if !slug.ends_with('-') {
                slug.push('-');
            }
        } else if !c.is_control() {
            slug.extend(c.to_lowercase());
        }
    }
    let slug = slug.trim_matches('-');
    if slug.starts_with(|c: char| c.is_ascii_digit()) {
        format!("_{slug}")
    } else {
        slug.to_string()
    }
}

/// The id a Markdown reader such as GitHub gives a heading with this text:
/// punctuation is dropped and each space is a hyphen.
fn markdown_slug(text: &str) -> String {
    text.trim()
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | ' '))
        .map(|c| if c == ' ' { '-' } else { c })
        .collect()
}

/// The text of a line outside its code spans.
#[cfg(test)]
pub(crate) fn prose_text(line: &str) -> String {
    text_spans(line)
        .filter(|(_, code)| !code)
        .map(|(text, _)| text)
        .collect()
}

/// Every id a link can name in a page of Markdown: its anchors, and the id a
/// Markdown reader gives each heading.
#[cfg(test)]
pub(crate) fn section_ids(markdown: &str) -> std::collections::BTreeSet<String> {
    let mut ids = Ids::default();
    let mut anchors = vec![];
    let mut fence: Option<Fence> = None;
    for line in markdown.lines() {
        if let Some(open) = &fence {
            if !leaves(open, line) {
                if closes(open, line) {
                    fence = None;
                }
                continue;
            }
            fence = None;
        }
        if let Some(open) = opens(line) {
            fence = Some(open);
            continue;
        }
        let line = line.trim_start_matches(['>', ' ']);
        if let Some(id) = line
            .strip_prefix("<a id=\"")
            .and_then(|rest| rest.strip_suffix("\"></a>"))
        {
            anchors.push(id.to_string());
        } else if let Some(c) = HEADING.captures(line).filter(|_| line.starts_with('#')) {
            ids.unique(markdown_slug(&heading_text(&c[2])));
        }
    }
    ids.0.extend(anchors);
    ids.0
}

impl Writer {
    /// A line of the page, inside whichever containers are open. Spaces at
    /// its end go, except the two that break the line there.
    fn push(&mut self, line: &str) {
        let text = line.trim_end();
        if !text.is_empty() && line[text.len()..].starts_with("  ") {
            self.push_code(&format!("{text}  "));
        } else {
            self.push_code(text);
        }
    }

    /// A line of a code block, whose spaces at the end are part of the code.
    fn push_code(&mut self, line: &str) {
        let mut line = line.to_string();
        for container in self.containers.iter().rev() {
            if let Container::Quote(indent) = container {
                let rest = line
                    .strip_prefix(indent.as_str())
                    .unwrap_or(line.trim_start());
                line = if rest.is_empty() {
                    format!("{indent}>")
                } else {
                    format!("{indent}> {rest}")
                };
            }
        }
        self.lines.push(line);
    }

    fn blank(&mut self) {
        self.push("");
    }
}

/// The Markdown for the page at `path` (`tasks/index.md`), whose source is `source`.
pub(crate) fn transform(ctx: &Context, path: &str, source: &str) -> Result<String, String> {
    // Blank lines take the place of what is dropped, so that an error names
    // the line of the source.
    let blank = |text: &str| "\n".repeat(text.matches('\n').count());
    let source = FRONTMATTER.replace(source, |c: &Captures| blank(&c[0]));
    let mut scripts = String::new();
    let source = replace_outside_fences(&source, |text| {
        SCRIPT
            .replace_all(text, |c: &Captures| {
                scripts.push_str(&c[0]);
                blank(&c[0])
            })
            .into_owned()
    });
    let mut out = Writer {
        lines: vec![],
        containers: vec![],
        site_ids: Ids::default(),
        markdown_ids: Ids::default(),
    };
    write(ctx, path, &source, &scripts, &mut out)?;
    Ok(finish(out.lines))
}

/// Applies `edit` to the stretches of `source` between code fences.
fn replace_outside_fences(source: &str, mut edit: impl FnMut(&str) -> String) -> String {
    let mut out = String::new();
    let mut text = String::new();
    let mut fence: Option<Fence> = None;
    let mut in_comment = false;
    for line in source.split_inclusive('\n') {
        let bare = line.trim_end_matches(['\n', '\r']);
        if let Some(open) = &fence {
            if !leaves(open, bare) {
                out.push_str(line);
                if closes(open, bare) {
                    fence = None;
                }
                continue;
            }
            fence = None;
        }
        // What `write` reads as a fence: a marker in a comment is not one.
        let opened = if in_comment || bare.contains("<!--") {
            opens(&without_comments(bare, &mut in_comment))
        } else {
            opens(bare)
        };
        if let Some(open) = opened {
            out.push_str(&edit(&text));
            text.clear();
            out.push_str(line);
            fence = Some(open);
        } else {
            text.push_str(line);
        }
    }
    out.push_str(&edit(&text));
    out
}

// The checks below run on every line of every page, in a build script that is
// not optimized, so each looks for a plain substring before it runs a regex.

fn opens(line: &str) -> Option<Fence> {
    if !line.contains("```") && !line.contains("~~~") {
        return None;
    }
    let c = FENCE.captures(line)?;
    let marker = c[2].chars().next()?;
    // A backtick fence cannot have a backtick in its info string: that is a code span.
    if marker == '`' && c[3].contains('`') {
        return None;
    }
    Some(Fence {
        marker,
        len: c[2].len(),
        prefix: c[1].to_string(),
    })
}

fn closes(fence: &Fence, line: &str) -> bool {
    let run = if fence.marker == '`' { "```" } else { "~~~" };
    // A fence ends in the block quote it began in: inside a plain fence,
    // `> ```` is a line of the code.
    let quotes = |prefix: &str| prefix.matches('>').count();
    line.contains(run)
        && FENCE.captures(line).is_some_and(|c| {
            c[2].starts_with(fence.marker)
                && c[2].len() >= fence.len
                && c[3].trim().is_empty()
                && quotes(&c[1]) == quotes(&fence.prefix)
        })
}

/// How many block quotes `line` is in.
fn quote_depth(line: &str) -> usize {
    let mut depth = 0;
    let mut rest = line.trim_start();
    while let Some(after) = rest.strip_prefix('>') {
        depth += 1;
        rest = after.trim_start();
    }
    depth
}

/// Whether `line` is outside the block quote `fence` began in. A code block
/// ends with its quote, closing marker or not, and the line is Markdown again.
fn leaves(fence: &Fence, line: &str) -> bool {
    quote_depth(line) < quote_depth(&fence.prefix)
}

/// `line` without its HTML comments. `open` says a comment began on an
/// earlier line and has not ended, and is set when one begins here and does
/// not end. A `<!--` in a code span is text, as it is on the site.
fn without_comments(line: &str, open: &mut bool) -> String {
    let mut out = String::new();
    let mut rest = line;
    loop {
        if *open {
            match rest.split_once("-->") {
                Some((_, after)) => {
                    *open = false;
                    rest = after;
                }
                None => return out,
            }
        }
        let mut start = None;
        let mut offset = 0;
        for (text, code) in text_spans(rest) {
            if !code && let Some(i) = text.find("<!--") {
                start = Some(offset + i);
                break;
            }
            offset += text.len();
        }
        let Some(start) = start else {
            out.push_str(rest);
            return out;
        };
        out.push_str(&rest[..start]);
        rest = &rest[start + "<!--".len()..];
        *open = true;
    }
}

fn write(
    ctx: &Context,
    path: &str,
    source: &str,
    scripts: &str,
    out: &mut Writer,
) -> Result<(), String> {
    let mut fence: Option<Fence> = None;
    let mut in_comment = false;
    // Each `<div>` that is open, and whether it is a `<div v-pre>`.
    let mut divs: Vec<bool> = vec![];
    let depth = out.containers.len();
    for (i, line) in source.lines().enumerate() {
        let at = |what: String| format!("docs/{path}:{}: {what}", i + 1);
        if let Some(open) = &fence {
            if !leaves(open, line) {
                if closes(open, line) {
                    fence = None;
                    out.push(line);
                } else {
                    out.push_code(line);
                }
                continue;
            }
            fence = None;
        }
        let uncommented;
        let line = if in_comment || line.contains("<!--") {
            let continued = in_comment;
            uncommented = without_comments(line, &mut in_comment);
            // a line that held only a comment leaves no blank line behind
            if uncommented.trim().is_empty() {
                continue;
            }
            // what follows a comment from the line before starts the line
            if continued {
                uncommented.trim_start()
            } else {
                uncommented.as_str()
            }
        } else {
            line
        };
        if let Some(open) = opens(line) {
            let c = FENCE.captures(line).expect("opens matched");
            let info = c[3].trim();
            let lang: String = info
                .chars()
                .take_while(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '+' | '#'))
                .collect();
            let lang = if lang == "mise-toml" { "toml" } else { &lang };
            if let Some(title) = FENCE_TITLE.captures(info) {
                let title = &title[1];
                let named = title.contains(['.', '/', '~']) && !title.contains(' ');
                let title = if named {
                    format!("`{title}`:")
                } else {
                    format!("{title}:")
                };
                out.push(&format!("{}{title}", open.prefix));
                out.push(&open.prefix);
            }
            out.push(&format!("{}{}{lang}", open.prefix, &c[2]));
            fence = Some(open);
            continue;
        }
        let trimmed = line.trim();
        // A `<div v-pre>` keeps Vue from reading `{{ }}` in what it wraps. It
        // goes with its own closing tag, not that of a `<div>` inside it.
        if trimmed == "<div v-pre>" {
            divs.push(true);
            continue;
        }
        if trimmed == "</div>" {
            if divs.pop() == Some(true) {
                continue;
            }
        } else if trimmed.contains("div") {
            let prose: String = text_spans(trimmed)
                .filter(|(_, code)| !code)
                .map(|(text, _)| text)
                .collect();
            let opened = DIV.find_iter(&prose).count();
            let closed = prose.matches("</div>").count();
            divs.extend(std::iter::repeat_n(false, opened.saturating_sub(closed)));
            divs.truncate(divs.len().saturating_sub(closed.saturating_sub(opened)));
        }
        if trimmed.starts_with('<')
            && let Some(c) = ANCHOR.captures(trimmed)
        {
            out.push(&format!("<a id=\"{}\"></a>", &c[1]));
            continue;
        }
        let container = trimmed.starts_with(":::");
        if container && CONTAINER_END.is_match(line) {
            if out.containers.len() > depth
                && matches!(out.containers.pop(), Some(Container::Quote(_)))
            {
                // Without it the next paragraph would continue the quote.
                out.blank();
            }
            continue;
        }
        if container && let Some(c) = CONTAINER.captures(line) {
            let (indent, kind, title) = (&c[1], &c[2], c[3].trim());
            let alert = match kind {
                "tip" => Some("TIP"),
                "info" | "note" => Some("NOTE"),
                "warning" => Some("WARNING"),
                "danger" => Some("CAUTION"),
                "details" => {
                    let title = if title.is_empty() { "Details" } else { title };
                    out.push(&format!("{indent}**{}**", inline(ctx, path, title)));
                    out.blank();
                    out.containers.push(Container::Plain);
                    continue;
                }
                "code-group" | "v-pre" | "raw" => {
                    out.containers.push(Container::Plain);
                    continue;
                }
                "tabs" => {
                    out.containers.push(Container::Tabs);
                    continue;
                }
                other => {
                    return Err(at(format!(
                        "no Markdown form for a `::: {other}` container"
                    )));
                }
            };
            out.containers.push(Container::Quote(indent.to_string()));
            out.push(&format!("{indent}[!{}]", alert.expect("an alert")));
            if !title.is_empty() {
                out.push(&format!("{indent}**{}**", inline(ctx, path, title)));
                out.push(indent);
            }
            continue;
        }
        if matches!(out.containers.last(), Some(Container::Tabs))
            && let Some(c) = TAB.captures(line)
        {
            out.blank();
            out.push(&format!("**{}**", &c[1]));
            out.blank();
            continue;
        }
        if trimmed.starts_with('<')
            && let Some(c) = COMPONENT_LINE.captures(line).filter(|c| &c[1] != "Badge")
        {
            let markdown = component(ctx, &c[1], &c[2], scripts).map_err(at)?;
            out.blank();
            write(ctx, path, &markdown, scripts, out)?;
            out.blank();
            continue;
        }
        let heading = HEADING.captures(line).filter(|_| line.starts_with('#'));
        // A link's label can start on the line before, so look for its end.
        if heading.is_none()
            && !line.contains(['<', '{'])
            && !line.contains("](")
            && !line.starts_with('[')
        {
            out.push(line);
            continue;
        }
        // The id links to this heading name: the one the page gives it, or
        // the one the site makes from its text.
        let site_id = heading.as_ref().map(|c| match c.get(3) {
            Some(id) => {
                out.site_ids.0.insert(id.as_str().to_string());
                id.as_str().to_string()
            }
            None => out.site_ids.unique(site_slug(&heading_text(&c[2]))),
        });
        let line = match &heading {
            Some(c) => format!("{} {}", &c[1], &c[2]),
            None => line.to_string(),
        };
        let line = if line.contains("v-pre") {
            SPAN_V_PRE
                .replace_all(&line, "$1")
                .replace("<code v-pre>", "<code>")
        } else {
            line
        };
        if line.contains('<')
            && let Some(c) = text_spans(&line)
                .filter(|(_, code)| !code)
                .find_map(|(text, _)| COMPONENT.captures_iter(text).find(|c| &c[1] != "Badge"))
        {
            return Err(at(format!(
                "no Markdown form for <{}>: add one to build/agent_docs/page.rs",
                &c[1]
            )));
        }
        let definition = LINK_DEFINITION
            .captures(&line)
            .filter(|_| line.starts_with('['));
        let line = match definition {
            Some(c) => format!("{}{}{}", &c[1], ctx.links.rewrite(path, &c[2]), &c[3]),
            None => inline(ctx, path, &line),
        };
        // A Markdown reader makes its own id from the text. Where that is not
        // the id links use, an anchor keeps those links working.
        if let Some(site_id) = site_id {
            let text = heading_text(line.trim_start_matches('#'));
            let markdown_id = out.markdown_ids.unique(markdown_slug(&text));
            if site_id != markdown_id && !site_id.is_empty() {
                out.push(&format!("<a id=\"{site_id}\"></a>"));
            }
        }
        out.push(&line);
    }
    out.containers.truncate(depth);
    Ok(())
}

/// The parts of a line, each with whether it is a code span.
fn text_spans(line: &str) -> impl Iterator<Item = (&str, bool)> {
    let mut spans = vec![];
    let mut rest = line;
    // Where in `rest` to look for the next run of backticks.
    let mut from = 0;
    while let Some(found) = rest[from..].find('`') {
        let start = from + found;
        let ticks = rest[start..].chars().take_while(|c| *c == '`').count();
        let body = &rest[start + ticks..];
        let fence = &rest[start..start + ticks];
        // The closing run has exactly as many backticks as the opening one.
        let end = body
            .match_indices(fence)
            .map(|(i, _)| i)
            .find(|i| !body[i + ticks..].starts_with('`') && !body[..*i].ends_with('`'));
        let Some(end) = end else {
            // a run nothing closes is text, and a span can still follow it
            from = start + ticks;
            continue;
        };
        let stop = start + ticks + end + ticks;
        spans.push((&rest[..start], false));
        spans.push((&rest[start..stop], true));
        rest = &rest[stop..];
        from = 0;
    }
    spans.push((rest, false));
    spans.into_iter().filter(|(text, _)| !text.is_empty())
}

/// The changes made inside a line, which leave code spans as they are.
fn inline(ctx: &Context, path: &str, line: &str) -> String {
    text_spans(line)
        .map(|(text, code)| {
            if code {
                return text.to_string();
            }
            let mut text = text.to_string();
            if text.contains('<') {
                text = BADGE.replace_all(&text, "($1)").into_owned();
                text = HTML_LINK
                    .replace_all(&text, |c: &Captures| {
                        format!("{}=\"{}\"", &c[1], ctx.links.rewrite(path, &c[2]))
                    })
                    .into_owned();
            }
            if text.contains("](") {
                text = LINK
                    .replace_all(&text, |c: &Captures| {
                        format!("]({}{})", ctx.links.rewrite(path, &c[1]), &c[2])
                    })
                    .into_owned();
            }
            if text.contains("<https://") {
                text = AUTOLINK
                    .replace_all(&text, |c: &Captures| autolink(ctx, path, &c[1]))
                    .into_owned();
            }
            text
        })
        .collect()
}

/// `<url>` for a URL of the site. One that names a page is a link to that
/// page like any other; only a URL with a scheme can be written in angle
/// brackets, so a relative path is a link with the path as its text.
fn autolink(ctx: &Context, path: &str, url: &str) -> String {
    let target = ctx.links.rewrite(path, url);
    if target.contains("://") {
        return format!("<{target}>");
    }
    let label = target.replace('[', "\\[").replace(']', "\\]");
    // a parenthesis would end a bare destination early
    if target.contains(['(', ')']) {
        format!("[{label}](<{target}>)")
    } else {
        format!("[{label}]({target})")
    }
}

/// What a component on a line of its own shows, in the syntax of a docs page.
fn component(ctx: &Context, name: &str, attrs: &str, scripts: &str) -> Result<String, String> {
    let attr = |name: &str| {
        ATTR.captures_iter(attrs)
            .find(|c| &c[2] == name)
            .map(|c| c.get(3).map(|v| v.as_str().to_string()).unwrap_or_default())
    };
    match name {
        "Settings" => {
            let keys = attr("keys").map(|keys| {
                keys.trim_matches(['[', ']'])
                    .split(',')
                    .map(|k| k.trim().trim_matches('\'').to_string())
                    .filter(|k| !k.is_empty())
                    .collect()
            });
            ctx.settings.render(&Attrs {
                child: attr("child"),
                prefix: attr("prefix"),
                keys,
                level: attr("level").and_then(|l| l.parse().ok()).unwrap_or(2),
                index: attr("index").is_some(),
                intro: attr("intro").map(|v| v != "false"),
            })
        }
        // The examples and reference entries are already in the Markdown.
        "RecipeFilter" | "StarterDownload" | "SettingsFinder" => Ok(String::new()),
        "SetupPlanner" => Ok(
            "Follow [installation](/installing-mise.html) and [shell setup](/shell-setup.html). \
             In an empty directory, create `mise.toml` and run `mise install` followed by `mise run versions`.\n\n\
             ```toml\n[tools]\nnode = \"24\"\n\n[tasks.versions]\nrun = \"node --version\"\n```"
                .to_string(),
        ),
        "ProjectExplorer" => Ok(
            "In the sample, the global file selects Node 22 and GUEST=world, \
            the project selects Node 24 and GUEST=team, and mise.local.toml selects Node 22. \
            The result is Node 22 and GUEST=team. Disable the local file to select Node 24."
                .to_string(),
        ),
        "Diagnosis" => Ok(
            "Run `mise doctor` in the affected directory. For a wrong Node version, \
            compare `mise ls --current` with `mise exec -- node --version` and `node --version`. \
            A difference only in the last command points to shell setup."
                .to_string(),
        ),
        "Registry" => Ok(
            "The site builds this table in the browser from mise's registry: see \
             <https://mise.jdx.dev/registry.html>. `mise registry` lists every tool \
             with its backends, and `mise registry <name>` shows one tool."
                .to_string(),
        ),
        "Releases" => Ok("The site draws the timeline from the release list: see \
             <https://mise.jdx.dev/releases.html> or \
             <https://github.com/jdx/mise/releases>."
            .to_string()),
        "VPTeamMembers" => {
            let list = attr("members").unwrap_or_default();
            let members = MEMBER_LIST
                .captures_iter(scripts)
                .find(|c| c[1] == list)
                .ok_or_else(|| {
                    format!("<VPTeamMembers> names no list in the page's script: {list}")
                })?;
            let quoted = |s: &str| {
                let s = s.trim_start().strip_prefix('\'')?;
                s.split('\'').next().map(str::to_string)
            };
            // Each member is a `name: '...'` followed by its links.
            let people: Vec<String> = members[2]
                .split("name:")
                .skip(1)
                .filter_map(|member| {
                    let link = member.split("link:").nth(1).and_then(quoted)?;
                    Some(format!("- [{}]({link})", quoted(member)?))
                })
                .collect();
            if people.is_empty() {
                return Err(format!("<VPTeamMembers> found nobody in `{list}`"));
            }
            Ok(people.join("\n"))
        }
        other => Err(format!(
            "no Markdown form for <{other}>: add one to build/agent_docs/page.rs"
        )),
    }
}

/// Drops the blank lines at the start and the repeated ones outside code.
fn finish(lines: Vec<String>) -> String {
    let mut out = String::new();
    let mut fence: Option<Fence> = None;
    let mut blank = true;
    for line in lines {
        if fence.as_ref().is_some_and(|open| leaves(open, &line)) {
            fence = None;
        }
        match &fence {
            Some(open) => {
                if closes(open, &line) {
                    fence = None;
                }
            }
            None => {
                let is_blank = line.trim().is_empty();
                if is_blank && blank {
                    continue;
                }
                blank = is_blank;
                fence = opens(&line);
            }
        }
        out.push_str(&line);
        out.push('\n');
    }
    // A code block the page never closed runs to its end, spaces and blank
    // lines included.
    if fence.is_none() {
        let trimmed = out.trim_end().len();
        out.truncate(trimmed);
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SETTINGS: &str = r#"
[node.mirror_url]
description = "Where to download node from."
docs = "See [the node page](/lang/node.html)."
optional = true
type = "Url"
"#;

    fn md(path: &str, source: &str) -> Result<String, String> {
        let links = Links {
            pages: [
                "index.md",
                "faq.md",
                "tasks/index.md",
                "lang/node.md",
                "cli/settings/set.md",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
            absolute: false,
        };
        let settings = Settings::parse(SETTINGS).unwrap();
        transform(
            &Context {
                links: &links,
                settings: &settings,
            },
            path,
            source,
        )
    }

    fn page(source: &str) -> String {
        md("faq.md", source).unwrap()
    }

    #[test]
    fn a_heading_keeps_the_id_that_links_use() {
        let source = "<span id=\"old-name\"></span>\n\n## The mise skill {#mise-skill}\n\n## `mise.toml`\n\n### Plain words\n\n### Plain words\n\n## New <Badge type=\"warning\" text=\"beta\" />\n\nSee [it](#mise-skill).\n";
        let markdown = page(source);
        assert_eq!(
            markdown,
            "<a id=\"old-name\"></a>\n\n<a id=\"mise-skill\"></a>\n## The mise skill\n\n<a id=\"mise-toml\"></a>\n## `mise.toml`\n\n### Plain words\n\n### Plain words\n\n<a id=\"new\"></a>\n## New (beta)\n\nSee [it](#mise-skill).\n"
        );
        let ids = section_ids(&markdown);
        let expected = [
            "old-name",
            "mise-skill",
            "the-mise-skill",
            "mise-toml",
            "misetoml",
            "plain-words",
            "plain-words-1",
            "new",
            "new-beta",
        ];
        assert_eq!(ids, expected.into_iter().map(String::from).collect());
    }

    #[test]
    fn a_comment_goes_and_the_text_around_it_stays() {
        let source = "Before <!-- note\nmore --> after.\n\n<!-- only\na comment -->\nNext `<!-- kept -->` line. <!-- a `span` in it --> End.\n";
        assert_eq!(
            page(source),
            "Before\nafter.\n\nNext `<!-- kept -->` line.  End.\n"
        );
    }

    #[test]
    fn code_keeps_its_trailing_spaces_and_its_quoted_fences() {
        let source = "```toml\na = \"\"\"x  \n> ```\n## Literal {#keep}\n\"\"\"\n```\n\n::: tip\n```sh\necho  \n```\n:::\n";
        assert_eq!(
            page(source),
            "```toml\na = \"\"\"x  \n> ```\n## Literal {#keep}\n\"\"\"\n```\n\n> [!TIP]\n> ```sh\n> echo  \n> ```\n"
        );
    }

    #[test]
    fn frontmatter_scripts_and_comments_are_dropped() {
        let source = "---\ndescription: \"x\"\n---\n\n# Title\n\n<script setup>\nimport A from 'a';\n</script>\n\n<!-- cli: skip -->\nText `mise x`<!-- cli: skip --> here.\n\n<!-- errors: unchecked\nmore -->\nEnd.\n";
        assert_eq!(page(source), "# Title\n\nText `mise x` here.\n\nEnd.\n");
    }

    #[test]
    fn containers_become_alerts_and_wrappers_go() {
        let source = "::: warning\nCareful with [this](/faq.html).\n:::\nNext.\n\n::: tip Remember\nBody.\n:::\n\n::: details More\nHidden.\n:::\n\n::: code-group\n\n```sh [macOS]\nbrew install mise\n```\n\n:::\n";
        assert_eq!(
            page(source),
            "> [!WARNING]\n> Careful with [this](faq.md).\n\nNext.\n\n> [!TIP]\n> **Remember**\n>\n> Body.\n\n**More**\n\nHidden.\n\nmacOS:\n\n```sh\nbrew install mise\n```\n"
        );
    }

    #[test]
    fn an_indented_container_stays_in_its_list_item() {
        let source = "- Item\n\n  ::: warning\n  Careful.\n\n  ```sh\n  rm x\n  ```\n  :::\n";
        assert_eq!(
            page(source),
            "- Item\n\n  > [!WARNING]\n  > Careful.\n  >\n  > ```sh\n  > rm x\n  > ```\n"
        );
    }

    #[test]
    fn tabs_become_headed_sections() {
        let source = "::: tabs\n== VS Code\n\n![a](./shims.png)\n\n== IntelliJ\nText.\n:::\n";
        assert_eq!(
            page(source),
            "**VS Code**\n\n![a](https://raw.githubusercontent.com/jdx/mise/main/docs/shims.png)\n\n**IntelliJ**\n\nText.\n"
        );
    }

    #[test]
    fn a_fence_keeps_its_code_and_loses_its_decoration() {
        let source = "```mise-toml [mise.toml]\n[tools]\n# [x](/faq.html) <Foo /> ::: tip\nnode = \"24\"\n\n\n```\n\n```toml editor share\na = 1\n```\n\n````md\n```sh\n:::\n```\n````\n";
        assert_eq!(
            page(source),
            "`mise.toml`:\n\n```toml\n[tools]\n# [x](/faq.html) <Foo /> ::: tip\nnode = \"24\"\n\n\n```\n\n```toml\na = 1\n```\n\n````md\n```sh\n:::\n```\n````\n"
        );
    }

    #[test]
    fn inline_markup_is_plain_markdown() {
        let source = "## Tools {#tools}\n\nNew <Badge type=\"warning\" text=\"experimental\" /> and <span v-pre>`{{ x }}`</span>, <code v-pre>{{ y }}</code>, `<Tab>` and `[a](/faq.html)`.\n\nSee [`[tasks]`](/tasks/ \"Tasks\"), [home](/), [x](https://mise.jdx.dev/tasks/#a) and [gone](/gone.html).\n\n[ref]: /lang/node.html\n";
        assert_eq!(
            page(source),
            "## Tools\n\nNew (experimental) and `{{ x }}`, <code>{{ y }}</code>, `<Tab>` and `[a](/faq.html)`.\n\nSee [`[tasks]`](tasks/index.md \"Tasks\"), [home](index.md), [x](tasks/index.md#a) and [gone](https://mise.jdx.dev/gone.html).\n\n[ref]: lang/node.md\n"
        );
    }

    #[test]
    fn an_autolink_to_a_page_is_a_link_to_its_markdown() {
        assert_eq!(
            md(
                "cli/token.md",
                "See <https://mise.jdx.dev/faq.html#a>, <https://mise.jdx.dev/schema/mise.json>, <https://example.com/faq.html> and `<https://mise.jdx.dev/faq.html>`.\n"
            )
            .unwrap(),
            "See [../faq.md#a](../faq.md#a), <https://mise.jdx.dev/schema/mise.json>, <https://example.com/faq.html> and `<https://mise.jdx.dev/faq.html>`.\n"
        );
    }

    #[test]
    fn two_spaces_at_the_end_of_a_line_still_break_it() {
        assert_eq!(
            page("one  \ntwo   \nthree \n\n::: tip\nfour  \nfive\n:::\n"),
            "one  \ntwo  \nthree\n\n> [!TIP]\n> four  \n> five\n"
        );
    }

    #[test]
    fn a_fence_marker_in_a_comment_does_not_hide_a_script() {
        let source = "<!--\n```\n-->\n\n<script setup>\nconst board = [\n  { name: 'A', links: [{ icon: 'github', link: 'https://github.com/a' }] }\n]\n</script>\n\n<VPTeamMembers :members=\"board\" />\n";
        assert_eq!(page(source), "- [A](https://github.com/a)\n");
    }

    #[test]
    fn a_quoted_code_block_ends_with_its_quote() {
        // no closing marker: the block is over where the quote is
        assert_eq!(
            page("> ```sh\n> mise use node\n\n[Tasks](/tasks/) and <!-- x -->more\n"),
            "> ```sh\n> mise use node\n\n[Tasks](tasks/index.md) and more\n"
        );
        assert_eq!(
            section_ids("> ```md\n> ## In the code\n\n## After\n"),
            ["after".to_string()].into_iter().collect()
        );
    }

    #[test]
    fn a_v_pre_div_goes_with_its_own_closing_tag() {
        let source = "<div v-pre>\n<div class=\"a\">\ninner\n</div>\nafter `<div>` and <div>x\ny</div>\n</div>\n\nend\n";
        assert_eq!(
            page(source),
            "<div class=\"a\">\ninner\n</div>\nafter `<div>` and <div>x\ny</div>\n\nend\n"
        );
    }

    #[test]
    fn a_component_after_a_badge_is_still_an_error() {
        let err = md("faq.md", "New <Badge text=\"beta\" /> <Chart />.\n").unwrap_err();
        assert!(err.contains("no Markdown form for <Chart>"), "{err}");
    }

    #[test]
    fn a_heading_with_emphasis_keeps_the_id_that_links_use() {
        // a reader's id comes from the text it shows, `foo-bar`, not `foo-_bar_`
        assert_eq!(
            page("## Foo _Bar_ {#foo-_bar_}\n\n## snake_case and _.file\n"),
            "<a id=\"foo-_bar_\"></a>\n## Foo _Bar_\n\n<a id=\"snake-case-and-file\"></a>\n## snake_case and _.file\n"
        );
    }

    #[test]
    fn a_code_span_after_backticks_nothing_closes_is_still_code() {
        assert_eq!(
            page("Two `` and then `<Chart />` and [a](/faq.html).\n"),
            "Two `` and then `<Chart />` and [a](faq.md).\n"
        );
    }

    #[test]
    fn an_autolink_with_a_parenthesis_keeps_all_of_its_address() {
        assert_eq!(
            page("<https://mise.jdx.dev/tasks/?q=a)>\n"),
            "[tasks/index.md?q=a)](<tasks/index.md?q=a)>)\n"
        );
    }

    #[test]
    fn a_code_block_the_page_never_closes_keeps_its_last_lines() {
        assert_eq!(page("```\ncode  \n\n"), "```\ncode  \n\n");
    }

    #[test]
    fn a_v_pre_div_leaves_what_it_wraps() {
        let source =
            "<div v-pre>\n\n```jinja\n{{ x }}\n```\n\n</div>\n\n<div class=\"a\">\nkept\n</div>\n";
        assert_eq!(
            page(source),
            "```jinja\n{{ x }}\n```\n\n<div class=\"a\">\nkept\n</div>\n"
        );
    }

    #[test]
    fn links_are_relative_to_the_page() {
        assert_eq!(
            md(
                "tasks/index.md",
                "[faq](/faq.html) <a href=\"/lang/node.html\">n</a>\n"
            )
            .unwrap(),
            "[faq](../faq.md) <a href=\"../lang/node.md\">n</a>\n"
        );
    }

    #[test]
    fn settings_are_written_out() {
        let out = page("# Node\n\n<Settings child=\"node\" :level=\"3\" />\n\nAfter.\n");
        assert!(out.starts_with("# Node\n\nSet these under `[settings]` in a config file, with [`mise settings set`](cli/settings/set.md)"), "{out}");
        assert!(out.contains("\n\n<a id=\"node.mirror_url\"></a>\n### `node.mirror_url`\n\nWhere to download node from.\n\n- Type: `URL`\n- Default: unset\n\nSee [the node page](lang/node.md).\n\nAfter.\n"), "{out}");
    }

    #[test]
    fn team_members_come_from_the_page_script() {
        let source = "<script setup>\nconst board = [\n  {\n    name: 'A B',\n    links: [\n      { icon: 'github', link: 'https://github.com/ab' },\n    ]\n  },\n  {\n    name: 'C',\n    links: [{ icon: 'github', link: 'https://github.com/c' }]\n  }\n]\n</script>\n\n<VPTeamMembers :members=\"board\" />\n";
        assert_eq!(
            page(source),
            "- [A B](https://github.com/ab)\n- [C](https://github.com/c)\n"
        );
    }

    #[test]
    fn a_component_or_container_with_no_markdown_form_is_an_error() {
        assert_eq!(
            md("faq.md", "# T\n\n<Chart :data=\"d\" />\n").unwrap_err(),
            "docs/faq.md:3: no Markdown form for <Chart>: add one to build/agent_docs/page.rs"
        );
        assert_eq!(
            md("faq.md", "Text <NewThing>x</NewThing>.\n").unwrap_err(),
            "docs/faq.md:1: no Markdown form for <NewThing>: add one to build/agent_docs/page.rs"
        );
        assert_eq!(
            md("faq.md", "::: mystery\nx\n:::\n").unwrap_err(),
            "docs/faq.md:1: no Markdown form for a `::: mystery` container"
        );
        // Placeholders are not components.
        assert_eq!(page("Use <NAME> and <T>.\n"), "Use <NAME> and <T>.\n");
    }
}
