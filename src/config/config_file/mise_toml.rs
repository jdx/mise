use indexmap::IndexMap;
use itertools::Itertools;
use once_cell::sync::OnceCell;
use path_absolutize::Absolutize;
use std::fmt::{Debug, Formatter};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::{
    collections::{BTreeMap, HashMap},
    sync::Mutex,
};
use tera::Context as TeraContext;
use toml_edit::DocumentMut;

use crate::args::BackendArg;
use crate::config::EnvResults;
use crate::config::config_file::config_root;
use crate::config::config_file::{
    ConfigFile, TaskConfig, ToolConfig, ToolOptionTemplate, trust_after_write,
    trust_check_before_write,
};
use crate::config::env_directive::EnvDirective;
use crate::config::settings::SettingsPartial;
use crate::config::{
    Alias, AliasMap, CommandWrapper, Settings, SettingsExt, is_global_config,
    safe_mode_ignores_bootstrap,
};
use crate::deps::{DepsConfig, DepsTemplateContext};
use crate::file;
use crate::file::{create_dir_all, display_path};
use crate::hooks::{Hook, HookDef, Hooks};
use crate::oci::OciConfig;
use crate::redactions::Redactions;
use crate::task::{Task, TaskTemplate};
use crate::toolset::{ToolRequest, ToolRequestSet, ToolSource, ToolVersionOptions};
use crate::watch_files::WatchFile;
use mise_config::bootstrap::BootstrapTomlConfig;
use mise_config::dotfiles::DotfilesTomlConfig;

use super::min_version::MinVersionSpec;
use super::{ToolDeclaration, ensure_tool_request_count, is_path_version};

mod deferred;
mod deserialize;
mod edit;
mod env_edit;
mod load;
mod template;
mod unlent_templates;
mod write_tools;

pub(crate) use deferred::{render_option_for_backend, shield_raw_blocks};
pub(crate) use template::{toml_document_has_template, toml_value_has_template};

use template::tool_has_template;

const LEGACY_ENV_KEYS_DEPRECATED_WARN_AT: &str = "2026.4.17";
const LEGACY_ENV_KEYS_DEPRECATED_REMOVE_AT: &str = "2027.4.0";

/// What a file seen from another directory renders with. See [`ConfigFile::set_template_view`].
#[derive(Debug, Clone)]
struct TemplateView {
    cwd: PathBuf,
    vars: IndexMap<String, String>,
    environments: Option<crate::env::TaskEnvironments>,
}

