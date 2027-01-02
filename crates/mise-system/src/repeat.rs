//! `[bootstrap.repeat.<name>]`: one set of entries declared once and expanded per item.
//!
//! A block's `for_each` gives the items: a number N (the items 1 to N), an array, or a
//! template that renders to either, usually from the host's inventory vars. For each item
//! mise renders the block's keys and strings with `repeat.item` and `repeat.index` added to
//! the bootstrap template context, then parses the copy as `[bootstrap]` and adds its entries
//! to the declaring file's own. Everything after that (merging across files, plan, apply,
//! status, the last-applied record) sees ordinary entries, so an item that goes away is the
//! same as a static entry deleted from the file.
//!
//! A file's `content` and `block` are not rendered here: they keep their own `template = true`
//! rule, so literal `{{ ... }}` payloads stay untouched, and a templated one renders with the
//! copy's `repeat` when the file is applied.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Mutex;

use indexmap::IndexMap;
use jdx_err::{Result, bail, err};
use mise_config::bootstrap::BootstrapTomlConfig;
use mise_config::repeat::RepeatTomlConfig;
use mise_util::tera::{TeraEngine, contains_template_syntax, get_tera_without_exec};
use tera::Context;

/// The most items one block may expand to, so a mistyped count fails instead of declaring
/// a million files.
const MAX_ITEMS: usize = 1000;

/// `bootstrap` with each `[bootstrap.repeat]` block replaced by the entries it expands to.
///
/// `ctx` is the bootstrap template context of the config that holds the file, or `None` for
/// the loaded config's. A block that cannot be expanded warns and adds nothing here, so
/// commands that only read the config keep working; `mise bootstrap` itself calls [`check`]
/// first and fails instead.
pub fn expand(
    bootstrap: BootstrapTomlConfig,
    config_path: &Path,
    ctx: Option<&Context>,
) -> BootstrapTomlConfig {
    if bootstrap.repeat.is_empty() {
        return bootstrap;
    }
    let ctx = context(config_path, ctx);
    let (bootstrap, warnings, errors) = expand_with(bootstrap, &ctx, config_path);
    for message in warnings.into_iter().chain(errors) {
        warn_once(message);
    }
    bootstrap
}

/// Fails when a `[bootstrap.repeat]` block of this file cannot be expanded, such as a
/// `for_each` or a key that does not render, instead of letting it declare nothing. `ctx` is
/// as for [`expand`].
pub fn check_file(
    bootstrap: &BootstrapTomlConfig,
    config_path: &Path,
    ctx: Option<&Context>,
) -> Result<()> {
    if bootstrap.repeat.is_empty() {
        return Ok(());
    }
    let ctx = context(config_path, ctx);
    let (_, _, errors) = expand_with(bootstrap.clone(), &ctx, config_path);
    if !errors.is_empty() {
        bail!("{}", errors.join("\n"));
    }
    Ok(())
}

/// [`check_file`] for every config file bootstrap reads.
pub fn check(config: &crate::host::Config) -> Result<()> {
    let mut seen = HashSet::new();
    let mut errors = vec![];
    for map in config.bootstrap_config_maps() {
        for (path, file) in map {
            if seen.insert(path)
                && let Err(err) = file.check_bootstrap_config()
            {
                errors.push(format!("{err}"));
            }
        }
    }
    if !errors.is_empty() {
        bail!("{}", errors.join("\n"));
    }
    Ok(())
}

/// The bootstrap template context for the file at `config_path`: `ctx`, or the loaded
/// config's.
fn context(config_path: &Path, ctx: Option<&Context>) -> Context {
    let mut ctx = match ctx {
        Some(ctx) => ctx.clone(),
        None => crate::host::loaded_config()
            .map(|config| config.bootstrap_tera_ctx(config_path).clone())
            .unwrap_or_default(),
    };
    if ctx.get("config_root").is_none() {
        let config_root = crate::host::config_root(config_path);
        ctx.insert("config_root", &config_root.to_string_lossy());
    }
    crate::host_context::insert(&mut ctx);
    ctx
}

/// Every view of a config file expands it again, so report each problem once.
fn warn_once(message: String) {
    static WARNED: Mutex<Option<HashSet<String>>> = Mutex::new(None);
    let mut warned = WARNED.lock().unwrap();
    if warned
        .get_or_insert_with(HashSet::new)
        .insert(message.clone())
    {
        warn!("{message}");
    }
}

/// Expand the declaring file first, then its includes in priority order.
fn ranked_blocks(repeat: &IndexMap<String, RepeatTomlConfig>) -> Vec<(&String, &RepeatTomlConfig)> {
    let mut blocks: Vec<_> = repeat
        .iter()
        .flat_map(|(name, block)| {
            block
                .included
                .iter()
                .chain(std::iter::once(block))
                .map(move |block| (name, block))
        })
        .collect();
    blocks.sort_by_key(|(_, block)| block.rank);
    blocks
}

/// Keep the spelling already declared in the file for manager aliases and WinGet IDs.
fn package_spellings(bootstrap: &BootstrapTomlConfig) -> std::collections::HashMap<String, String> {
    bootstrap
        .packages
        .keys()
        .map(|key| (crate::package_identity(key), key.clone()))
        .collect()
}

