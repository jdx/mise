use std::sync::Arc;

use console::style;
use jdx_err::Result;
use tokio::{sync::Semaphore, task::JoinSet};

use crate::config::Settings;
use crate::plugins;
use crate::toolset::install_state;
use crate::ui::multi_progress_report::MultiProgressReport;

use super::{PluginTaskNames, PluginTaskResult, join_plugin_tasks, spawn_plugin_task};

/// Update installed plugins
///
/// With no names, updates every installed plugin. This updates the plugin code,
/// not the tool versions it manages. Linked local plugins are skipped; plugins
/// installed from an archive cannot be updated with Git. A system plugin, such
/// as one in `/usr/share/mise/plugins`, is skipped with a warning: update it
/// with the package or admin that installed it.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    visible_aliases = ["up", "upgrade"],
    example(r###"mise plugins update"###, help = "Update every installed plugin"),
    example(r###"mise plugins update my-tool"###, help = "Update one plugin"),
    example(
        r###"mise plugins update my-tool#main"###,
        help = "Switch a plugin to its main branch"
    )
)]
pub(super) struct Update {
    /// Plugins to update; append #ref to switch to a branch, tag, or commit
    #[usage()]
    plugin: Option<Vec<String>>,

    /// Number of plugins to update in parallel (default: the `jobs` setting)
    #[usage(long, short, verbatim_doc_comment)]
    jobs: Option<usize>,
}

impl Update {
    pub(super) async fn run(self) -> Result<()> {
        let plugins: Vec<_> = match self.plugin {
            Some(plugins) => plugins
                .into_iter()
                .map(|p| match p.split_once('#') {
                    Some((p, ref_)) => (p.to_string(), Some(ref_.to_string())),
                    None => (p, None),
                })
                .collect(),
            None => install_state::list_plugins()
                .keys()
                .map(|p| (p.clone(), None))
                .collect::<Vec<_>>(),
        };

        let settings = Settings::try_get()?;
        let mut jset: JoinSet<PluginTaskResult> = JoinSet::new();
        let mut task_names = PluginTaskNames::new();
        let jobs = crate::jobs::resolve(settings.jobs, self.jobs);
        let semaphore = Arc::new(Semaphore::new(jobs));
        for (short, ref_) in plugins {
            if let Some(system) = plugins::system_plugins::find(&short) {
                warn!(
                    "{short} is a system plugin in {}; update it with the package or admin that installed it",
                    crate::file::display_path(&system.path)
                );
                continue;
            }
            let semaphore = semaphore.clone();
            let plugin_name = short.clone();
            spawn_plugin_task(&mut jset, &mut task_names, plugin_name, async move {
                let _permit = semaphore.acquire_owned().await?;
                let plugin = plugins::get(&short)?;
                let prefix = format!("plugin:{}", style(plugin.name()).blue().for_stderr());
                let mpr = MultiProgressReport::get();
                let pr = mpr.add(&prefix);
                plugin.update(pr.as_ref(), ref_).await?;
                Ok(())
            });
        }

        join_plugin_tasks(jset, task_names, "update").await
    }
}
