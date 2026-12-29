use jdx_err::Result;
use tabled::{Table, Tabled};

use crate::config::Config;
use crate::skills::Copies;
use crate::ui::table;

/// List the skills of the active tools and of `[skills]`
///
/// Each line is a skill of a tool that is installed and active in the current
/// directory, or one `[skills]` declares that `mise install` has fetched, with
/// the version or commit it belongs to and the directory holding its
/// `SKILL.md`. mise's own skill, `mise`, is listed too unless the
/// `skills.builtin` setting is off.
#[derive(Debug, Default, usage_rs::Args)]
#[usage(
    visible_alias = "list",
    verbatim_doc_comment,
    example(
        r###"mise skills ls
Skill         Tool                        Version    Path
hk-configure  packslip:github.com/jdx/hk  2.5.0      ~/.local/share/mise/installs/packslip-github-com-jdx-hk/2.5.0/skills/hk-configure
hk-debug      packslip:github.com/jdx/hk  2.5.0      ~/.local/share/mise/installs/packslip-github-com-jdx-hk/2.5.0/skills/hk-debug
mise          mise                        2026.12.9  ~/.local/share/mise/builtin-skills/mise"###,
        help = "List the skills of the active tools, and mise's own"
    )
)]
pub(super) struct SkillsLs {
    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,
}

#[derive(Tabled)]
struct Row {
    #[tabled(rename = "Skill")]
    name: String,
    #[tabled(rename = "Tool")]
    tool: String,
    #[tabled(rename = "Version")]
    version: String,
    #[tabled(rename = "Path")]
    path: String,
}

impl SkillsLs {
    pub(super) async fn run(self) -> Result<()> {
        let config = Config::get().await?;
        let skills = crate::skills::active_skills(&config, Copies::Find).await?;
        // A declared skill that is not on disk is the one case an empty
        // listing cannot explain by itself, so say it before the listing.
        for missing in &skills.missing {
            warn!("{missing}");
        }
        let declared = skills.missing.iter().any(|missing| missing.from_config);
        if self.json {
            miseprintln!("{}", serde_json::to_string_pretty(&skills.found)?);
            return Ok(());
        }
        if skills.found.is_empty() {
            if skills.missing.is_empty() {
                miseprintln!("no skills declared by the active tools or [skills]");
            } else if declared {
                miseprintln!("skills are declared, but none are installed");
            } else {
                miseprintln!("the active tools declare skills, but none are installed");
            }
            return Ok(());
        }
        let rows = skills.found.into_iter().map(|s| Row {
            name: s.name,
            tool: s.tool,
            version: s.version,
            path: crate::file::display_path(&s.path),
        });
        let mut table = Table::new(rows);
        table::print(&mut table, false)
    }
}
