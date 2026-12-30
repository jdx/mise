//! Loading a `mise.toml`: reading and parsing the file, the trust exemption for configs that
//! cannot run code, and merging remote `include` fragments.

use crate::system::BootstrapMerge;
use indexmap::IndexMap;
use jdx_err::err;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::config::config_file::config_root;
use crate::config::config_file::{
    ConfigFile, config_trust_root, is_config_ignored_via_setting, is_persisted_ignored, trust_check,
};
use crate::config::env_directive::EnvDirective;
use crate::config::{AliasMap, Settings, SettingsExt, is_global_config};
use crate::file::display_path;
use crate::tera::{BASE_CONTEXT, contains_template_syntax};
use crate::{env, file};

use super::super::diagnostic::{
    hidden_in_safe_mode, hide_in_safe_mode, is_chosen_in_safe_mode, toml_parse_error,
};
use super::super::{tool_key_requires_trust, tool_version_requires_trust};
use super::template::toml_document_has_template;
use super::{MiseToml, declared_tool_names};

impl MiseToml {
    fn enforce_min_version_fallback(body: &str) -> jdx_err::Result<()> {
        if let Ok(val) = toml::from_str::<toml::Value>(body)
            && let Some(min_val) = val.get("min_version")
        {
            let mut hard_req: Option<versions::Versioning> = None;
            let mut soft_req: Option<versions::Versioning> = None;
            match min_val {
                toml::Value::String(s) => {
                    hard_req = versions::Versioning::new(s);
                }
                toml::Value::Table(t) => {
                    if let Some(toml::Value::String(s)) = t.get("hard") {
                        hard_req = versions::Versioning::new(s);
                    }
                    if let Some(toml::Value::String(s)) = t.get("soft") {
                        soft_req = versions::Versioning::new(s);
                    }
                }
                _ => {}
            }
            if let Some(spec) =
                crate::config::config_file::min_version::MinVersionSpec::new(hard_req, soft_req)
            {
                crate::config::Config::enforce_min_version_spec(&spec)?;
            }
        }
        Ok(())
    }
    pub fn init(path: &Path) -> Self {
        let mut context = BASE_CONTEXT.clone();
        context.insert(
            "config_root",
            &config_root::config_root(path).to_string_lossy(),
        );
        context.insert("config_source", &config_root::config_source(path));
        let mut rf = Self {
            path: path.to_path_buf(),
            context,
            ..Default::default()
        };
        rf.update_context_env(env::PRISTINE_ENV.clone());
        rf
    }

    pub fn from_file(path: &Path) -> jdx_err::Result<Self> {
        let body = file::read_config_to_string(path)?;
        let mut rf = Self::from_str(&body, path)?;
        // Only disk-backed configs keep their text; synthetic configs created via
        // from_str (such as daemon provider_tool_config) do not match bytes on disk.
        rf.loaded_text = Some(Arc::new(body));
        Ok(rf)
    }

    /// Merge the remote `include` fragments (`(cache file, body)`, in the order
    /// they were listed) into a copy of this config. A fragment becomes part of
    /// the including file, so trust, config root, lockfile and every path that
    /// is resolved from this file apply to it unchanged, and it is never
    /// written back. Later fragments outrank earlier ones, and this file
    /// outranks them all.
    pub(crate) fn with_remote_fragments(
        &self,
        fragments: Vec<(PathBuf, String)>,
    ) -> jdx_err::Result<Self> {
        let mut merged = self.clone();
        for (cache, body) in fragments.into_iter().rev() {
            let fragment = Self::parse_remote_fragment(&body, &self.path, Some(&cache))?;
            merged.merge_fragment_below(fragment);
            merged.included.push((cache, Arc::new(body)));
        }
        Ok(merged)
    }

