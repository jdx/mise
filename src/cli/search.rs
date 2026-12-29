use demand::DemandOption;
use demand::Select;
use itertools::Itertools;
use jdx_err::Result;
use jdx_err::bail;
use jdx_err::err;
use xx::regex;

use crate::backend::packslip as packslip_backend;
use crate::fuzzy::{FuzzyMatcher, FuzzyPattern};
use crate::registry::RegistryTool;
use crate::tool_catalog::{ToolCatalogEntry, ToolCatalogSource};
use crate::ui::table::MiseTable;

#[derive(Debug, Clone, usage_rs::ValueEnum)]
pub(crate) enum MatchType {
    Equal,
    Contains,
    Fuzzy,
}

/// Search for available tools
///
/// Searches the registry and the tool lists of installed backend plugins for
/// tools matching NAME, and the tools `[tool_alias]` defines. When nothing
/// matches, it also searches the aqua registry. Prefix NAME with `npm:`,
/// `cargo:`, `conda:`, `gem:`, or `dotnet:` to also search that package
/// registry, or pass `--all` to search every source.
///
/// Matching is fuzzy by default. Use `--match-type equal` or
/// `--match-type contains` for stricter matches.
#[derive(Debug, usage_rs::Args)]
#[usage(
    example(
        r###"mise search jq
Tool  Description
jq    Command-line JSON processor. https://github.com/jqlang/jq
jqp   A TUI playground to experiment with jq. https://github.com/noahgorstein/jqp
jiq   jid on jq - interactive JSON query tool using jq expressions. https://github.com/fiatjaf/jiq
gojq  Pure Go implementation of jq. https://github.com/itchyny/gojq"###,
        help = "Fuzzy-search the registry for jq"
    ),
    example(
        r###"mise search --match-type equal npm:typescript-language-server
Tool                            Description
npm:typescript-language-server  Language Server Protocol (LSP) implementation for TypeScript using tsserver"###,
        help = "Look up one npm package by its exact name"
    ),
    example(
        r###"mise search --interactive"###,
        help = "Pick a tool from a filterable list"
    ),
    verbatim_doc_comment
)]
pub(crate) struct Search {
    /// The tool to search for
    name: Option<String>,

    /// Search every source: the registry, aqua, installed backend plugins, and
    /// the npm, cargo, conda, gem, and dotnet package registries
    #[usage(long, short)]
    all: bool,

    /// Show an interactive search menu
    #[usage(long, short, conflicts = &["match_type", "no_header"])]
    interactive: bool,

    /// Match type: equal, contains, or fuzzy
    #[usage(long, short, value_enum, default = "fuzzy")]
    match_type: MatchType,

    /// Do not print the table header
    #[usage(long, alias = "no-headers")]
    no_header: bool,

    /// Print all tools with descriptions for shell completions
    #[usage(long, hide = true)]
    complete: bool,

    /// Print only tool identifiers for shell completions
    #[usage(long, hide = true)]
    complete_ids: bool,
}

impl Search {
    pub(crate) async fn run(self) -> Result<()> {
        let query = self.name.as_deref().unwrap_or_default();
        if self.complete || self.complete_ids {
            let tools = crate::tool_catalog::search(query).await;
            self.print_completions(&tools, self.complete)?;
            return Ok(());
        }
        let (catalog, package_registry) = tokio::join!(
            crate::tool_catalog::search(query),
            crate::tool_catalog::search_package_registry(query, self.all),
        );
        let tools = crate::tool_catalog::with_aliases(catalog)
            .await
            .into_iter()
            .chain(package_registry)
            .unique_by(|tool| tool.id.clone())
            .collect_vec();
        if self.interactive {
            self.interactive(&tools)?;
        } else {
            self.display_table(&tools)?;
        }
        Ok(())
    }