/// A loaded `mise.toml`: what it declares, deserialized through
/// [`MiseTomlDecl`](mise_config::mise_toml::MiseTomlDecl), plus the state loading adds (its path,
/// template context, text and editable document).
#[derive(Default)]
pub struct MiseToml {
    custom: Option<toml::Value>,
    min_version: Option<MinVersionSpec>,
    context: TeraContext,
    /// See [`ConfigFile::set_template_view`].
    template_view: std::sync::OnceLock<TemplateView>,
    /// See [`ConfigFile::set_template_env`].
    template_env: std::sync::OnceLock<EnvResults>,
    /// See [`ConfigFile::set_loaded_with_includes`].
    loaded_with_includes: std::sync::OnceLock<Arc<dyn ConfigFile>>,
    path: PathBuf,
    /// See [`ConfigFile::loaded_text`]. Shared by the clones of this config.
    loaded_text: Option<Arc<String>>,
    /// See [`ConfigFile::unknown_field`].
    unknown_field: Option<String>,
    include: Vec<String>,
    /// The cache files of the remote `include` fragments merged into this
    /// config, so `hook-env` notices when one is refreshed, and their text.
    included: Vec<(PathBuf, Arc<String>)>,
    /// The entries of `skills` that a fragment gave, with its file in `included`.
    included_skills: IndexMap<String, PathBuf>,
    env_file: Vec<String>,
    dotenv: Vec<String>,
    env: EnvList,
    env_path: Vec<String>,
    alias: AliasMap,
    tool_alias: AliasMap,
    shell_alias: IndexMap<String, String>,
    daemons: IndexMap<String, crate::daemons::Declaration>,
    daemons_settings: Option<crate::daemons::DaemonSettings>,
    daemon_providers: IndexMap<String, toml::Table>,
    daemon_templates: IndexMap<String, toml::Table>,
    daemon_groups: IndexMap<String, crate::daemons::GroupDeclaration>,
    wrappers: IndexMap<String, CommandWrapper>,
    completions: IndexMap<String, mise_config::completions::CompletionDecl>,
    doc: Mutex<OnceCell<DocumentMut>>,
    hooks: IndexMap<Hooks, HookDef>,
    tools: Mutex<IndexMap<BackendArg, MiseTomlToolList>>,
    /// The names in `tools` as the file was parsed. Kept apart so that lockfile
    /// lookups, which happen while `tools` is locked, can read them.
    declared_tools: Vec<String>,
    plugins: HashMap<String, String>,
    redactions: Redactions,
    /// Raw on purpose: a malformed `[secrets]` must not fail the whole file.
    secrets: Option<toml::Value>,
    task_config: TaskConfig,
    tool_config: ToolConfig,
    tasks: Tasks,
    task_templates: TaskTemplates,
    watch_files: Vec<WatchFile>,
    skills: IndexMap<String, mise_config::skills::SkillDecl>,
    packages: IndexMap<String, String>,
    deps: Option<crate::deps::DepsDecl>,
    oci: Option<OciConfig>,
    bootstrap: Option<BootstrapTomlConfig>,
    doctor: crate::config::doctor::DoctorConfig,
    dotfiles: Option<DotfilesTomlConfig>,
    dotfile_groups: Option<mise_config::dotfiles::DotfileGroupsTomlConfig>,
    history: Option<mise_config::history::HistoryTomlConfig>,
    upgrade_prs: Option<mise_config::upgrade_prs::UpgradePrsTable>,
    flake: Option<mise_config::flake::FlakeConfig>,
    vars: EnvList,
    settings: SettingsPartial,
    /// Marks this config as a monorepo root, enabling target path syntax for tasks
    monorepo_root: Option<bool>,
    /// Legacy name for monorepo_root, retained during its deprecation period
    experimental_monorepo_root: Option<bool>,
    /// Configuration for monorepo and workspace discovery
    monorepo: Option<MonorepoConfig>,
}

#[derive(Debug, Default, Clone)]
pub(crate) struct MiseTomlToolList(Vec<MiseTomlTool>);

#[derive(Debug, Clone)]
pub(crate) struct MiseTomlTool {
    /// The version request exactly as written, still un-rendered.
    ///
    /// Deliberately not parsed into a [`ToolVersionType`] here: a `:` inside a template belongs to
    /// the template, not to a version selector, and templates are not rendered until
    /// [`MiseToml::to_tool_request_set`]. Parsing at deserialize time made
    /// `{{ exec(command='echo VER: 1.2.3') | split(pat=': ') | last }}` fail as
    /// `invalid prefix: {{ exec(command='echo VER`. `ToolRequest::new` parses the rendered string,
    /// so selectors like `prefix:` and `ref:` are still honoured — just later. This matches what
    /// `[tasks.*.tools]` and `.tool-versions` already do.
    ///
    /// See: <https://github.com/jdx/mise/discussions/5531>
    pub request: String,
    pub options: Option<ToolVersionOptions>,
}

#[derive(Debug, Default, Clone)]
pub(crate) struct Tasks(pub BTreeMap<String, Task>);

#[derive(Debug, Default, Clone)]
pub(crate) struct TaskTemplates(pub IndexMap<String, TaskTemplate>);

pub use mise_config::env::EnvList;

pub use mise_config::monorepo::MonorepoConfig;

impl MiseToml {
    fn warn_deprecated_env_keys(&self) {
        if !self.env_file.is_empty() {
            deprecated_at!(
                LEGACY_ENV_KEYS_DEPRECATED_WARN_AT,
                LEGACY_ENV_KEYS_DEPRECATED_REMOVE_AT,
                "config.env_file",
                "`env_file` in {} is deprecated. Use `env._.file` instead.",
                display_path(&self.path)
            );
        }
        if !self.dotenv.is_empty() {
            deprecated_at!(
                LEGACY_ENV_KEYS_DEPRECATED_WARN_AT,
                LEGACY_ENV_KEYS_DEPRECATED_REMOVE_AT,
                "config.dotenv",
                "`dotenv` in {} is deprecated. Use `env._.file` instead.",
                display_path(&self.path)
            );
        }
        if !self.env_path.is_empty() {
            deprecated_at!(
                LEGACY_ENV_KEYS_DEPRECATED_WARN_AT,
                LEGACY_ENV_KEYS_DEPRECATED_REMOVE_AT,
                "config.env_path",
                "`env_path` in {} is deprecated. Use `env._.path` instead.",
                display_path(&self.path)
            );
        }
    }
}

