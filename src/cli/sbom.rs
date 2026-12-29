use itertools::Itertools;
use jdx_err::{Result, ensure};

use crate::audit::sarif;
use crate::cli::project_tools::{ProjectTools, Resolution};
use crate::sbom::Bom;

/// Print a software bill of materials (SBOM) for the project's tools
///
/// Writes a CycloneDX 1.6 JSON document listing each tool version the current
/// config uses, for handing to a security or compliance process. It reads the
/// same set of tools as `mise audit`, and identifies them the same way.
///
/// A tool has a package URL (`purl`) when `mise audit` can look it up: npm,
/// pipx, cargo, gem, go and dotnet packages, tools released from a GitHub or
/// GitLab repository (github, gitlab, aqua, packslip), and the core tools go,
/// node, python, deno, bun and erlang. Other tools are listed without one.
///
/// Download URLs, checksums and provenance come from `mise.lock`, for every
/// platform it has locked rather than only this one. Run `mise lock` first.
/// A tool without a lockfile entry is still listed, with no downloads.
///
/// The libraries inside a tool, such as the dependencies of an npm package, are
/// not listed, and neither are licenses, which mise does not know.
///
/// The document is printed even when a version does not resolve, listing that
/// tool without a version, and then the command exits with status 1.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example(
        r###"mise sbom > mise.cdx.json"###,
        help = "Write the bill of materials for the current project"
    ),
    example(
        r###"mise sbom --no-global > mise.cdx.json"###,
        help = "Leave out your global tools"
    ),
    example(
        r###"mise sbom --monorepo --no-global > mise.cdx.json"###,
        help = "List the tools of every project in a monorepo"
    )
)]
pub(crate) struct Sbom {
    /// Also list the tools of every config root in `[monorepo].config_roots`
    ///
    /// Requires `monorepo_root = true` and an explicit `config_roots` list in the
    /// monorepo root's config. Uses the active MISE_ENV.
    #[usage(long, env = "MISE_MONOREPO", verbatim_doc_comment)]
    monorepo: bool,

    /// Skip tools from global and system configs and `MISE_<TOOL>_VERSION`
    /// environment variables
    #[usage(long)]
    no_global: bool,
}

impl Sbom {
    pub(crate) async fn run(self) -> Result<()> {
        let tools = ProjectTools::collect(
            &[],
            self.monorepo,
            self.no_global,
            "mise sbom",
            Resolution::EachRequest,
        )
        .await?;
        // Config paths are given relative to the repository.
        let root = sarif::source_root()?;
        let project = if self.monorepo {
            tools.config.monorepo_root()
        } else {
            tools.config.project_root.clone()
        };
        let project = project
            .as_deref()
            .unwrap_or(&root)
            .file_name()
            .map_or_else(|| "project".into(), |n| n.to_string_lossy().into_owned());

        let mut bom = Bom::new(project);
        for (backend, tv, config) in &tools.items {
            bom.add(config, backend, tv, &root).await;
        }
        for (ba, request) in &tools.unresolved {
            bom.add_unresolved(ba, request, &root);
        }
        miseprintln!("{}", serde_json::to_string_pretty(&bom.document())?);

        let without_purl = bom.without_purl();
        if !without_purl.is_empty() {
            info!(
                "listed without a package URL, no known identity: {}",
                without_purl.join(", ")
            );
        }
        if !tools.other_os.is_empty() {
            warn!(
                "not listed, `os` excludes this machine: {}",
                tools.other_os.iter().join(", ")
            );
        }
        ensure!(
            tools.unresolved.is_empty(),
            "listed without a version, it did not resolve: {}",
            tools
                .unresolved
                .iter()
                .map(|(ba, request)| format!("{ba}@{}", request.version()))
                .unique()
                .join(", ")
        );
        Ok(())
    }
}
