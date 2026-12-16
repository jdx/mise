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
use toml_edit::{Array, DocumentMut, InlineTable, Item, Value, table, value};

use crate::args::BackendArg;
use crate::config::EnvResults;
use crate::config::config_file::config_root;
use crate::config::config_file::{
    ConfigFile, TaskConfig, ToolConfig, ToolOptionTemplate, ensure_versions_are_not_templates,
    trust_after_write, trust_check_before_write,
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
use crate::registry::REGISTRY;
use crate::task::{Task, TaskTemplate};
use crate::toolset::{ToolRequest, ToolRequestSet, ToolSource, ToolVersionOptions};
use crate::watch_files::WatchFile;
use mise_config::bootstrap::BootstrapTomlConfig;
use mise_config::dotfiles::DotfilesTomlConfig;

use super::min_version::MinVersionSpec;
use super::{ensure_tool_request_count, is_path_version};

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

use edit::{get_key_with_decor_from, get_value_decor, set_value_decor, tool_keys_for};
use template::tool_has_template;
use unlent_templates::drop_unlent_templates;
use write_tools::{
    insert_core_options, is_tools_sorted, option_value_to_edit,
    replace_tool_entries_preserving_position, restore_option_templates, scalars_for,
    update_standard_tool_table, written_scalar_options,
};

const LEGACY_ENV_KEYS_DEPRECATED_WARN_AT: &str = "2026.4.17";
const LEGACY_ENV_KEYS_DEPRECATED_REMOVE_AT: &str = "2027.4.0";

/// A loaded `mise.toml`: what it declares, deserialized through
/// [`MiseTomlDecl`](mise_config::mise_toml::MiseTomlDecl), plus the state loading adds (its path,
/// template context, hash and editable document).
#[derive(Default)]
pub struct MiseToml {
    custom: Option<toml::Value>,
    min_version: Option<MinVersionSpec>,
    context: TeraContext,
    /// See [`ConfigFile::set_template_view`].
    template_view: std::sync::OnceLock<(PathBuf, IndexMap<String, String>)>,
    /// See [`ConfigFile::set_template_env`].
    template_env: std::sync::OnceLock<EnvResults>,
    path: PathBuf,
    /// Hash of the text this config was parsed from, so a command can tell that the
    /// file changed after it was loaded.
    loaded_hash: String,
    include: Vec<String>,
    /// The cache files of the remote `include` fragments merged into this
    /// config, so `hook-env` notices when one is refreshed.
    included_paths: Vec<PathBuf>,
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
    deps: Option<crate::deps::DepsDecl>,
    oci: Option<OciConfig>,
    bootstrap: Option<BootstrapTomlConfig>,
    doctor: crate::config::doctor::DoctorConfig,
    dotfiles: Option<DotfilesTomlConfig>,
    dotfile_groups: Option<mise_config::dotfiles::DotfileGroupsTomlConfig>,
    history: Option<mise_config::history::HistoryTomlConfig>,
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

    fn plugins(&self) -> eyre::Result<HashMap<String, String>> {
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

    fn daemon_providers(&self) -> IndexMap<String, toml::Table> {
        self.daemon_providers.clone()
    }

    fn daemon_settings(&self) -> Option<crate::daemons::DaemonSettings> {
        self.daemons_settings.clone()
    }
    fn daemon_group_declarations(&self) -> IndexMap<String, crate::daemons::GroupDeclaration> {
        self.daemon_groups.clone()
    }

    fn env_entries(&self) -> eyre::Result<Vec<EnvDirective>> {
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

    fn vars_entries(&self) -> eyre::Result<Vec<EnvDirective>> {
        Ok(self.vars.0.clone())
    }

    fn tasks(&self) -> Vec<&Task> {
        self.tasks.0.values().collect()
    }

    fn task_templates(&self) -> IndexMap<String, TaskTemplate> {
        self.task_templates.0.clone()
    }

    fn remove_tool(&self, fa: &BackendArg) -> eyre::Result<()> {
        let mut tools = self.tools.lock().unwrap();
        tools.shift_remove(fa);
        let mut doc = self.doc_mut()?;
        let doc = doc.get_mut().unwrap();
        if let Some(tools) = doc.get_mut("tools")
            && let Some(tools) = tools.as_table_like_mut()
        {
            // the tool may be written as an alias ("nodejs"), a qualified name ("core:node") or the
            // fully-qualified backend rather than as fa.short; removing only the short name leaves
            // the entry in the document and save() writes it straight back out
            let keys = tool_keys_for(&*tools, fa);
            for key in &keys {
                tools.remove(key);
            }
            if tools.is_empty() {
                doc.as_table_mut().remove("tools");
            }
        }
        Ok(())
    }

    fn replace_versions(
        &self,
        ba: &BackendArg,
        mut versions: Vec<ToolRequest>,
    ) -> eyre::Result<()> {
        trace!("replacing versions {ba:?} {versions:?}");
        ensure_versions_are_not_templates(&self.path, ba, &versions)?;
        // A request only has its options rendered, whether it inherited them from a config entry
        // (`mise use`) or is a copy of one (`mise upgrade --bump`). Writing those back would
        // replace `{{ env.TOKEN }}` with the token, so a value that a template renders to is
        // written as that template.
        let templates = self.templates_for_rewrite(ba);
        let safe_mode = Settings::safe_mode();
        // The registry's defaults for a tool are not the file's to record: they apply on their
        // own, and writing them would pin today's registry choices (such as packslip's
        // `workflow`) into the user's config. An option the file already spells out stays.
        let written_keys: std::collections::HashSet<String> = self
            .tools
            .lock()
            .unwrap()
            .get(ba)
            .into_iter()
            .flat_map(|tools| tools.0.iter())
            .filter_map(|tool| tool.options.as_ref())
            .flat_map(|opts| opts.opts.keys().cloned())
            .collect();
        for tr in &mut versions {
            // Options given on the command line or inline are explicit even when they match
            // the registry default. The request's own registry lookup follows aliases.
            let explicit = tr.explicit_options();
            let defaults = tr.ba().registry_opts();
            tr.options_mut().opts.retain(|k, v| {
                written_keys.contains(k)
                    || explicit.opts.contains_key(k)
                    || defaults.opts.get(k) != Some(v)
            });
            restore_option_templates(tr, &templates);
            if safe_mode {
                drop_unlent_templates(tr, &templates, &explicit);
            }
        }
        let mut tools = self.tools.lock().unwrap();
        let is_tools_sorted = is_tools_sorted(&tools); // was it previously sorted (if so we'll keep it sorted)
        let existing = tools.entry(ba.clone()).or_default();
        let output_empty_opts = |opts: &ToolVersionOptions| {
            if opts.os.as_ref().is_some_and(|o| !o.is_empty())
                || opts.depends.as_ref().is_some_and(|d| !d.is_empty())
                || !opts.install_env.is_empty()
                || opts.lazy.is_some()
                || !opts.lazy_bins.is_empty()
            {
                return false;
            }
            if let Some(reg_ba) = REGISTRY.get(ba.short.as_str()).and_then(|b| b.ba())
                && reg_ba.opts.as_ref().is_some_and(|o| o == opts)
            {
                // in this case the options specified are the same as in the registry so output no options and rely on the defaults
                return true;
            }
            opts.is_empty()
        };
        existing.0 = versions
            .iter()
            .map(|tr| MiseTomlTool::from(tr.clone()))
            .collect();
        if is_tools_sorted {
            // Keep the parsed representation in sync with the document ordering. Sorting only the
            // document leaves this map in insertion order, so a later replacement in the same
            // `mise use` command can mistake an originally sorted table for an unsorted one.
            tools.sort_keys();
        }
        trace!("done replacing versions");
        let mut doc = self.doc_mut()?;
        trace!("got doc");
        let tools = doc
            .get_mut()
            .unwrap()
            .entry("tools")
            .or_insert_with(table)
            .as_table_mut()
            .unwrap();

        // the entry may be written under any spelling of this tool — an alias like "nodejs", a
        // qualified "core:node", or the fully-qualified backend — so collect every key in the
        // document that refers to it. The first one is the entry the file appears to define, so it
        // supplies the decorations; the last one is the effective entry after deserialization.
        // The rest are duplicates and are dropped below.
        let keys = tool_keys_for(&*tools, ba);
        let existing = keys.first().cloned().unwrap_or_else(|| ba.short.clone());
        let effective = keys.last().cloned().unwrap_or_else(|| ba.short.clone());
        if keys.len() > 1 {
            let dupes = keys.iter().map(|k| format!("`{k}`")).join(", ");
            warn!(
                "{}: {dupes} are the same tool; collapsing them into a single `{}` entry",
                display_path(&self.path),
                ba.short
            );
        }
        // create a key from the short name preserving any decorations like prefix/suffix if the key already exists
        let key = get_key_with_decor_from(tools, ba.short.as_str(), &existing);
        // and the same for the value, so a comment after the version survives the replacement
        let value_decor = get_value_decor(tools, &existing);
        // keep the array as it was written so its layout — multi-line shape, trailing comma and any
        // comments between the elements — can be reused when only the versions change. Read before
        // the removal below, which drops the entry when it is stored under a long name.
        let written_scalars = written_scalar_options(tools.get(&effective));
        let existing_arr = tools
            .get(&existing)
            .and_then(|i| i.as_value())
            .and_then(|v| v.as_array())
            .cloned();

        if versions.len() == 1
            && let Some(mut table) = tools.get(&effective).and_then(Item::as_table).cloned()
        {
            if let Some(first_table) = tools.get(&existing).and_then(Item::as_table) {
                let decor = first_table.decor().clone();
                let position = first_table.position();
                *table.decor_mut() = decor;
                table.set_position(position);
            }
            let explicit_options = versions[0].explicit_options();
            update_standard_tool_table(&mut table, &versions[0], Some(&explicit_options));
            replace_tool_entries_preserving_position(tools, &keys, key, Item::Table(table));
            if is_tools_sorted {
                tools.sort_values();
            }
            return Ok(());
        }

        // drop the other spellings: they all deserialize to this one entry, so leaving one behind
        // means the file has two keys for one tool and the later one silently wins on read-back.
        // ba.short itself is kept so insert_formatted overwrites it in place instead of appending.
        for k in &keys {
            if k != &ba.short {
                tools.remove(k);
            }
        }

        if versions.len() == 1 {
            let options = versions[0].options();
            let mut item = if output_empty_opts(&options) {
                value(versions[0].version())
            } else {
                let mut table = InlineTable::new();
                table.insert("version", versions[0].version().into());
                let scalars = scalars_for(&written_scalars, 0, 1, &versions[0].version(), false);
                for (k, v) in &options.opts {
                    table.insert(k, option_value_to_edit(k, v, scalars));
                }
                insert_core_options(&mut table, options);
                Item::Value(Value::InlineTable(table))
            };
            set_value_decor(&mut item, &value_decor);
            tools.insert_formatted(&key, item);
        } else {
            // Reuse the existing array when the version count is unchanged: swapping the values in
            // place keeps the layout, including comments written between the elements. A comment
            // after an element belongs to the decor of the element that follows it, so an array
            // built from scratch always drops it. When the count changes there is no way to line
            // the old decor up with the new elements, so build a fresh array as before.
            let reused = existing_arr.filter(|a| a.len() == versions.len());
            let reusing = reused.is_some();
            let mut arr = reused.unwrap_or_else(Array::new);
            let count = versions.len();
            let names: Vec<String> = versions.iter().map(|tr| tr.version()).collect();
            for (i, tr) in versions.into_iter().enumerate() {
                let v = tr.version();
                let val: Value = if output_empty_opts(&tr.options()) {
                    v.to_string().into()
                } else {
                    let mut table = InlineTable::new();
                    table.insert("version", v.to_string().into());
                    let options = tr.options();
                    let scalars = scalars_for(
                        &written_scalars,
                        i,
                        count,
                        &v,
                        names.iter().filter(|n| **n == v).count() > 1,
                    );
                    for (k, v) in &options.opts {
                        table.insert(k, option_value_to_edit(k, v, scalars));
                    }
                    insert_core_options(&mut table, options);
                    table.into()
                };
                match reusing.then(|| arr.get_mut(i)).flatten() {
                    Some(slot) => {
                        let mut val = val;
                        *val.decor_mut() = slot.decor().clone();
                        *slot = val;
                    }
                    // `push` applies the default separators, exactly as before
                    None => arr.push(val),
                }
            }
            let mut item = Item::Value(Value::Array(arr));
            set_value_decor(&mut item, &value_decor);
            tools.insert_formatted(&key, item);
        }

        if is_tools_sorted {
            tools.sort_values();
        }

        Ok(())
    }

    fn save(&self) -> eyre::Result<()> {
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
        super::note_saved(&self.path);
        trust_after_write(trusted_before, &contents)?;
        Ok(())
    }

    fn dump(&self) -> eyre::Result<String> {
        Ok(self.doc()?.to_string())
    }

    fn source(&self) -> ToolSource {
        ToolSource::MiseToml(self.path.clone())
    }

    fn set_template_view(&self, cwd: &Path, vars: &IndexMap<String, String>) {
        let _ = self.template_view.set((cwd.to_path_buf(), vars.clone()));
    }

    fn set_template_env(&self, env: &EnvResults) {
        let _ = self.template_env.set(env.clone());
    }

    fn loaded_hash(&self) -> Option<String> {
        (!self.loaded_hash.is_empty()).then(|| self.loaded_hash.clone())
    }

    fn to_tool_request_set(&self) -> eyre::Result<ToolRequestSet> {
        self.build_tool_request_set(false)
    }

    fn declared_tool_names(&self) -> Vec<String> {
        self.declared_tools.clone()
    }

    fn to_tool_request_set_skipping_templated(&self) -> eyre::Result<ToolRequestSet> {
        self.build_tool_request_set(true)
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

    fn backend_aliases(&self) -> IndexMap<String, String> {
        // [tool_alias] wins over the deprecated [alias], as in `aliases`.
        let mut combined = self.alias.clone();
        for (name, alias) in &self.tool_alias {
            combined.insert(name.clone(), alias.clone());
        }
        combined
            .into_iter()
            .filter_map(|(name, alias)| Some((name, alias.backend?)))
            .collect()
    }

    fn aliases(&self) -> eyre::Result<AliasMap> {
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
                        Ok::<(String, String), eyre::Report>((k, v))
                    })
                    .collect::<eyre::Result<IndexMap<_, _>>>()?;
                Ok((
                    k.clone(),
                    Alias {
                        backend: v.backend.clone(),
                        versions,
                    },
                ))
            })
            .collect()
    }

    fn shell_aliases(&self) -> eyre::Result<IndexMap<String, String>> {
        self.shell_alias
            .iter()
            .map(|(k, v)| {
                let v = self.parse_template(v)?;
                Ok((k.clone(), v))
            })
            .collect()
    }

    fn command_wrappers(&self) -> eyre::Result<IndexMap<String, CommandWrapper>> {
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

    fn remote_includes(&self) -> eyre::Result<Vec<String>> {
        self.include
            .iter()
            .map(|include| self.parse_template(include))
            .collect()
    }

    fn with_remote_fragments(
        &self,
        fragments: Vec<(PathBuf, String)>,
    ) -> eyre::Result<Option<Arc<dyn ConfigFile>>> {
        Ok(Some(Arc::new(MiseToml::with_remote_fragments(
            self, fragments,
        )?)))
    }

    fn included_paths(&self) -> Vec<PathBuf> {
        self.included_paths.clone()
    }

    fn task_config_includes(&self) -> eyre::Result<Option<Vec<String>>> {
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

    fn task_config_excludes(&self) -> eyre::Result<Option<Vec<String>>> {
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

    fn watch_files(&self) -> eyre::Result<Vec<WatchFile>> {
        self.watch_files
            .iter()
            .map(|wf| {
                Ok(WatchFile {
                    patterns: wf
                        .patterns
                        .iter()
                        .map(|p| self.parse_template(p))
                        .collect::<eyre::Result<Vec<String>>>()?,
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

    fn hooks(&self) -> eyre::Result<Vec<Hook>> {
        Ok(self
            .hooks
            .iter()
            .map(|(hook_type, def)| {
                let mut hooks = crate::hooks::hooks_from_def(def.clone(), *hook_type);
                for hook in hooks.iter_mut() {
                    hook.render_templates(|s| self.parse_template(s))?;
                }
                eyre::Ok(hooks)
            })
            .collect::<eyre::Result<Vec<_>>>()?
            .into_iter()
            .flatten()
            .collect())
    }

    fn deps_config(&self) -> eyre::Result<Option<DepsConfig>> {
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
    ) -> eyre::Result<crate::config::doctor::DoctorCheck> {
        let mut check = check.clone();
        check.run = self.parse_template(&check.run)?;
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

fn resolve_plugin_source_path(config_path: &Path, source: String) -> eyre::Result<String> {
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
            custom: self.custom.clone(),
            min_version: self.min_version.clone(),
            context: self.context.clone(),
            path: self.path.clone(),
            loaded_hash: self.loaded_hash.clone(),
            include: self.include.clone(),
            included_paths: self.included_paths.clone(),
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
            deps: self.deps.clone(),
            oci: self.oci.clone(),
            bootstrap: self.bootstrap.clone(),
            doctor: self.doctor.clone(),
            dotfiles: self.dotfiles.clone(),
            dotfile_groups: self.dotfile_groups.clone(),
            history: self.history.clone(),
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