/// [`expand`] against an explicit context, returning the warnings and the errors of the blocks
/// that could not be expanded instead of printing them. A block with an error adds nothing.
fn expand_with(
    mut bootstrap: BootstrapTomlConfig,
    ctx: &Context,
    config_path: &Path,
) -> (BootstrapTomlConfig, Vec<String>, Vec<String>) {
    let display = mise_util::file::display_path(config_path);
    let mut warnings = vec![];
    let mut errors = vec![];
    let mut spellings = None;
    let repeat = std::mem::take(&mut bootstrap.repeat);
    for (name, block) in ranked_blocks(&repeat) {
        let included = block.rank > 0;
        let mut unknown = vec![];
        match expand_block(name, block, ctx, config_path, &mut unknown) {
            Ok(mut generated) => {
                for field in unknown {
                    warnings.push(format!(
                        "unknown field in {display}: bootstrap.repeat.{name}.{field}"
                    ));
                }
                // Settings plugins compare dotted keys and accept aliases for the plugin name.
                // Normalize only the static tables to which this block contributes.
                for plugin in generated.settings.keys() {
                    crate::merge_plugin_settings(
                        &mut bootstrap.settings,
                        plugin.clone(),
                        toml::Table::new(),
                        crate::merge_settings_table,
                    );
                }
                // Within a block any duplicate is an error. Against the file, a package
                // skip only wins when its selectors match, and inherits names for prune.
                let packages = std::mem::take(&mut generated.packages)
                    .into_iter()
                    .map(|(key, package)| {
                        let names = spellings.get_or_insert_with(|| package_spellings(&bootstrap));
                        let name = names.entry(crate::package_identity(&key)).or_insert(key);
                        (name.clone(), package)
                    })
                    .collect();
                crate::services_common::drop_skips_for_other_platforms(&mut bootstrap.services);
                let mut both = add_entries(&mut bootstrap, generated);
                crate::merge_packages_below(&mut bootstrap, packages, |key| {
                    both.push(format!("packages.{key:?}"));
                });
                // an included block's copy yields quietly, as an included entry does
                for key in both.into_iter().filter(|_| !included) {
                    warnings.push(format!(
                        "[bootstrap.repeat.{name}] in {display}: {key} is also declared \
                         outside the block; keeping that declaration"
                    ));
                }
            }
            Err(err) => errors.push(format!("[bootstrap.repeat.{name}] in {display}: {err}")),
        }
    }
    (bootstrap, warnings, errors)
}

/// Packages owned by repeat blocks in an edit target. Writers cannot edit a single
/// generated entry without shadowing the block and losing its options.
pub fn package_blocks(
    bootstrap: &BootstrapTomlConfig,
    path: &Path,
    ctx: &Context,
) -> Result<IndexMap<String, String>> {
    let mut owners = IndexMap::new();
    if bootstrap.repeat.is_empty() {
        return Ok(owners);
    }
    let ctx = context(path, Some(ctx));
    let spellings = package_spellings(bootstrap);
    for (name, block) in ranked_blocks(&bootstrap.repeat) {
        if block.packages.is_empty() {
            continue;
        }
        let generated = expand_block(name, block, &ctx, path, &mut vec![])
            .map_err(|err| err!("[bootstrap.repeat.{name}] in {}: {err}", path.display()))?;
        for (key, package) in generated.packages {
            if package.is_skip() && !crate::skip_applies(&package) {
                continue;
            }
            if spellings
                .get(&crate::package_identity(&key))
                .map(|name| &bootstrap.packages[name])
                .is_none_or(|own| own.is_skip() && !crate::skip_applies(own))
            {
                owners.entry(key).or_insert_with(|| name.clone());
            }
        }
    }
    Ok(owners)
}

/// Render and parse one copy of the block per item, all of them together.
fn expand_block(
    name: &str,
    block: &RepeatTomlConfig,
    ctx: &Context,
    config_path: &Path,
    unknown: &mut Vec<String>,
) -> Result<BootstrapTomlConfig> {
    let mut tera = get_tera_without_exec(config_path.parent());
    let Some(for_each) = &block.for_each else {
        bail!("for_each is required: a number, an array, or a template");
    };
    let items = items(for_each, &mut tera, ctx, config_path)?;
    let body = block.body();
    let mut out = BootstrapTomlConfig::default();
    let mut package_ids = HashSet::new();
    for (index, item) in items.into_iter().enumerate() {
        let repeat = serde_json::json!({ "name": name, "item": item, "index": index });
        let mut item_ctx = ctx.clone();
        item_ctx.insert("repeat", &repeat);
        let mut copy = body.clone();
        render_body(&mut copy, &mut tera, &item_ctx, config_path)
            .map_err(|err| err!("item {item}: {err}"))?;
        let mut parsed: BootstrapTomlConfig =
            serde_ignored::deserialize(toml::Value::Table(copy), |path| {
                let path = path.to_string();
                if !unknown.contains(&path) {
                    unknown.push(path);
                }
            })
            .map_err(|err| err!("item {item}: {err}"))?;
        for name in parsed.settings.keys() {
            let plugin = crate::plugin_identity(name);
            if matches!(plugin.as_str(), "git" | "host" | "macos") {
                bail!(
                    "item {item}: repeat only supports settings plugins; declare built-in settings in [bootstrap.settings.{plugin}] outside the block"
                );
            }
        }
        // a templated file's content renders when it is applied, in its own context; a file
        // without templates keeps none, so it still matches the same file declared elsewhere
        for file in parsed.files.values_mut().filter(|file| file.template) {
            file.repeat = Some(repeat.clone());
        }
        // flagged only where rendering again would differ, so a copy still
        // matches the same entry declared elsewhere
        let templated = |commands: &[String]| {
            commands
                .iter()
                .any(|command| contains_template_syntax(command))
        };
        for file in parsed.files.values_mut() {
            file.on_change.rendered = templated(&file.on_change.commands);
        }
        for directory in parsed.directories.values_mut() {
            directory.on_change.rendered = templated(&directory.on_change.commands);
        }
        // the rest is rendered: rendering it again would evaluate template syntax that a
        // value, such as an item's text, carries as data
        let launchd = &mut parsed.macos.launchd;
        launchd
            .agents
            .values_mut()
            .for_each(|agent| agent.rendered = true);
        launchd
            .daemons
            .values_mut()
            .for_each(|daemon| daemon.rendered = true);
        parsed
            .linux
            .systemd
            .units
            .values_mut()
            .for_each(|unit| unit.rendered = true);
        parsed
            .compose
            .values_mut()
            .for_each(|project| project.rendered = true);
        parsed
            .repos
            .values_mut()
            .for_each(|repo| repo.rendered = true);
        let duplicate = parsed
            .packages
            .keys()
            .find(|key| !package_ids.insert(crate::package_identity(key)))
            .map(|key| format!("packages.{key:?}"));
        if let Some(key) = duplicate.or_else(|| add_entries(&mut out, parsed).into_iter().next()) {
            bail!(
                "item {item} declares {key} again; use {{{{ repeat.item }}}} or \
                 {{{{ repeat.index }}}} in the key, or declare it outside the block"
            );
        }
    }
    Ok(out)
}

