use std::borrow::Cow;
use std::collections::HashSet;

use super::configured_args::ConfiguredArgs;
use super::task_updates::{NamedTools, TaskCheck, TaskLookup, TaskUpdate};
use crate::args::ToolArg;
use crate::config::Config;
use crate::skills::{OutdatedSkill, SkillsScope};
use crate::task::declared_tools;
use crate::toolset::outdated_info::OutdatedInfo;
use crate::toolset::outdated_info::drop_replaced_inactive;
use crate::toolset::{
    ConfigScope, OutdatedSelection, ResolveOptions, ToolSource, Toolset, ToolsetBuilder,
};
use crate::ui::table;
use indexmap::IndexMap;
use itertools::Itertools;
use jdx_err::Result;
use serde::Serialize;
use tabled::Tabled;
use tabled::builder::Builder;
use tabled::settings::Remove;
use tabled::settings::location::ByColumnName;

/// Show outdated tool versions
///
/// Lists tools whose installed version is older than the newest version their
/// config request allows. For `node = "20"`, that is the newest 20.x release;
/// pass `--bump` to compare against the newest release overall instead. Run
/// `mise upgrade` to install the newer versions.
///
/// Without a tool argument, the skills `[skills]` declares that
/// `mise upgrade` would move are listed too, as `skill:<name>`.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment, after_long_help = AFTER_LONG_HELP,
    example(r###"mise outdated
name    requested  current  latest  source
node    20         20.0.0   20.1.0  ~/src/app/mise.toml
python  3.11       3.11.0   3.11.1  ~/src/app/mise.toml"###,
        help = "Show tools with a newer version inside their configured range"),
    example(r###"mise outdated --bump
name  requested  current  bump  latest  source
node  20         20.0.0   24    24.1.0  ~/src/app/mise.toml"###,
        help = "Compare against the newest release overall and show the request for it"),
    example(r###"mise outdated --json
{
  "node": {
    "name": "node",
    "requested": "20",
    "current": "20.0.0",
    "bump": null,
    "latest": "20.1.0",
    "source": {
      "type": "mise.toml",
      "path": "/home/me/src/app/mise.toml"
    }
  }
}"###,
        help = "Print the same information as JSON"),
    example(r###"mise outdated --include-task-tools
name  requested  current  latest  source
node  20         20.0.0   20.1.0  ~/src/app/mise.toml
jq    1.7        1.7.0    1.7.1   ~/src/app/mise.toml (task report)"###,
        help = "Also show the tools that tasks declare"),
    example(r###"mise outdated --no-global"###,
        help = "Skip tools that only the global config requests"),
    example(r###"mise outdated --global claude --json"###,
        help = "Check the global config's request for claude, even inside a project that sets its own"))]
pub(crate) struct Outdated {
    /// Tools to check, such as `node@20 python@3.10`
    ///
    /// Checks every tool in the global and project configs when omitted.
    #[usage(value_name = "TOOL@VERSION")]
    pub tool: Vec<ToolArg>,

    /// Compare against the newest release overall, not only the configured range
    ///
    /// With `node = "20"` in your config, `mise outdated` reports the newest 20.x
    /// release. With this flag the `latest` column shows the newest release overall,
    /// such as 24.1.0, and a `bump` column shows the request `mise upgrade --bump`
    /// would write, such as `24`.
    #[usage(long, short = 'b')]
    pub bump: bool,

    /// Output in JSON format
    #[usage(short = 'J', long, verbatim_doc_comment)]
    pub json: bool,

    /// Deprecated shorthand for --bump
    #[usage(short = 'l', hide = true)]
    pub legacy_bump: bool,

    /// Also check installed tools that the current config does not request
    ///
    /// By default, `mise outdated` checks only tools that come from the current config.
    #[usage(long, conflicts = ["local", "no_global"])]
    pub inactive: bool,

    /// Also check the tools that tasks declare in their `tools`
    ///
    /// Each task gets a row of its own, also when `[tools]` or another task has the
    /// same tool in another version. The source is the file that declares the tool,
    /// with the task's name. With --json, the key is `<tool> (task <task>)`.
    /// Tools can be named only without a version.
    #[usage(long, conflicts = ["inactive", "monorepo"])]
    pub include_task_tools: bool,

    /// Only check tools defined in the global config
    ///
    /// Reports the requests in the global and system config
    /// (~/.config/mise/config.toml, /etc/mise/config.toml), even where a project
    /// config or a `MISE_<TOOL>_VERSION` environment variable sets its own
    /// version of the tool: what `mise upgrade --global` would install.
    #[usage(long, short = 'g', conflicts = ["local", "no_global", "inactive"])]
    pub global: bool,