    fn interactive(&self, tools: &[ToolCatalogEntry]) -> Result<()> {
        if mise_util::env::prompts_disabled() {
            jdx_err::bail!("--interactive needs a prompt, but `prompt` is disabled");
        }
        let theme = crate::ui::theme::get_theme();
        let mut s = Select::new("Tool")
            .description("Search a tool")
            .filtering(true)
            .filterable(true)
            .theme(&theme);
        for tool in tools {
            s = s.option(
                DemandOption::new(tool.id.as_str())
                    .label(tool.id.as_str())
                    .description(&search_description(tool)),
            );
        }
        match s.run() {
            Ok(_) => Ok(()),
            Err(err) => {
                if err.kind() == std::io::ErrorKind::Interrupted {
                    // user interrupted, exit gracefully
                    Ok(())
                } else {
                    Err(err!(err))
                }
            }
        }
    }

    fn display_table(&self, catalog: &[ToolCatalogEntry]) -> Result<()> {
        let tools = self
            .get_matches(catalog)
            .into_iter()
            .map(|(short, description)| vec![short, description])
            .collect_vec();
        if tools.is_empty() {
            let name = self.name.as_deref().unwrap_or_default();
            let mut message =
                format!("tool {name} not found in registry or installed backend catalogs");
            if let Some(hint) = self.not_found_hint(name) {
                message = format!("{message}\n{hint}");
            }
            bail!(message);
        }

        let mut table = MiseTable::new(self.no_header, &["Tool", "Description"]);
        for row in tools {
            table.add_row(row);
        }
        table.print()
    }

    /// Where else to look for a tool no source had.
    fn not_found_hint(&self, name: &str) -> Option<String> {
        let searchable = crate::tool_catalog::searchable_package_registries();
        if let Some((backend, _)) = name.split_once(':') {
            let unsearchable = crate::tool_catalog::has_no_search(backend);
            return unsearchable.then(|| {
                format!(
                    "mise cannot search {backend} packages; run `mise ls-remote {name}` to check for that exact name"
                )
            });
        }
        if searchable.is_empty() || self.all {
            return None;
        }
        let example = searchable.first()?;
        Some(format!(
            "Run `mise search --all {name}` to also search packages from {}, or `mise search {example}:{name}` for just one of them",
            searchable.join(", "),
        ))
    }

    fn get_matches(&self, catalog: &[ToolCatalogEntry]) -> Vec<(String, String)> {
        let name = self.name.as_deref().unwrap_or("");
        let mut fuzzy_matcher = FuzzyMatcher::default();
        let fuzzy_pattern = FuzzyPattern::new(&name.to_lowercase());
        let mut matches = catalog
            .iter()
            .filter_map(|tool| {
                if name.is_empty() {
                    Some((0, tool))
                } else {
                    match self.match_type {
                        MatchType::Equal => {
                            if tool.id == name || tool.name == name {
                                Some((0, tool))
                            } else {
                                None
                            }
                        }
                        MatchType::Contains => {
                            if tool.id.contains(name) || tool.name.contains(name) {
                                Some((0, tool))
                            } else {
                                None
                            }
                        }
                        MatchType::Fuzzy => {
                            let candidate = if name.contains(':') {
                                &tool.id
                            } else {
                                &tool.name
                            };
                            fuzzy_matcher
                                .score_pattern(&candidate.to_lowercase(), &fuzzy_pattern)
                                .map(|score| (score, tool))
                        }
                    }
                }
            })
            .map(|(score, tool)| (score, tool.id.clone(), search_description(tool)))
            .collect_vec();

        if matches.is_empty() || self.all {
            matches.extend(self.get_aqua_matches(name, &mut fuzzy_matcher, &fuzzy_pattern));
        }

        matches
            .into_iter()
            .sorted_by_key(|(score, _short, _description)| std::cmp::Reverse(*score))
            // With --all, an aqua package can translate to the same backend id
            // as a package registry result (e.g. cargo:jaq)
            .unique_by(|(_score, short, _description)| short.clone())
            .map(|(_score, short, description)| (short, description))
            .collect()
    }

