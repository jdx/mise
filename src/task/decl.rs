//! Building a [`Task`] from its declaration, and overlaying a `[tasks.<name>]` table onto a file
//! task.

use super::Task;
use super::task_env::literal_directive_values;
use crate::config::{Config, ConfigMap};
use crate::lockfile;
use indexmap::IndexMap;
use mise_config::task::TaskDecl;
use std::fmt::Debug;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Where the value of a task's boolean field came from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum BoolSource {
    /// Nothing set it, so the value is the type's default.
    #[default]
    Unset,
    /// `[monorepo.task_defaults]` filled it in. Anything a task or its template says wins.
    WorkspaceDefault,
    /// The task set it, or the template it named with `extends` did.
    Declared,
}

impl BoolSource {
    fn declared_if(declared: bool) -> Self {
        if declared {
            Self::Declared
        } else {
            Self::Unset
        }
    }

    /// Take a template's value when the task has none of its own.
    pub(super) fn inherit<T: Clone + Default + PartialEq>(
        &mut self,
        value: &mut T,
        template: &Option<T>,
        source: Self,
    ) {
        if let Some(template) = template
            && *self == Self::Unset
            && *value == T::default()
        {
            *value = template.clone();
            *self = source;
        }
    }

    /// Apply an overlay's value. One the overlay only got from a workspace default does not
    /// replace what the base declares.
    fn overlay<T: Default + PartialEq>(&mut self, value: &mut T, overlay: T, source: Self) {
        let is_set = overlay != T::default();
        let applies = match source {
            Self::Declared => true,
            Self::Unset => is_set,
            Self::WorkspaceDefault => *self == Self::Unset && *value == T::default(),
        };
        if applies {
            *value = overlay;
            *self = match source {
                Self::WorkspaceDefault => source,
                Self::Declared | Self::Unset => Self::Declared,
            };
        }
    }
}

/// Where each boolean field of a task came from.
///
/// `Task` keeps resolved booleans for runtime use, but templates and overlays also need to
/// distinguish an omitted field from an explicit `false`.
#[derive(Debug, Clone, Default)]
pub(crate) struct TaskBoolSources {
    pub(super) hide: BoolSource,
    pub(super) raw: BoolSource,
    pub(super) raw_args: BoolSource,
    pub(super) interactive: BoolSource,
    pub(super) quiet: BoolSource,
    pub(super) silent: BoolSource,
}

impl Task {
    /// Whether `raw_args` only comes from `[monorepo.task_defaults]`. The `#MISE` header of a
    /// script that is not fetched yet can still change it.
    pub fn raw_args_is_workspace_default(&self) -> bool {
        self.bool_sources.raw_args == BoolSource::WorkspaceDefault
    }

    pub fn is_toml_include(&self) -> bool {
        self.is_toml_include
    }

    /// Only a standalone task in a local project's include has a single
    /// package table that can be edited without rewriting inherited values.
    pub fn package_include_root(&self, config: &Config) -> Option<&Path> {
        if !self.is_toml_include
            || self.global
            || self.remote_include.is_some()
            || !self.additional_config_sources.is_empty()
            || self.extends.is_some()
            || self.package_overlay_path.is_some()
            || self.package_lock_config_path(config).is_none()
            || config.config_files.contains_key(&self.config_source)
        {
            return None;
        }
        self.config_root.as_deref()
    }

    /// Match the task tool resolver's config, including a monorepo script's
    /// stored config. Only look for a config at the root when it has none.
    pub fn tool_lock_config_path(
        &self,
        config: &Config,
        files: &ConfigMap,
        config_paths: &[PathBuf],
    ) -> Option<PathBuf> {
        let include = |path: &Path| config_paths.iter().any(|p| p == path);
        if let Some(cf) = self.cf(config) {
            let path = cf.get_path();
            return include(path).then(|| path.to_path_buf());
        }
        self.lock_config_at_root(config, files, include)
    }

