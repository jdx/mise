//! Release notes as HTML that stays inside the comment it is put in.
//!
//! The notes are text by strangers. They are parsed as Markdown and written
//! again as HTML, on one line, with every character of the text escaped:
//!
//! - GitHub ends a block of HTML at a blank line and reads Markdown after it,
//!   so without a line break nothing in the notes can leave the block.
//! - Without a `<` of their own they cannot close the section around them or
//!   write an HTML comment, which is how mise marks what it wrote, and a git
//!   trailer or a task list box needs a line of its own.
//! - A zero-width space goes where GitHub would read a mention or a reference
//!   to an issue, and links to GitHub go through redirect.github.com, which
//!   GitHub does not count as a reference.

use std::sync::LazyLock;

use itertools::Itertools;
use pulldown_cmark::{Event, Options, Parser, Tag};
use regex::Regex;

/// Notes as HTML, and whether they were cut short to fit.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Html {
    pub text: String,
    pub cut: bool,
}

/// Breaks up what GitHub would link without showing.
const BREAK: &str = "&#8203;";

/// `markdown` as at most `limit` bytes of HTML. `host` is the server of the
/// repository it is shown in: an Enterprise Server has no address that leads
/// to an issue without counting as a reference, so links to it are left out.
pub(super) fn render(markdown: &str, host: &str, limit: usize) -> Html {
    let mut writer = Writer {
        host,
        limit,
        out: String::new(),
        open: vec![],
        frames: vec![],
        text: String::new(),
        html: None,
        in_head: false,
        shown: false,
        cut: false,
    };
    let options = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH;
    for event in Parser::new_ext(markdown, options) {
        writer.event(event);
        if writer.cut {
            break;
        }
    }
    writer.flush();
    while !writer.open.is_empty() {
        writer.close();
    }
    Html {
        // Tags around nothing are no notes.
        text: if writer.shown {
            writer.out
        } else {
            String::new()
        },
        cut: writer.cut,
    }
}

struct Writer<'a> {
    host: &'a str,
    limit: usize,
    out: String,
    /// The tags to close, the innermost last.
    open: Vec<&'static str>,
    /// How many tags each Markdown element being read opened.
    frames: Vec<usize>,
    /// Text not written yet: what is left out between two pieces of text
    /// joins them, so it is looked at as a whole.
    text: String,
    /// The HTML of the notes' own block being read.
    html: Option<String>,
    in_head: bool,
    /// Whether any text was written.
    shown: bool,
    cut: bool,
}