    fn get_aqua_matches(
        &self,
        name: &str,
        fuzzy_matcher: &mut FuzzyMatcher,
        fuzzy_pattern: &FuzzyPattern,
    ) -> Vec<(u32, String, String)> {
        if name.is_empty() {
            return vec![];
        }

        crate::aqua::aqua_registry_wrapper::aqua_search_entries()
            .filter_map(|entry| {
                let tool_name = entry.name();
                let score = if entry.backend_matches(name) {
                    Some(0)
                } else {
                    match self.match_type {
                        MatchType::Equal => {
                            if tool_name == name || entry.id == name {
                                Some(0)
                            } else {
                                None
                            }
                        }
                        MatchType::Contains => {
                            if tool_name.contains(name) || entry.id.contains(name) {
                                Some(0)
                            } else {
                                None
                            }
                        }
                        MatchType::Fuzzy => {
                            fuzzy_matcher.score_pattern(&tool_name.to_lowercase(), fuzzy_pattern)
                        }
                    }
                }?;

                let search_backend = entry.backend();
                let description = get_aqua_description(entry.id, &search_backend);

                Some((score, search_backend, description))
            })
            // Distinct aqua packages can translate to the same backend
            // (e.g. crates.io/eza and eza-community/eza both to cargo:eza)
            .unique_by(|(_score, search_backend, _description)| search_backend.clone())
            .collect()
    }

    fn print_completions(&self, tools: &[ToolCatalogEntry], descriptions: bool) -> Result<()> {
        for tool in tools {
            if descriptions {
                miseprintln!(
                    "{}:{}",
                    tool.id.replace(':', "\\:"),
                    tool.selector_description().replace(':', "\\:")
                );
            } else {
                miseprintln!("{}", tool.id);
            }
        }
        Ok(())
    }
}

fn search_description(tool: &ToolCatalogEntry) -> String {
    match &tool.source {
        ToolCatalogSource::Registry(registry_tool) => get_description(
            registry_tool,
            tool.description.as_deref(),
            tool.url.as_deref(),
        ),
        ToolCatalogSource::Backend => format_description(
            tool.description.as_deref().unwrap_or(&tool.id),
            tool.url.as_deref().unwrap_or_default(),
        ),
    }
}

/// `description` and `url` are the ones to show for `tool`: a `[tool_alias]` can set its own.
fn get_description(tool: &RegistryTool, description: Option<&str>, url: Option<&str>) -> String {
    let description = description.unwrap_or_default();
    // an explicit registry url is the real homepage; the backend-derived link
    // is only a guess (e.g. a tool published from a monorepo)
    let url = url.or(tool.url).map(str::to_string).or_else(|| {
        tool.backends()
            .into_iter()
            .filter(|b| crate::backend::is_backend_name_allowed(b.split(':').next().unwrap_or(b)))
            .find_map(inferred_url)
    });
    format_description(description, url.as_deref().unwrap_or_default())
}

fn format_description(description: &str, url: &str) -> String {
    match (description.is_empty(), url.is_empty()) {
        (true, _) => url.to_string(),
        (false, true) => description.to_string(),
        (false, false) => format!("{description}. {url}"),
    }
}

fn inferred_url(backend: &str) -> Option<String> {
    let (prefix, slug) = backend.split_once(':')?;
    let slug = regex!(r"^(.*?)\[.*\]$").replace_all(slug, "$1");
    backend_homepage_url(prefix, &slug)
}

