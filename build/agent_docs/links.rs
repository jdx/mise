//! Rewrites a link in a docs page so that it works from a Markdown file: a
//! link to another page becomes a relative path to that page's `.md` file, and
//! a link to anything else the site serves becomes an absolute URL.

use std::collections::BTreeSet;

use super::SITE;

pub(crate) struct Links {
    /// Every Markdown file of the tree, such as `dev-tools/index.md`.
    pub(crate) pages: BTreeSet<String>,
    /// Every other file the site serves, such as `schema/mise.json`.
    pub(crate) assets: BTreeSet<String>,
    /// Write a link to a page as the URL of its Markdown, not as a path.
    pub(crate) absolute: bool,
}

impl Links {
    /// `url` as written in the page at `from`.
    pub(crate) fn rewrite(&self, from: &str, url: &str) -> String {
        if url.is_empty() || url.starts_with('#') {
            return url.to_string();
        }
        let dir = from.rsplit_once('/').map(|(dir, _)| dir).unwrap_or("");
        let (path, rest) = match url.find(['#', '?']) {
            Some(i) => url.split_at(i),
            None => (url, ""),
        };
        // `written` is false for a relative link, which may be text that only
        // looks like one; it changes only when it names a file that exists.
        let (site_path, written) = if let Some(path) = path.strip_prefix(SITE) {
            if !path.is_empty() && !path.starts_with('/') {
                return url.to_string();
            }
            (normalize(path), true)
        } else if path.contains("://") || path.starts_with("mailto:") || path.starts_with("//") {
            return url.to_string();
        } else if path.starts_with('/') {
            (normalize(path), true)
        } else {
            (normalize(&format!("{dir}/{path}")), false)
        };
        if let Some(page) = self.page(&site_path) {
            return if self.absolute {
                format!("{SITE}/{page}{rest}")
            } else {
                format!("{}{rest}", relative(dir, &page))
            };
        }
        if written || self.assets.contains(&site_path) {
            return format!("{SITE}/{site_path}{rest}");
        }
        url.to_string()
    }

    /// The Markdown file for a path of the site: `tasks/` is
    /// `tasks/index.md`, and `faq.html` and `faq` are `faq.md`.
    fn page(&self, path: &str) -> Option<String> {
        let candidates = if path.is_empty() {
            vec!["index.md".to_string()]
        } else if path.ends_with('/') {
            vec![format!("{path}index.md")]
        } else if let Some(stem) = path.strip_suffix(".html") {
            vec![format!("{stem}.md")]
        } else if path.ends_with(".md") {
            vec![path.to_string()]
        } else {
            vec![format!("{path}.md"), format!("{path}/index.md")]
        };
        candidates.into_iter().find(|c| self.pages.contains(c))
    }
}

/// Resolves `.` and `..`, and drops the leading slash. A trailing slash stays,
/// since it says the path is a directory.
fn normalize(path: &str) -> String {
    let mut parts: Vec<&str> = vec![];
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    let mut out = parts.join("/");
    if path.ends_with('/') && !out.is_empty() {
        out.push('/');
    }
    out
}

/// The path to `target` from a file in `dir`, both relative to the tree's root.
fn relative(dir: &str, target: &str) -> String {
    let from: Vec<&str> = dir.split('/').filter(|p| !p.is_empty()).collect();
    let to: Vec<&str> = target.split('/').collect();
    let shared = from
        .iter()
        .zip(&to[..to.len() - 1])
        .take_while(|(a, b)| a == b)
        .count();
    let mut parts = vec![".."; from.len() - shared];
    parts.extend(&to[shared..]);
    parts.join("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn links() -> Links {
        Links {
            pages: [
                "index.md",
                "faq.md",
                "tasks/index.md",
                "tasks/toml-tasks.md",
                "dev-tools/backends/aqua.md",
                "cli/use.md",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
            assets: ["schema/mise.json", "tasks/graph.png"]
                .into_iter()
                .map(String::from)
                .collect(),
            absolute: false,
        }
    }

    #[test]
    fn a_link_to_a_page_is_a_relative_path_to_its_markdown() {
        let l = links();
        assert_eq!(l.rewrite("faq.md", "/tasks/"), "tasks/index.md");
        assert_eq!(
            l.rewrite("faq.md", "/tasks/toml-tasks.html#run"),
            "tasks/toml-tasks.md#run"
        );
        assert_eq!(l.rewrite("tasks/toml-tasks.md", "/faq.html"), "../faq.md");
        assert_eq!(l.rewrite("tasks/toml-tasks.md", "/tasks/"), "index.md");
        assert_eq!(l.rewrite("tasks/toml-tasks.md", "./index.md"), "index.md");
        assert_eq!(l.rewrite("tasks/index.md", "toml-tasks"), "toml-tasks.md");
        assert_eq!(
            l.rewrite("dev-tools/backends/aqua.md", "../../cli/use.html"),
            "../../cli/use.md"
        );
        assert_eq!(l.rewrite("cli/use.md", "/tasks"), "../tasks/index.md");
        assert_eq!(l.rewrite("cli/use.md", "/"), "../index.md");
        assert_eq!(
            l.rewrite("faq.md", "https://mise.jdx.dev/cli/use.html#flags"),
            "cli/use.md#flags"
        );
    }

    #[test]
    fn a_link_to_a_page_can_be_the_url_of_its_markdown() {
        let l = Links {
            absolute: true,
            ..links()
        };
        assert_eq!(
            l.rewrite("tasks/index.md", "/faq.html#x"),
            "https://mise.jdx.dev/faq.md#x"
        );
        assert_eq!(
            l.rewrite("tasks/index.md", "./toml-tasks.md"),
            "https://mise.jdx.dev/tasks/toml-tasks.md"
        );
        assert_eq!(l.rewrite("tasks/index.md", "#x"), "#x");
    }

    #[test]
    fn a_link_to_anything_else_on_the_site_is_absolute() {
        let l = links();
        assert_eq!(
            l.rewrite("faq.md", "/schema/mise.json"),
            "https://mise.jdx.dev/schema/mise.json"
        );
        assert_eq!(
            l.rewrite("tasks/index.md", "./graph.png"),
            "https://mise.jdx.dev/tasks/graph.png"
        );
        assert_eq!(
            l.rewrite("faq.md", "/gone.html#x"),
            "https://mise.jdx.dev/gone.html#x"
        );
    }

    #[test]
    fn other_links_stay_as_written() {
        let l = links();
        for url in [
            "#anchor",
            "https://github.com/jdx/mise",
            "https://mise.jdx.dev.example.com/faq.html",
            "mailto:security@example.com",
            "not-a-file",
            "",
        ] {
            assert_eq!(l.rewrite("faq.md", url), url);
        }
    }
}
