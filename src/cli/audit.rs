use std::collections::HashMap;

use console::style;
use indexmap::IndexSet;
use itertools::Itertools;
use jdx_err::{Result, ensure};
use serde::Serialize;

use crate::args::ToolArg;
use crate::audit::{self, Finding, Severity, Unchecked, sarif};
use crate::cli::project_tools::{ProjectTools, Resolution};
use crate::ui::table::MiseTable;
use crate::{dirs, exit};

/// Check tool versions for known vulnerabilities
///
/// Looks up each tool version the current config uses in the OSV.dev
/// vulnerability database and lists the advisories that affect it. Exits
/// with status 1 when it finds any. Run `mise upgrade --vulnerable` to
/// upgrade only the affected tools.
///
/// Package registry tools (npm, pipx, cargo, gem, go, dotnet) are looked up
/// by package name. Tools released from GitHub (github, aqua, packslip) are
/// looked up by repository and release tag, and Go programs also as Go
/// modules. Of the core tools, go, node, python, deno, bun and erlang are
/// covered. Other tools are listed as not checked.
///
/// Severity is the rating the advisory database gives, or else the one the
/// advisory's CVSS vector (v4, v3 or v2) scores. `--json` also gives that
/// vector and its base score.
///
/// `--monorepo` checks the monorepo root and every directory in
/// `[monorepo].config_roots` in one run, each with the configs it would see if
/// mise ran there. The table and `--json` list a tool version once however many
/// of them ask for it, while SARIF has a result for each line that asks for it,
/// so projects that include the same file share one. A `[tool_alias]` that
/// gives a tool another backend has to be the same in all of these directories
/// and in the current one, or the audit fails.
///
/// `--inactive` also checks every installed version that the current config does
/// not ask for, which are the rest of the versions `mise ls` lists. It finds
/// what other projects left installed. `mise upgrade --vulnerable --inactive`
/// upgrades the affected ones. A package from a private registry is not looked
/// up, and for these versions the registry is the one recorded when they were
/// installed. `npm:` installs, gems installed without a `source` option, and any
/// install made without the identity install layout have no such record, so mise
/// goes by the tool's options and the settings in effect now.
///
/// `--no-global` leaves out the tools that only global and system configs or
/// `MISE_<TOOL>_VERSION` environment variables ask for, so that the result
/// depends on the project alone.
///
/// `--json` prints an object with two lists. Each entry of `vulnerabilities`
/// has `tool`, `version`, `id`, `aliases`, `severity`, `cvss`, `summary`,
/// `fixed`, `url` and `source`, and each entry of `unchecked` has `tool`,
/// `version` and `source`. `source` says what asked for the version: its
/// `type`, and the `path` of the file when it is one. The `type` is `unknown`
/// for an installed version that `--inactive` adds.
///
/// `--format sarif` prints a SARIF 2.1.0 log, which GitHub code scanning
/// accepts. Each result points at the line of the config file that asks for
/// the tool, relative to the root of the git repository. For a tool a config
/// gets from a local file in its `include`, that is the line of the included
/// file. An advisory for a version that no file asks for, such as one named on
/// the command line or one that `--inactive` adds, has no location to report,
/// so it is listed as a notification instead of a result. Nothing is printed
/// when a version does not resolve, so a partial report cannot close alerts.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment,
    example(r###"mise audit
Tool        Version  ID                   Severity  Fixed    Summary
npm:lodash  4.17.15  GHSA-35jh-r3h4-6jhm  high      4.17.21  Command Injection in lodash
go          1.22.0   GO-2024-2887         -         1.22.4   Unexpected behavior from Is methods for IPv4-mapped IPv6 addresses in net/netip"###,
        help = "Check every tool in the current config"),
    example(r###"mise audit node python"###,
        help = "Check only some tools"),
    example(r###"mise audit --inactive"###,
        help = "Check every installed version, not only those the current config uses"),
    example(r###"mise audit --json"###,
        help = "Print the advisories as JSON"),
    example(r###"mise audit --monorepo --no-global"###,
        help = "Check every project of a monorepo, without your global tools"),
    example(r###"mise audit --format sarif > mise-audit.sarif"###,
        help = "Write a report for GitHub code scanning"))]
pub(crate) struct Audit {
    /// Tools to check, such as `node` or `node@20`
    ///
    /// Checks every tool in the current config when omitted.
    #[usage(value_name = "TOOL@VERSION")]
    tool: Vec<ToolArg>,

    /// Also check installed versions that the current config does not ask for
    ///
    /// With a tool named, checks every installed version of that tool.
    #[usage(long, verbatim_doc_comment, conflicts = ["no_global"])]
    inactive: bool,

    /// Output in JSON format, the same as `--format json`
    #[usage(short = 'J', long, overrides = "format")]
    json: bool,

    /// Output format [default: table]
    #[usage(long, value_enum, overrides = "json")]
    format: Option<AuditFormat>,

    /// Also check the tools of every config root in `[monorepo].config_roots`
    ///
    /// Requires `monorepo_root = true` and an explicit `config_roots` list in the
    /// monorepo root's config. Uses the active MISE_ENV.
    #[usage(long, env = "MISE_MONOREPO", verbatim_doc_comment)]
    monorepo: bool,

    /// Skip tools from global and system configs and `MISE_<TOOL>_VERSION`
    /// environment variables
    #[usage(long)]
    no_global: bool,