/// The project page a backend name points to, or `None` when the name does not
/// say where that is. The registry page does the same in `docs/registry.data.ts`.
fn backend_homepage_url(prefix: &str, slug: &str) -> Option<String> {
    if matches!(prefix, "asdf" | "spm" | "vfox")
        && (slug.starts_with("https://") || slug.starts_with("http://"))
    {
        return Some(slug.to_string());
    }
    let url = match prefix {
        "aqua" => {
            let mut parts = slug.split('/');
            let (owner, repo) = (parts.next()?, parts.next()?);
            // a GitHub owner has no dot: this is a host, as in `oracle.com/sqlcl`
            if owner.contains('.') {
                return None;
            }
            format!("https://github.com/{owner}/{repo}")
        }
        "packslip" => {
            // the project name is a github.com repository or a vendor's host
            let project = packslip_backend::project_name(slug).ok()?;
            match packslip::model::repository(&project) {
                Some((host, owner, repo)) => format!("https://{host}/{owner}/{repo}"),
                None => format!("https://{}", packslip::model::project_host(&project)),
            }
        }
        "asdf" | "github" | "spinel" | "spm" | "vfox" => format!("https://github.com/{slug}"),
        "gitlab" => format!("https://gitlab.com/{slug}"),
        "forgejo" => format!("https://codeberg.org/{slug}"),
        "core" => format!("https://mise.jdx.dev/lang/{slug}.html"),
        "cargo" => format!("https://crates.io/crates/{slug}"),
        "conda" => format!("https://anaconda.org/conda-forge/{slug}"),
        "dotnet" => format!("https://www.nuget.org/packages/{slug}"),
        "gem" => format!("https://rubygems.org/gems/{slug}"),
        "go" => format!("https://pkg.go.dev/{slug}"),
        "npm" => format!("https://www.npmjs.com/package/{slug}"),
        "pipx" | "pypi" => format!("https://pypi.org/project/{slug}"),
        _ => return None,
    };
    Some(url)
}

fn get_aqua_description(id: &str, search_backend: &str) -> String {
    let fallback = search_backend.to_string();
    let Ok(pkg) =
        crate::aqua::standard_registry::package(id).unwrap_or_else(|| Ok(Default::default()))
    else {
        return fallback;
    };

    let backend = if !pkg.repo_owner.is_empty() && !pkg.repo_name.is_empty() {
        format!("https://github.com/{}/{}", pkg.repo_owner, pkg.repo_name)
    } else {
        let (backend_type, tool) = search_backend.split_once(':').unwrap_or_default();
        backend_homepage_url(backend_type, tool).unwrap_or(fallback)
    };

    match pkg.description.as_deref().filter(|d| !d.is_empty()) {
        Some(description) => format!("{description}. {backend}"),
        None => backend,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn description_prefers_registry_url() {
        // oc's first backend is http:oc, which must not become github.com/oc
        let tool = crate::registry::REGISTRY.get("oc").unwrap();
        assert_eq!(
            get_description(tool, tool.description, None),
            "OpenShift Client CLI (oc). https://github.com/openshift/oc"
        );
    }

    #[test]
    fn description_does_not_repeat_the_packslip_host() {
        let tool = crate::registry::REGISTRY.get("jactionlint").unwrap();
        assert!(
            get_description(tool, tool.description, None)
                .ends_with(". https://github.com/jdx/jactionlint"),
            "{}",
            get_description(tool, tool.description, None)
        );
    }

    #[test]
    fn infers_urls_from_backend_names() {
        for (backend, url) in [
            ("packslip:github.com/o/r", "https://github.com/o/r"),
            ("packslip:o/r", "https://github.com/o/r"),
            ("packslip:github.com/o/r/sub", "https://github.com/o/r"),
            ("packslip:tool.example.com", "https://tool.example.com"),
            ("packslip:example.com/tool", "https://example.com"),
            ("aqua:o/r/cmd", "https://github.com/o/r"),
            ("github:o/r[bin=x]", "https://github.com/o/r"),
            ("gitlab:o/r", "https://gitlab.com/o/r"),
            ("spinel:o/r", "https://github.com/o/r"),
            ("forgejo:o/r", "https://codeberg.org/o/r"),
            ("asdf:https://example.com/p", "https://example.com/p"),
            ("gem:bundler", "https://rubygems.org/gems/bundler"),
        ] {
            assert_eq!(inferred_url(backend).as_deref(), Some(url), "{backend}");
        }
        for backend in [
            "http:nim",
            "s3:tool",
            "aqua:oracle.com/sqlcl",
            "packslip:github.com",
        ] {
            assert_eq!(inferred_url(backend), None, "{backend}");
        }
    }
}