    /// Scripts, includes and inferred tasks use the declaring project's base
    /// config, even when a local config was used to render them.
    pub(crate) fn package_lock_config_path(&self, config: &Config) -> Option<PathBuf> {
        if let Some(owner) = &self.remote_package_owner {
            return Some(owner.clone());
        }
        let owner = self.package_lock_owner(config)?;
        // An ancestor's template can select a local lock, but the task
        // still belongs to its own project in a shared monorepo lockfile.
        if let Some(local) = &self.package_overlay_path
            && !lockfile::is_local_config(&owner)
        {
            let name = crate::packages::inherited_local_name(&owner, local);
            return Some(owner.with_file_name(name).with_extension("toml"));
        }
        Some(owner)
    }

    pub(crate) fn package_lock_owner(&self, config: &Config) -> Option<PathBuf> {
        if !self.is_file_task()
            && !self.is_toml_include
            && self.package_root.is_none()
            && let Some(cf) = self.cf(config)
        {
            Some(cf.get_path().to_path_buf())
        } else {
            self.lock_config_at_root(config, &config.config_files, |path| {
                !lockfile::is_local_config(path)
            })
            .or_else(|| self.config_root.as_ref().map(|root| root.join("mise.toml")))
        }
    }

    fn lock_config_at_root(
        &self,
        config: &Config,
        effective_config_files: &ConfigMap,
        include: impl Fn(&Path) -> bool,
    ) -> Option<PathBuf> {
        let config_root = self.config_root.as_ref()?;
        effective_config_files
            .iter()
            .filter(|(path, cf)| {
                include(path)
                    && cf.source().is_mise_toml()
                    && cf
                        .project_root()
                        .unwrap_or_else(|| cf.config_root())
                        .as_path()
                        == config_root
            })
            .max_by_key(|(path, _)| {
                let (lockfile_path, _) = lockfile::lockfile_path_for_config(
                    path,
                    config.monorepo_lockfile_root().as_deref(),
                );
                let is_base = lockfile_path
                    .file_name()
                    .is_some_and(|name| name == "mise.lock");
                (is_base, path.components().count())
            })
            .map(|(path, _)| path.clone())
    }

    // A local requirement can change the provider of an inherited package.
    // Keep duplicates within a single scope visible to the resolver.
    pub(super) fn merge_packages(&mut self, local: IndexMap<String, String>) {
        use crate::packages::same_declaration;
        self.packages
            .retain(|key, _| !local.keys().any(|name| same_declaration(name, key)));
        self.packages.extend(local);
    }

