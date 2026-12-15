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

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

mod links;
mod page;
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
    let mut assets = BTreeSet::new();
    for (path, file) in walk(&docs, "")? {
        // The home page is a layout of components, and the README is for
        // people who edit the docs.
        if path == "index.md" || path == "README.md" {
            continue;
        }
        if path.ends_with(".md") {
            sources.insert(path, file);
        } else {
            assets.insert(path);
        }
    }
    // A Markdown file under `public/` is served as it is. The docs tooling
    // writes one where a page shows its content with a script, so it takes the
    // place of that page.
    for (path, file) in walk(&docs.join("public"), "")? {
        if path.ends_with(".md") {
            sources.insert(path, file);
        } else {
            assets.insert(path);
        }
    }
    sources.insert("index.md".to_string(), root.join(INDEX));

    let links = links::Links {
        pages: sources.keys().cloned().collect(),
        assets,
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
    for target in index
        .split("](")
        .skip(1)
        .filter_map(|s| s.split(')').next())
    {
        let target = target.strip_prefix(&site).unwrap_or(target);
        if target.ends_with(".md") && !links.pages.contains(target) {
            return Err(format!(
                "{INDEX} links to {target}, which is not a page: run `mise run render:llms`"
            ));
        }
        if let Some((path, text)) = pages.remove_entry(target) {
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