    /// Deprecated alias for --no-global
    ///
    /// Removed in mise 2027.7.0.
    #[usage(long, conflicts = ["global", "no_global"])]
    pub local: bool,

    /// Only check tools defined in project config files
    ///
    /// Skips tools defined in the global config (~/.config/mise/config.toml) and
    /// tools set through `MISE_<TOOL>_VERSION` environment variables.
    #[usage(long, conflicts = ["global", "local"])]
    pub no_global: bool,

    /// Placeholder for future monorepo outdated checks; `mise outdated --monorepo` is not implemented yet.
    #[usage(long, hide = true, verbatim_doc_comment)]
    pub monorepo: bool,

    /// Do not print the table header
    #[usage(long)]
    pub no_header: bool,
}

impl Outdated {
    pub(crate) async fn run(mut self) -> Result<()> {
        if self.local {
            deprecated_at!(
                "2027.1.0",
                "2027.7.0",
                "cli.outdated.local",
                "`mise outdated --local` is deprecated. Use `mise outdated --no-global` instead."
            );
        }
        if self.legacy_bump {
            deprecated_at!(
                "2026.8.5",
                "2027.8.5",
                "cli.outdated.bump-l",
                "`mise outdated -l` is deprecated. Use `mise outdated -b` or `mise outdated --bump` instead."
            );
            self.bump = true;
        }
        if self.monorepo {
            jdx_err::bail!("--monorepo is not supported by mise outdated yet");
        }
        if self.global && super::tool_update::needs_global_scope() {
            return super::tool_update::rerun_in_global_scope();
        }
        let config = Config::get().await?;
        let scope = if self.global {
            ConfigScope::GlobalOnly
        } else if self.local || self.no_global {
            ConfigScope::LocalOnly
        } else {
            ConfigScope::All
        };
        let global = self.global;
        let builder = || {
            let builder = ToolsetBuilder::new().with_scope(scope);
            if global {
                builder.without_runtime_env()
            } else {
                builder
            }
        };
        // Naming tools leaves everything else alone.
        let sweep = self.tool.is_empty();
        let plugins = super::bootstrap::named_plugins(
            &config,
            &self.tool,
            builder(),
            self.inactive,
            self.include_task_tools,
        )?;
        if !plugins.is_empty() {
            self.tool.clear();
        }
        let mut tasks = TaskCheck::default();
        let mut named = NamedTools::default();
        if self.include_task_tools {
            let mut tools = declared_tools::task_tools(&config, scope).await?;
            let effective = builder().build_unresolved(&config)?;
            let configured = effective.versions.keys().map(|ba| ba.as_ref());
            named = NamedTools::split(&self.tool, configured, &tools)?;
            named.select(&mut tools, &[]);
            self.tool.clone_from(&named.config);
            tasks = TaskCheck::new(&config, tools, &ResolveOptions::default()).await?;
        }
        let mut all_named_configured = true;
        if !self.tool.is_empty() {
            let effective = builder().build_unresolved(&config)?;
            let configured = || effective.versions.keys().map(|ba| ba.as_ref());
            let named = ConfiguredArgs::new(configured(), &self.tool, self.inactive)?;
            named.warn_unmatched(configured());
            all_named_configured = named.all_matched();
            self.tool = named.tools;
        }
        // Nothing of `[tools]` is looked up when only the tools of tasks are named.
        let mut ts = if named.only_tasks() || !plugins.is_empty() {
            Toolset::default()
        } else {
            builder().with_args(&self.tool).build(&config).await?
        };
        let tool_set = self
            .tool
            .iter()
            .map(|t| t.ba.clone())
            .collect::<HashSet<_>>();
        ts.versions
            .retain(|_, tvl| tool_set.is_empty() || tool_set.contains(&tvl.backend));
        let task_tools = named.tasks;
        // Naming a tool asks for it, even one that sets `bump = false`.
        let named = (!self.tool.is_empty()).then_some(self.tool.as_slice());
        let mut checked = ts
            .list_outdated_versions_filtered(
                &config,
                self.bump,
                &ResolveOptions {
                    inactive: self.inactive,
                    outdated_release_urls: self.json,
                    ..Default::default()
                },
                named,
                None,
            )
            .await;
        let mut outdated = std::mem::take(&mut checked.outdated);
        if self.inactive {
            drop_replaced_inactive(&config, &ts, &mut outdated).await?;
        }
        let (task_updates, unchecked) = tasks
            .updates(
                &config,
                TaskLookup {
                    bump: self.bump,
                    opts: &ResolveOptions {
                        outdated_release_urls: self.json,
                        ..Default::default()
                    },
                    named: &task_tools,
                    show_progress: false,
                    missing_lazy: true,
                },
            )
            .await;
        checked.unchecked.extend(unchecked);
        let bump_available =
            if !self.json && !self.bump && outdated.is_empty() && task_updates.is_empty() {
                let mut bumps = ts
                    .list_outdated_versions_selecting(
                        &config,
                        true,
                        &ResolveOptions {
                            inactive: self.inactive,
                            ..Default::default()
                        },
                        OutdatedSelection {
                            filter_tools: named,
                            exclude_tools: None,
                            named_tools: named,
                            show_progress: false,
                            select: &|_| true,
                        },
                    )
                    .await;
                // A tool whose backend-wide lookup failed may be out of date too.
                checked.unchecked.extend(bumps.unchecked);
                if self.inactive {
                    drop_replaced_inactive(&config, &ts, &mut bumps.outdated).await?;
                }
                let (task_bumps, unchecked) = tasks
                    .updates(
                        &config,
                        TaskLookup {
                            bump: true,
                            opts: &ResolveOptions::default(),
                            named: &task_tools,
                            show_progress: false,
                            missing_lazy: true,
                        },
                    )
                    .await;
                checked.unchecked.extend(unchecked);
                let flags = if task_bumps.iter().any(|update| update.info.bump.is_some()) {
                    "--bump --include-task-tools"
                } else {
                    "--bump"
                };
                (bumps.outdated).extend(task_bumps.into_iter().map(|update| update.info));
                let available = bumps.outdated.iter().filter(|o| o.bump.is_some());
                // A tool that sets `bump = false` shows up in `--bump` only when named.
                let names = available
                    .clone()
                    .map(|o| quote_tool_name(&o.name))
                    .collect::<Vec<_>>();
                available.clone().next().is_some().then(|| {
                    if available
                        .clone()
                        .any(|o| !o.tool_request.options().bump_enabled())
                    {
                        format!("mise outdated {flags} {}", names.iter().unique().join(" "))
                    } else {
                        format!("mise outdated {flags}")
                    }
                })
            } else {
                None
            };
        // naming tools leaves skills alone, as `mise upgrade` does
        let skills = if sweep {
            let scope = match scope {
                ConfigScope::GlobalOnly | ConfigScope::SystemOnly => SkillsScope::Global,
                ConfigScope::LocalOnly => SkillsScope::Project,
                ConfigScope::All => SkillsScope::Active,
            };
            crate::skills::outdated_declared(&config, scope, self.bump).await?
        } else {
            Default::default()
        };
        let plugins = if sweep || !plugins.is_empty() {
            let global = match scope {
                ConfigScope::GlobalOnly | ConfigScope::SystemOnly => Some(true),
                ConfigScope::LocalOnly => Some(false),
                ConfigScope::All => None,
            };
            crate::cli::bootstrap::plugin_updates(&config, global, self.bump, &plugins).await?
        } else {
            Default::default()
        };
        let all_checked = all_named_configured
            && checked.unchecked.is_empty()
            && skills.unchecked.is_empty()
            && plugins.unchecked.is_empty();
        // Plugins are listed with the skills: neither is a tool.
        let skills = skills
            .outdated
            .into_iter()
            .map(SkillRow::from)
            .chain(plugins.updates.into_iter().map(|plugin| SkillRow {
                name: format!("plugin:{}", plugin.name),
                requested: plugin.requested,
                current: Some(plugin.current),
                bump: plugin.bump,
                latest: plugin.latest.tag,
                source: ToolSource::MiseToml(plugin.declared.config),
            }))
            .collect();
        match self.json {
            true => self.display_json(outdated, task_updates, skills)?,
            false => {
                outdated.extend(task_updates.into_iter().map(|update| update.info));
                self.display_table(outdated, skills, bump_available, all_checked)?;
            }
        }
        checked.warn_unchecked();
        // A tool nobody maintains is never out of date, and the install warning is long past.
        for (short, reason) in ts
            .versions
            .keys()
            .chain(tasks.tools.iter().map(|tool| tool.ba()))
            .filter_map(|ba| ba.registry_deprecation())
            .unique()
        {
            warn!("{short} is deprecated: {reason}");
        }
        Ok(())
    }