impl Writer<'_> {
    fn event(&mut self, event: Event) {
        match event {
            Event::Start(tag) => {
                let before = self.open.len();
                self.start(tag);
                self.frames.push(self.open.len() - before);
            }
            Event::End(_) => {
                if let Some(html) = self.html.take() {
                    let text = without_tags(&html);
                    if !text.is_empty() {
                        self.open("p", "");
                        self.text.push_str(&text);
                        self.close();
                    }
                }
                for _ in 0..self.frames.pop().unwrap_or_default() {
                    if matches!(self.open.last(), Some(&"thead")) {
                        self.in_head = false;
                    }
                    self.close();
                }
            }
            Event::Text(text) => {
                if !self.in_code() {
                    self.text.push_str(&text);
                    return;
                }
                // Each line of a code block fits or not on its own.
                for line in text.split_inclusive('\n') {
                    self.shown |= self.push(&code_text(line));
                }
            }
            Event::Code(code) => {
                self.flush();
                self.shown |= self.push(&format!("<code>{}</code>", code_text(&code)));
            }
            Event::Html(html) => match &mut self.html {
                Some(block) => block.push_str(&html),
                None => self.text.push_str(&without_tags(&html)),
            },
            Event::InlineHtml(html) => {
                if html.to_ascii_lowercase().starts_with("<br") {
                    self.void("<br>");
                }
            }
            Event::SoftBreak => self.text.push(' '),
            Event::HardBreak => self.void("<br>"),
            Event::Rule => self.void("<hr>"),
            // Turned off in the options.
            Event::InlineMath(_)
            | Event::DisplayMath(_)
            | Event::FootnoteReference(_)
            | Event::TaskListMarker(_) => {}
        }
    }

    fn start(&mut self, tag: Tag) {
        match tag {
            Tag::Paragraph => self.open("p", ""),
            Tag::Heading { .. } => self.open("h5", ""),
            Tag::BlockQuote(_) => self.open("blockquote", ""),
            Tag::CodeBlock(_) => {
                self.open("pre", "");
                self.open("code", "");
            }
            Tag::HtmlBlock => self.html = Some(String::new()),
            Tag::List(Some(first)) => self.open("ol", &format!(" start=\"{first}\"")),
            Tag::List(None) => self.open("ul", ""),
            Tag::Item => self.open("li", ""),
            Tag::Table(_) => self.open("table", ""),
            Tag::TableHead => {
                self.open("thead", "");
                self.open("tr", "");
                self.in_head = true;
            }
            Tag::TableRow => self.open("tr", ""),
            Tag::TableCell if self.in_head => self.open("th", ""),
            Tag::TableCell => self.open("td", ""),
            Tag::Emphasis => self.open("em", ""),
            Tag::Strong => self.open("strong", ""),
            Tag::Strikethrough => self.open("del", ""),
            Tag::Link { dest_url, .. } => {
                if let Some(href) = link(&dest_url, self.host).filter(|_| !self.in_link()) {
                    self.open("a", &format!(" href=\"{}\"", escape(&href)));
                }
            }
            // An image would load from wherever the notes say: only its
            // description is kept. The rest is turned off in the options.
            _ => {}
        }
    }

    fn in_code(&self) -> bool {
        self.open.contains(&"pre")
    }

    fn in_link(&self) -> bool {
        self.open.contains(&"a")
    }

    /// Writes the text read so far.
    fn flush(&mut self) {
        if self.text.is_empty() {
            return;
        }
        let text = std::mem::take(&mut self.text);
        let (in_link, host) = (self.in_link(), self.host);
        let html = |text: &str| match in_link {
            true => plain(text),
            false => prose(text, host),
        };
        let whole = html(&text);
        if self.cut || whole.len() <= self.room() {
            self.shown |= self.push(&whole);
            return;
        }
        // As many of its words as fit: notes can be one long paragraph.
        let words = text
            .char_indices()
            .filter(|(_, c)| c.is_whitespace())
            .map(|(i, _)| i)
            .collect_vec();
        let fits = |end: usize| html(&text[..end]).len() <= self.room();
        let near = words.partition_point(|end| fits(*end));
        // A word can make the ones before it shorter, such as the rest of a
        // link, so the search may end next to one that fits.
        if let Some(end) = words[..near].iter().copied().rev().find(|end| fits(*end))
            && !text[..end].trim().is_empty()
        {
            self.shown |= self.push(&html(&text[..end]));
        }
        self.cut = true;
    }

    /// How many bytes fit with the tags that are still to be closed.
    fn room(&self) -> usize {
        let closing: usize = self.open.iter().map(|tag| tag.len() + 3).sum();
        self.limit.saturating_sub(self.out.len() + closing)
    }

    /// Writes `piece` if there is [`Self::room`], and says whether it did.
    /// Nothing is written after a piece that does not fit.
    fn push(&mut self, piece: &str) -> bool {
        let closing: usize = self.open.iter().map(|tag| tag.len() + 3).sum();
        if self.cut || self.out.len() + piece.len() + closing > self.limit {
            self.cut = true;
            return false;
        }
        self.out.push_str(piece);
        true
    }

    fn open(&mut self, tag: &'static str, attributes: &str) {
        self.flush();
        // Counts its own closing tag too.
        self.open.push(tag);
        let before = self.out.len();
        self.push(&format!("<{tag}{attributes}>"));
        if self.out.len() == before {
            self.open.pop();
        }
    }

    fn close(&mut self) {
        self.flush();
        if let Some(tag) = self.open.pop() {
            // `push` left room for it.
            self.out.push_str(&format!("</{tag}>"));
        }
    }

    fn void(&mut self, tag: &str) {
        self.flush();
        self.push(tag);
    }
}