/// The items `for_each` names.
fn items(
    for_each: &toml::Value,
    tera: &mut TeraEngine,
    ctx: &Context,
    config_path: &Path,
) -> Result<Vec<serde_json::Value>> {
    let items = match for_each {
        toml::Value::Integer(n) => count(*n)?,
        toml::Value::Array(items) => items
            .iter()
            .map(serde_json::to_value)
            .collect::<std::result::Result<_, _>>()?,
        toml::Value::String(s) => {
            let rendered = if contains_template_syntax(s) {
                crate::host::render_config_str(tera, s, ctx, config_path)
                    .map_err(|err| err!("failed to render for_each: {err}"))?
            } else {
                s.clone()
            };
            let rendered = rendered.trim();
            match serde_json::from_str(rendered) {
                Ok(serde_json::Value::Number(n)) if n.as_i64().is_some() => {
                    count(n.as_i64().unwrap_or_default())?
                }
                Ok(serde_json::Value::Array(items)) => items,
                _ => bail!(
                    "for_each rendered {rendered:?}, which is not a whole number or a JSON \
                     array; pipe a list through json_encode(), such as \
                     {{{{ bootstrap.host.vars.names | json_encode() }}}}"
                ),
            }
        }
        other => bail!(
            "for_each must be a number, an array, or a template, not {}",
            other.type_str()
        ),
    };
    if items.len() > MAX_ITEMS {
        bail!(
            "for_each names {} items; a block expands to at most {MAX_ITEMS}",
            items.len()
        );
    }
    Ok(items)
}

fn count(n: i64) -> Result<Vec<serde_json::Value>> {
    if n < 0 {
        bail!("for_each is {n}; a count cannot be negative");
    }
    if n as u64 > MAX_ITEMS as u64 {
        bail!("for_each is {n}; a block expands to at most {MAX_ITEMS} items");
    }
    Ok((1..=n).map(serde_json::Value::from).collect())
}

/// Render every key and string of one copy, except a file's `content` and `block`: they keep
/// their own `template = true` rule and see `repeat` when the file is applied.
fn render_body(
    body: &mut toml::Table,
    tera: &mut TeraEngine,
    ctx: &Context,
    config_path: &Path,
) -> Result<()> {
    let files = body.remove("files");
    render_table(body, Scope::Body, tera, ctx, config_path)?;
    let Some(toml::Value::Table(files)) = files else {
        return Ok(());
    };
    let mut rendered = toml::Table::new();
    for (key, mut entry) in files {
        let key = render_str(&key, tera, ctx, config_path)?;
        if let toml::Value::Table(entry) = &mut entry {
            let kept: Vec<_> = ["content", "block"]
                .into_iter()
                .filter_map(|field| entry.remove(field).map(|value| (field, value)))
                .collect();
            render_table(entry, Scope::Other, tera, ctx, config_path)?;
            for (field, value) in kept {
                if entry.insert(field.into(), value).is_some() {
                    bail!("two keys of {key:?} render to {field:?}");
                }
            }
        }
        if rendered.insert(key.clone(), entry).is_some() {
            bail!("two keys render to {key:?}");
        }
    }
    body.insert("files".into(), toml::Value::Table(rendered));
    Ok(())
}

enum Scope {
    Body,
    Packages,
    MacosApp,
    Other,
}

fn render_table(
    table: &mut toml::Table,
    scope: Scope,
    tera: &mut TeraEngine,
    ctx: &Context,
    config_path: &Path,
) -> Result<()> {
    let mut rendered = toml::Table::new();
    for (key, mut value) in std::mem::take(table) {
        let new_key = render_str(&key, tera, ctx, config_path)?;
        match (&scope, new_key.as_str(), &mut value) {
            (Scope::Body, "packages", toml::Value::Table(packages)) => {
                render_table(packages, Scope::Packages, tera, ctx, config_path)?;
            }
            (Scope::Packages, name, toml::Value::Table(options))
                if name
                    .split_once(':')
                    .is_none_or(|(manager, _)| crate::is_same_manager(manager, "macos-app")) =>
            {
                render_table(options, Scope::MacosApp, tera, ctx, config_path)?;
            }
            (Scope::MacosApp, "url", toml::Value::String(url)) if url.contains("{{version}}") => {
                // The package manager substitutes this placeholder after expansion.
                let mut url_ctx = ctx.clone();
                url_ctx.insert("version", "{{version}}");
                *url = render_str(url, tera, &url_ctx, config_path)?;
            }
            _ => render_value(&mut value, tera, ctx, config_path)?,
        }
        if rendered.insert(new_key.clone(), value).is_some() {
            bail!("two keys render to {new_key:?}");
        }
    }
    *table = rendered;
    Ok(())
}

