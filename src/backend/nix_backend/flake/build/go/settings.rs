//! Which Go modules of a flake may be public. Several places can have Go settings, and each of
//! them has to allow a module: with Go's own precedence a project could turn off what the user
//! keeps private, and a folder what its project does.
use super::super::super::dirs;
use crate::config::config_file::ConfigFile;
use crate::config::env_directive::{EnvResults, is_env_module_installed, plain_files};
use crate::config::{Config, hidden_by_project, is_global_config};
use crate::env::PRISTINE_ENV;
use crate::file::display_path;
use crate::toolset::Toolset;
use jdix_nix_build::{BuildError, GoProxyRequest, GoRefusal, GoSettings, PublicGoProxy};
use jdx_err::{Result, WrapErr, bail};
use mise_config::env::EnvDirective;
use mise_util::user_go;
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Where Go settings come from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Origin {
    /// The environment that the user started mise in, and the file of `go env -w`.
    User,
    /// The same from before a mise around this one replaced it, as a flake shell does.
    Replaced,
    /// The same, of which `deny_env` hides this variable.
    Hidden(String),
    /// A config file on top of those below it, or all files of a folder.
    Config(PathBuf),
}

/// The Go settings of one place.
#[derive(Clone, Debug)]
pub(super) struct Layer {
    origin: Origin,
    settings: GoSettings,
    /// Whether they keep any name from the public servers, whatever a build needs.
    private: bool,
}

impl Layer {
    pub(super) fn new(origin: Origin, var: impl Fn(&str) -> Option<OsString>) -> Result<Self> {
        let var = |name: &str| Some(as_patterns(name, var(name)?));
        let settings = GoSettings::from_vars(var)?;
        let private = has_private(var)? || settings.check_proxy(1).is_err();
        Ok(Self {
            origin,
            settings,
            private,
        })
    }

    /// The user's, for a tool, whose modules are public.
    pub(super) fn of_tool(settings: GoSettings) -> Self {
        Self {
            origin: Origin::User,
            settings,
            private: false,
        }
    }

    #[cfg(test)]
    pub(super) fn of_file(path: PathBuf, settings: GoSettings) -> Self {
        Self {
            origin: Origin::Config(path),
            ..Self::of_tool(settings)
        }
    }
}

/// The value of a variable, with module paths instead of URLs in a list of private ones. Go
/// ignores those, but whoever wrote one meant to keep something private.
fn as_patterns(name: &str, value: OsString) -> OsString {
    match value.to_str() {
        Some(list) if user_go::LISTS.contains(&name) => user_go::patterns(list).into(),
        _ => value,
    }
}

/// `GOPRIVATE` and `GONOPROXY`, with the same `GOPROXY` for all.
fn lists(var: impl Fn(&str) -> Option<OsString>) -> Result<GoSettings> {
    Ok(GoSettings::from_vars(|name| match name {
        "GOPROXY" => Some("-".into()),
        name => var(name),
    })?)
}

/// Whether `GOPRIVATE` or `GONOPROXY` is set, also if that is to `none`.
fn has_lists(var: impl Fn(&str) -> Option<OsString>) -> Result<bool> {
    Ok(lists(var)? != GoSettings::new("-", "", ""))
}

/// Whether `GOPRIVATE` or `GONOPROXY` has any name.
fn has_private(var: impl Fn(&str) -> Option<OsString>) -> Result<bool> {
    let lists = lists(var)?;
    // "none" is Go's word for an empty list.
    let empty = ["", "none"];
    let mut pairs = empty.iter().flat_map(|a| empty.map(|b| (*a, b)));
    Ok(!pairs.any(|(private, no_proxy)| lists == GoSettings::new("-", private, no_proxy)))
}

