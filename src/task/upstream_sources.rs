//! `^glob` sources, which name files in the projects a workspace task depends on.

use super::render::tera_template_has_usage_ref;
use super::{Task, task_fetcher, task_source_checker, task_source_gitignore, workspace};
use crate::config::{Config, desymlink_project_root};
use crate::file;
use eyre::{Result, WrapErr, bail, eyre};
use itertools::Itertools;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Debug;
use std::path::{Path, PathBuf};
use std::sync::Arc;

impl Task {
    /// Puts back the `sources` that `^glob` expansion replaced.
    pub(crate) fn restore_unexpanded_sources(&mut self, upstream: &UpstreamSources) {
        self.sources = upstream.unexpanded.clone();
    }

    /// Whether this task needs to know its upstream projects: it has a `^glob` source, or
    /// could get one later from a usage argument or a remote task file.
    pub(crate) fn may_have_upstream_sources(&self) -> bool {
        self.sources
            .iter()
            .any(|source| split_upstream_source(source).is_some())
            || self
                .raw_sources
                .iter()
                .flatten()
                .any(|source| tera_template_has_usage_ref(source))
            || self.file.as_ref().is_some_and(|file| {
                task_fetcher::TaskFetcher::is_remote_source(&file.to_string_lossy())
            })
    }

    /// Whether this task lists `^glob` sources, so its `sources` follow the workspace graph.
    pub(crate) fn tracks_upstream_sources(&self) -> bool {
        self.upstream_sources.as_ref().is_some_and(|upstream| {
            upstream
                .unexpanded
                .iter()
                .any(|source| split_upstream_source(source).is_some())
        })
    }

    /// `sources` with `^glob` entries as written rather than expanded, so they stay the same
    /// when the workspace graph changes.
    pub(crate) fn declared_sources(&self) -> &[String] {
        match &self.upstream_sources {
            Some(upstream) if self.tracks_upstream_sources() => &upstream.unexpanded,
            _ => &self.sources,
        }
    }

    /// The directories of every project upstream of this task's projects.
    pub(crate) fn upstream_project_dirs(
        &self,
        graph: &workspace::WorkspaceProjectGraph,
        project_ids_by_root: &BTreeMap<PathBuf, BTreeSet<workspace::ProjectId>>,
        workspace_root: &Path,
    ) -> Result<Vec<PathBuf>, String> {
        // An incomplete graph could leave out an upstream project and skip a stale task.
        if let Some(error) = graph.provider_discovery_error() {
            return Err(format!("workspace provider discovery failed: {error}"));
        }
        let project_ids = self.workspace_project_ids(graph, project_ids_by_root);
        let roots =
            upstream_project_roots(graph, &project_ids).map_err(|err| format!("{err:#}"))?;
        Ok(roots
            .iter()
            .map(|root| desymlink_project_root(&workspace_root.join(root)))
            .collect())
    }

    /// Records what `^glob` sources stand for and expands the ones the task has now.
    /// A problem is kept on the task, which then fails when it runs, rather than on the
    /// whole task list or in a pattern that matches nothing.
    pub(crate) async fn set_upstream_sources(
        &mut self,
        config: &Arc<Config>,
        dirs: Result<Vec<PathBuf>, String>,
    ) {
        self.upstream_sources = Some(Box::new(UpstreamSources {
            dirs,
            unexpanded: self.sources.clone(),
            error: None,
        }));
        self.expand_upstream_sources_or_record(config).await;
    }

    pub(crate) async fn expand_upstream_sources_or_record(&mut self, config: &Arc<Config>) {
        let error = Box::pin(self.expand_upstream_sources(config)).await.err();
        if let Some(upstream) = &mut self.upstream_sources {
            upstream.error = error.map(|err| format!("{err:#}"));
        }
    }

    /// Why this task cannot run: its `^task` dependencies or `^glob` sources are unknown.
    pub(super) fn workspace_error(&self) -> Option<&str> {
        self.workspace_dependency_error.as_deref().or_else(|| {
            self.upstream_sources
                .as_ref()
                .and_then(|upstream| upstream.error.as_deref())
        })
    }

    /// Expands each `^glob` in the recorded sources to `glob` in every upstream project,
    /// written relative to the task's directory, the way a task would list those files by
    /// hand. It runs again whenever `sources` or that directory can have changed.
    pub(super) async fn expand_upstream_sources(&mut self, config: &Arc<Config>) -> Result<()> {
        if !self.tracks_upstream_sources() {
            return Ok(());
        }
        let Some(upstream) = self.upstream_sources.as_deref().cloned() else {
            return Ok(());
        };
        let context = format!(
            "failed to resolve upstream `^` sources of task {}",
            self.name
        );
        let dirs = upstream
            .dirs
            .map_err(|reason| eyre!("{reason}"))
            .wrap_err_with(|| context.clone())?;
        // The directory the up-to-date check resolves `sources` from.
        let task_dir = task_source_checker::task_cwd(self, config)
            .await
            .wrap_err_with(|| context.clone())?;
        let task_dir = file::desymlink_path(&task_dir);
        let dirs = dirs
            .iter()
            .map(|dir| {
                relative_source_dir(&task_dir, dir).ok_or_else(|| {
                    eyre!(
                        "upstream project {} is on a different drive from the task directory {}",
                        dir.display(),
                        task_dir.display()
                    )
                })
            })
            .collect::<Result<Vec<_>>>()
            .wrap_err_with(|| context.clone())?;
        let mut sources = upstream.unexpanded;
        expand_upstream_sources(&mut sources, &dirs).wrap_err_with(|| context)?;
        self.sources = sources;
        Ok(())
    }
}