    /// Decode one remote fragment, which must be usable with this mise: a
    /// `min_version` it does not meet counts like any other reason it cannot
    /// load. Trust is not checked: the including file was loaded first, and
    /// `include` is not something a config can use without trust.
    ///
    /// `source` is the file the body was read from, for the line an unknown
    /// key warns with. Without one the body is only checked, quietly: it is
    /// checked before it is cached, and warns when it loads.
    pub(crate) fn parse_remote_fragment(
        body: &str,
        including: &Path,
        source: Option<&Path>,
    ) -> jdx_err::Result<Self> {
        if let Ok(toml::Value::Table(table)) = toml::from_str::<toml::Value>(body) {
            // Only what is resolved from the merged config. `[settings]` and the
            // monorepo keys are read before any include exists, tasks are
            // discovered from files, and the other system sections (dotfiles,
            // daemons, ...) are loaded per file.
            const ALLOWED: &[&str] = &[
                "_",
                "min_version",
                "tools",
                "tool_alias",
                "alias",
                "shell_alias",
                "plugins",
                "wrappers",
                "hooks",
                "env",
                "env_path",
                "vars",
                "bootstrap",
            ];
            for key in table.keys() {
                if !ALLOWED.contains(&key.as_str()) {
                    jdx_err::bail!(
                        "`{key}` is not supported in a config include (supported: {}; share \
                         tasks with `task_config.includes`)",
                        ALLOWED[1..].join(", ")
                    );
                }
            }
        }
        if source.is_none() && Settings::safe_mode() && !is_global_config(including) {
            Self::check_unquoted(body, including)?;
        }
        let fragment = Self::parse_body(body, including, source, false)?;
        if let Some(spec) = &fragment.min_version {
            crate::config::Config::enforce_min_version_spec(spec)?;
        }
        Ok(fragment)
    }

    /// Add the entries of `fragment` below this file's own.
    fn merge_fragment_below(&mut self, fragment: Self) {
        fn below<T>(own: &mut Vec<T>, mut lower: Vec<T>) {
            lower.append(own);
            *own = lower;
        }
        fn fill<K: std::hash::Hash + Eq, V>(own: &mut IndexMap<K, V>, lower: IndexMap<K, V>) {
            for (key, value) in lower {
                own.entry(key).or_insert(value);
            }
        }
        self.unknown_field = self.unknown_field.take().or(fragment.unknown_field);
        // Values rank by position, the later the stronger, so shared ones go
        // first. A PATH entry is the opposite: the earlier one is found first,
        // so shared directories go after this file's own.
        // `env_path` is emitted ahead of every `[env]` entry, so a shared one
        // would beat this file's `_.path`; it joins the shared directives after
        // this file's own instead, exactly as `env_entries` would emit it.
        let (shared_paths, shared_rest): (Vec<_>, Vec<_>) = fragment
            .env_path
            .into_iter()
            .map(|path| EnvDirective::Path(path, Default::default()))
            .chain(fragment.env.0)
            .partition(|directive| matches!(directive, EnvDirective::Path(..)));
        below(&mut self.env.0, shared_rest);
        self.env.0.extend(shared_paths);
        below(&mut self.vars.0, fragment.vars.0);
        fill_aliases(&mut self.alias, fragment.alias);
        fill_aliases(&mut self.tool_alias, fragment.tool_alias);
        fill(&mut self.shell_alias, fragment.shell_alias);
        fill(&mut self.wrappers, fragment.wrappers);
        // both run: the shared hooks first, then this file's
        for (hook, shared) in fragment.hooks {
            match self.hooks.entry(hook) {
                indexmap::map::Entry::Occupied(mut own) => {
                    let mine = own.get().clone();
                    own.insert(shared.then(mine));
                }
                indexmap::map::Entry::Vacant(slot) => {
                    slot.insert(shared);
                }
            }
        }
        for (name, url) in fragment.plugins {
            self.plugins.entry(name).or_insert(url);
        }
        if let Some(shared) = fragment.bootstrap {
            self.bootstrap
                .get_or_insert_with(Default::default)
                .merge_below(shared);
        }
        let mut tools = self.tools.lock().unwrap();
        fill(&mut tools, fragment.tools.into_inner().unwrap());
        self.declared_tools = declared_tool_names(&tools);
    }

    /// Decode a proposed configuration without trusting, evaluating, or
    /// activating it. Only static declarations may be inspected on this
    /// value; normal loading still goes through `from_str` and its trust gate.
    pub(crate) fn for_history_preflight(body: &str, path: &Path) -> jdx_err::Result<Self> {
        let mut parsed: Self = toml::from_str(body)?;
        // read `[bootstrap.settings.macos]` as normal loading does, rejecting what it would
        if let Some(bootstrap) = parsed.bootstrap.as_mut() {
            Self::reject_unreadable_macos_settings(&bootstrap.move_macos_settings(), path)?;
        }
        parsed.path = path.to_path_buf();
        Ok(parsed)
    }

