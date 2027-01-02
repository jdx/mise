//! Which Go modules of a flake may be public. Several places can have Go settings, and each of
//! them has to allow a module: with Go's own precedence a project could turn off what the user
//! keeps private, and a folder what its project does.
//!
//! mise takes the values that `[env]` leaves, and also reads the text of each config and dotenv
//! file. A setting that is only in the text has to be plain, or the build stops. What could
//! have settings that nobody sees is `open`: then only the user's own `GOPRIVATE` lets the
//! build go on. So a new way to lose a setting stops a build instead of sending a name.
use super::super::super::dirs;
use crate::config::env_directive::{
    EnvResults, SKIP_TOOLS_ENV, is_env_module_installed, is_templated,
};
use crate::config::{Config, Settings, SettingsExt, all_config_files, miserc};
use crate::env::PRISTINE_ENV;
use crate::file::{decode_text, display_path};
use crate::toolset::Toolset;
use jdix_nix_build::{BuildError, GoProxyRequest, GoRefusal, GoSettings, PublicGoProxy};
use jdx_err::{Result, WrapErr, bail, ensure};
use mise_config::env::EnvDirective;
use mise_util::user_go;
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Where Go settings come from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Origin {
    /// The environment that the user started mise in, and the file of `go env -w`.
    User,
    /// A config or dotenv file, or all files of a folder.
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
        refuse_urls(&origin, &var)?;
        let settings = GoSettings::from_vars(&var)?;
        let private = has_private(&var)? || settings.check_proxy(1).is_err();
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

/// Fail if a list of private modules, also in the file of `go env -w`, has a URL.
fn refuse_urls(origin: &Origin, var: impl Fn(&str) -> Option<OsString>) -> Result<()> {
    let text = |name: &str| Some(var(name)?.to_string_lossy().into_owned());
    let place = match origin {
        Origin::User => String::new(),
        Origin::Config(path) => format!(" in {}", display_path(path)),
    };
    let refuse = |name: &str, list: &str, place: &str| match user_go::url_in(list) {
        Some(instead) => {
            bail!("{name}{place} has a URL or clone address, which Go ignores. {instead}")
        }
        None => Ok(()),
    };
    for name in user_go::LISTS {
        refuse(name, &text(name).unwrap_or_default(), &place)?;
    }
    // [GoSettings] says so if it can't read this file.
    let Some(file) = user_go::go_env_file(text).filter(|file| file.is_file()) else {
        return Ok(());
    };
    let lines = std::fs::read(&file).unwrap_or_default();
    for line in String::from_utf8_lossy(&lines).lines() {
        if let Some((name, list)) = line.split_once('=')
            && user_go::LISTS.contains(&name.trim())
        {
            refuse(name.trim(), list, &format!(" in {}", display_path(&file)))?;
        }
    }
    Ok(())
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
    ensure!(
        !user_go::replaced(),
        "a task, a shell or `deny_env` changed or hid your own Go settings (GOPRIVATE, GONOPROXY, \
         GOPROXY, GOENV or the file of `go env -w`) for this command. Run it outside of that, or \
         don't change them there. If you changed them yourself, start this in a new shell"
    );
    let mut found = Found {
        layers: vec![Layer::new(Origin::User, user_var)?],
        open: None,
        seen: BTreeSet::new(),
    };
    if let Some(name) = user_go::changed_config() {
        let sets = |entry: &EnvDirective| {
            matches!(entry, EnvDirective::Val(other, ..) | EnvDirective::Rm(other, _)
                if other == name)
        };
        let file = (config.config_files.iter())
            .find(|(_, file)| file.env_entries().is_ok_and(|all| all.iter().any(sets)));
        // One that it hides itself is not known here.
        let whose = match file {
            Some((path, _)) => format!("`[env]` in {}", display_path(path)),
            None => "the `[env]` of a mise config".into(),
        };
        found.open(format!(
            "{whose} sets {name}, which can hide your own mise config. Remove it"
        ));
    }
    tokio::runtime::Handle::current().block_on(async {
        // As this command sees it, for example with a config that its options name.
        let cwd = dirs::CWD.clone().unwrap_or_default();
        found.read(config, &cwd).await?;
        // The user's own without the project's, which could leave it out, and the flake's, which
        // can be in another project.
        for dir in [&dirs::CONFIG, flake] {
            if cwd.canonicalize().is_ok_and(|cwd| cwd == dir) {
                continue;
            }
            let view = config.seen_from_root_strict(dir, None).await;
            let view =
                view.wrap_err_with(|| format!("reading the mise config of {}", display_path(dir)))?;
            found.read(&view, dir).await?;
        }
        found.look_for_others(&[&cwd, flake]);
        Ok::<_, jdx_err::Report>(())
    })?;
    if let Some(open) = found
        .open
        .filter(|_| !matches!(has_lists(user_var), Ok(true)))
    {
        bail!(
            "{open}. Or set GOPRIVATE yourself, in your environment or with `go env -w`: to the \
             names that are private, or to `none`"
        );
    }
    Ok(found.layers)
}

/// Variables with their values, as a file has them.
type Values = Vec<(String, String)>;

struct Found {
    layers: Vec<Layer>,
    /// The first thing that could have Go settings which mise doesn't see, and what to do.
    open: Option<String>,
    /// The config and dotenv files that these come from.
    seen: BTreeSet<PathBuf>,
}

impl Found {
    /// Whatever hid it, a file with Go settings in a usual place that is not among those seen
    /// stops the build, except for one that the user's own settings ignore.
    fn look_for_others(&mut self, dirs: &[&Path]) {
        let real = |path: &PathBuf| path.canonicalize().unwrap_or_else(|_| path.clone());
        let seen: BTreeSet<_> = self.seen.iter().map(real).collect();
        let ignored = &*crate::env::MISE_GLOBAL_IGNORED_CONFIG_PATHS;
        for path in all_config_files(dirs) {
            let is_ignored = (ignored.iter()).any(|ignored| path.starts_with(ignored));
            if is_ignored || seen.contains(&real(&path)) {
                continue;
            }
            let text = std::fs::read(&path).map_err(Into::into);
            let has = |text: &str| {
                let text = user_go::without_comments(&user_go::without_escapes(text));
                user_go::SETTINGS.iter().any(|name| text.contains(name))
            };
            // Any mention counts, as in `env.GOPRIVATE`.
            if (text.and_then(|text| decode_text(&text))).map_or(true, |text| has(&text)) {
                return self.open(format!(
                    "{} can have Go settings, but nothing loads it here. Load it, or remove them",
                    display_path(&path)
                ));
            }
        }
    }

    fn open(&mut self, what: String) {
        self.open.get_or_insert(what);
    }

    /// Add what the config of the folder `dir` says.
    async fn read(&mut self, config: &Arc<Config>, dir: &Path) -> Result<()> {
        if let Some(file) = miserc::hiding_configs(dir) {
            self.open(format!(
                "{} can hide a mise config that has Go settings. Move what it hides to {}",
                display_path(file),
                display_path(dirs::CONFIG.join("miserc.toml"))
            ));
        }
        let (no_env, mut files) = config.dotenv_files()?;
        self.seen.extend(config.config_files.keys().cloned());
        let off = no_env || Settings::safe_mode();
        let mut all = vec![config.env_results().await?.clone()];
        let is_set = |env: &EnvResults, name: &str| {
            env.env.contains_key(name) || env.env_remove.contains(name)
        };
        let unused = match off {
            true => vec![],
            false => (unused_defaults(config)?.into_iter())
                .filter(|name| !is_set(&all[0], name))
                .collect(),
        };
        // What ran and can set any variable, and whether a file sets one for Go or moves the file
        // of `go env -w`.
        let mut ran = vec![];
        let mut plain = false;
        let mut late = None;
        let mut unread = vec![];
        for (path, file) in &config.config_files {
            let mut set = vec![];
            let mut names = vec![];
            for entry in file.env_entries()? {
                let tools = entry.options().tools;
                let (what, is_file) = match &entry {
                    EnvDirective::Default(name, ..) if unused.contains(&name.as_str()) => continue,
                    EnvDirective::Val(name, value, _) | EnvDirective::Default(name, value, _)
                        if user_go::NAMES.contains(&name.as_str()) =>
                    {
                        if tools {
                            late.get_or_insert_with(|| format!("{name} in {}", display_path(path)));
                        }
                        names.push(name.clone());
                        match is_templated(value) {
                            true => unread.push((name.clone(), path.clone())),
                            false => set.push((name.clone(), value.clone())),
                        }
                        continue;
                    }
                    EnvDirective::Age { key, .. } if user_go::NAMES.contains(&key.as_str()) => {
                        names.push(key.clone());
                        unread.push((key.clone(), path.clone()));
                        continue;
                    }
                    EnvDirective::Rm(name, _) => {
                        plain |= user_go::NAMES.contains(&name.as_str());
                        continue;
                    }
                    // The files that it names are read below.
                    EnvDirective::File(..) | EnvDirective::FileGroup(..) => ("file", true),
                    EnvDirective::Source(..) => ("source", false),
                    EnvDirective::Module(name, ..) => (name.as_str(), false),
                    // They set none of these.
                    _ => continue,
                };
                let what = format!("`_.{what}` in {}", display_path(path));
                if off {
                    self.open(format!(
                        "{what} can have Go settings, and MISE_NO_ENV, `no_env` or safe mode turns \
                         it off. Run this without that"
                    ));
                } else if let EnvDirective::Module(name, ..) = &entry
                    && !is_env_module_installed(name)
                {
                    self.open(format!(
                        "the plugin for {what} is not installed. Install it"
                    ));
                } else {
                    if tools {
                        late.get_or_insert_with(|| what.clone());
                    }
                    if !is_file {
                        ran.push(what);
                    }
                }
            }
            // One value of several in a file, as with `include`, can't be told from the others.
            let twice = |name: &String| names.iter().filter(|other| *other == name).count() > 1;
            if let Some((name, _)) = unread
                .iter()
                .find(|(name, from)| from == path && twice(name))
            {
                bail!("{}", unreadable(name, path));
            }
            plain |= self.add(path, set)?;
        }
        if let Some(what) = late {
            match Toolset::late_env(config).await {
                Ok(Some(env)) => all.insert(0, env),
                Ok(None) if *SKIP_TOOLS_ENV => self.open(format!(
                    "{what} is left out in this uninstall hook. Run this outside of it"
                )),
                Ok(None) => self.open(format!(
                    "{what} needs tools that are not installed. Run `mise install`"
                )),
                Err(error) => self.open(format!("{what} failed: {error:#}. Fix that")),
            }
        }
        // It has to be the value that counts in the end, as only that is known.
        let known = |name: &str, path: &Path| {
            let last = all.iter().find(|env| is_set(env, name));
            let value = last.and_then(|env| env.env.get(name));
            value.is_some_and(|(value, from)| from == path && !value.is_empty())
        };
        let mut unknown = vec![];
        files.extend(all.iter().flat_map(|env| env.env_files.clone()));
        self.seen.extend(files.iter().cloned());
        for path in files.into_iter().collect::<BTreeSet<_>>() {
            let set = match dotenv(&path) {
                Ok(Dotenv::Plain(set)) => set,
                Ok(Dotenv::Unread(names)) => {
                    for name in &names {
                        let is_only = names.iter().filter(|other| *other == name).count() == 1;
                        let list = if is_only { &mut unread } else { &mut unknown };
                        list.push((name.to_string(), path.clone()));
                    }
                    continue;
                }
                Ok(Dotenv::Unknown(names)) => {
                    unknown.extend(names.into_iter().map(|name| (name.into(), path.clone())));
                    continue;
                }
                Err(error) => {
                    self.open(format!("{} can't be read: {error:#}", display_path(&path)));
                    continue;
                }
            };
            plain |= self.add(&path, set)?;
        }
        let unread = unread
            .iter()
            .map(|(name, path)| (name, path, known(name, path)));
        let unknown = unknown.iter().map(|(name, path)| (name, path, false));
        for (name, path, is_known) in unread.chain(unknown) {
            let decides = user_go::SETTINGS.contains(&name.as_str());
            match is_known {
                true => plain = true,
                false if decides => bail!("{}", unreadable(name, path)),
                // It only moves the file of `go env -w`.
                false => self.open(unreadable(name, path)),
            }
        }
        let any = (all.iter()).any(|env| user_go::NAMES.iter().any(|name| is_set(env, name)));
        // The value of a script or plugin counts, but not one that something else replaced.
        // A glob is one entry with several scripts.
        let scripts: usize = all.iter().map(|env| env.env_scripts.len()).sum();
        let several = ran.len() > 1 || scripts > 1;
        if let Some(what) = ran.first().filter(|_| plain || any && several) {
            self.open(format!(
                "{what} can have Go settings that another entry or file replaces"
            ));
        }
        let var = |name: &str| match all.iter().find(|env| is_set(env, name)) {
            Some(env) => env.env.get(name).map(|(value, _)| value.into()),
            None => user_var(name),
        };
        // The file that sets it, or the script of `_.source`.
        let mut values = all
            .iter()
            .flat_map(|env| user_go::SETTINGS.map(|name| env.env.get(name)));
        let from = values.find_map(|value| Some(value?.1.as_path()));
        let origin = Origin::Config(from.unwrap_or(dir).into());
        self.layers.push(Layer::new(origin, var)?);
        Ok(())
    }

    /// Each of the values that the file `path` sets counts, also one that a later one replaces.
    /// Returns whether there is any.
    fn add(&mut self, path: &Path, set: Values) -> Result<bool> {
        for (own, value) in &set {
            let last = |name: &str| set.iter().rfind(|(other, _)| other == name);
            let var = |name: &str| match last(name) {
                Some(_) if name == own => Some(value.into()),
                Some((_, value)) => Some(value.into()),
                None => user_var(name),
            };
            self.layers
                .push(Layer::new(Origin::Config(path.into()), var)?);
        }
        Ok(!set.is_empty())
    }
}

fn unreadable(name: &str, path: &Path) -> String {
    format!(
        "mise can't tell what {name} in {} is: it can't be decrypted or parsed, is empty, is next \
         to a broken line or a value over several lines, needs tools that are not installed, or \
         something replaces it. Fix that, or write it there as plain text",
        display_path(path)
    )
}

/// The Go settings with a default in `[env]` that is not used, since the user has a value. If
/// something that runs after the tools could take that away, there are none.
fn unused_defaults(config: &Config) -> Result<Vec<&'static str>> {
    for file in config.config_files.values() {
        let is_late = |entry: &EnvDirective| {
            entry.options().tools
                && match entry {
                    EnvDirective::Val(name, ..)
                    | EnvDirective::Rm(name, _)
                    | EnvDirective::Age { key: name, .. } => {
                        user_go::NAMES.contains(&name.as_str())
                    }
                    EnvDirective::Default(..) => false,
                    _ => true,
                }
        };
        if file.env_entries()?.iter().any(is_late) {
            return Ok(vec![]);
        }
    }
    let mut names = user_go::SETTINGS.to_vec();
    names.retain(|name| user_go::is_own(name));
    Ok(names)
}