/// All settings that decide about the modules of the flake in the folder `flake`. The values
/// that the flake itself sets don't count.
///
/// This runs on a blocking thread, as builds do. It can run scripts that `[env]` names.
pub(super) fn of_flake(config: &Arc<Config>, flake: &Path) -> Result<Vec<Layer>> {
    let mut all = vec![Layer::new(Origin::User, user_var)?];
    let around = user_go::around().wrap_err_with(|| format!("reading {}", user_go::HANDED_ON))?;
    let mut settled = has_lists(user_var)?;
    for (index, layer) in around.into_iter().enumerate() {
        let var = |name: &str| layer.env.get(name).map(OsString::from);
        if index == 0 {
            // The user's own, before anything replaced them.
            settled = layer.hidden.is_none() && has_lists(var)?;
        }
        all.push(match &layer.hidden {
            Some(name) => Layer {
                origin: Origin::Hidden(name.clone()),
                settings: GoSettings::new("", "*", ""),
                private: true,
            },
            None => Layer::new(Origin::Replaced, var)?,
        });
    }
    let handle = tokio::runtime::Handle::current();
    let (views, unknown) = handle.block_on(views(config, flake))?;
    for view in views {
        if let Some((name, path)) = view.env.go_undecrypted.first() {
            bail!(
                "{name} in {} can't be decrypted, so mise can't tell which Go modules are private. \
                 With age.strict and sops.strict on, mise says why",
                display_path(path)
            );
        }
        // Each env file by itself, as a later one can replace what it says.
        for (path, env) in &view.env.go_of_files {
            all.push(Layer::new(Origin::Config(path.clone()), |name| {
                env.get(name).map(OsString::from).or_else(|| user_var(name))
            })?);
        }
        let origin = Origin::Config(view.path);
        all.push(Layer::new(origin, |name| config_var(&view.env, name))?);
    }
    // Nobody can say what such a plugin keeps private, so only the user can.
    if let Some(unknown) = unknown.first().filter(|_| !settled) {
        bail!(
            "{unknown}, or set GOPRIVATE yourself, in your environment or with `go env -w`: to the \
             names that are private, or to `none`"
        );
    }
    Ok(all)
}

/// The variables that one or more config files leave.
struct View {
    /// The last of these files, or the folder for all of them.
    path: PathBuf,
    env: EnvResults,
}

/// The mise config of the user, of the current folder and of the flake: as each file leaves it,
/// and as a whole. Also what is not known, each with what to do about it.
async fn views(config: &Arc<Config>, flake: &Path) -> Result<(Vec<View>, Vec<String>)> {
    // The user's own without the project's, which could leave it out. The command can name a
    // flake of another project, or start in a folder of the flake with a config of its own.
    let mut dirs = vec![dirs::CONFIG.to_path_buf()];
    dirs.extend(dirs::CWD.as_deref().and_then(|dir| dir.canonicalize().ok()));
    if !dirs.iter().any(|dir| dir == flake) {
        dirs.push(flake.to_owned());
    }
    let mut seen = BTreeSet::new();
    let mut views = vec![];
    let mut unknown = vec![];
    for (index, dir) in dirs.iter().enumerate() {
        refuse_hidden(dir).await?;
        let reading = || format!("reading the mise config of {}", display_path(dir));
        let whole = config.seen_from_root_strict(dir, None).await;
        let whole = whole.wrap_err_with(reading)?;
        let no_env = is_no_env(&whole)?;
        let by_file = config
            .seen_by_each_file(dir, |path, file| {
                let decides = decides(path, file, no_env)?;
                // Only the first folder has nothing but these.
                Ok(decides && (index == 0 || !is_global_config(path)))
            })
            .await
            .wrap_err_with(reading)?;
        for (path, view) in by_file {
            let files: Vec<_> = view.config_files.keys().cloned().collect();
            if !seen.insert(files) {
                continue;
            }
            let env = match plugins(&path, &view, no_env).await? {
                Plugins::Known(None) => view.env_results().await?.clone(),
                Plugins::Known(Some(env)) => *env,
                Plugins::Unknown(what) => {
                    unknown.push(what);
                    view.env_results().await?.clone()
                }
            };
            views.push(View { path, env });
        }
        let env = whole.env_results().await?.clone();
        views.push(View {
            path: dir.clone(),
            env,
        });
    }
    // As this command sees it, for example with a config that its options name.
    let no_env = is_no_env(config)?;
    for (path, file) in &config.config_files {
        decides(path, file.as_ref(), no_env)?;
    }
    views.push(View {
        path: dirs::CWD.clone().unwrap_or_default(),
        env: config.env_results().await?.clone(),
    });
    Ok((views, unknown))
}

/// Whether nothing of `[env]` counts in this config. It fails if its `env_file` has Go
/// settings then.
fn is_no_env(config: &Config) -> Result<bool> {
    let (no_env, files) = config.dotenv_files();
    if no_env {
        for file in &files {
            refuse_unused(file)?;
        }
    }
    Ok(no_env)
}