    /// Decode only the static monorepo declarations of a config, without
    /// trusting or evaluating it, applying the same legacy
    /// `experimental_monorepo_root` alias as normal loading. The deprecation
    /// warning is left to normal loading.
    pub(crate) fn for_monorepo_inspection(body: &str, path: &Path) -> jdx_err::Result<Self> {
        let mut parsed = Self::for_history_preflight(body, path)?;
        if let Some(legacy_monorepo_root) = parsed.experimental_monorepo_root.take() {
            parsed.monorepo_root.get_or_insert(legacy_monorepo_root);
        }
        Ok(parsed)
    }

    pub fn from_str(body: &str, path: &Path) -> jdx_err::Result<Self> {
        Self::parse_body(body, path, Some(path), true)
    }

    /// Whether `body` can be decoded, saying nothing of what it holds. For a file that safe
    /// mode does not quote, before [`Self::parse_body`], which warns about unknown keys and
    /// `min_version` also when it fails.
    fn check_unquoted(body: &str, path: &Path) -> jdx_err::Result<()> {
        let mut parsed: Self = toml::from_str(body).map_err(|err| {
            hidden_in_safe_mode(&err, body).wrap_err(format!(
                "Invalid TOML in config file {}",
                display_path(path)
            ))
        })?;
        match parsed.bootstrap.as_mut().map(|b| b.move_macos_settings()) {
            Some(moved) => Self::reject_unreadable_macos_settings(&moved, path)
                .map_err(|err| hide_in_safe_mode(err, path)),
            None => Ok(()),
        }
    }

    /// `path` is the config the body belongs to, and `source` the file it was read from, which
    /// differs for an include. Without a `source`, unknown keys are not reported.
    fn parse_body(
        body: &str,
        path: &Path,
        source: Option<&Path>,
        check_trust: bool,
    ) -> jdx_err::Result<Self> {
        let Some(source) = source else {
            return Self::parse_body_reporting(
                body,
                path,
                check_trust,
                &mut |_| {},
                &mut |moved| Self::reject_unreadable_macos_settings(&moved, path),
            );
        };
        if is_chosen_in_safe_mode(path) {
            Self::check_unquoted(body, path)?;
        }
        let unknown = super::super::unknown_key::UnknownKeys::new(source, Some(body));
        let mut unknown_field = None;
        let mut rf = Self::parse_body_reporting(
            body,
            path,
            check_trust,
            &mut |field| {
                let segments = super::super::unknown_key::segments(field);
                // Counts in a scan of all tracked configs that does not list problems.
                crate::config::tracked_configs::report_tracked_cause(
                    "unknown field",
                    &unknown.message(&segments),
                );
                if let [field] = segments.as_slice() {
                    unknown_field.get_or_insert_with(|| field.clone());
                }
            },
            // name the file the section is in, which for an include is not `path`
            &mut |moved| Self::report_macos_settings_move(moved, source),
        )?;
        rf.unknown_field = unknown_field;
        Ok(rf)
    }

    /// Fail like a malformed `[bootstrap.macos]` does: applying the rest of the config without
    /// this section could undo what it declares, such as exclusive login items.
    pub(super) fn reject_unreadable_macos_settings(
        moved: &mise_config::bootstrap::MacosSettingsMove,
        path: &Path,
    ) -> jdx_err::Result<()> {
        match &moved.error {
            Some(err) => Err(err!(
                "invalid [bootstrap.settings.macos] in {}: {err}",
                display_path(path)
            )),
            None => Ok(()),
        }
    }

    fn report_macos_settings_move(
        moved: mise_config::bootstrap::MacosSettingsMove,
        path: &Path,
    ) -> jdx_err::Result<()> {
        Self::reject_unreadable_macos_settings(&moved, path)?;
        if moved.legacy {
            // The new spelling is ignored by mise versions before it, so warn only once
            // releases that read it have been out for six months.
            deprecated_at!(
                "2027.5.0",
                "2028.5.0",
                "bootstrap.macos.preferences",
                "macOS preferences under [bootstrap.macos] in {} are deprecated. Move dock, finder, keyboard, trackpad, defaults, defaults_entries, and login_items to [bootstrap.settings.macos].",
                display_path(path)
            );
        }
        for key in moved.unknown {
            crate::config::tracked_configs::report_tracked_cause(
                "unknown field",
                &format!(
                    "unknown key in {}: bootstrap.settings.macos.{key}",
                    display_path(path)
                ),
            );
        }
        Ok(())
    }