/// The Go settings in an env file.
enum Dotenv {
    Plain(Values),
    /// Only what the file leaves in the end can be known of these.
    Unread(Vec<&'static str>),
    /// Not even that.
    Unknown(Vec<&'static str>),
}

/// Which of [user_go::NAMES] a JSON, YAML or TOML file sets, each as often as it does. A value
/// can mention them, too.
struct Keys(Vec<&'static str>);

impl<'de> serde::Deserialize<'de> for Keys {
    fn deserialize<D: serde::Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = Keys;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a mapping of environment variables")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Keys, A::Error> {
                let mut keys = vec![];
                while let Some(key) = map.next_key::<String>()? {
                    map.next_value::<serde::de::IgnoredAny>()?;
                    keys.extend(user_go::NAMES.into_iter().find(|name| *name == key));
                }
                Ok(Keys(keys))
            }
        }
        from.deserialize_map(Visitor)
    }
}

/// Only plain values of a file with nothing unusual are taken from its text.
fn dotenv(path: &Path) -> Result<Dotenv> {
    match std::fs::metadata(path) {
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(Dotenv::Plain(vec![]));
        }
        // Reading a pipe could take what is meant for another reader.
        found => ensure!(found?.is_file(), "it is no regular file"),
    }
    let text = decode_text(&std::fs::read(path)?)?;
    let ext = path.extension().and_then(|ext| ext.to_str());
    if let Some(ext @ ("json" | "yaml" | "toml")) = ext {
        let keys = match ext {
            "json" => serde_json::from_str(&text).ok(),
            "yaml" => mise_util::yaml::from_str(&text).ok(),
            _ => toml::from_str(&text).ok(),
        };
        return Ok(Dotenv::Unread(match keys {
            Some(Keys(keys)) => keys,
            None => user_go::assigned_in(&user_go::without_escapes(&text)),
        }));
    }
    let names = user_go::assigned_in(&user_go::without_comments(&text));
    if names.is_empty() {
        return Ok(Dotenv::Plain(vec![]));
    }
    let (mut set, error) = mise_dotenv::parse_partial(&text, true, []);
    if error.is_some() || !user_go::has_only_whole_lines(&text) {
        return Ok(Dotenv::Unknown(names));
    }
    let rest = user_go::without_plain_lines(&user_go::without_comments(&text));
    if !user_go::assigned_in(&rest).is_empty() {
        return Ok(Dotenv::Unread(names));
    }
    set.retain(|(name, _)| user_go::NAMES.contains(&name.as_str()));
    Ok(Dotenv::Plain(set))
}