/// The text in `html`, without its tags and comments. Whatever this misses is
/// text, which is escaped.
fn without_tags(html: &str) -> String {
    static TAGS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?s)<!--.*?(?:-->|\z)|</?[A-Za-z][^>]*>").unwrap());
    TAGS.replace_all(html, " ")
        .replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&amp;", "&")
        .split_whitespace()
        .join(" ")
}

/// Whether `c` shows nothing or changes the direction of the text around it.
fn is_hidden(c: char) -> bool {
    (c.is_control() && !matches!(c, '\n' | '\t'))
        || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}')
}

pub(super) fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// Code, in which GitHub links nothing, and whose line breaks are written as
/// entities.
fn code_text(text: &str) -> String {
    let text: String = text.chars().filter(|c| !is_hidden(*c)).collect();
    escape(&text).replace('\n', "&#10;")
}

/// Text that GitHub finds no mention, issue or issue address in.
pub(super) fn plain(text: &str) -> String {
    let chars = text
        .chars()
        .filter(|c| !is_hidden(*c))
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .collect_vec();
    let mut out = String::with_capacity(text.len());
    for (i, c) in chars.iter().enumerate() {
        out.push_str(&escape(&c.to_string()));
        // Text written after this one can begin with a digit.
        let number = || chars.get(i + 1).is_none_or(char::is_ascii_digit);
        let breaks = match c {
            // @user, @org/team, owner/repo@commit, #1, owner/repo#1
            '@' | '#' => true,
            // owner/repo/issues/1, in any address
            '/' => number(),
            // GH-1
            '-' => {
                number()
                    && i >= 2
                    && chars[i - 2].eq_ignore_ascii_case(&'g')
                    && chars[i - 1].eq_ignore_ascii_case(&'h')
            }
            _ => false,
        };
        if breaks {
            out.push_str(BREAK);
        }
    }
    out
}

/// [`plain`] text whose addresses are links. GitHub looks for none in HTML.
fn prose(text: &str, host: &str) -> String {
    static URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"https?://[^\s<>"]+"#).unwrap());
    let mut out = String::new();
    let mut end = 0;
    for found in URL.find_iter(text) {
        // Punctuation after an address is the sentence's.
        let url = found
            .as_str()
            .trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']', '\'', '*', '_']);
        out.push_str(&plain(&text[end..found.start()]));
        end = found.start() + url.len();
        match link(url, host) {
            Some(href) => {
                let label = issue_label(url).unwrap_or_else(|| url.to_string());
                out.push_str(&format!(
                    "<a href=\"{}\">{}</a>",
                    escape(&href),
                    plain(&label)
                ));
            }
            None => out.push_str(&plain(url)),
        }
    }
    out.push_str(&plain(&text[end..]));
    out
}

/// `#1` for the address of an issue or pull request, as GitHub shows it.
fn issue_label(url: &str) -> Option<String> {
    static ISSUE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^https?://[^/]+/[^/]+/[^/]+/(?:pull|issues|discussions)/([0-9]+)$").unwrap()
    });
    Some(format!("#{}", &ISSUE.captures(url)?[1]))
}