/// The tools with a version to request: an empty list declares nothing.
fn declared_tool_names(tools: &IndexMap<BackendArg, MiseTomlToolList>) -> Vec<String> {
    tools
        .iter()
        .filter(|(_, list)| !list.0.is_empty())
        .map(|(ba, _)| ba.short.clone())
        .collect()
}

impl ConfigFile for MiseToml {
    fn get_path(&self) -> &Path {
        self.path.as_path()
    }

    fn min_version(&self) -> Option<&MinVersionSpec> {
        self.min_version.as_ref()
    }

    fn settings(&self) -> Option<&SettingsPartial> {
        Some(&self.settings)
    }

    fn plugins(&self) -> jdx_err::Result<HashMap<String, String>> {
        self.plugins
            .clone()
            .into_iter()
            .map(|(k, v)| {
                let v = self.parse_template(&v)?;
                Ok((k, resolve_plugin_source_path(&self.path, v)?))
            })
            .collect()
    }

    fn daemon_declarations(&self) -> IndexMap<String, crate::daemons::Declaration> {
        self.daemons.clone()
    }

    fn daemon_templates(&self) -> IndexMap<String, toml::Table> {
        self.daemon_templates.clone()
    }

    fn daemon_providers(&self) -> IndexMap<String, toml::Table> {
        self.daemon_providers.clone()
    }

    fn daemon_settings(&self) -> Option<crate::daemons::DaemonSettings> {
        self.daemons_settings.clone()
    }
    fn daemon_group_declarations(&self) -> IndexMap<String, crate::daemons::GroupDeclaration> {
        self.daemon_groups.clone()
    }

    fn env_entries(&self) -> jdx_err::Result<Vec<EnvDirective>> {
        self.warn_deprecated_env_keys();
        let env_entries = self.env.0.iter().cloned();
        let path_entries = self
            .env_path
            .iter()
            .map(|p| EnvDirective::Path(p.clone(), Default::default()))
            .collect_vec();
        let env_files = self
            .env_file
            .iter()
            .chain(&self.dotenv)
            .map(|p| EnvDirective::File(p.clone(), Default::default()))
            .collect_vec();
        let all = path_entries
            .into_iter()
            .chain(env_files)
            .chain(env_entries)
            .collect::<Vec<_>>();
        Ok(all)
    }

    fn vars_entries(&self) -> jdx_err::Result<Vec<EnvDirective>> {
        Ok(self.vars.0.clone())
    }

    fn tasks(&self) -> Vec<&Task> {
        self.tasks.0.values().collect()
    }

    fn task_templates(&self) -> IndexMap<String, TaskTemplate> {
        self.task_templates.0.clone()
    }

    fn remove_tool(&self, fa: &BackendArg) -> jdx_err::Result<()> {
        self.remove_tool_entry(fa)
    }

    fn replace_versions(&self, ba: &BackendArg, versions: Vec<ToolRequest>) -> jdx_err::Result<()> {
        self.write_tool_versions(ba, versions)
    }

    fn save(&self) -> jdx_err::Result<()> {
        // never write a file that would then fail to load
        let count: usize = self
            .tools
            .lock()
            .unwrap()
            .values()
            .map(|tvp| tvp.0.len())
            .sum();
        ensure_tool_request_count(&self.path, count)?;
        let contents = self.dump()?;
        super::symlink_check_before_write(&self.path)?;
        trust_check_before_write(&self.path)?;
        // The trust prompt can wait on the user while the checkout changes, so where the file
        // leads is checked again, and the write goes to the destination that passed.
        let destination = super::checked_write_destination(&self.path)?;
        if let Some(parent) = destination.parent() {
            create_dir_all(parent)?;
        }
        let trusted_before = super::trusted_before_write(&self.path, &destination);
        file::write_atomic(&destination, &contents)?;
        super::note_saved(&self.path, &contents);
        trust_after_write(trusted_before, &contents)?;
        Ok(())
    }