    /// Overlay metadata from a `[tasks.<name>]` TOML block onto this task.
    ///
    /// Used when a file task (auto-discovered executable script) and a TOML
    /// `[tasks.<name>]` block share the same name: the TOML block is treated
    /// as a metadata overlay on top of the file task, so users can add env,
    /// description, dependencies, etc. in `mise.toml` without having to move
    /// the script out of the auto-discovered tasks directory.
    ///
    /// `self` is the file-task base (keeps its `run`/`file`/`config_source`);
    /// `other` contributes its non-default fields.
    ///
    /// Env/vars directives from `other` are stored in [`overlay_env`](Task::overlay_env) /
    /// [`overlay_vars`](Task::overlay_vars) alongside the overlay's own config path, so path-based
    /// directives (e.g. `_.file = ".env"`) keep resolving relative to the
    /// TOML file they were written in rather than the file task's script path.
    pub(crate) fn merge_toml_overlay(&mut self, mut other: Task) {
        let (mise_env, raw_dir) = match other.env_selection.take() {
            Some(selection) => (selection.mise_env, selection.raw_dir),
            None => (None, None),
        };
        for source in other.config_sources() {
            self.add_config_source(source);
        }

        if other.run_windows_declared {
            self.run_windows = other.run_windows;
            self.run_windows_declared = true;
        }
        if !other.description.is_empty() {
            self.description = other.description;
        }
        for alias in other.aliases {
            if !self.aliases.contains(&alias) {
                self.aliases.push(alias);
            }
        }
        for tag in other.tags {
            if !self.tags.contains(&tag) {
                self.tags.push(tag);
            }
        }
        // Preserve each env/var directive's origin so relative paths resolve
        // correctly against the config file they were declared in.
        let overlay_src = other.config_source.clone();
        // The context the task loaded with stays that of the merged task when the overlay's
        // `vars` can be added to it as they are written. One that needs evaluating leaves no
        // context to reuse.
        if !other.vars.0.is_empty() {
            // Like the context a run builds, which leaves out the `tools = true` ones.
            let applied = other.vars.0.iter().filter(|d| !d.options().tools);
            let added = literal_directive_values(applied.cloned());
            self.loaded_tera_ctx = match (self.loaded_tera_ctx.take(), added) {
                (Some(loaded), Some(added)) => {
                    let mut ctx = tera::Context::clone(&loaded);
                    let mut vars: IndexMap<String, String> = ctx
                        .get("vars")
                        .and_then(|vars| serde::Deserialize::deserialize(vars.clone()).ok())
                        .unwrap_or_default();
                    vars.extend(added);
                    ctx.insert("vars", &vars);
                    Some(Arc::new(ctx))
                }
                _ => None,
            };
        }
        self.overlay_env
            .extend(other.env.0.into_iter().map(|d| (d, overlay_src.clone())));
        self.overlay_vars
            .extend(other.vars.0.into_iter().map(|d| (d, overlay_src.clone())));
        // Only `other`'s own env moved to `overlay_env` above, so only its recorded values
        // follow it.
        self.late_secret_env.extend(
            other
                .late_secret_env
                .into_iter()
                .filter(|l| !l.overlay)
                .map(|l| crate::secrets::LateSecretEnv { overlay: true, ..l }),
        );
        // Keep the *_raw (pre-render) snapshots in sync with the live deps
        // so `render_runtime_templates_with_usage` re-renders the merged set rather
        // than silently dropping overlay deps. Prefer the overlay's raw
        // (unrendered) templates so `{{usage.*}}` refs survive re-rendering;
        // fall back to the rendered form if raw wasn't captured.
        // Compute/initialize the *_raw snapshots BEFORE extending the live
        // deps, so if a snapshot is missing we seed it from just self's
        // pre-overlay deps rather than the already-extended list.
        let other_depends_raw = other
            .depends_raw
            .clone()
            .unwrap_or_else(|| other.depends.clone());
        let other_depends_post_raw = other
            .depends_post_raw
            .clone()
            .unwrap_or_else(|| other.depends_post.clone());
        let other_wait_for_raw = other
            .wait_for_raw
            .clone()
            .unwrap_or_else(|| other.wait_for.clone());
        self.depends_raw
            .get_or_insert_with(|| self.depends.clone())
            .extend(other_depends_raw);
        self.depends_post_raw
            .get_or_insert_with(|| self.depends_post.clone())
            .extend(other_depends_post_raw);
        self.wait_for_raw
            .get_or_insert_with(|| self.wait_for.clone())
            .extend(other_wait_for_raw);
        self.depends.extend(other.depends);
        self.depends_post.extend(other.depends_post);
        self.wait_for.extend(other.wait_for);
        // A `[tasks.<name>] daemons` overlay replaces the file task's own
        // declaration rather than extending it, so a `true` or a shorter list
        // in the overlay means what it says.
        if other.daemons.is_some() {
            self.daemons = other.daemons;
        }
        // `secrets = []` in an overlay clears the file task's list.
        if other.secrets.is_some() {
            self.secrets = other.secrets;
        }
        if other.dir.is_some() {
            self.dir = other.dir;
            self.dir_rendered = other.dir_rendered;
            self.set_raw_dir(raw_dir);
        } else if mise_env.is_some()
            && let Some(raw) = self.take_raw_dir()
        {
            // rendered before this block chose the environments it reads
            self.dir = Some(raw.into());
            self.dir_rendered = false;
        }
        self.bool_sources
            .hide
            .overlay(&mut self.hide, other.hide, other.bool_sources.hide);
        self.bool_sources
            .raw
            .overlay(&mut self.raw, other.raw, other.bool_sources.raw);
        self.bool_sources.raw_args.overlay(
            &mut self.raw_args,
            other.raw_args,
            other.bool_sources.raw_args,
        );
        self.bool_sources.interactive.overlay(
            &mut self.interactive,
            other.interactive,
            other.bool_sources.interactive,
        );
        self.bool_sources
            .quiet
            .overlay(&mut self.quiet, other.quiet, other.bool_sources.quiet);
        self.bool_sources
            .silent
            .overlay(&mut self.silent, other.silent, other.bool_sources.silent);
        if other.output.is_some() {
            self.output = other.output;
        }
        let other_raw_sources = other
            .raw_sources
            .clone()
            .unwrap_or_else(|| other.sources.clone());
        self.raw_sources
            .get_or_insert_with(|| self.sources.clone())
            .extend(other_raw_sources);
        self.sources.extend(other.sources);
        if !other.shard.is_empty() {
            self.shard = other.shard;
        }
        // This is a complete ambient snapshot, not an overlay delta. Keep the
        // file task's environment when it has one so path rendering matches
        // command execution; use the TOML task snapshot only as a fallback.
        if self.raw_path_env.is_none() {
            self.raw_path_env = other.raw_path_env;
        }
        if other.watch.is_some() {
            self.watch = other.watch;
        }
        if !other.outputs.is_empty() {
            self.outputs = other.outputs;
            self.raw_outputs = other.raw_outputs;
        }
        if let Some(mut cache) = other.cache {
            // `cache.sandbox` is a sandbox field like the ones below: the
            // overlay can ask for it, and cannot drop what the file asked for.
            cache.sandbox |= self.cache.as_ref().is_some_and(|base| base.sandbox);
            self.cache = Some(cache);
        }
        if other.rust_cache.is_some() {
            self.rust_cache = other.rust_cache;
        }
        if other.shell.is_some() {
            self.shell = other.shell;
        }
        if other.timeout.is_some() {
            self.timeout = other.timeout;
        }
        if other.retry.is_some() {
            self.retry = other.retry;
        }
        if other.lock.is_some() {
            self.lock = other.lock;
        }
        if other.skip_if.is_some() {
            self.skip_if = other.skip_if;
        }
        if mise_env.is_some() {
            self.set_mise_env(mise_env);
        }
        if other.confirm.is_some() {
            self.confirm = other.confirm;
        }
        for (k, v) in other.tools {
            // What renders the options for another platform belongs to the tool replaced.
            match other.platform_tool_options.remove(&k) {
                Some(options) => self.platform_tool_options.insert(k.clone(), options),
                None => self.platform_tool_options.remove(&k),
            };
            self.tools.insert(k, v);
        }
        if other.packages.len() > other.default_package_count {
            if let Some(env) = lockfile::extract_env_from_config_path(&other.config_source)
                .or(other.package_environment)
            {
                self.package_environment = Some(env);
            }
            if lockfile::is_local_config(&other.config_source) {
                self.package_overlay_path = Some(other.config_source.clone());
            } else if other.package_overlay_path.is_some() {
                self.package_overlay_path = other.package_overlay_path;
            }
        }
        // Both sides already inherited workspace defaults. A metadata-only
        // overlay must not reapply them on top of explicit script requirements.
        self.merge_packages(
            other
                .packages
                .into_iter()
                .skip(other.default_package_count)
                .collect(),
        );
        if other.enable_tools.is_some() {
            self.enable_tools = other.enable_tools;
        }
        if !other.matrix.is_empty() {
            self.matrix = other.matrix;
        }
        if !other.usage.is_empty() {
            self.usage = other.usage;
        }
        // Sandbox fields — deny is OR (any deny wins), allow lists extend.
        self.deny_all |= other.deny_all;
        self.deny_read |= other.deny_read;
        self.deny_write |= other.deny_write;
        self.deny_net |= other.deny_net;
        self.deny_env |= other.deny_env;
        self.deny_unix |= other.deny_unix;
        self.allow_read.extend(other.allow_read);
        self.allow_write.extend(other.allow_write);
        self.allow_net.extend(other.allow_net);
        self.allow_unix.extend(other.allow_unix);
        self.allow_env.extend(other.allow_env);
        self.pass_through_env.extend(other.pass_through_env);
    }
}