/// Fail if a project's `.miserc.toml` hides Go settings of a folder above `dir`. This only looks at
/// the text of these files, since nobody asked whether to trust them.
async fn refuse_hidden(dir: &Path) -> Result<()> {
    for path in hidden_by_project(dir).await? {
        let Ok(text) = std::fs::read(&path) else {
            continue;
        };
        if let Some(what) = set_in_config(&String::from_utf8_lossy(&text)) {
            bail!(
                "{what} in {} can have Go settings, but a project's `.miserc.toml` hides that file. \
                 If that is right, hide it in {} instead",
                display_path(&path),
                display_path(dirs::CONFIG.join("miserc.toml"))
            );
        }
    }
    Ok(())
}

/// What in the text of a mise config can set a variable for Go, if anything.
fn set_in_config(text: &str) -> Option<String> {
    let Ok(config) = toml::from_str::<toml::Table>(text) else {
        return user_go::assigned_in(text).map(String::from);
    };
    // The setting, and older names of `_.file`.
    let settings = config.get("settings").and_then(|value| value.as_table());
    for name in ["env_file", "dotenv"] {
        if config.contains_key(name) || settings.is_some_and(|table| table.contains_key(name)) {
            return Some(format!("`{name}`"));
        }
    }
    let env = config.get("env")?;
    let tables = match env {
        toml::Value::Array(tables) => tables.iter().collect(),
        table => vec![table],
    };
    for (name, value) in tables.iter().filter_map(|table| table.as_table()).flatten() {
        if user_go::NAMES.contains(&name.as_str()) {
            return Some(name.clone());
        }
        let directives = value.as_table().filter(|_| name == "_");
        let mut names = directives.into_iter().flat_map(|table| table.keys());
        if let Some(name) = names.find(|name| !["path", "python"].contains(&name.as_str())) {
            return Some(format!("`_.{name}`"));
        }
    }
    None
}

/// Fail if this env file has Go settings, while nothing reads it. This only looks at its text.
fn refuse_unused(file: &Path) -> Result<()> {
    let Ok(text) = std::fs::read(file) else {
        // The same as one that doesn't exist, for whoever loads it.
        return Ok(());
    };
    if let Some(name) = user_go::assigned_in(&String::from_utf8_lossy(&text)) {
        bail!("{}", unused(name, file));
    }
    Ok(())
}

fn unused(what: &str, path: &Path) -> String {
    format!(
        "{what} in {} doesn't count while MISE_NO_ENV or the setting no_env is on",
        display_path(path)
    )
}

/// What the plugins in `[env]` of a config file leave.
enum Plugins {
    /// None if the file has no plugin that needs the tools first.
    Known(Option<Box<EnvResults>>),
    Unknown(String),
}

/// `view` has the config file `path` and those below it.
async fn plugins(path: &Path, view: &Arc<Config>, no_env: bool) -> Result<Plugins> {
    let file = view.config_files.get(path);
    let entries = file.map(|file| file.env_entries()).transpose()?;
    let mut late = None;
    for entry in entries.unwrap_or_default() {
        let EnvDirective::Module(name, ..) = &entry else {
            continue;
        };
        let what = format!("`_.{name}` in {}", display_path(path));
        if no_env {
            return Ok(Plugins::Unknown(format!(
                "{what} doesn't run while MISE_NO_ENV or the setting no_env is on. Run this \
                 without that"
            )));
        }
        if !is_env_module_installed(name) {
            return Ok(Plugins::Unknown(format!(
                "the plugin for {what} is not installed. Install it"
            )));
        }
        if entry.options().tools {
            late = Some(what);
        }
    }
    let Some(what) = late else {
        return Ok(Plugins::Known(None));
    };
    Ok(match Toolset::env_with_late_plugins(view).await {
        Ok(Some(env)) => Plugins::Known(Some(Box::new(with_early(view, env).await?))),
        Ok(None) => Plugins::Unknown(format!(
            "{what} runs after the tools, and some are not installed. Run `mise install`"
        )),
        Err(error) => Plugins::Unknown(format!("{what} failed: {error:#}. Fix that")),
    })
}

