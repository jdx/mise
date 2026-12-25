//! mise's documentation as plain Markdown, one file for each page of the site.
//!
//! The pages under `docs/` are written for VitePress: they hold frontmatter,
//! Vue components, `:::` containers and links to `.html` files. A reader that
//! is not a browser, such as a coding agent, gets these files instead. Two
//! things are made from them, by the same code so that they cannot differ:
//!
//! - `build.rs` packs them into the mise binary as the reference of mise's own
//!   skill (`src/skills/builtin.rs`).
//! - `crates/mise-agent-docs` writes them into the built site, where
//!   `llms.txt` links to them, and joins them into `llms-full.txt`.
//!
//! Both include this directory with `#[path]`, so it uses only what both have:
//! `regex` and `toml`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

mod links;
mod page;
#[cfg(test)]
pub(crate) use page::{prose_text, section_ids};
mod settings;

/// Where the docs are published.
pub(crate) const SITE: &str = "https://mise.jdx.dev";

/// The list of pages, which `docs/.vitepress/llms.ts` writes from the sidebar.
const INDEX: &str = "docs/public/llms.txt";

pub(crate) struct Page {
    /// Below the root of the docs, such as `tasks/index.md`.
    pub(crate) path: String,
    pub(crate) text: String,
}

/// Every page as Markdown: `index.md`, which lists the others, then the pages
/// in the order it lists them, then the ones it leaves out. A link to another
/// page is a relative path, or with `absolute` the URL of that page's Markdown,
/// for text that is not read from where the page is.
pub(crate) fn render(root: &Path, absolute: bool) -> Result<Vec<Page>, String> {
    let docs = root.join("docs");
    let mut sources: BTreeMap<String, PathBuf> = BTreeMap::new();
    for (path, file) in walk(&docs, "")? {
        // The home page is a layout of components, the README is for people who
        // edit the docs, and mise-en-place.md is the theme song page (matched
        // by excludedFromLlms in docs/.vitepress/llms.ts).
        if path == "index.md" || path == "README.md" || path == "mise-en-place.md" {
            continue;
        }
        if path.ends_with(".md") {
            sources.insert(path, file);
        }
    }
    // A Markdown file under `public/` is served as it is. The docs tooling
    // writes one where a page shows its content with a script, so it takes the
    // place of that page.
    for (path, file) in walk(&docs.join("public"), "")? {
        if path.ends_with(".md") {
            sources.insert(path, file);
        }
    }
    sources.insert("index.md".to_string(), root.join(INDEX));

    let links = links::Links {
        pages: sources.keys().cloned().collect(),
        absolute,
    };
    let settings = settings::Settings::parse(&read(&root.join("settings.toml"))?)?;
    let ctx = page::Context {
        links: &links,
        settings: &settings,
    };
    let mut pages = BTreeMap::new();
    for (path, file) in &sources {
        pages.insert(path.clone(), page::transform(&ctx, path, &read(file)?)?);
    }

    let index = pages.remove("index.md").expect("the index is a source");
    let mut ordered = vec![];
    let site = format!("{SITE}/");
    let targets = |text: &str| -> Vec<String> {
        text.split("](")
            .skip(1)
            .filter_map(|s| s.split(')').next())
            .map(|target| target.strip_prefix(&site).unwrap_or(target).to_string())
            .collect()
    };
    // The order is that of the entries, each a list item that starts with its
    // link. A page that an entry's description mentions keeps its own place.
    for entry in index.lines().filter(|line| line.starts_with("- [")) {
        let page = targets(entry)
            .first()
            .and_then(|target| pages.remove_entry(target));
        if let Some((path, text)) = page {
            ordered.push(Page { path, text });
        }
    }
    let mut out = vec![Page {
        path: "index.md".to_string(),
        text: index,
    }];
    out.extend(ordered);
    out.extend(pages.into_iter().map(|(path, text)| Page { path, text }));
    Ok(out)
}

/// What is wrong with the index, if it was written before a page moved or
/// went: it links to a page that is not there. `render` does not fail on it,
/// because `mise run render:llms`, which writes the index again, builds mise
/// first, and that build renders these pages.
pub(crate) fn stale_index(pages: &[Page]) -> Option<String> {
    let (index, rest) = pages.split_first()?;
    let site = format!("{SITE}/");
    index
        .text
        .split("](")
        .skip(1)
        .filter_map(|s| s.split(')').next())
        .map(|target| target.strip_prefix(&site).unwrap_or(target))
        .filter(|target| target.ends_with(".md") && !target.contains("://"))
        .find(|target| !rest.iter().any(|page| page.path == *target))
        .map(|target| {
            format!("{INDEX} links to {target}, which is not a page: run `mise run render:llms`")
        })
}

fn read(file: &Path) -> Result<String, String> {
    fs::read_to_string(file)
        .map(|text| text.replace("\r\n", "\n"))
        .map_err(|e| format!("{}: {e}", file.display()))
}

/// The files below `dir`, each with its path relative to it. Leaves out what
/// is not part of the site: hidden directories, dependencies and `public/`,
/// whose files are served from the root.
fn walk(dir: &Path, prefix: &str) -> Result<Vec<(String, PathBuf)>, String> {
    let mut out = vec![];
    let entries = fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        if path.is_dir() {
            let skip = name.starts_with('.')
                || name == "node_modules"
                || (prefix.is_empty() && name == "public");
            if !skip {
                out.extend(walk(&path, &format!("{prefix}{name}/"))?);
            }
        } else {
            out.push((format!("{prefix}{name}"), path));
        }
    }
    out.sort();
    Ok(out)
}