    /// Do not print the table header
    #[usage(long)]
    no_header: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, usage_rs::ValueEnum)]
pub(crate) enum AuditFormat {
    Table,
    Json,
    Sarif,
}

#[derive(Serialize)]
struct JsonReport<'a> {
    vulnerabilities: &'a [Finding],
    unchecked: &'a [Unchecked],
}

impl Audit {
    pub(crate) async fn run(self) -> Result<()> {
        mise_util::output::ignore_closed();
        if self.monorepo {
            ensure!(
                self.tool.iter().all(|t| t.tvr.is_none()),
                "TOOL@VERSION cannot be combined with --monorepo. Name the tool alone."
            );
        }
        if self.inactive {
            ensure!(
                self.tool.iter().all(|t| t.tvr.is_none()),
                "TOOL@VERSION cannot be combined with --inactive. Name the tool alone."
            );
        }
        let mut tools = ProjectTools::collect(
            &self.tool,
            self.monorepo,
            self.no_global,
            "mise audit",
            Resolution::Toolset,
        )
        .await?;
        if self.inactive {
            tools.add_installed(&self.tool).await?;
        }
        let ProjectTools {
            configs,
            items,
            unresolved,
            configured,
            ..
        } = tools;
        // The files each config includes, for SARIF to find a tool in.
        let mut includes = HashMap::new();
        for (path, cf) in configs.iter().flat_map(|c| &c.config_files) {
            includes.entry(path.clone()).or_insert_with(|| {
                cf.included_paths()
                    .into_iter()
                    .map(|path| sarif::Include {
                        remote: path.starts_with(*dirs::CACHE),
                        path,
                    })
                    .collect_vec()
            });
        }
        for t in &self.tool {
            let hint = if self.monorepo || self.inactive {
                String::new()
            } else {
                format!(" Pass {}@VERSION to check one.", t.ba)
            };
            ensure!(
                configured.contains(&t.ba),
                "no version of {} is configured{}.{hint}",
                t.ba,
                if self.inactive { " or installed" } else { "" }
            );
        }
        let unresolved = unresolved
            .iter()
            .map(|(ba, request)| format!("{ba}@{}", request.version()))
            .collect::<IndexSet<_>>();
        let report = audit::scan(items).await?;
        let format = match self.format {
            _ if self.json => AuditFormat::Json,
            Some(format) => format,
            None => AuditFormat::Table,
        };

        match format {
            AuditFormat::Table => self.display_report(&report)?,
            AuditFormat::Json => miseprintln!(
                "{}",
                serde_json::to_string_pretty(&JsonReport {
                    vulnerabilities: &report.findings,
                    unchecked: &report.unchecked,
                })?
            ),
            // Code scanning closes the alerts a report no longer has, so an
            // incomplete one is not printed.
            AuditFormat::Sarif if unresolved.is_empty() => {
                let log = sarif::log(&report, &sarif::source_root()?, &includes);
                miseprintln!("{}", serde_json::to_string_pretty(&log)?);
            }
            AuditFormat::Sarif => {}
        }
        ensure!(
            unresolved.is_empty(),
            "not checked, the version did not resolve: {}",
            unresolved.iter().join(", ")
        );
        if !report.findings.is_empty() {
            return Err(exit::request(1));
        }
        Ok(())
    }

    fn display_report(&self, report: &audit::Report) -> Result<()> {
        self.display_table(&report.findings)?;
        report.log_unchecked();
        let checked = report.checked;
        if report.findings.is_empty() {
            if checked > 0 {
                info!(
                    "no known vulnerabilities in {checked} tool version{}",
                    if checked == 1 { "" } else { "s" }
                );
            }
        } else {
            let tools = report.findings.iter().map(|f| &f.tool).unique().count();
            let n = report.findings.len();
            let mut upgrade = "mise upgrade --vulnerable".to_string();
            if self.inactive {
                // Without the names it would upgrade tools this audit left out.
                upgrade += " --inactive";
                for tool in &self.tool {
                    upgrade += &format!(" {}", tool.short);
                }
            }
            info!(
                "{n} known vulnerabilit{} in {tools} tool{}. Run `{upgrade}` to upgrade them.",
                if n == 1 { "y" } else { "ies" },
                if tools == 1 { "" } else { "s" },
            );
        }
        Ok(())
    }

    fn display_table(&self, findings: &[Finding]) -> Result<()> {
        if findings.is_empty() {
            return Ok(());
        }
        let mut table = MiseTable::new(
            self.no_header,
            &["Tool", "Version", "ID", "Severity", "Fixed", "Summary"],
        );
        for f in findings {
            table.add_row(vec![
                f.tool.clone(),
                f.version.clone(),
                f.id.clone(),
                display_severity(f.severity),
                if f.fixed.is_empty() {
                    "-".to_string()
                } else {
                    f.fixed.join(", ")
                },
                f.summary.clone(),
            ]);
        }
        table.print()
    }
}

fn display_severity(severity: Option<Severity>) -> String {
    match severity {
        None => "-".to_string(),
        Some(s @ (Severity::Critical | Severity::High)) => style(s).red().to_string(),
        Some(s @ Severity::Medium) => style(s).yellow().to_string(),
        Some(s @ Severity::Low) => style(s).dim().to_string(),
    }
}