impl Task {
    /// The runtime task for a `[tasks.<name>]` table. Template rendering, tool resolution and
    /// overlay merging happen later; this only carries the declaration over and records which
    /// overlay flags the table set.
    pub(crate) fn from_decl(decl: TaskDecl) -> Self {
        // What `#[serde(skip)]` gave a table-form task before `TaskDecl`; `Task::default()`
        // starts at `usize::MAX`. Loading reassigns it either way.
        let mut task = Task {
            config_precedence: 0,
            ..Default::default()
        };
        task.apply_decl(decl);
        task
    }

    /// Sets every field a [`TaskDecl`] declares, keeping the rest: where the task was loaded
    /// from, its name, and its runtime state.
    pub(crate) fn apply_decl(&mut self, decl: TaskDecl) {
        let bool_sources = TaskBoolSources {
            hide: BoolSource::declared_if(decl.hide.is_some()),
            raw: BoolSource::declared_if(decl.raw.is_some()),
            raw_args: BoolSource::declared_if(decl.raw_args.is_some()),
            interactive: BoolSource::declared_if(decl.interactive.is_some()),
            quiet: BoolSource::declared_if(decl.quiet.is_some()),
            silent: BoolSource::declared_if(decl.silent.is_some()),
        };
        *self = Task {
            description: decl.description,
            aliases: decl.aliases,
            tags: decl.tags,
            confirm: decl.confirm,
            depends: decl.depends,
            daemons: decl.daemons,
            secrets: decl.secrets,
            depends_post: decl.depends_post,
            wait_for: decl.wait_for,
            env: decl.env,
            vars: decl.vars,
            dir: decl.dir,
            dir_rendered: false,
            env_selection: decl.mise_env.map(|mise_env| {
                Box::new(super::EnvSelection {
                    mise_env: Some(mise_env),
                    raw_dir: None,
                })
            }),
            hide: decl.hide.unwrap_or(false),
            // Where the task was loaded from decides this, never the declaration: a
            // project task that says `global = true` would otherwise pass for a global
            // one, which safe mode and other checks trust.
            global: self.global,
            raw: decl.raw.unwrap_or(false),
            raw_args: decl.raw_args.unwrap_or(false),
            interactive: decl.interactive.unwrap_or(false),
            sources: decl.sources,
            shard: decl.shard,
            watch: decl.watch,
            outputs: decl.outputs,
            cache: decl.cache,
            rust_cache: decl.rust_cache,
            shell: decl.shell,
            quiet: decl.quiet.unwrap_or(false),
            silent: decl.silent.unwrap_or_default(),
            output: decl.output,
            tools: decl.tools,
            packages: decl.packages,
            enable_tools: decl.enable_tools,
            matrix: decl.matrix,
            usage: decl.usage,
            timeout: decl.timeout,
            retry: decl.retry,
            lock: decl.lock,
            skip_if: decl.skip_if,
            run: decl.run,
            run_windows_declared: decl.run_windows.is_some(),
            run_windows: decl.run_windows.unwrap_or_default(),
            args: decl.args,
            file: decl.file,
            deny_all: decl.deny_all,
            deny_read: decl.deny_read,
            deny_write: decl.deny_write,
            deny_net: decl.deny_net,
            deny_env: decl.deny_env,
            deny_unix: decl.deny_unix,
            allow_read: decl.allow_read,
            allow_write: decl.allow_write,
            allow_net: decl.allow_net,
            allow_unix: decl.allow_unix,
            allow_env: decl.allow_env,
            pass_through_env: decl.pass_through_env,
            extends: decl.extends,
            bool_sources,
            ..std::mem::take(self)
        };
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use std::path::{Path, PathBuf};

    use crate::task::task_sources::{RawOutputTemplates, TaskOutputs};
    use crate::task::{RunEntry, Task, TaskRustCacheConfig, TaskWatchOptions};

    use pretty_assertions::assert_eq;

    use crate::task::TaskCacheConfig;

    #[test]
    fn test_merge_toml_overlay_tracks_definition_sources() {
        let mut file_task = Task {
            config_source: PathBuf::from(".mise/tasks/build"),
            file: Some(PathBuf::from(".mise/tasks/build")),
            ..Default::default()
        };
        let overlay = Task {
            config_source: PathBuf::from("mise.toml"),
            depends: vec!["lint".to_string().into()],
            ..Default::default()
        };

        file_task.merge_toml_overlay(overlay);

        assert_eq!(
            file_task.config_sources(),
            vec![Path::new(".mise/tasks/build"), Path::new("mise.toml")]
        );
    }

    #[test]
    fn test_merge_toml_overlay_takes_platform_options_with_the_tool() {
        use crate::toolset::platform_options::PlatformOptions;

        let value = toml::Value::from("tool-linux");
        let platform_options = || {
            PlatformOptions::new(
                vec![("asset_pattern".to_string(), "tool-{{ os() }}".into())],
                |_| Some(&value),
                true,
                tera::Context::new(),
                |_, _, _, _| Ok(()),
            )
            .unwrap()
        };
        let task = |tools: &[&str], platform: &[&str]| Task {
            tools: tools
                .iter()
                .map(|tool| {
                    (
                        tool.to_string(),
                        crate::task::TaskToolValue::String("1".into()),
                    )
                })
                .collect(),
            platform_tool_options: platform
                .iter()
                .map(|tool| (tool.to_string(), platform_options()))
                .collect(),
            ..Default::default()
        };
        let mut file_task = task(&["kept", "literal", "templated"], &["kept", "literal"]);
        let overlay = task(&["literal", "templated"], &["templated"]);
        let templated = overlay.platform_tool_options["templated"].clone();

        file_task.merge_toml_overlay(overlay);

        let options = &file_task.platform_tool_options;
        assert_eq!(options.keys().collect::<Vec<_>>(), ["kept", "templated"]);
        assert!(std::sync::Arc::ptr_eq(&options["templated"], &templated));
    }

    #[test]
    fn test_merge_toml_overlay_keeps_empty_run_windows() {
        let mut base = Task {
            run: vec![RunEntry::Script("echo unix".to_string())],
            ..Default::default()
        };
        let overlay = Task {
            run_windows_declared: true,
            ..Default::default()
        };

        base.merge_toml_overlay(overlay);

        assert!(base.run_windows_declared);
        assert!(base.run_windows.is_empty());
    }

    #[test]
    fn test_merge_toml_overlay_preserves_raw_paths() {
        let base_sources = vec!["base.txt".to_string(), "{{usage.name}}.txt".to_string()];
        let base_outputs = vec!["{{usage.name}}.out".to_string()];
        let mut file_task = Task {
            sources: base_sources.clone(),
            raw_sources: Some(base_sources.clone()),
            raw_path_env: Some(BTreeMap::from([
                ("BASE".to_string(), "base".to_string()),
                ("SHARED".to_string(), "base".to_string()),
            ])),
            outputs: TaskOutputs::Files(base_outputs.clone()),
            raw_outputs: RawOutputTemplates {
                templates: Some(base_outputs.clone()),
            },
            ..Default::default()
        };
        let metadata_only_overlay = Task {
            raw_sources: Some(vec![]),
            raw_path_env: Some(BTreeMap::from([
                ("OVERLAY".to_string(), "overlay".to_string()),
                ("SHARED".to_string(), "overlay".to_string()),
            ])),
            raw_outputs: RawOutputTemplates {
                templates: Some(vec![]),
            },
            ..Default::default()
        };

        file_task.merge_toml_overlay(metadata_only_overlay);

        assert_eq!(file_task.sources, base_sources);
        assert_eq!(file_task.raw_sources, Some(base_sources));
        assert_eq!(file_task.outputs, TaskOutputs::Files(base_outputs.clone()));
        assert_eq!(file_task.raw_outputs.templates, Some(base_outputs));
        assert_eq!(
            file_task.raw_path_env,
            Some(BTreeMap::from([
                ("BASE".to_string(), "base".to_string()),
                ("SHARED".to_string(), "base".to_string()),
            ]))
        );

        let overlay_path_env = BTreeMap::from([("OVERLAY".to_string(), "overlay".to_string())]);
        let mut task_without_path_env = Task::default();
        task_without_path_env.merge_toml_overlay(Task {
            raw_path_env: Some(overlay_path_env.clone()),
            ..Default::default()
        });
        assert_eq!(task_without_path_env.raw_path_env, Some(overlay_path_env));

        let source_overlay = Task {
            sources: vec!["overlay-{{usage.name}}.txt".to_string()],
            raw_sources: Some(vec!["overlay-{{usage.name}}.txt".to_string()]),
            ..Default::default()
        };
        file_task.merge_toml_overlay(source_overlay);

        assert_eq!(
            file_task.raw_sources,
            Some(vec![
                "base.txt".to_string(),
                "{{usage.name}}.txt".to_string(),
                "overlay-{{usage.name}}.txt".to_string(),
            ])
        );
    }

    /// A task as a `[tasks.<name>]` table would declare it.
    fn parse_task(toml: &str) -> Task {
        Task::from_decl(toml::from_str(toml).unwrap())
    }

    #[test]
    fn test_task_watch_options_deserialize() {
        let task = parse_task(
            r#"
run = "echo build"
watch = { no_vcs_ignore = true }
"#,
        );

        assert_eq!(
            task.watch,
            Some(TaskWatchOptions {
                no_vcs_ignore: true
            })
        );
    }

    #[test]
    fn test_task_rust_cache_deserializes_boolean_and_table() {
        let enabled = parse_task(
            r#"
run = "cargo build"
rust_cache = true
"#,
        );
        let table = parse_task(
            r#"
run = "cargo build"
rust_cache = {}
"#,
        );

        assert_eq!(enabled.rust_cache, Some(TaskRustCacheConfig::default()));
        assert_eq!(table.rust_cache, Some(TaskRustCacheConfig::default()));

        let verify = parse_task(
            r#"
run = "cargo build"
rust_cache = { verify = true }
"#,
        );
        assert_eq!(verify.rust_cache, Some(TaskRustCacheConfig::default()));
    }

    #[test]
    fn test_task_rust_cache_deserializes_disabled() {
        let disabled = parse_task(
            r#"
run = "cargo build"
rust_cache = false
"#,
        );
        let table = parse_task(
            r#"
run = "cargo build"
rust_cache = { enabled = false }
"#,
        );

        assert_eq!(
            disabled.rust_cache,
            Some(TaskRustCacheConfig { enabled: false })
        );
        assert_eq!(
            table.rust_cache,
            Some(TaskRustCacheConfig { enabled: false })
        );
    }

    #[test]
    fn test_task_language_cache_rejects_unknown_option() {
        let error = toml::from_str::<crate::task::TaskDecl>(
            r#"
run = "cargo build"
rust_cache = { unknown = true }
"#,
        )
        .unwrap_err();

        assert!(error.to_string().contains("unknown field `unknown`"));
    }

    #[test]
    fn test_merge_toml_overlay_replaces_watch_options() {
        let mut file_task = Task {
            watch: Some(TaskWatchOptions {
                no_vcs_ignore: true,
            }),
            ..Default::default()
        };
        let overlay = Task {
            watch: Some(TaskWatchOptions {
                no_vcs_ignore: false,
            }),
            ..Default::default()
        };

        file_task.merge_toml_overlay(overlay);

        assert_eq!(
            file_task.watch,
            Some(TaskWatchOptions {
                no_vcs_ignore: false
            })
        );
    }

    #[test]
    fn test_merge_toml_overlay_keeps_cache_sandbox() {
        let cache = |sandbox: bool, env: &[&str]| {
            Some(TaskCacheConfig {
                enabled: true,
                sandbox,
                env: env.iter().map(|name| name.to_string()).collect(),
                ..Default::default()
            })
        };
        let merged = |file: Option<TaskCacheConfig>, overlay: Option<TaskCacheConfig>| {
            let mut file_task = Task {
                cache: file,
                ..Default::default()
            };
            file_task.merge_toml_overlay(Task {
                cache: overlay,
                ..Default::default()
            });
            file_task.cache
        };

        // The overlay replaces the rest of `cache`, and cannot drop the sandbox
        // the file asked for.
        assert_eq!(
            merged(cache(true, &[]), cache(false, &["PROFILE"])),
            cache(true, &["PROFILE"])
        );
        // It can ask for the sandbox itself.
        assert_eq!(
            merged(cache(false, &[]), cache(true, &[])),
            cache(true, &[])
        );
        assert_eq!(merged(None, cache(true, &[])), cache(true, &[]));
        // Without a `cache` of its own it changes nothing.
        assert_eq!(
            merged(cache(true, &["PROFILE"]), None),
            cache(true, &["PROFILE"])
        );
        assert_eq!(
            merged(cache(false, &[]), cache(false, &[])),
            cache(false, &[])
        );
    }

    #[test]
    fn test_empty_run_windows_is_declared() {
        let decl: mise_config::task::TaskDecl =
            toml::from_str("run = 'echo hi'\nrun_windows = []").unwrap();
        let task = Task::from_decl(decl);
        assert!(task.run_windows.is_empty());
        assert!(task.run_windows_declared);
        #[cfg(windows)]
        assert!(task.run().is_empty());
        #[cfg(not(windows))]
        assert_eq!(task.run().len(), 1);

        let decl: mise_config::task::TaskDecl = toml::from_str("run = 'echo hi'").unwrap();
        assert!(!Task::from_decl(decl).run_windows_declared);
    }

    /// A project task cannot pass for a global one by declaring it: safe mode
    /// fetches only global tasks' remote files.
    #[test]
    fn test_declared_global_is_ignored() {
        let decl: mise_config::task::TaskDecl =
            toml::from_str("file = 'https://example.com/x.sh'\nglobal = true").unwrap();
        assert!(!Task::from_decl(decl).global);

        // Loading from a global config still marks it, after the declaration.
        let decl: mise_config::task::TaskDecl = toml::from_str("run = 'echo hi'").unwrap();
        let mut task = Task {
            global: true,
            ..Default::default()
        };
        task.apply_decl(decl);
        assert!(task.global);
    }

    #[test]
    fn toml_overlay_replaces_a_file_task_daemon_requirement() {
        use crate::task::TaskDaemons;
        let overlay = |daemons: Option<TaskDaemons>| {
            let mut task = Task {
                daemons: Some(TaskDaemons::Names(vec!["postgres".into()])),
                ..Default::default()
            };
            task.merge_toml_overlay(Task {
                daemons,
                ..Default::default()
            });
            task.daemons
        };
        // The overlay replaces rather than extends, so a shorter list and an
        // explicit opt-out both mean what they say.
        assert_eq!(
            overlay(Some(TaskDaemons::Names(vec!["nats".into()]))),
            Some(TaskDaemons::Names(vec!["nats".into()]))
        );
        assert_eq!(
            overlay(Some(TaskDaemons::All(false))),
            Some(TaskDaemons::All(false))
        );
        // An overlay that says nothing leaves the file task's declaration.
        assert_eq!(
            overlay(None),
            Some(TaskDaemons::Names(vec!["postgres".into()]))
        );
    }

    #[test]
    fn toml_overlay_replaces_and_clears_secrets() {
        use crate::secrets::TaskSecrets;
        let overlay = |secrets: Option<TaskSecrets>| {
            let mut task = Task {
                secrets: Some(TaskSecrets(vec!["A".into()])),
                remote_include: Some("git::x".into()),
                ..Default::default()
            };
            task.merge_toml_overlay(Task {
                secrets,
                ..Default::default()
            });
            (task.secrets, task.remote_include)
        };
        assert_eq!(
            overlay(Some(TaskSecrets(vec!["B".into()]))).0,
            Some(TaskSecrets(vec!["B".into()]))
        );
        let (cleared, remote) = overlay(Some(TaskSecrets(vec![])));
        assert_eq!(cleared, Some(TaskSecrets(vec![])));
        assert_eq!(remote.as_deref(), Some("git::x"));
        assert_eq!(overlay(None).0, Some(TaskSecrets(vec!["A".into()])));
    }
}