fn render_value(
    value: &mut toml::Value,
    tera: &mut TeraEngine,
    ctx: &Context,
    config_path: &Path,
) -> Result<()> {
    match value {
        toml::Value::String(s) => *s = render_str(s, tera, ctx, config_path)?,
        toml::Value::Array(values) => {
            for value in values {
                render_value(value, tera, ctx, config_path)?;
            }
        }
        toml::Value::Table(table) => render_table(table, Scope::Other, tera, ctx, config_path)?,
        _ => {}
    }
    Ok(())
}

fn render_str(s: &str, tera: &mut TeraEngine, ctx: &Context, config_path: &Path) -> Result<String> {
    if !contains_template_syntax(s) {
        return Ok(s.to_string());
    }
    crate::host::render_config_str(tera, s, ctx, config_path)
        .map_err(|err| err!("failed to render {s:?}: {err}"))
}

/// Add the entries of `new` to `own`, keeping `own`'s where both declare a key. Returns the
/// keys both declared, such as `files."/etc/motd"`.
fn add_entries(own: &mut BootstrapTomlConfig, new: BootstrapTomlConfig) -> Vec<String> {
    fn add<V>(
        section: &str,
        own: &mut IndexMap<String, V>,
        new: IndexMap<String, V>,
        both: &mut Vec<String>,
    ) {
        for (key, value) in new {
            match own.entry(key) {
                indexmap::map::Entry::Occupied(entry) => {
                    both.push(format!("{section}.{:?}", entry.key()));
                }
                indexmap::map::Entry::Vacant(entry) => {
                    entry.insert(value);
                }
            }
        }
    }
    let mut both = vec![];
    own.packages.extend(new.packages);
    for (name, table) in new.settings {
        let plugin = crate::plugin_identity(&name);
        let settings = own.settings.entry(plugin.clone()).or_default();
        crate::for_each_setting(None, table, &mut |key, value| {
            if settings.contains_key(&key) {
                both.push(format!("settings.{plugin}.{key:?}"));
            } else {
                settings.insert(key, value);
            }
        });
    }
    add("files", &mut own.files, new.files, &mut both);
    add(
        "directories",
        &mut own.directories,
        new.directories,
        &mut both,
    );
    add("services", &mut own.services, new.services, &mut both);
    add("compose", &mut own.compose, new.compose, &mut both);
    add("repos", &mut own.repos, new.repos, &mut both);
    add("groups", &mut own.groups, new.groups, &mut both);
    add("users", &mut own.users, new.users, &mut both);
    add("tools", &mut own.tools, new.tools, &mut both);
    add(
        "macos.launchd.agents",
        &mut own.macos.launchd.agents,
        new.macos.launchd.agents,
        &mut both,
    );
    add(
        "macos.launchd.daemons",
        &mut own.macos.launchd.daemons,
        new.macos.launchd.daemons,
        &mut both,
    );
    add(
        "linux.systemd.units",
        &mut own.linux.systemd.units,
        new.linux.systemd.units,
        &mut both,
    );
    both
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bootstrap(toml: &str) -> BootstrapTomlConfig {
        toml::from_str(toml).unwrap()
    }

    fn ctx(runners: Option<i64>) -> Context {
        let mut ctx = Context::new();
        ctx.insert("config_root", "/home/u/proj");
        let vars = runners.map_or(
            serde_json::json!({}),
            |n| serde_json::json!({ "runners": n }),
        );
        ctx.insert(
            "bootstrap",
            &serde_json::json!({ "host": { "name": "mini-1", "vars": vars } }),
        );
        ctx
    }

    fn expand_ok(toml: &str, ctx: &Context) -> BootstrapTomlConfig {
        let (out, warnings, errors) =
            expand_with(bootstrap(toml), ctx, Path::new("/home/u/proj/mise.toml"));
        assert_eq!(warnings, Vec::<String>::new());
        assert_eq!(errors, Vec::<String>::new());
        out
    }

    fn expand_err(toml: &str, ctx: &Context) -> String {
        let (out, warnings, errors) =
            expand_with(bootstrap(toml), ctx, Path::new("/home/u/proj/mise.toml"));
        assert!(out.files.is_empty() && out.directories.is_empty());
        assert_eq!(warnings, Vec::<String>::new());
        assert_eq!(errors.len(), 1, "{errors:?}");
        errors[0].clone()
    }

    #[test]
    fn a_service_skip_for_another_platform_keeps_the_copy() {
        for (os, skip) in [(std::env::consts::OS, true), ("plan9", false)] {
            let (out, warnings, errors) = expand_with(
                bootstrap(&format!(
                    r#"
                    [services.web]
                    skip = true
                    os = "{os}"
                    [repeat.servers]
                    for_each = ["web"]
                    [repeat.servers.services."{{{{ repeat.item }}}}"]
                    "#
                )),
                &ctx(None),
                Path::new("/home/u/proj/mise.toml"),
            );
            assert_eq!(errors, Vec::<String>::new());
            assert_eq!(warnings.is_empty(), !skip, "{warnings:?}");
            let skips = out.services.values().map(|service| service.skip);
            assert_eq!(skips.collect::<Vec<_>>(), [skip], "{:?}", out.services);
        }
    }

    #[test]
    fn settings_and_packages_expand_like_static_entries() {
        let out = expand_ok(
            r#"
            [repeat.console-services]
            for_each = ["ps5upload", "poords4"]
            [repeat.console-services.settings.ps5-config.pldmgr.slot]
            "{{ repeat.item }}" = "{{ repeat.item }}"
            [repeat.console-services.settings.ps5-config.service]
            "{{ repeat.item }}" = "{{ repeat.item }}"
            [repeat.console-apps]
            for_each = ["pokopia", "pitstop", "rommps"]
            [repeat.console-apps.packages]
            "ps5:{{ repeat.item }}" = "latest"
            "other:{{ repeat.item }}" = { version = "{{ repeat.name }}-{{ repeat.index }}" }
        "#,
            &ctx(None),
        );
        let settings = &out.settings["ps5-config"];
        assert_eq!(settings.len(), 4);
        for name in ["ps5upload", "poords4"] {
            for prefix in ["pldmgr.slot", "service"] {
                assert_eq!(settings[&format!("{prefix}.{name}")].as_str(), Some(name));
            }
        }
        for (i, name) in ["pokopia", "pitstop", "rommps"].iter().enumerate() {
            assert_eq!(out.packages[&format!("ps5:{name}")].version(), "latest");
            assert_eq!(
                out.packages[&format!("other:{name}")].version(),
                format!("console-apps-{i}")
            );
        }
    }

    #[test]
    fn macos_app_url_keeps_its_version_placeholder() {
        let out = expand_ok(
            r#"
            [repeat.apps]
            for_each = ["macos-app:notes", "macos_app:mail", "calendar"]
            [repeat.apps.packages."{{ repeat.item }}"]
            version = "1.0"
            url = "https://example.org/{{ repeat.name }}/{{version}}.zip"
        "#,
            &ctx(None),
        );
        for key in ["macos-app:notes", "macos_app:mail", "calendar"] {
            let mise_config::packages::PackageTomlConfig::Options(options) = &out.packages[key]
            else {
                panic!("expected package options");
            };
            assert_eq!(
                options.url.as_deref(),
                Some("https://example.org/apps/{{version}}.zip")
            );
        }
    }

    #[test]
    fn repeated_settings_and_packages_must_be_unique() {
        for entry in [
            r#"settings.desk.home."{{ repeat.item }}" = true"#,
            r#"packages."fake:{{ repeat.item }}" = "latest""#,
        ] {
            let input = format!(
                r#"[repeat.apps]
                for_each = ["one", "one"]
                {entry}"#
            );
            assert!(expand_err(&input, &ctx(None)).contains("again"));
        }
        for name in ["git", "host", "Macos"] {
            let input = format!(
                r#"[repeat.apps]
                for_each = ["{name}"]
                settings."{{{{ repeat.item }}}}".key = true"#
            );
            assert!(expand_err(&input, &ctx(None)).contains("built-in settings"));
        }
    }

    #[test]
    fn explicit_settings_and_packages_win_by_key() {
        let input = bootstrap(
            r#"
            [settings.my_desk]
            "home.one" = false
            [packages]
            "fake:one" = "1"
            [repeat.apps]
            for_each = ["one", "two"]
            [repeat.apps.settings.my-desk.home]
            "{{ repeat.item }}" = true
            [repeat.apps.packages]
            "fake:{{ repeat.item }}" = "latest"
        "#,
        );
        let (out, warnings, errors) = expand_with(input, &ctx(None), Path::new("mise.toml"));
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(warnings.len(), 2);
        assert!(warnings.iter().any(|w| w.contains("home.one")));
        assert!(warnings.iter().any(|w| w.contains("fake:one")));
        let settings = &out.settings["my-desk"];
        assert_eq!(settings["home.one"].as_bool(), Some(false));
        assert_eq!(settings["home.two"].as_bool(), Some(true));
        assert_eq!(out.packages["fake:one"].version(), "1");
        assert_eq!(out.packages["fake:two"].version(), "latest");
    }

    const RUNNERS: &str = r#"
        [repeat.runners]
        for_each = "{{ bootstrap.host.vars.runners | default(value=1) }}"

        [repeat.runners.macos.launchd.daemons."ci.actions-runner{% if repeat.index > 0 %}-{{ repeat.item }}{% endif %}"]
        user = "mise-ci"
        program = "/opt/mise-ci/actions-runner{% if repeat.index > 0 %}-{{ repeat.item }}{% endif %}/run.sh"
        environment = { HOME = "/opt/mise-ci/home/{{ repeat.item }}" }

        [repeat.runners.directories."/opt/mise-ci/actions-runner{% if repeat.index > 0 %}-{{ repeat.item }}{% endif %}"]
        owner = "mise-ci"
    "#;

    #[test]
    fn a_count_from_host_vars_names_one_entry_per_item() {
        let out = expand_ok(RUNNERS, &ctx(Some(3)));
        assert!(out.repeat.is_empty());
        assert_eq!(
            out.macos.launchd.daemons.keys().collect::<Vec<_>>(),
            [
                "ci.actions-runner",
                "ci.actions-runner-2",
                "ci.actions-runner-3"
            ]
        );
        assert_eq!(
            out.directories.keys().collect::<Vec<_>>(),
            [
                "/opt/mise-ci/actions-runner",
                "/opt/mise-ci/actions-runner-2",
                "/opt/mise-ci/actions-runner-3"
            ]
        );
        // the copies are still raw: their own render finds no template syntax left
        let third = &out.macos.launchd.daemons["ci.actions-runner-3"];
        assert_eq!(
            third.job.program.as_deref(),
            Some("/opt/mise-ci/actions-runner-3/run.sh")
        );
        assert_eq!(
            third.raw["environment"]["HOME"].as_str(),
            Some("/opt/mise-ci/home/3")
        );
    }

    #[test]
    fn a_lower_count_declares_fewer_entries() {
        let out = expand_ok(RUNNERS, &ctx(Some(2)));
        assert_eq!(out.macos.launchd.daemons.len(), 2);
        let out = expand_ok(RUNNERS, &ctx(None));
        assert_eq!(
            out.macos.launchd.daemons.keys().collect::<Vec<_>>(),
            ["ci.actions-runner"]
        );
        let out = expand_ok(RUNNERS, &ctx(Some(0)));
        assert!(out.macos.launchd.daemons.is_empty());
        assert!(out.directories.is_empty());
    }

    #[test]
    fn an_array_gives_each_item_and_its_index() {
        let out = expand_ok(
            r#"
            [repeat.sites]
            for_each = [{ name = "a", port = 8001 }, { name = "b", port = 8002 }]
            [repeat.sites.files."/etc/sites/{{ repeat.item.name }}.conf"]
            mode = "06{{ repeat.index }}0"
            template = true
            content = "listen {{ repeat.item.port }}"
            "#,
            &ctx(None),
        );
        let a = &out.files["/etc/sites/a.conf"];
        assert_eq!(a.mode.as_deref(), Some("0600"));
        // content waits for apply, with this copy's item
        assert_eq!(a.content.as_deref(), Some("listen {{ repeat.item.port }}"));
        assert_eq!(a.repeat.as_ref().unwrap()["item"]["port"], 8001);
        assert_eq!(out.files["/etc/sites/b.conf"].mode.as_deref(), Some("0610"));
    }

    #[test]
    fn a_json_list_from_a_template_is_the_items() {
        let mut ctx = ctx(None);
        ctx.insert(
            "bootstrap",
            &serde_json::json!({ "host": { "vars": { "users": ["ci1", "ci2"] } } }),
        );
        let out = expand_ok(
            r#"
            [repeat.accounts]
            for_each = "{{ bootstrap.host.vars.users | json_encode() }}"
            [repeat.accounts.users."{{ repeat.item }}"]
            group = "staff"
            "#,
            &ctx,
        );
        assert_eq!(out.users.keys().collect::<Vec<_>>(), ["ci1", "ci2"]);
    }

    #[test]
    fn a_copy_never_replaces_an_entry_declared_outside_the_block() {
        let (out, warnings, _) = expand_with(
            bootstrap(
                r#"
                [directories."/srv/2"]
                mode = "0700"
                [repeat.dirs]
                for_each = 2
                [repeat.dirs.directories."/srv/{{ repeat.item }}"]
                mode = "0755"
                "#,
            ),
            &ctx(None),
            Path::new("/home/u/proj/mise.toml"),
        );
        assert_eq!(out.directories["/srv/1"].mode.as_deref(), Some("0755"));
        assert_eq!(out.directories["/srv/2"].mode.as_deref(), Some("0700"));
        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0].contains(r#"directories."/srv/2" is also declared"#),
            "{warnings:?}"
        );
    }

    #[test]
    fn a_key_that_does_not_change_per_item_is_an_error() {
        let err = expand_err(
            r#"
            [repeat.dirs]
            for_each = 2
            [repeat.dirs.directories."/srv/shared"]
            "#,
            &ctx(None),
        );
        assert!(
            err.contains(r#"item 2 declares directories."/srv/shared" again"#),
            "{err}"
        );
    }

    #[test]
    fn for_each_must_name_a_count_or_a_list() {
        for (for_each, message) in [
            (r#""three""#, "not a whole number or a JSON array"),
            ("-1", "cannot be negative"),
            ("100000", "at most 1000"),
            ("true", "must be a number, an array, or a template"),
            (r#""{{ nope }}""#, "failed to render for_each"),
            (
                r#""{% if false %}2{% endif %}""#,
                "not a whole number or a JSON array",
            ),
        ] {
            let err = expand_err(
                &format!(
                    "[repeat.dirs]\nfor_each = {for_each}\n[repeat.dirs.directories.\"/srv/{{{{ repeat.item }}}}\"]\n"
                ),
                &ctx(None),
            );
            assert!(err.contains(message), "{for_each}: {err}");
            assert!(err.starts_with("[bootstrap.repeat.dirs] in "), "{err}");
        }
    }

    #[test]
    fn a_for_each_that_does_not_render_is_an_error() {
        // a Tera test takes named arguments, so this does not parse
        let err = expand_err(
            r#"
            [repeat.runners]
            for_each = '{% if bootstrap.host.name is starting_with("mini") %}3{% else %}2{% endif %}'
            [repeat.runners.directories."/srv/{{ repeat.item }}"]
            "#,
            &ctx(None),
        );
        assert!(err.starts_with("[bootstrap.repeat.runners] in "), "{err}");
        assert!(err.contains("failed to render for_each"), "{err}");
    }

    #[test]
    fn a_key_that_does_not_render_is_an_error() {
        let err = expand_err(
            r#"
            [repeat.dirs]
            for_each = 1
            [repeat.dirs.directories."/srv/{{ repeat.nope }}"]
            "#,
            &ctx(None),
        );
        assert!(err.contains("item 1: failed to render"), "{err}");
    }

    #[test]
    fn check_file_fails_on_a_block_that_does_not_expand() {
        let path = Path::new("/home/u/proj/mise.toml");
        let ok = bootstrap(
            r#"
            [repeat.dirs]
            for_each = 1
            [repeat.dirs.directories."/srv/{{ repeat.item }}"]
            "#,
        );
        check_file(&ok, path, Some(&ctx(None))).unwrap();
        let bad = bootstrap(
            r#"
            [repeat.dirs]
            for_each = "{{ nope }}"
            [repeat.dirs.directories."/srv/{{ repeat.item }}"]
            "#,
        );
        let err = check_file(&bad, path, Some(&ctx(None)))
            .unwrap_err()
            .to_string();
        assert!(err.contains("[bootstrap.repeat.dirs]"), "{err}");
        assert!(err.contains("failed to render for_each"), "{err}");
    }

    #[test]
    fn check_file_renders_with_the_given_context() {
        // such as a config a dry run simulates, whose vars the loaded config lacks
        let path = Path::new("/home/u/proj/mise.toml");
        let block = bootstrap(
            r#"
            [repeat.dirs]
            for_each = "{{ vars.runners }}"
            [repeat.dirs.directories."/srv/{{ repeat.item }}"]
            "#,
        );
        let mut with_vars = ctx(None);
        with_vars.insert("vars", &serde_json::json!({ "runners": 3 }));
        check_file(&block, path, Some(&with_vars)).unwrap();
        assert!(check_file(&block, path, Some(&ctx(None))).is_err());
    }

    #[test]
    fn an_invalid_copy_names_the_item() {
        let err = expand_err(
            r#"
            [repeat.dirs]
            for_each = 1
            [repeat.dirs.directories."/srv/{{ repeat.item }}"]
            mode = 755
            "#,
            &ctx(None),
        );
        assert!(err.contains("item 1:"), "{err}");
    }

    #[test]
    fn an_unknown_key_in_a_copy_warns() {
        let (out, warnings, _) = expand_with(
            bootstrap(
                r#"
                [repeat.dirs]
                for_each = 2
                [repeat.dirs.directories."/srv/{{ repeat.item }}"]
                moed = "0755"
                "#,
            ),
            &ctx(None),
            Path::new("/home/u/proj/mise.toml"),
        );
        assert_eq!(out.directories.len(), 2);
        // one per copy, each naming the key it has there
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(
            warnings[0].contains("bootstrap.repeat.dirs.directories./srv/1.moed"),
            "{warnings:?}"
        );
    }

    #[test]
    fn a_copy_without_templates_matches_the_entry_declared_elsewhere() {
        let copy = expand_ok(
            r#"
            [repeat.apps]
            for_each = [1]
            [repeat.apps.files."/etc/app"]
            content = "x"
            on_change = "reload app-{{ repeat.item }}"
            [repeat.apps.directories."/etc/app.d"]
            on_change = "reload"
            "#,
            &ctx(None),
        );
        let direct: BootstrapTomlConfig = toml::from_str(
            r#"
            [files."/etc/app"]
            content = "x"
            on_change = "reload app-1"
            [directories."/etc/app.d"]
            on_change = "reload"
            "#,
        )
        .unwrap();
        assert_eq!(copy.files["/etc/app"], direct.files["/etc/app"]);
        assert_eq!(
            copy.directories["/etc/app.d"],
            direct.directories["/etc/app.d"]
        );
    }

    #[test]
    fn a_copy_is_not_rendered_again() {
        use crate::templating::TemplatedExt;
        let out = expand_ok(
            r#"
            [repeat.apps]
            for_each = [{ value = "{{ application_port }}" }]
            [repeat.apps.macos.launchd.daemons."app-{{ repeat.index }}"]
            program = "/opt/app/run"
            environment = { APP = "{{ repeat.item.value }}" }
            [repeat.apps.repos."/srv/app-{{ repeat.index }}"]
            url = "https://example.com/{{ repeat.item.value }}.git"
            "#,
            &ctx(None),
        );
        let daemon = out.macos.launchd.daemons["app-0"].clone();
        let daemon = daemon
            .render_with(&ctx(None), Path::new("/home/u/proj/mise.toml"))
            .unwrap();
        assert_eq!(daemon.job.environment["APP"], "{{ application_port }}");
        assert!(out.repos["/srv/app-0"].rendered);
    }

    #[test]
    fn only_a_templated_file_keeps_its_item() {
        let out = expand_ok(
            r#"
            [repeat.f]
            for_each = 1
            [repeat.f.files."/etc/plain"]
            content = "x"
            [repeat.f.files."/etc/templated"]
            template = true
            content = "{{ repeat.item }}"
            "#,
            &ctx(None),
        );
        // so a plain copy still matches the same file declared in another root
        assert_eq!(out.files["/etc/plain"].repeat, None);
        assert!(out.files["/etc/templated"].repeat.is_some());
    }

    #[test]
    fn a_block_without_for_each_is_an_error_and_the_rest_stays() {
        let (out, warnings, errors) = expand_with(
            bootstrap(
                r#"
                [directories."/srv/static"]
                [repeat.dirs.directories."/srv/{{ repeat.item }}"]
                "#,
            ),
            &ctx(None),
            Path::new("/home/u/proj/mise.toml"),
        );
        assert_eq!(out.directories.keys().collect::<Vec<_>>(), ["/srv/static"]);
        assert_eq!(warnings, Vec::<String>::new());
        assert!(errors[0].contains("for_each is required"), "{errors:?}");
    }

    #[test]
    fn package_aliases_collide_before_status_and_apply() {
        let input = bootstrap(
            r#"
            [packages]
            "winget:Git.Git" = "2"
            "flatpak_user:Maps" = "2"
            [repeat.apps]
            for_each = ["1"]
            [repeat.apps.packages]
            "winget:git.git" = "{{ repeat.item }}"
            "flatpak-user:Maps" = "{{ repeat.item }}"
        "#,
        );
        let path = Path::new("mise.toml");
        assert!(package_blocks(&input, path, &ctx(None)).unwrap().is_empty());
        let (out, warnings, errors) = expand_with(input, &ctx(None), path);
        assert!(errors.is_empty());
        assert_eq!(warnings.len(), 2);
        assert_eq!(out.packages.len(), 2);
        assert_eq!(out.packages["winget:Git.Git"].version(), "2");
        assert_eq!(out.packages["flatpak_user:Maps"].version(), "2");

        let err = expand_err(
            r#"
            [repeat.apps]
            for_each = ["Git.Git", "git.git"]
            [repeat.apps.packages]
            "winget:{{ repeat.item }}" = "latest"
        "#,
            &ctx(None),
        );
        assert!(err.contains("again"));
    }

    #[test]
    fn only_a_matching_skip_overrides_a_repeated_package() {
        let input = bootstrap(
            r#"
            [packages]
            ssl = { skip = true, os = "windows" }
            [repeat.libs]
            for_each = ["ssl"]
            [repeat.libs.packages]
            "{{ repeat.item }}" = { names = { apt = "libssl-dev" } }
        "#,
        );
        let (out, warnings, errors) = expand_with(input, &ctx(None), Path::new("mise.toml"));
        assert!(errors.is_empty());
        let ssl = &out.packages["ssl"];
        assert_eq!(ssl.is_skip(), cfg!(windows));
        assert_eq!(warnings.len(), usize::from(cfg!(windows)));
        assert_eq!(ssl.name_for("apt"), Some("libssl-dev"));
    }

    #[test]
    fn skip_inherits_names_from_an_included_repeat() {
        use crate::BootstrapMerge;
        let mut own = bootstrap("packages.ssl = { skip = true }");
        own.merge_below(bootstrap(
            r#"
            [repeat.libs]
            for_each = ["ssl"]
            [repeat.libs.packages]
            "{{ repeat.item }}" = { names = { apt = "lib{{ repeat.item }}-dev" } }
        "#,
        ));
        let (out, warnings, errors) = expand_with(own, &ctx(None), Path::new("mise.toml"));
        assert!(errors.is_empty() && warnings.is_empty());
        let ssl = &out.packages["ssl"];
        assert!(ssl.is_skip());
        assert_eq!(ssl.name_for("apt"), Some("libssl-dev"));
        assert!(out.bound_skips.contains("ssl"));
    }

    #[test]
    fn an_included_block_of_the_same_name_fills_in_below() {
        use crate::BootstrapMerge;
        let mut own = bootstrap(
            r#"
            [repeat.workers]
            for_each = 1
            [repeat.workers.directories."/srv/local-{{ repeat.item }}"]
            mode = "0700"
            [repeat.workers.directories."/srv/both-{{ repeat.item }}"]
            mode = "0700"
            "#,
        );
        own.merge_below(bootstrap(
            r#"
            [repeat.workers]
            for_each = 1
            [repeat.workers.directories."/srv/base-{{ repeat.item }}"]
            [repeat.workers.directories."/srv/both-{{ repeat.item }}"]
            mode = "0755"
            "#,
        ));
        let (out, warnings, _) = expand_with(own, &ctx(None), Path::new("/home/u/proj/mise.toml"));
        assert_eq!(warnings, Vec::<String>::new());
        assert_eq!(
            out.directories.keys().collect::<Vec<_>>(),
            ["/srv/local-1", "/srv/both-1", "/srv/base-1"]
        );
        assert_eq!(out.directories["/srv/both-1"].mode.as_deref(), Some("0700"));
    }

    #[test]
    fn an_included_block_never_beats_another_own_block() {
        use crate::BootstrapMerge;
        let mut own = bootstrap(
            r#"
            [repeat.a]
            for_each = 1
            [repeat.a.directories."/srv/a-{{ repeat.item }}"]
            [repeat.b]
            for_each = 1
            [repeat.b.directories."/srv/shared"]
            mode = "0700"
            "#,
        );
        own.merge_below(bootstrap(
            r#"
            [repeat.a]
            for_each = 1
            [repeat.a.directories."/srv/shared"]
            mode = "0755"
            "#,
        ));
        let (out, _, _) = expand_with(own, &ctx(None), Path::new("/home/u/proj/mise.toml"));
        assert_eq!(out.directories["/srv/shared"].mode.as_deref(), Some("0700"));
    }

    #[test]
    fn a_higher_priority_include_beats_a_lower_one() {
        use crate::BootstrapMerge;
        let mut own = bootstrap(
            r#"
            [repeat.a]
            for_each = 1
            [repeat.a.directories."/srv/own-{{ repeat.item }}"]
            "#,
        );
        // includes merge below one at a time, the higher-priority one first
        own.merge_below(bootstrap(
            r#"
            [repeat.a]
            for_each = 1
            [repeat.a.directories."/srv/shared"]
            mode = "0700"
            "#,
        ));
        own.merge_below(bootstrap(
            r#"
            [repeat.b]
            for_each = 1
            [repeat.b.directories."/srv/shared"]
            mode = "0755"
            "#,
        ));
        let (out, _, _) = expand_with(own, &ctx(None), Path::new("/home/u/proj/mise.toml"));
        assert_eq!(out.directories["/srv/shared"].mode.as_deref(), Some("0700"));
    }

    #[test]
    fn a_kept_field_cannot_collide_with_a_rendered_key() {
        let err = expand_err(
            r#"
            [repeat.f]
            for_each = ["content"]
            [repeat.f.files."/etc/x"]
            content = "first"
            "{{ repeat.item }}" = "second"
            "#,
            &ctx(None),
        );
        assert!(err.contains(r#"render to "content""#), "{err}");
    }
}