    fn dump(&self) -> jdx_err::Result<String> {
        Ok(self.doc()?.to_string())
    }

    fn source(&self) -> ToolSource {
        ToolSource::MiseToml(self.path.clone())
    }

    fn set_template_view(
        &self,
        cwd: &Path,
        vars: &IndexMap<String, String>,
        envs: Option<&crate::env::TaskEnvironments>,
    ) {
        let _ = self.template_view.set(TemplateView {
            cwd: cwd.to_path_buf(),
            vars: vars.clone(),
            environments: envs.cloned(),
        });
    }

    fn set_template_env(&self, env: &EnvResults) {
        let _ = self.template_env.set(env.clone());
    }

    fn set_loaded_with_includes(&self, loaded: Arc<dyn ConfigFile>) {
        let _ = self.loaded_with_includes.set(loaded);
    }

    fn unknown_field(&self) -> Option<&str> {
        self.unknown_field.as_deref()
    }

    fn loaded_text(&self) -> Option<&str> {
        self.loaded_text.as_ref().map(|text| text.as_str())
    }

    fn to_tool_request_set(&self) -> jdx_err::Result<ToolRequestSet> {
        self.build_tool_request_set(|_, _| true)
    }

    fn declared_tool_names(&self) -> Vec<String> {
        self.declared_tools.clone()
    }

    fn to_tool_request_set_skipping_templated(&self) -> jdx_err::Result<ToolRequestSet> {
        self.build_tool_request_set(|_, tool| !tool_has_template(tool))
    }

    fn to_tool_request_set_of(&self, shorts: &[String]) -> jdx_err::Result<ToolRequestSet> {
        self.build_tool_request_set(|ba, _| shorts.contains(&ba.short))
    }

    fn has_templates_of(&self, shorts: &[String]) -> bool {
        self.tools
            .lock()
            .unwrap()
            .iter()
            .filter(|(ba, _)| shorts.contains(&ba.short))
            .any(|(_, tvp)| tvp.0.iter().any(tool_has_template))
    }

    fn tool_option_templates(&self, ba: &BackendArg) -> Vec<ToolOptionTemplate> {
        let tools = self.tools.lock().unwrap();
        let entries = tools
            .get(ba)
            .into_iter()
            .flat_map(|tvp| &tvp.0)
            .filter(|tool| tool_has_template(tool))
            .filter_map(|tool| Some((&tool.request, tool.options.as_ref()?)))
            .collect_vec();
        if entries.is_empty() {
            return vec![];
        }
        let context = self.tool_template_context();
        entries
            .into_iter()
            .filter_map(|(request, written)| {
                let version = self.parse_template_with_context(&context, request).ok()?;
                let mut rendered = written.clone();
                self.render_tool_options(&context, ba, &mut rendered).ok()?;
                Some(ToolOptionTemplate {
                    version,
                    written: written.clone(),
                    rendered,
                })
            })
            .collect()
    }

    fn templated_tool_backends(&self) -> Vec<String> {
        let mut backends = vec![];
        for (ba, tvp) in self.tools.lock().unwrap().iter() {
            // A tool this platform never resolves is never recorded either.
            if !ba.is_os_supported() {
                continue;
            }
            for tool in &tvp.0 {
                let on_this_os = tool
                    .options
                    .as_ref()
                    .and_then(|options| options.os.as_ref())
                    .is_none_or(|os| {
                        os.iter()
                            .any(|entry| crate::platform::os_selector_matches(entry))
                    });
                if on_this_os
                    && tool_has_template(tool)
                    && !backends.contains(&ba.short.to_string())
                {
                    backends.push(ba.short.to_string());
                }
            }
        }
        backends
    }

    fn tool_declaration(&self, ba: &BackendArg) -> Option<ToolDeclaration> {
        let tools = self.tools.lock().unwrap();
        let (name, list) = tools.get_key_value(ba)?;
        let versions = list.0.iter();
        Some(ToolDeclaration {
            name_options: name.opts.clone(),
            versions: versions
                .map(|tool| (tool.request.clone(), tool.options.clone()))
                .collect(),
        })
    }