    fn display_table(
        &self,
        outdated: Vec<OutdatedInfo>,
        skills: Vec<SkillRow>,
        bump_available: Option<String>,
        all_checked: bool,
    ) -> Result<()> {
        if outdated.is_empty() && skills.is_empty() {
            if all_checked {
                info!("All tools are up to date");
            }
            if let Some(command) = bump_available {
                info!(
                    "Newer versions are available outside the configured version ranges. Use `{command}` to view them."
                );
            }
            return Ok(());
        }
        let mut rows = Builder::default();
        rows.push_record(OutdatedInfo::headers());
        for o in &outdated {
            rows.push_record(o.fields());
        }
        for skill in &skills {
            rows.push_record(skill.fields());
        }
        let mut table = rows.build();
        if !self.bump {
            table.with(Remove::column(ByColumnName::new("bump")));
        }
        table::print(&mut table, self.no_header)?;
        Ok(())
    }

    fn display_json(
        &self,
        outdated: Vec<OutdatedInfo>,
        task_updates: Vec<TaskUpdate>,
        skills: Vec<SkillRow>,
    ) -> Result<()> {
        let mut map = IndexMap::new();
        for o in outdated {
            map.insert(o.name.to_string(), serde_json::to_value(o)?);
        }
        for TaskUpdate { tool, info } in task_updates {
            // No tool has a space in its name, so no two rows share a key.
            let key = format!("{} (task {})", info.name, tool.task);
            map.insert(key, serde_json::to_value(info)?);
        }
        for skill in skills {
            // a project and the global config may declare one name, and the
            // project's, listed first, keeps the plain key; no name holds a `:`
            let mut key = skill.name.clone();
            if map.contains_key(&key) {
                key.push_str(":global");
            }
            map.insert(key, serde_json::to_value(skill)?);
        }
        miseprintln!("{}", serde_json::to_string_pretty(&map)?);
        Ok(())
    }
}