/// `late` with what the entries that need no tools set.
async fn with_early(view: &Arc<Config>, late: EnvResults) -> Result<EnvResults> {
    let mut env = view.env_results().await?.clone();
    for name in late.env.keys() {
        env.env_remove.remove(name);
    }
    env.env.extend(late.env);
    env.env_remove.extend(late.env_remove);
    env.go_of_files.extend(late.go_of_files);
    env.go_undecrypted.extend(late.go_undecrypted);
    Ok(env)
}

/// A variable as the user has it, without what `mise activate` or `mise exec` set.
fn user_var(name: &str) -> Option<OsString> {
    let value = PRISTINE_ENV.get(name).map(OsString::from);
    // That has only text. The caller refuses anything else.
    value.or_else(|| std::env::var_os(name).filter(|value| value.to_str().is_none()))
}

fn config_var(env: &EnvResults, name: &str) -> Option<OsString> {
    match env.env.get(name) {
        Some((value, _)) => Some(value.into()),
        None if env.env_remove.contains(name) => None,
        None => user_var(name),
    }
}

/// Whether this config file can have Go settings. It fails if they can't be read here.
fn decides(path: &Path, file: &dyn ConfigFile, no_env: bool) -> Result<bool> {
    let mut decides = false;
    for entry in file.env_entries()? {
        let what = match &entry {
            EnvDirective::Val(name, ..)
            | EnvDirective::Default(name, ..)
            | EnvDirective::Rm(name, _)
            | EnvDirective::Age { key: name, .. } => {
                if !user_go::NAMES.contains(&name.as_str()) {
                    continue;
                }
                name.as_str()
            }
            // They can set any variable.
            EnvDirective::File(..) | EnvDirective::FileGroup(..) => "`_.file`",
            EnvDirective::Source(..) => "`_.source`",
            // See [plugins].
            EnvDirective::Module(..) => {
                decides = true;
                continue;
            }
            // They set none of these.
            EnvDirective::Required(..)
            | EnvDirective::Path(..)
            | EnvDirective::PythonVenv { .. } => continue,
        };
        if entry.options().tools {
            bail!(
                "{what} in {} has `tools = true`, so mise doesn't know its Go settings before the \
                 tools are installed. Put them in an entry without `tools = true`",
                display_path(path)
            );
        }
        decides = true;
        if !no_env {
            continue;
        }
        match &entry {
            EnvDirective::Source(..) => bail!(
                "{what} in {} can have Go settings, and mise doesn't run it while MISE_NO_ENV or \
                 the setting no_env is on. Run this without that",
                display_path(path)
            ),
            EnvDirective::File(..) | EnvDirective::FileGroup(..) => {
                let Some(files) = plain_files(&entry, path) else {
                    bail!(
                        "{what} in {} can have Go settings, and mise doesn't look for a template \
                         or glob while MISE_NO_ENV or the setting no_env is on. Run this without \
                         that",
                        display_path(path)
                    );
                };
                for file in &files {
                    refuse_unused(file)?;
                }
            }
            _ => bail!("{}", unused(what, path)),
        }
    }
    Ok(decides)
}

/// Why no builder with network access may start that may get Go modules, if a place that jdix
/// doesn't look at keeps names private. jdix reads the environment of this process and the
/// file of `go env -w`.
pub(super) fn unseen_by_builders(all: &[Layer]) -> Result<Option<String>> {
    let var = |name: &str| std::env::var_os(name);
    if has_private(var)? {
        // It refuses such a builder itself.
        return Ok(None);
    }
    let seen = GoSettings::from_vars(var)?;
    let unseen = all
        .iter()
        .find(|layer| layer.private && layer.settings != seen);
    Ok(unseen.map(|layer| match &layer.origin {
        Origin::User | Origin::Replaced | Origin::Hidden(_) => {
            "Your own Go settings, which a project or a shell replaced here,".into()
        }
        Origin::Config(path) => format!("The Go settings in {}", display_path(path)),
    }))
}

/// The modules that all of these settings allow. It fails if one that is needed is private, or
/// if any of them has another proxy.
pub(super) fn approve(
    all: &[Layer],
    requests: &[GoProxyRequest],
) -> Result<PublicGoProxy, BuildError> {
    let mut allowed = PublicGoProxy::for_requests(requests);
    for layer in all {
        let these = layer
            .settings
            .approve(requests, |_, _| false)
            .map_err(|refusal| BuildError::Unsupported(explain(&refusal, &layer.origin)))?;
        let these: BTreeSet<_> = these.modules().collect();
        let both = allowed.modules().filter(|module| these.contains(module));
        allowed = PublicGoProxy::new(both)?;
    }
    Ok(allowed)
}