    fn tool_backends(&self) -> Vec<String> {
        // `tiny = []` adds no request, so it does not replace a parent's.
        self.tools
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, tvp)| !tvp.0.is_empty())
            .map(|(ba, _)| ba.short.to_string())
            .collect()
    }

    fn safe_mode_project_tool_backends(&self) -> Vec<String> {
        // Read as written, like `tool_backends`: a template could render to a `path:`
        // version, and such a tool still counts as the project's, which withholds credentials.
        self.tools
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, tvp)| tvp.0.iter().any(|tool| !is_path_version(&tool.request)))
            .map(|(ba, _)| ba.short.to_string())
            .collect()
    }

    fn has_templated_tool_versions(&self) -> bool {
        self.tools
            .lock()
            .unwrap()
            .values()
            .any(|tvp| tvp.0.iter().any(tool_has_template))
    }

    fn aliases_without_versions(&self) -> AliasMap {
        // [tool_alias] wins over the deprecated [alias], as in `aliases`.
        let mut combined = self.alias.clone();
        for (name, alias) in &self.tool_alias {
            combined.insert(name.clone(), alias.clone());
        }
        combined
            .values_mut()
            .for_each(|alias| alias.versions.clear());
        combined
    }

    fn aliases(&self) -> jdx_err::Result<AliasMap> {
        // Emit deprecation warning if [alias] is used
        if !self.alias.is_empty() {
            deprecated!(
                "alias",
                "[alias] is deprecated, use [tool_alias] instead in {}",
                display_path(&self.path)
            );
        }

        // Merge alias and tool_alias, with tool_alias taking precedence
        let mut combined: AliasMap = self.alias.clone();
        for (k, v) in &self.tool_alias {
            combined.insert(k.clone(), v.clone());
        }

        combined
            .iter()
            .map(|(k, v)| {
                let versions = v
                    .clone()
                    .versions
                    .into_iter()
                    .map(|(k, v)| {
                        let v = self.parse_template(&v)?;
                        Ok::<(String, String), jdx_err::Report>((k, v))
                    })
                    .collect::<jdx_err::Result<IndexMap<_, _>>>()?;
                Ok((
                    k.clone(),
                    Alias {
                        backend: v.backend.clone(),
                        versions,
                        metadata: v.metadata.clone(),
                    },
                ))
            })
            .collect()
    }

    fn shell_aliases(&self) -> jdx_err::Result<IndexMap<String, String>> {
        self.shell_alias
            .iter()
            .map(|(k, v)| {
                let v = self.parse_template(v)?;
                Ok((k.clone(), v))
            })
            .collect()
    }

    fn command_wrappers(&self) -> jdx_err::Result<IndexMap<String, CommandWrapper>> {
        Ok(self.wrappers.clone())
    }

    fn completions(&self) -> IndexMap<String, mise_config::completions::CompletionDecl> {
        if self.completions.is_empty() {
            return Default::default();
        }
        // A declared command is one mise runs when a shell completes the tool. Safe mode
        // loads project config without trust, so like project `[wrappers]` and `[skills]`
        // only global and system config may declare one there.
        if Settings::safe_mode() && !is_global_config(&self.path) {
            debug!(
                "ignoring [completions] in {}: safe mode (MISE_SAFE=1)",
                display_path(&self.path)
            );
            return Default::default();
        }
        self.completions.clone()
    }

    fn task_config(&self) -> &TaskConfig {
        &self.task_config
    }

    fn tool_config(&self) -> &ToolConfig {
        &self.tool_config
    }

    fn unrendered_includes(&self) -> &[String] {
        &self.include
    }

    fn remote_includes(&self, cwd: Option<&Path>) -> jdx_err::Result<Vec<String>> {
        let context = match cwd {
            // As when mise loads this file there: no vars are resolved yet, and those of
            // the current directory are not this file's.
            Some(cwd) => {
                let mut context = self.context.clone();
                context.insert("cwd", &cwd.to_string_lossy());
                context
            }
            None => self.template_context(),
        };
        self.include
            .iter()
            .map(|include| self.parse_template_with_context(&context, include))
            .collect()
    }

    fn with_remote_fragments(
        &self,
        fragments: Vec<(PathBuf, String)>,
    ) -> jdx_err::Result<Option<Arc<dyn ConfigFile>>> {
        Ok(Some(Arc::new(MiseToml::with_remote_fragments(
            self, fragments,
        )?)))
    }

    fn included_paths(&self) -> Vec<PathBuf> {
        self.included.iter().map(|(path, _)| path.clone()).collect()
    }

    fn included_texts(&self) -> Vec<(&Path, &str)> {
        self.included
            .iter()
            .map(|(path, text)| (path.as_path(), text.as_str()))
            .collect()
    }

    fn task_config_includes(&self) -> jdx_err::Result<Option<Vec<String>>> {
        self.task_config
            .includes
            .as_ref()
            .map(|includes| {
                includes
                    .iter()
                    .map(|include| self.parse_template(include))
                    .collect()
            })
            .transpose()
    }

    fn task_config_excludes(&self) -> jdx_err::Result<Option<Vec<String>>> {
        self.task_config
            .excludes
            .as_ref()
            .map(|excludes| {
                excludes
                    .iter()
                    .map(|exclude| self.parse_template(exclude))
                    .collect()
            })
            .transpose()
    }

    fn monorepo_root(&self) -> Option<bool> {
        self.monorepo_root
    }

    fn monorepo(&self) -> Option<&MonorepoConfig> {
        self.monorepo.as_ref()
    }

    fn redactions(&self) -> &Redactions {
        &self.redactions
    }

    fn watch_files(&self) -> jdx_err::Result<Vec<WatchFile>> {
        self.watch_files
            .iter()
            .map(|wf| {
                Ok(WatchFile {
                    patterns: wf
                        .patterns
                        .iter()
                        .map(|p| self.parse_template(p))
                        .collect::<jdx_err::Result<Vec<String>>>()?,
                    run: wf
                        .run
                        .as_ref()
                        .map(|r| self.parse_template(r))
                        .transpose()?,
                    shell: wf
                        .shell
                        .as_ref()
                        .map(|s| self.parse_template(s))
                        .transpose()?,
                    task: wf
                        .task
                        .as_ref()
                        .map(|t| self.parse_template(t))
                        .transpose()?,
                })
            })
            .collect()
    }

    fn hooks(&self) -> jdx_err::Result<Vec<Hook>> {
        Ok(self
            .hooks
            .iter()
            .map(|(hook_type, def)| {
                let mut hooks = crate::hooks::hooks_from_def(def.clone(), *hook_type);
                for hook in hooks.iter_mut() {
                    hook.render_templates(|s| self.parse_template(s))?;
                }
                jdx_err::Ok(hooks)
            })
            .collect::<jdx_err::Result<Vec<_>>>()?
            .into_iter()
            .flatten()
            .collect())
    }

    fn packages(&self) -> IndexMap<String, String> {
        if Settings::safe_mode() && !is_global_config(&self.path) {
            return IndexMap::new();
        }
        self.packages.clone()
    }

    fn deps_config(&self) -> jdx_err::Result<Option<DepsConfig>> {
        let Some(decl) = self.deps.clone() else {
            return Ok(None);
        };
        // A provider is a command line that `mise deps`, `mise exec` and
        // `mise deps add` run. Safe mode loads project config without trust,
        // so like project `[env]` and `[wrappers]` only global and system
        // config may declare providers there.
        if Settings::safe_mode() && !is_global_config(&self.path) {
            debug!(
                "ignoring [deps] in {}: safe mode (MISE_SAFE=1)",
                display_path(&self.path)
            );
            return Ok(None);
        }
        let mut deps = DepsConfig::from_decl(decl);
        let context = self.template_context();
        for (provider_id, provider) in &mut deps.providers {
            provider.template_context = Some(DepsTemplateContext {
                config_path: self.path.clone(),
                provider_id: provider_id.clone(),
                context: context.clone(),
            });
            provider.validate_template_syntax()?;
        }
        Ok(Some(deps))
    }

    fn oci_config(&self) -> Option<OciConfig> {
        let oci = self.oci.as_ref()?;
        // `[[oci.copy]]` packs any host path into the image, and `from` pulls
        // a base image with the registry credentials of whoever runs mise.
        // Safe mode loads project config without trust, so like project
        // `[deps]` only global and system config may declare `[oci]` there.
        // `mise oci` builds less than the file declares, so say why.
        if Settings::safe_mode() && !is_global_config(&self.path) {
            warn_once!(
                "ignoring [oci] in {}: safe mode (MISE_SAFE=1)",
                display_path(&self.path)
            );
            return None;
        }
        Some(oci.clone())
    }

    fn doctor_config(&self) -> crate::config::doctor::DoctorConfig {
        self.doctor.clone()
    }

    fn render_doctor_check(
        &self,
        check: &crate::config::doctor::DoctorCheck,
    ) -> jdx_err::Result<crate::config::doctor::DoctorCheck> {
        let mut check = check.clone();
        check.description = check
            .description
            .as_deref()
            .map(|s| self.parse_template(s))
            .transpose()?;
        check.hint = check
            .hint
            .as_deref()
            .map(|s| self.parse_template(s))
            .transpose()?;
        Ok(check)
    }

    fn render_doctor_command(&self, command: &str) -> jdx_err::Result<String> {
        self.parse_template(command)
    }

    fn bootstrap_config(&self) -> Option<BootstrapTomlConfig> {
        self.bootstrap
            .as_ref()
            .filter(|_| !self.ignored_in_safe_mode("[bootstrap]"))
            .cloned()
    }

    fn secrets_config(&self) -> Option<toml::Value> {
        self.secrets.clone()
    }

    fn skills_config(&self) -> IndexMap<String, mise_config::skills::SkillDecl> {
        if self.skills.is_empty() {
            return Default::default();
        }
        // Stricter than `[bootstrap]`: a root that global config selected for
        // bootstrapping is still a project as far as its skills go.
        if Settings::safe_mode() && !is_global_config(&self.path) {
            debug!(
                "ignoring [skills] in {}: safe mode (MISE_SAFE=1)",
                display_path(&self.path)
            );
            return Default::default();
        }
        self.skills.clone()
    }

    fn skills_to_lock(&self) -> IndexMap<String, mise_config::skills::SkillDecl> {
        self.skills.clone()
    }

    fn skill_include(&self, name: &str) -> Option<&Path> {
        self.included_skills.get(name).map(PathBuf::as_path)
    }

    fn dotfiles_config(&self) -> Option<DotfilesTomlConfig> {
        self.dotfiles
            .as_ref()
            .filter(|_| !self.ignored_in_safe_mode("[dotfiles]"))
            .cloned()
    }

    fn dotfile_groups_config(&self) -> Option<mise_config::dotfiles::DotfileGroupsTomlConfig> {
        self.dotfile_groups
            .as_ref()
            .filter(|_| !self.ignored_in_safe_mode("[dotfile_groups]"))
            .cloned()
    }

    fn history_config(&self) -> Option<mise_config::history::HistoryTomlConfig> {
        self.history.clone()
    }

    fn upgrade_prs_config(
        &self,
    ) -> Option<jdx_err::Result<mise_config::upgrade_prs::UpgradePrsConfig>> {
        let table = self.upgrade_prs.as_ref()?;
        Some(table.read().map_err(|err| {
            jdx_err::err!(
                "mise {} cannot read [upgrade_prs] in {}: {}\nIf that is not a typo, it may need a newer mise",
                env!("CARGO_PKG_VERSION"),
                display_path(&self.path),
                err.to_string().trim_end()
            )
        }))
    }

    fn flake_config(&self) -> Option<mise_config::flake::FlakeConfig> {
        self.flake.clone()
    }
}

