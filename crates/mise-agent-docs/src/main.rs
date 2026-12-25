//! Writes the Markdown copy of every docs page into the built site, and
//! `llms-full.txt`, which holds all of them:
//!
//! ```sh
//! cargo run -p mise-agent-docs -- docs/.vitepress/dist
//! ```
//!
//! `mise run docs:build` runs it after VitePress. `docs/public/llms.txt` links
//! to the files it writes, and mise's own skill holds the same files: see
//! `build/agent_docs/mod.rs`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[path = "../../../build/agent_docs/mod.rs"]
mod agent_docs;

fn main() -> ExitCode {
    let Some(out) = std::env::args_os().nth(1).map(PathBuf::from) else {
        eprintln!("usage: mise-agent-docs <site directory>");
        return ExitCode::FAILURE;
    };
    match write_site(&repo_root(), &out) {
        Ok(summary) => {
            println!("{summary}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("mise-agent-docs: {err}");
            ExitCode::FAILURE
        }
    }
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn write_site(root: &Path, out: &Path) -> Result<String, String> {
    let pages = agent_docs::render(root, false)?;
    if let Some(stale) = agent_docs::stale_index(&pages) {
        return Err(stale);
    }
    for page in &pages {
        let file = out.join(&page.path);
        let dir = file.parent().expect("a page is below the site directory");
        fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        fs::write(&file, &page.text).map_err(|e| format!("{}: {e}", file.display()))?;
    }
    let full = llms_full(&agent_docs::render(root, true)?);
    let file = out.join("llms-full.txt");
    fs::write(&file, &full).map_err(|e| format!("{}: {e}", file.display()))?;
    Ok(format!(
        "wrote {} Markdown pages and llms-full.txt ({} bytes) to {}",
        pages.len(),
        full.len(),
        out.display()
    ))
}

/// Every page in one file, in the order of the index, each under the URL of
/// its own Markdown file.
fn llms_full(pages: &[agent_docs::Page]) -> String {
    let (index, pages) = pages.split_first().expect("the index is the first page");
    // The title and summary of the index, without its list of pages.
    let head = index
        .text
        .split("\n## ")
        .next()
        .unwrap_or_default()
        .trim_end();
    let mut out = format!(
        "{head}\n\nEvery page of the mise documentation in one file. \
         {site}/llms.txt lists the same pages as separate files.\n",
        site = agent_docs::SITE
    );
    for page in pages {
        out.push_str(&format!(
            "\n---\n\nSource: {}/{}\n\n{}",
            agent_docs::SITE,
            page.path,
            page.text
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::*;

    /// The lines of a page that are not in a code block.
    fn prose(text: &str) -> Vec<&str> {
        let mut fence: Option<String> = None;
        let mut out = vec![];
        for line in text.lines() {
            let bare = line.trim_start_matches([' ', '\t', '>']);
            let ticks: String = bare
                .chars()
                .take_while(|c| *c == '`' || *c == '~')
                .collect();
            match &fence {
                Some(open) => {
                    if ticks.len() >= open.len()
                        && ticks.starts_with(open.as_str())
                        && bare == ticks
                    {
                        fence = None;
                    }
                }
                None if ticks.len() >= 3 => fence = Some(ticks),
                None => out.push(line),
            }
        }
        out
    }

    /// The text of a line outside its code spans, as the renderer finds them.
    fn outside_code(line: &str) -> String {
        agent_docs::prose_text(line)
    }

    #[test]
    fn site_syntax_in_a_code_span_is_not_prose() {
        let text = outside_code("See ``<Settings />`` and `<Badge>`, not <Badge here.");
        assert_eq!(text, "See  and , not <Badge here.");
    }

    /// The page a relative link in the page at `from` leads to.
    fn resolve(from: &str, target: &str) -> String {
        let dir = from.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
        let mut parts: Vec<&str> = dir.split('/').filter(|p| !p.is_empty()).collect();
        for part in target.split('/') {
            match part {
                ".." => {
                    parts.pop();
                }
                "." | "" => {}
                part => parts.push(part),
            }
        }
        parts.join("/")
    }

    /// Where each link of a line leads, as written.
    fn targets(line: &str) -> Vec<String> {
        outside_code(line)
            .split("](")
            .skip(1)
            .filter_map(|s| s.split([')', ' ']).next())
            .map(String::from)
            .collect()
    }

    #[test]
    fn every_page_becomes_markdown_without_site_syntax() {
        let pages = agent_docs::render(&repo_root(), false).unwrap();
        let paths: BTreeSet<&str> = pages.iter().map(|p| p.path.as_str()).collect();
        assert!(pages.len() > 400, "only {} pages", pages.len());
        for expected in [
            "index.md",
            "configuration.md",
            "configuration/settings.md",
            "configuration/reference.md",
            "configuration/reference/vars.md",
            "tasks/index.md",
            "cli/use.md",
        ] {
            assert!(paths.contains(expected), "no {expected}");
        }
        assert!(!paths.contains("README.md"));
        assert!(!paths.contains("mise-en-place.md"));

        let mut problems = vec![];
        for page in &pages {
            assert!(
                !page.text.starts_with("---\n"),
                "{} keeps its frontmatter",
                page.path
            );
            for line in prose(&page.text) {
                let text = outside_code(line);
                let site_syntax = text.trim_start().starts_with(":::")
                    || text.contains("<script")
                    || text.contains("<Badge")
                    || text.contains("<Settings")
                    || text.contains("v-pre")
                    || text.contains("<!--")
                    || (text.starts_with('#') && text.contains("{#"));
                if site_syntax {
                    problems.push(format!("{}: {line}", page.path));
                }
                // A link to a page is a path to a file of the tree.
                for target in targets(line) {
                    let target = target.split('#').next().unwrap_or_default();
                    if target.starts_with('/')
                        || target.ends_with(".html")
                            && target.starts_with(agent_docs::SITE)
                            && !target.contains("/reference.html")
                    {
                        problems.push(format!("{}: link to {target}", page.path));
                    }
                    if target.is_empty() || target.contains("://") {
                        continue;
                    }
                    let file = resolve(&page.path, target);
                    if target.ends_with(".md") {
                        if !paths.contains(file.as_str()) {
                            problems.push(format!("{}: link to missing {target}", page.path));
                        }
                    } else if repo_root().join("docs").join(&file).is_file() {
                        // The skill holds pages only, so a path to any other
                        // file of the docs leads nowhere from it.
                        problems.push(format!(
                            "{}: link to {target}, which the Markdown tree does not hold",
                            page.path
                        ));
                    }
                }
            }
        }
        assert!(problems.is_empty(), "{}", problems.join("\n"));
    }

    #[test]
    fn the_index_lists_pages_that_exist_and_settings_are_written_out() {
        let pages = agent_docs::render(&repo_root(), false).unwrap();
        let index = &pages[0];
        assert_eq!(index.path, "index.md");
        assert_eq!(agent_docs::stale_index(&pages), None);
        let mut gone: Vec<agent_docs::Page> = pages
            .iter()
            .map(|page| agent_docs::Page {
                path: page.path.clone(),
                text: page.text.clone(),
            })
            .collect();
        gone[0].text.push_str("- [Gone](gone.md): moved\n");
        let stale = agent_docs::stale_index(&gone).unwrap();
        assert!(stale.contains("links to gone.md"), "{stale}");
        let listed = index.text.matches("](").count();
        assert!(listed > 150, "the index lists {listed} pages");
        // every link is to a file of the tree
        assert!(!index.text.contains("](http"), "{}", index.text);
        // The pages the index lists come first, in the order of its entries.
        // A page that only an entry's description links is not one of them.
        let mut entries: Vec<String> = vec![];
        for line in index.text.lines().filter(|line| line.starts_with("- [")) {
            let target = targets(line).remove(0);
            if !entries.contains(&target) {
                entries.push(target);
            }
        }
        let first: Vec<&str> = pages[1..=entries.len()]
            .iter()
            .map(|page| page.path.as_str())
            .collect();
        assert_eq!(first, entries);
        assert!(!entries.iter().any(|entry| entry == "cli/activate.md"));

        // build.rs watches the files and directories directly below docs/
        // that hold a page, and cannot see a new one. The index it also
        // watches has to change when one is added, so each is in it.
        let top = |path: &str| path.split('/').next().unwrap_or_default().to_string();
        let indexed: BTreeSet<String> = entries.iter().map(|entry| top(entry)).collect();
        let unindexed: Vec<String> = pages[1..]
            .iter()
            .map(|page| top(&page.path))
            .filter(|name| !indexed.contains(name))
            .collect();
        assert!(
            unindexed.is_empty(),
            "docs/public/llms.txt lists no page of {unindexed:?}: add one to docs/.vitepress/sidebar.ts"
        );
        assert!(index.text.contains("](cli/activate.md)"), "{}", index.text);

        let settings = pages
            .iter()
            .find(|p| p.path == "configuration/settings.md")
            .unwrap();
        assert!(settings.text.contains("\n### `jobs`\n"), "no jobs setting");
        assert!(
            settings
                .text
                .contains("- Environment variable: `MISE_JOBS`")
        );
        let node = pages.iter().find(|p| p.path == "lang/node.md").unwrap();
        assert!(node.text.contains("### `node.compile`"), "no node settings");
    }

    /// A link to a section names an id its page has: an anchor kept from the
    /// site, or the id a Markdown reader makes from the heading.
    #[test]
    fn a_link_to_a_section_names_an_id_of_its_page() {
        let pages = agent_docs::render(&repo_root(), false).unwrap();
        let ids: BTreeMap<&str, BTreeSet<String>> = pages
            .iter()
            .map(|page| (page.path.as_str(), agent_docs::section_ids(&page.text)))
            .collect();
        let mut problems = vec![];
        let mut checked = 0;
        for page in &pages {
            for line in prose(&page.text) {
                for target in targets(line) {
                    let Some((file, id)) = target.split_once('#') else {
                        continue;
                    };
                    if file.contains("://") || id.is_empty() {
                        continue;
                    }
                    let path = if file.is_empty() {
                        page.path.clone()
                    } else {
                        resolve(&page.path, file)
                    };
                    let Some(ids) = ids.get(path.as_str()) else {
                        continue;
                    };
                    checked += 1;
                    if !ids.contains(id) {
                        problems.push(format!("{}: {target}", page.path));
                    }
                }
            }
        }
        assert!(checked > 500, "only {checked} links to a section");
        assert!(
            problems.is_empty(),
            "{} links to a section that is not there:\n{}",
            problems.len(),
            problems.join("\n")
        );
    }

    #[test]
    fn llms_full_has_every_page_under_its_url() {
        let pages = agent_docs::render(&repo_root(), true).unwrap();
        let full = llms_full(&pages);
        assert!(full.starts_with("# mise"), "{}", &full[..200]);
        assert_eq!(
            full.matches("\n---\n\nSource: https://mise.jdx.dev/")
                .count(),
            pages.len() - 1
        );
        assert!(full.contains("Source: https://mise.jdx.dev/tasks/index.md\n\n# "));
        assert!(!full.contains("mise-en-place.md"));
        assert!(!full.contains("](../"), "a relative link in llms-full.txt");
        // a link to a section of its own page names that page
        assert!(
            full.contains("](https://mise.jdx.dev/bootstrap.md#hooks)"),
            "no link to bootstrap.md#hooks"
        );
    }
}
