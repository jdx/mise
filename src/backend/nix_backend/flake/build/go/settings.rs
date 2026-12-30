//! Which Go modules of a flake may be public. Several places can have Go settings, and each of
//! them has to allow a module: with Go's own precedence a project could turn off what the user
//! keeps private, and a folder what its project does.
use super::super::super::dirs;
use crate::config::config_file::ConfigFile;
use crate::config::env_directive::EnvResults;
use crate::config::{Config, Settings, SettingsExt, is_global_config};
use crate::env::PRISTINE_ENV;
use crate::file::display_path;
use crate::user_go;
use jdix_nix_build::{BuildError, GoProxyRequest, GoRefusal, GoSettings, PublicGoProxy};
use jdx_err::{Result, WrapErr, bail};
use mise_config::env::EnvDirective;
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

/// Whether `GOPRIVATE` or `GONOPROXY` has any name.
fn has_private(var: impl Fn(&str) -> Option<OsString>) -> Result<bool> {
    let lists = GoSettings::from_vars(|name| match name {
        "GOPROXY" => Some("-".into()),
        name => var(name),
    })?;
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
    for env in user_go::replaced()? {
        all.push(Layer::new(Origin::Replaced, |name| {
            env.get(name).map(OsString::from)
        })?);
    }
    let views = tokio::runtime::Handle::current().block_on(views(config, flake))?;
    for (path, view) in views {
        let env = view.env_results_cached();
        all.push(Layer::new(Origin::Config(path), |name| match env {
            Some(env) => config_var(env, name),
            None => user_var(name),
        })?);
    }
    Ok(all)
}

/// The mise config of the user, of the current folder and of the flake: as each file leaves it,
/// and as a whole.
async fn views(config: &Arc<Config>, flake: &Path) -> Result<Vec<(PathBuf, Arc<Config>)>> {
    // The user's own without the project's, which could leave it out. The command can name a
    // flake of another project, or start in a folder of the flake with a config of its own.
    let mut dirs = vec![dirs::CONFIG.to_path_buf()];
    dirs.extend(dirs::CWD.as_deref().and_then(|dir| dir.canonicalize().ok()));
    if !dirs.iter().any(|dir| dir == flake) {
        dirs.push(flake.to_owned());
    }
    let no_env = Settings::no_env() || Settings::get().no_env.unwrap_or(false);
    let mut seen = BTreeSet::new();
    let mut views = vec![];
    for dir in dirs {
        let reading = || format!("reading the mise config of {}", display_path(&dir));
        let by_file = config
            .seen_by_each_file(&dir, |path, file| {
                let decides = decides(path, file, no_env)?;
                // Only the first folder has nothing but these.
                Ok(decides && (views.is_empty() || !is_global_config(path)))
            })
            .await
            .wrap_err_with(reading)?;
        views.extend(by_file.into_iter().filter(|(_, view)| {
            let files: Vec<_> = view.config_files.keys().cloned().collect();
            seen.insert(files)
        }));
        let whole = config.seen_from_root_strict(&dir, None).await;
        views.push((dir.clone(), whole.wrap_err_with(reading)?));
    }
    // As this command sees it, for example with a config that its options name.
    for (path, file) in &config.config_files {
        decides(path, file.as_ref(), no_env)?;
    }
    config.env_results().await?;
    let here = dirs::CWD.clone().unwrap_or_default();
    views.push((here, config.clone()));
    Ok(views)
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
        let (what, named) = match &entry {
            EnvDirective::Val(name, ..)
            | EnvDirective::Default(name, ..)
            | EnvDirective::Rm(name, _)
            | EnvDirective::Age { key: name, .. } => {
                if !user_go::NAMES.contains(&name.as_str()) {
                    continue;
                }
                (name.as_str(), true)
            }
            // They can set any variable.
            EnvDirective::File(..) | EnvDirective::FileGroup(..) => ("`_.file`", false),
            EnvDirective::Source(..) => ("`_.source`", false),
            EnvDirective::Module(..) => ("a plugin in `[env]`", false),
            // They set none of these.
            EnvDirective::Required(..)
            | EnvDirective::Path(..)
            | EnvDirective::PythonVenv { .. } => continue,
        };
        if entry.options().tools {
            bail!(
                "{what} in {} has `tools = true`, so mise doesn't know its Go settings before the \
                 tools are installed. Remove `tools = true` there",
                display_path(path)
            );
        }
        if no_env && named {
            bail!(
                "{what} in {} doesn't count while MISE_NO_ENV or the setting no_env is on",
                display_path(path)
            );
        }
        decides = true;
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
        Origin::User | Origin::Replaced => {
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