impl MiseToml {
    /// Whether safe mode drops `section` from this file; see
    /// [`safe_mode_ignores_bootstrap`]. Safe mode loads project config without a
    /// trust check, which makes all of it untrusted here.
    fn ignored_in_safe_mode(&self, section: &str) -> bool {
        let ignored = safe_mode_ignores_bootstrap(&self.path);
        if ignored {
            debug!(
                "ignoring {section} in {}: safe mode (MISE_SAFE=1)",
                display_path(&self.path)
            );
        }
        ignored
    }
}

fn resolve_plugin_source_path(config_path: &Path, source: String) -> jdx_err::Result<String> {
    let source_path = Path::new(&source);
    let is_explicit_relative = matches!(
        source_path.components().next(),
        Some(Component::CurDir | Component::ParentDir)
    );
    let expanded = file::replace_path(source_path);
    let path = if expanded.is_absolute() {
        Some(expanded)
    } else if is_explicit_relative {
        Some(config_root::config_root(config_path).join(expanded))
    } else {
        None
    };

    match path {
        Some(path) => Ok(path.absolutize()?.to_string_lossy().into_owned()),
        None => Ok(source),
    }
}

impl Debug for MiseToml {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let tools = self.to_tool_request_set().unwrap().to_string();
        let title = format!("MiseToml({}): {tools}", display_path(&self.path));
        let mut d = f.debug_struct(&title);
        if let Some(min_version) = &self.min_version {
            d.field("min_version", min_version);
        }
        if !self.env_file.is_empty() {
            d.field("env_file", &self.env_file);
        }
        if !self.dotenv.is_empty() {
            d.field("dotenv", &self.dotenv);
        }
        if let Ok(env) = self.env_entries()
            && !env.is_empty()
        {
            d.field("env", &env);
        }
        if !self.alias.is_empty() {
            d.field("alias", &self.alias);
        }
        if !self.plugins.is_empty() {
            d.field("plugins", &self.plugins);
        }
        if self.task_config.includes.is_some() {
            d.field("task_config", &self.task_config);
        }
        d.finish()
    }
}