    /// [`Self::parse_body`], handing each field the deserializer skipped to
    /// `on_unknown` instead of warning about it, and what moving `[bootstrap.settings.macos]`
    /// found to `on_macos_move`.
    pub(super) fn parse_body_reporting(
        body: &str,
        path: &Path,
        check_trust: bool,
        on_unknown: &mut dyn FnMut(&serde_ignored::Path),
        on_macos_move: &mut dyn FnMut(
            mise_config::bootstrap::MacosSettingsMove,
        ) -> jdx_err::Result<()>,
    ) -> jdx_err::Result<Self> {
        if check_trust && !Self::is_trust_exempt(body, path) {
            trust_check(path)?;
        }
        trace!("parsing: {}", display_path(path));
        let des = toml::Deserializer::parse(body).map_err(|e| toml_parse_error(&e, body, path))?;
        let de_res = serde_ignored::deserialize(des, |p| on_unknown(&p));
        let mut rf: MiseToml = match de_res {
            Ok(rf) => rf,
            Err(err) => {
                Self::enforce_min_version_fallback(body)?;
                return Err(toml_parse_error(&err, body, path));
            }
        };
        if let Some(upgrade_prs) = rf.upgrade_prs.as_mut()
            && upgrade_prs.extends.is_some()
            && let Some(toml::Value::Table(table)) =
                toml::from_str::<toml::Table>(body)?.remove("upgrade_prs")
        {
            upgrade_prs.written = table;
        }
        if let Some(legacy_monorepo_root) = rf.experimental_monorepo_root.take() {
            deprecated_at!(
                "2026.7.7",
                "2027.12.0",
                "config.experimental_monorepo_root",
                "`experimental_monorepo_root` in {} is deprecated. Use `monorepo_root` instead.",
                display_path(path)
            );
            rf.monorepo_root.get_or_insert(legacy_monorepo_root);
        }
        if let Some(bootstrap) = rf.bootstrap.as_mut() {
            // the callback rejects a section it cannot read, naming the file it is in
            on_macos_move(bootstrap.move_macos_settings())?;
        }
        rf.context = BASE_CONTEXT.clone();
        rf.context.insert(
            "config_root",
            &config_root::config_root(path).to_string_lossy(),
        );
        rf.context
            .insert("config_source", &config_root::config_source(path));
        rf.update_context_env(env::PRISTINE_ENV.clone());
        rf.path = path.to_path_buf();
        let project_root = rf.project_root().map(|p| p.to_path_buf());
        // A cached task can outlive the config bytes read by a later lock run.
        let declaration_hash = (!rf.tasks.0.is_empty()).then(|| blake3::hash(body.as_bytes()));
        for task in rf.tasks.0.values_mut() {
            task.declaration_hash = declaration_hash;
            task.config_source.clone_from(&rf.path);
            task.config_root = project_root.clone();
            task.record_late_secret_env(path)?;
        }
        // `{{ secrets.X }}` is allowed only in a task's own env values. Checked on the decoded
        // document, so an escaped delimiter is caught too; a body that cannot name `secrets`
        // (no such word, no escape that could spell it) is not parsed a second time.
        if crate::secrets::may_name_secrets(body)
            && let Ok(table) = toml::from_str::<toml::Table>(body)
        {
            crate::secrets::check_toml_locations(
                crate::secrets::TomlShape::MiseToml,
                &table,
                path,
            )?;
        }
        // trace!("{}", rf.dump()?);
        Ok(rf)
    }

    /// Whether the config file at `path` loads without trust (see
    /// [`Self::is_trust_exempt`]). Returns false for unreadable files and for
    /// non-mise.toml files (e.g. `.tool-versions`), which have their own flow.
    pub(crate) fn path_is_trust_exempt(path: &Path) -> bool {
        file::read_config_to_string(path).is_ok_and(|body| Self::is_trust_exempt(&body, path))
    }