/// The directories, relative to the workspace root, of every project the given projects
/// depend on, directly or transitively.
pub(super) fn upstream_project_roots(
    graph: &workspace::WorkspaceProjectGraph,
    project_ids: &BTreeSet<workspace::ProjectId>,
) -> Result<BTreeSet<PathBuf>> {
    let mut roots = BTreeSet::new();
    for project_id in project_ids {
        roots.extend(
            graph
                .matching_dependency_projects(project_id, |_| true)?
                .into_iter()
                .map(|project| project.root.clone()),
        );
    }
    Ok(roots)
}

/// The upstream projects of a task and its `sources` before `^glob` expansion.
#[derive(Debug, Clone)]
pub(crate) struct UpstreamSources {
    /// Absolute project directories, or why they are unknown.
    dirs: Result<Vec<PathBuf>, String>,
    pub(super) unexpanded: Vec<String>,
    /// Why the last expansion failed. Kept apart from `workspace_dependency_error`
    /// because expanding again, with another `dir`, can succeed.
    error: Option<String>,
}

impl UpstreamSources {
    pub(crate) fn set_unexpanded(&mut self, sources: Vec<String>) {
        self.unexpanded = sources;
    }
}

/// Splits a `^glob` or `!^glob` source into its negation prefix and glob.
fn split_upstream_source(source: &str) -> Option<(&'static str, &str)> {
    match source.strip_prefix('!') {
        Some(rest) => rest.strip_prefix('^').map(|glob| ("!", glob)),
        None => source.strip_prefix('^').map(|glob| ("", glob)),
    }
}

/// `to` relative to `from` as a source pattern prefix: `/`-separated, with any glob
/// metacharacters in directory names escaped. Empty when they are the same directory,
/// `None` when no relative path exists, as between two Windows drives.
fn relative_source_dir(from: &Path, to: &Path) -> Option<String> {
    let from = from.components().collect_vec();
    let to = to.components().collect_vec();
    let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    if common == 0 {
        return None;
    }
    let relative = from[common..]
        .iter()
        .map(|_| "..".to_string())
        .chain(
            to[common..]
                .iter()
                .map(|part| globset::escape(&part.as_os_str().to_string_lossy())),
        )
        .join("/");
    Some(relative)
}

pub(super) fn expand_upstream_sources(
    sources: &mut Vec<String>,
    upstream_dirs: &[String],
) -> Result<()> {
    let mut expanded = Vec::new();
    for source in sources.drain(..) {
        let Some((negation, glob)) = split_upstream_source(&source) else {
            expanded.push(source);
            continue;
        };
        if glob.is_empty()
            || Path::new(glob).has_root()
            || task_source_gitignore::is_gitignore_entry(glob)
        {
            bail!("invalid source {source:?}: `^` must be followed by a relative glob");
        }
        expanded.extend(upstream_dirs.iter().map(|dir| {
            let path = if dir.is_empty() {
                glob.to_string()
            } else {
                format!("{dir}/{glob}")
            };
            // A leading `!` or `#` here is part of a file name, not pattern syntax.
            let literal = if path.starts_with(['!', '#']) {
                "./"
            } else {
                ""
            };
            format!("{negation}{literal}{path}")
        }));
    }
    *sources = expanded;
    Ok(())
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    #[test]
    fn upstream_sources_keep_leading_pattern_characters_literal() {
        use super::expand_upstream_sources;

        let dirs = ["", "!pkg", "#pkg", "../lib"].map(String::from);
        let mut sources = vec!["^src/**".to_string(), "!^!draft".to_string()];

        expand_upstream_sources(&mut sources, &dirs).unwrap();

        assert_eq!(
            sources,
            [
                "src/**",
                "./!pkg/src/**",
                "./#pkg/src/**",
                "../lib/src/**",
                "!./!draft",
                "!./!pkg/!draft",
                "!./#pkg/!draft",
                "!../lib/!draft",
            ]
        );
    }

    #[cfg(windows)]
    #[test]
    fn upstream_sources_cannot_cross_windows_drives() {
        use super::relative_source_dir;
        use std::path::Path;

        assert_eq!(
            relative_source_dir(Path::new(r"D:\app"), Path::new(r"C:\lib")),
            None
        );
        assert_eq!(
            relative_source_dir(Path::new(r"C:\app"), Path::new(r"C:\lib")),
            Some("../lib".to_string())
        );
    }
}