/// Why Go settings stop a build, and what the user can do.
fn explain(refusal: &GoRefusal, origin: &Origin) -> String {
    let place = match origin {
        Origin::Hidden(name) => {
            return format!(
                "this command doesn't get your {name}, since `deny_env` or `--deny-env` is on, so \
                 mise can't tell which Go modules are private and asked proxy.golang.org for none. \
                 If it may know, allow it with `allow_env = [\"{name}\"]` or `--allow-env={name}`"
            );
        }
        Origin::User => String::new(),
        Origin::Replaced => " in the environment around this shell".into(),
        Origin::Config(path) => format!(" in {}", display_path(path)),
    };
    match refusal {
        GoRefusal::Private {
            module,
            others,
            setting,
            ..
        } => {
            let (are_private, them) = match others {
                0 => ("is private".to_owned(), "it"),
                others => (format!("and {others} more are private"), "them"),
            };
            format!(
                "{setting}{place} says that the Go module {module} {are_private}, so mise did not \
                 ask proxy.golang.org for {them}"
            )
        }
        GoRefusal::Proxy { proxy, modules, .. } => {
            let names = match modules {
                1 => "the name of 1 module".into(),
                modules => format!("the names of {modules} modules"),
            };
            let change = match origin {
                Origin::User => "run this again with GOPROXY=https://proxy.golang.org",
                _ => "set it to https://proxy.golang.org there",
            };
            format!(
                "GOPROXY{place} names {proxy} first, and mise gets Go modules only from \
                 https://proxy.golang.org. If that may learn {names}, {change}"
            )
        }
        refusal => refusal.reason(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn a_url_in_a_list_keeps_its_path_private() {
        for (value, module) in [
            ("https://a.example/x/*", "a.example/x/y"),
            ("git@a.example:x/*", "a.example/x/y"),
            ("b.example,https://u:p@a.example", "a.example/x"),
        ] {
            for name in user_go::LISTS {
                let var = |asked: &str| (asked == name).then(|| value.into());
                let layer = Layer::new(Origin::User, var).unwrap();
                assert!(layer.private, "{value}");
                let private = layer.settings.private_modules([(module, "v1.0.0")]);
                assert_eq!(private.unwrap().len(), 1, "{value}");
            }
        }
    }

    #[test]
    fn what_a_config_can_set_is_found_in_its_text() {
        for (text, what) in [
            ("[env]\nGOPRIVATE = 'a'", Some("GOPRIVATE")),
            ("env.GOPROXY = { value = 'off' }", Some("GOPROXY")),
            ("[[env]]\nA = '1'\n[[env]]\nGOENV = 'a'", Some("GOENV")),
            ("[env]\n_.path = 'a'\n_.file = '.env'", Some("`_.file`")),
            ("[env._.late]\ntools = true", Some("`_.late`")),
            ("env_file = '.env'", Some("`env_file`")),
            ("[settings]\nenv_file = '.env'", Some("`env_file`")),
            ("not toml\nGOPRIVATE = a", Some("GOPRIVATE")),
            ("[env]\n_.path = 'bin'\nA = 'GOPRIVATE'", None),
            ("[tasks.a]\nenv.GOPRIVATE = 'a'", None),
            ("[tools]\ngo = '1'", None),
        ] {
            assert_eq!(set_in_config(text).as_deref(), what, "{text}");
        }
    }

    /// Where a command gets an environment of its own instead of the one of mise, how often in
    /// that file, and why a mise that it starts still knows what the user keeps private.
    const OWN_ENVIRONMENTS: &[(&str, usize, &str)] = &[
        // It is made from PRISTINE_ENV, which has the user's Go settings.
        ("crates/mise-util/src/env_diff.rs", 2, "pristine"),
        ("crates/mise-util/src/tera.rs", 4, "pristine"),
        ("crates/vfox/src/lua_mod/cmd.rs", 1, "pristine"),
        ("src/backend/cli_version.rs", 1, "pristine"),
        ("src/backend/go.rs", 1, "pristine"),
        ("src/backend/npm.rs", 2, "pristine"),
        ("src/backend/spm.rs", 3, "pristine"),
        ("src/cli/doctor/project.rs", 1, "pristine"),
        ("src/cli/tool_update.rs", 1, "pristine"),
        ("src/hooks.rs", 3, "pristine"),
        ("src/plugins/asdf_plugin.rs", 1, "pristine"),
        ("src/plugins/script_manager.rs", 2, "pristine"),
        ("src/secrets/fnox/mod.rs", 1, "pristine"),
        ("src/task/task_executor/exec.rs", 1, "pristine"),
        ("src/task/task_executor/preflight.rs", 1, "pristine"),
        ("src/watch_files.rs", 3, "pristine"),
        // The caller's environment, which came from one of the others.
        ("crates/mise-util/src/cmd.rs", 4, "the caller's"),
        (
            "crates/mise-util/src/cmd/ctrl_c_group.rs",
            1,
            "the caller's",
        ),
        ("crates/mise-util/src/inline_command.rs", 3, "the caller's"),
        ("crates/mise-daemons/src/providers.rs", 1, "the caller's"),
        (
            "crates/mise-daemons/src/providers_nats.rs",
            1,
            "the caller's",
        ),
        ("src/daemons/provider_commands.rs", 1, "the caller's"),
        // Another account has Go settings of its own.
        (
            "crates/mise-system/src/account_tools.rs",
            1,
            "another account",
        ),
        (
            "crates/mise-system/src/bootstrap_user.rs",
            1,
            "another account",
        ),
        (
            "crates/mise-system/src/ssh/hardware_keys.rs",
            1,
            "another account",
        ),
        // These start no mise.
        ("crates/mise-system-packages/src/brew/source.rs", 2, "Ruby"),
        (
            "crates/mise-util/src/cmd/foreground/darwin.rs",
            1,
            "a system tool",
        ),
        (
            "src/backend/nix_backend/admission/memory.rs",
            1,
            "a system tool",
        ),
        (
            "src/backend/nix_backend/flake/run/cleanup.rs",
            1,
            "a system tool",
        ),
        ("src/cli/nix/witness.rs", 1, "mise itself, which only waits"),
    ];

    /// The number of `.env_clear()` and duct's `.full_env(...)` outside of tests, by file.
    fn own_environments(root: &Path) -> BTreeMap<String, usize> {
        let mut found = BTreeMap::new();
        for entry in walkdir::WalkDir::new(root.join("src"))
            .into_iter()
            .chain(walkdir::WalkDir::new(root.join("crates")))
        {
            let entry = entry.unwrap();
            let path = entry.path().strip_prefix(root).unwrap().to_str().unwrap();
            let is_test = (path.split('/')).any(|part| part.contains("test"));
            if is_test || !path.ends_with(".rs") || !path.contains("src/") {
                continue;
            }
            let text = std::fs::read_to_string(entry.path()).unwrap();
            // Tests come last in a file.
            let tests = ["\n#[cfg(test)]\nmod ", "\n    #[cfg(test)]\n    mod "];
            let ends = tests.iter().filter_map(|start| text.find(start));
            let code = &text[..ends.min().unwrap_or(text.len())];
            let count = (code.lines())
                .filter(|line| !line.trim_start().starts_with("//"))
                // The method of Toolset, which gives an environment, has another argument.
                .filter(|line| !line.contains("full_env(&config)"))
                .filter(|line| !line.contains("full_env(config)"))
                .filter(|line| !line.contains("full_env(&view)"))
                .filter(|line| line.contains(".env_clear()") || line.contains(".full_env("))
                .count();
            if count > 0 {
                found.insert(path.to_owned(), count);
            }
        }
        found
    }

    #[test]
    fn every_command_gets_what_the_user_keeps_private() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let known: BTreeMap<_, _> = (OWN_ENVIRONMENTS.iter())
            .map(|(path, count, _)| (path.to_string(), *count))
            .collect();
        assert_eq!(
            own_environments(root),
            known,
            "a command starts without the environment of mise. Make it from PRISTINE_ENV, so that \
             a mise it starts has {}, and add it to OWN_ENVIRONMENTS",
            user_go::HANDED_ON
        );
    }
}