    /// Whether this config body can be loaded without trusting the file.
    ///
    /// Safe configs cannot execute code or change mise's behavior beyond
    /// requesting tool versions and defining tasks, so there is nothing to
    /// gate behind a trust prompt. Anything else — env vars, hooks, settings,
    /// aliases, templates, tool options like `postinstall`/`install_env` —
    /// still requires trust.
    fn is_trust_exempt(body: &str, path: &Path) -> bool {
        if Settings::try_get().is_ok_and(|settings| settings.paranoid.config()) {
            return false;
        }
        // configs the user chose to ignore should stay unloaded rather than
        // becoming loadable because their content happens to be safe
        if is_config_ignored_via_setting(path)
            || is_persisted_ignored(&config_trust_root(path))
            || is_persisted_ignored(path)
        {
            return false;
        }
        is_safe_config_body(body)
    }
}

/// A config body is safe to load without trust when nothing in it can execute
/// code at load time or change mise's behavior without an explicit user
/// action:
/// - `min_version` is inert
/// - `[tools]` entries with plain version strings only matter when the user
///   runs something like `mise install`. Entries with options (tables) are
///   excluded because options like `postinstall` and `install_env` run code
///   or alter the install environment. Options can also ride in the key
///   (`"tool[postinstall=...]" = "1"`), so keys with inline options are
///   excluded too, and so is an `spm:` key naming a self-hosted forge by URL,
///   whose host would receive the user's forge token like an `api_url`
///   option's. A `path:` version is excluded as well: it needs no install,
///   so it would put a directory of the repository on PATH as soon as the
///   config loads. So is one that can name a commit nobody published, such as
///   a pull request's (see [`tool_version_requires_trust`]).
/// - `[tasks]` definitions are inert until the user explicitly runs one
/// - no Tera template syntax anywhere — templates render while config and
///   tasks load and can run arbitrary commands via exec()
pub(super) fn is_safe_config_body(body: &str) -> bool {
    // Fast reject: literal Tera delimiters in the raw text.
    if contains_template_syntax(body) {
        return false;
    }
    use toml::de::DeValue;
    // The document as the parser reads it, before any serde type sees it: `MiseToml` is
    // deserialized from the same text, and `toml::Value` would hide entries it keeps (see
    // `toml_document_has_template`).
    let Ok(table) = toml::de::DeTable::parse(body) else {
        // let the normal trust + parse flow handle invalid TOML
        return false;
    };
    let table = table.get_ref();
    // The raw-body check above misses escaped delimiters that TOML decodes,
    // e.g. `"{{ exec(...) }}"` becomes `{{ exec(...) }}`
    // after parsing and would still render via Tera. Re-check every decoded
    // string (keys and values, at any depth) so no exec()-capable template
    // can slip through into tool versions or task fields.
    if toml_document_has_template(table) {
        return false;
    }
    fn as_table<'a, 'i>(v: &'a DeValue<'i>) -> Option<&'a toml::de::DeTable<'i>> {
        match v {
            DeValue::Table(t) => Some(t),
            _ => None,
        }
    }
    table
        .iter()
        .all(|(key, value)| match key.get_ref().as_ref() {
            "min_version" => true,
            // a task that lists secrets is only inert once the file is trusted
            "tasks" => !as_table(value.get_ref()).is_some_and(|tasks| {
                tasks.values().any(|t| {
                    as_table(t.get_ref())
                        .is_some_and(|t| t.keys().any(|k| k.get_ref() == "secrets"))
                })
            }),
            "tools" => as_table(value.get_ref()).is_some_and(|tools| {
                tools.iter().all(|(tool, version)| {
                let tool = tool.get_ref();
                let is_safe = |v: &DeValue| {
                    matches!(v, DeValue::String(v) if !tool_version_requires_trust(tool, v))
                };
                !tool_key_requires_trust(tool)
                    && match version.get_ref() {
                        DeValue::Array(versions) => versions.iter().all(|v| is_safe(v.get_ref())),
                        version => is_safe(version),
                    }
            })
            }),
            _ => false,
        })
}

/// Merge version aliases per tool: a name this file defines overrides the same
/// name in `lower`, but the other names `lower` defines for that tool stay.
fn fill_aliases(own: &mut AliasMap, lower: AliasMap) {
    for (tool, lower) in lower {
        let alias = own.entry(tool).or_default();
        alias.fill_backend(lower.backend, lower.metadata);
        for (name, version) in lower.versions {
            alias.versions.entry(name).or_insert(version);
        }
    }
}