/// A variable as the user has it, without what `mise activate` or `mise exec` set.
fn user_var(name: &str) -> Option<OsString> {
    let value = PRISTINE_ENV.get(name).map(OsString::from);
    // That has only text. The caller refuses anything else.
    value.or_else(|| std::env::var_os(name).filter(|value| value.to_str().is_none()))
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
        Origin::User => "Your own Go settings, which a project or a shell replaced here,".into(),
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
        Origin::User => String::new(),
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
        (
            "src/cli/bootstrap/pull.rs",
            1,
            "the preview uses the root service's home and Go settings",
        ),
        // These start no mise.
        (
            "crates/mise-util/src/github_relay/unix/paired.rs",
            1,
            "an isolated Git clone without checkout, hooks or user config",
        ),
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
            "src/backend/nix_backend/flake/develop/layer.rs",
            1,
            "a system tool",
        ),
        (
            "src/backend/nix_backend/flake/run/cleanup.rs",
            1,
            "a system tool",
        ),
        (
            "src/backend/nix_backend/flake/runtime/sandboxed_macos.rs",
            1,
            "a system tool",
        ),
        ("src/cli/nix/witness.rs", 1, "mise itself, which only waits"),
    ];

    /// A variable that decides which configs load can hide one that keeps modules private.
    #[test]
    fn every_variable_that_chooses_configs_is_known() {
        use mise_settings::SETTINGS_META;
        // Only read before the configs, or about something else.
        let others = [
            "MISE_DEBUG",
            "MISE_SWIFT_PLATFORM",
            "MISE_SHELL",
            "MISE_SELF_UPDATE_AVAILABLE",
            // Where a MISE_ENV came from, which is known itself.
            "__MISE_ENV_GIVEN",
            "__MISE_ENV_SELECTED",
        ];
        let settings = (SETTINGS_META.values())
            .filter(|meta| meta.rc || meta.env_only)
            .filter_map(|meta| meta.env);
        let name = regex::Regex::new(r#""((?:__)?MISE_[A-Z_]+|XDG_[A-Z_]+)""#).unwrap();
        // The folders, among many other variables.
        let folder = regex::Regex::new(r"(?s)static \w*(?:CONFIG|STATE)\w*: .*?;\r?\n").unwrap();
        let folders: String = (folder.find_iter(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/crates/mise-util/src/env.rs"
        ))))
        .map(|found| found.as_str())
        .collect();
        let sources = [
            &folders,
            include_str!("../../../../../env.rs"),
            include_str!("../../../../../config/miserc.rs"),
            include_str!("../../../../../config/discovery.rs"),
            include_str!("../../../../../config/filenames.rs"),
            include_str!("../../../../../config/global_config.rs"),
        ];
        let read = (sources.iter()).flat_map(|text| {
            let code = text.split("\n#[cfg(test)]\nmod ").next().unwrap();
            name.captures_iter(code)
                .map(|found| found.get(1).unwrap().as_str())
        });
        let found: BTreeSet<_> = settings.chain(read).collect();
        for name in ["MISE_ENV_CONF_D", "MISE_SYSTEM_DIR", "XDG_CONFIG_HOME"] {
            assert!(found.contains(name), "{name}");
        }
        let missing: Vec<_> = (found.into_iter())
            .filter(|name| !user_go::CONFIGS.contains(name) && !others.contains(name))
            .collect();
        assert!(
            missing.is_empty(),
            "add {missing:?} to user_go::CONFIGS, or to `others` if they can't hide a config"
        );
    }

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