/// A declared skill or plugin, in the columns of [`OutdatedInfo`].
#[derive(Serialize, Tabled)]
struct SkillRow {
    name: String,
    requested: String,
    #[tabled(display("Self::display_current"))]
    current: Option<String>,
    #[tabled(display("Self::display_bump"))]
    bump: Option<String>,
    latest: String,
    source: ToolSource,
}

impl SkillRow {
    fn display_current(current: &Option<String>) -> String {
        current.clone().unwrap_or_else(|| "[MISSING]".into())
    }

    fn display_bump(bump: &Option<String>) -> String {
        bump.clone().unwrap_or_default()
    }
}

impl From<OutdatedSkill> for SkillRow {
    fn from(skill: OutdatedSkill) -> Self {
        Self {
            name: format!("skill:{}", skill.name),
            requested: skill.requested,
            current: skill.current,
            bump: skill.bump,
            latest: skill.latest,
            source: ToolSource::MiseToml(skill.config),
        }
    }
}

/// Quotes a tool name for a suggested command, which may be pasted into cmd.exe,
/// PowerShell, or a POSIX shell. cmd.exe passes single quotes through, so prefer
/// none, then double quotes.
pub(super) fn quote_tool_name(name: &str) -> Cow<'_, str> {
    // A leading `#` starts a comment, and a leading `@` splats in PowerShell.
    if !name.starts_with(['#', '@'])
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.:/@+=,%#".contains(c))
    {
        name.into()
    } else if !name.contains(['"', '$', '`', '\\', '!']) {
        format!("\"{name}\"").into()
    } else {
        shell_words::quote(name)
    }
}

static AFTER_LONG_HELP: &str = color_print::cstr!(
    r###"<bold><underline>Deprecation:</underline></bold>

The `-l` shorthand for `--bump` is deprecated and will be removed in mise 2027.8.5.
Use `-b` or `--bump` instead.

The `--local` flag is deprecated in favor of `--no-global`. mise warns about it from
2027.1.0 and removes it in 2027.7.0."###
);

#[cfg(test)]
mod tests {
    use super::quote_tool_name;

    #[test]
    fn test_quote_tool_name() {
        assert_eq!(quote_tool_name("gem:cocoapods"), "gem:cocoapods");
        assert_eq!(
            quote_tool_name("npm:git+https://h/r#v1"),
            "npm:git+https://h/r#v1"
        );
        assert_eq!(quote_tool_name("http:a?x&y"), "\"http:a?x&y\"");
        assert_eq!(quote_tool_name("a$b"), "'a$b'");
        assert_eq!(quote_tool_name("#node"), "\"#node\"");
        assert_eq!(quote_tool_name("@node"), "\"@node\"");
    }
}