/// Where a link to `url` leads, if it may be one: to the web, and to GitHub
/// only by the address that makes no reference.
pub(super) fn link(url: &str, host: &str) -> Option<String> {
    let mut url = url::Url::parse(url.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let to = url.host_str()?.trim_end_matches('.').to_ascii_lowercase();
    if to == "github.com" || to == "www.github.com" {
        url.set_scheme("https").ok()?;
        url.set_host(Some("redirect.github.com")).ok()?;
        url.set_port(None).ok()?;
        url.set_username("").ok()?;
        url.set_password(None).ok()?;
    } else if to == host.trim_end_matches('.').to_ascii_lowercase() {
        return None;
    }
    Some(url.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn html(markdown: &str) -> String {
        let html = render(markdown, "github.com", 10_000);
        assert!(!html.cut);
        html.text
    }

    #[test]
    fn markdown_becomes_html() {
        for (markdown, expected) in [
            (
                "# New\n\nSome *big* **news**",
                "<h5>New</h5><p>Some <em>big</em> <strong>news</strong></p>",
            ),
            ("- a\n- b", "<ul><li>a</li><li>b</li></ul>"),
            ("3. a", "<ol start=\"3\"><li>a</li></ol>"),
            (
                "```sh\na\n\nb <c>\n```",
                "<pre><code>a&#10;&#10;b &lt;c&gt;&#10;</code></pre>",
            ),
            (
                "|a|b|\n|-|-|\n|1|2|",
                "<table><thead><tr><th>a</th><th>b</th></tr></thead><tr><td>1</td><td>2</td></tr></table>",
            ),
            (
                "[docs](https://example.com/?a=1&b=2) ![logo](https://example.com/x.png)",
                "<p><a href=\"https://example.com/?a=1&amp;b=2\">docs</a> logo</p>",
            ),
            (
                "See https://example.com/a.",
                "<p>See <a href=\"https://example.com/a\">https://example.com/a</a>.</p>",
            ),
        ] {
            assert_eq!(html(markdown), expected, "{markdown}");
        }
    }

    #[test]
    fn mentions_and_references_are_broken_up() {
        for (markdown, expected) in [
            ("@jdx", "@&#8203;jdx"),
            ("&#64;jdx", "@&#8203;jdx"),
            ("@<!-- x -->jdx", "@&#8203;jdx"),
            ("\\@jdx", "@&#8203;jdx"),
            ("Fixes #1", "Fixes #&#8203;1"),
            ("Fixes #<b></b>1", "Fixes #&#8203;1"),
            ("jdx/mise#1", "jdx/mise#&#8203;1"),
            ("jdx/mise@6140f1a", "jdx/mise@&#8203;6140f1a"),
            ("GH-1 gh-2 x-3", "GH-&#8203;1 gh-&#8203;2 x-3"),
            ("GH-<i></i>1", "GH-&#8203;1"),
            ("G\u{200b}H-1", "GH-&#8203;1"),
            ("jdx/mise/issues/1", "jdx/mise/issues/&#8203;1"),
            (
                "ftp://github.com/a/b/pull/1",
                "ftp://github.com/a/b/pull/&#8203;1",
            ),
            (
                "Fixes https://github.com/jdx/mise/pull/12.",
                "Fixes <a href=\"https://redirect.github.com/jdx/mise/pull/12\">#&#8203;12</a>.",
            ),
            (
                "https://git<!-- -->hub.com/jdx/mise/issues/1",
                "<a href=\"https://redirect.github.com/jdx/mise/issues/1\">#&#8203;1</a>",
            ),
            (
                "[x](https://x@WWW.GitHub.com.:443/jdx/mise/issues/1)",
                "<a href=\"https://redirect.github.com/jdx/mise/issues/1\">x</a>",
            ),
            (
                "[@jdx](https://example.com)",
                "<a href=\"https://example.com/\">@&#8203;jdx</a>",
            ),
        ] {
            assert_eq!(html(markdown), format!("<p>{expected}</p>"), "{markdown}");
        }
    }

    #[test]
    fn links_lead_only_to_the_web() {
        for url in [
            "javascript:alert(1)",
            "/a",
            "#a",
            "data:text/html,a",
            "mailto:a@b.c",
        ] {
            assert_eq!(link(url, "github.com"), None, "{url}");
        }
        // Nothing redirects to an Enterprise Server.
        for url in [
            "https://GHE.example/a/b/issues/1",
            "https://ghe.example./a/b/issues/1",
        ] {
            assert_eq!(link(url, "ghe.example"), None, "{url}");
            assert_eq!(link(url, "ghe.example."), None, "{url}");
        }
        assert_eq!(
            render("https://ghe.example/a/b/issues/1", "ghe.example", 1000).text,
            "<p>https://ghe.example/a/b/issues/&#8203;1</p>"
        );
    }

    /// What mise and the generated workflow look for in a comment or a
    /// description, and what would end the block of HTML, in every place
    /// Markdown has for it.
    #[test]
    fn nothing_leaves_the_block() {
        let attacks = [
            "</details>",
            "</code></pre></details>",
            "<!-- mise upgrade --pr -->",
            "- [x] <!-- mise rebase --> Tick",
            "<!-- mise updates: 01234567 -->",
            "<!-- mise release notes -->",
            "Mise-Upgrade-Fixup: mise/upgrade",
            "Co-authored-by: a <a@example.com>",
            "<img src=x onerror=alert(1)>",
            "<script>alert(1)</script>",
            "&lt;/details&gt;",
            "<details",
            "<!--",
        ];
        let places = [
            "{}",
            "a\n\n{}\n\nb",
            "`{}`",
            "```\n{}\n\n{}\n```",
            "    {}\n\n    {}",
            "# {}",
            "- {}\n\n  {}",
            "> {}",
            "[{}](https://example.com/{})",
            "![{}](https://example.com/{} \"{}\")",
            "|a|\n|-|\n|{}|",
            "<div>\n{}\n</div>",
            "\r\n{}\r{}\u{2028}{}",
        ];
        // A tag this writes, with the attributes it gives one.
        let tag = Regex::new(
            r#"</?(p|h5|blockquote|pre|code|ul|li|table|thead|tr|th|td|em|strong|del)>|<a href="[^"<>]*">|</a>|<ol start="\d+">|</ol>|<br>|<hr>"#,
        )
        .unwrap();
        for attack in attacks {
            for place in places {
                let markdown = place.replace("{}", attack);
                for limit in [10_000, 60, 20, 0] {
                    let html = render(&markdown, "github.com", limit).text;
                    assert!(html.len() <= limit);
                    assert!(!html.contains(['\n', '\r']), "{markdown:?}: {html}");
                    let rest = tag.replace_all(&html, "");
                    assert!(!rest.contains(['<', '>']), "{markdown:?}: {html}");
                    let mut open = vec![];
                    for found in tag.find_iter(&html) {
                        let name = found.as_str().trim_matches(['<', '>', '/']);
                        let name = name.split(' ').next().unwrap();
                        match found.as_str() {
                            "<br>" | "<hr>" => {}
                            tag if tag.starts_with("</") => assert_eq!(open.pop(), Some(name)),
                            _ => open.push(name),
                        }
                    }
                    assert!(open.is_empty(), "{markdown:?}: {html}");
                }
            }
        }
    }

    #[test]
    fn a_long_paragraph_is_cut_between_words() {
        let html = render("one two three four", "github.com", 16);
        assert_eq!(html.text, "<p>one two</p>");
        assert!(html.cut);
        let html = render(&"@someone's #1 ".repeat(1000), "github.com", 500);
        assert!(html.text.len() <= 500 && html.text.len() > 400);
        assert_eq!(
            html.text.matches('@').count(),
            html.text.matches("@&#8203;").count()
        );
        // Tags with nothing in them are left out.
        let html = render("incomprehensible", "github.com", 10);
        assert_eq!((html.text.as_str(), html.cut), ("", true));
    }

    #[test]
    fn long_notes_are_cut_between_pieces() {
        let html = render("one\n\ntwo **three**", "github.com", 25);
        assert_eq!(html.text, "<p>one</p><p>two </p>");
        assert!(html.cut);
        let html = render("```\none\ntwo\n```", "github.com", 34);
        assert_eq!(html.text, "<pre><code>one&#10;</code></pre>");
    }
}