impl Clone for MiseToml {
    fn clone(&self) -> Self {
        Self {
            template_view: self.template_view.clone(),
            template_env: self.template_env.clone(),
            loaded_with_includes: self.loaded_with_includes.clone(),
            custom: self.custom.clone(),
            min_version: self.min_version.clone(),
            context: self.context.clone(),
            path: self.path.clone(),
            loaded_text: self.loaded_text.clone(),
            unknown_field: self.unknown_field.clone(),
            include: self.include.clone(),
            included: self.included.clone(),
            included_skills: self.included_skills.clone(),
            env_file: self.env_file.clone(),
            dotenv: self.dotenv.clone(),
            env: self.env.clone(),
            env_path: self.env_path.clone(),
            alias: self.alias.clone(),
            tool_alias: self.tool_alias.clone(),
            shell_alias: self.shell_alias.clone(),
            daemons: self.daemons.clone(),
            daemons_settings: self.daemons_settings.clone(),
            daemon_providers: self.daemon_providers.clone(),
            daemon_templates: self.daemon_templates.clone(),
            daemon_groups: self.daemon_groups.clone(),
            wrappers: self.wrappers.clone(),
            completions: self.completions.clone(),
            doc: Mutex::new(self.doc.lock().unwrap().clone()),
            hooks: self.hooks.clone(),
            tools: Mutex::new(self.tools.lock().unwrap().clone()),
            declared_tools: self.declared_tools.clone(),
            redactions: self.redactions.clone(),
            secrets: self.secrets.clone(),
            plugins: self.plugins.clone(),
            tasks: self.tasks.clone(),
            task_templates: self.task_templates.clone(),
            task_config: self.task_config.clone(),
            tool_config: self.tool_config.clone(),
            settings: self.settings.clone(),
            watch_files: self.watch_files.clone(),
            skills: self.skills.clone(),
            packages: self.packages.clone(),
            deps: self.deps.clone(),
            oci: self.oci.clone(),
            bootstrap: self.bootstrap.clone(),
            doctor: self.doctor.clone(),
            dotfiles: self.dotfiles.clone(),
            dotfile_groups: self.dotfile_groups.clone(),
            history: self.history.clone(),
            upgrade_prs: self.upgrade_prs.clone(),
            flake: self.flake.clone(),
            vars: self.vars.clone(),
            monorepo_root: self.monorepo_root,
            experimental_monorepo_root: self.experimental_monorepo_root,
            monorepo: self.monorepo.clone(),
        }
    }
}

#[cfg(test)]
mod schema_conformance;

#[cfg(test)]
#[cfg(unix)]
mod tests;
