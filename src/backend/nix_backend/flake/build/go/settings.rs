//! Which Go modules of a flake may be public. Several places can have Go settings, and each of
//! them has to allow a module: with Go's own precedence a project could turn off what the user
//! keeps private.
use super::super::super::dirs;
use crate::config::Config;
use crate::config::env_directive::EnvResults;
use crate::env::PRISTINE_ENV;
use jdix_nix_build::{BuildError, GoProxyRequest, GoRefusal, GoSettings, PublicGoProxy};
use jdx_err::{Result, WrapErr, bail};
use mise_config::env::EnvDirective;
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;

/// What decides whether a module is private.
const NAMES: [&str; 4] = ["GOPROXY", "GOPRIVATE", "GONOPROXY", "GOENV"];

/// Where Go settings come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Origin {
    /// The environment that the user started mise in, and the file of `go env -w`.
    User,
    /// The user's own mise config, on top of that.
    UserConfig,
    /// The mise config of the project, on top of both.
    Project,
}

/// All settings that decide about the modules of the flake in the folder `flake`. The values
/// that the flake itself sets don't count.
///
/// This runs on a blocking thread, as builds do. It can run scripts that `[env]` names.
pub(super) fn of_flake(config: &Arc<Config>, flake: &Path) -> Result<Vec<(Origin, GoSettings)>> {
    let mut all = vec![(Origin::User, GoSettings::from_vars(user_var)?)];
    let views = tokio::runtime::Handle::current().block_on(async {
        // Without the project's config, which could unset what this has.
        let own = config.seen_from_root_strict(&dirs::CONFIG, None).await;
        let own = own.wrap_err("reading your mise config")?;
        let mut views = vec![(Origin::UserConfig, own), (Origin::Project, config.clone())];
        // The command can name a flake of another project.
        let here = dirs::CWD.as_deref().and_then(|dir| dir.canonicalize().ok());
        if !here.is_some_and(|dir| dir.starts_with(flake)) {
            let there = config.seen_from_root_strict(flake, None).await;
            let there = there.wrap_err("reading the mise config of the flake's project")?;
            views.push((Origin::Project, there));
        }
        for (_, view) in &views {
            view.env_results().await?;
        }
        jdx_err::Ok(views)
    })?;
    for (origin, view) in views {
        refuse_late_values(&view)?;
        let env = view.env_results_cached();
        let settings = GoSettings::from_vars(|name| match env {
            Some(env) => config_var(env, name),
            None => user_var(name),
        })?;
        all.push((origin, settings));
    }
    Ok(all)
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

/// Values with `tools = true` need the tools, which a build doesn't wait for.
fn refuse_late_values(config: &Config) -> Result<()> {
    for (path, file) in &config.config_files {
        for entry in file.env_entries()? {
            let (EnvDirective::Val(name, _, options) | EnvDirective::Default(name, _, options)) =
                &entry
            else {
                continue;
            };
            if options.tools && NAMES.contains(&name.as_str()) {
                bail!(
                    "{name} in {} has `tools = true`, which mise can't use here",
                    crate::file::display_path(path)
                );
            }
        }
    }
    Ok(())
}

/// The modules that all of these settings allow. It fails if one that is needed is private, or
/// if any of them has another proxy.
pub(super) fn approve(
    all: &[(Origin, GoSettings)],
    requests: &[GoProxyRequest],
) -> Result<PublicGoProxy, BuildError> {
    let mut allowed = PublicGoProxy::for_requests(requests);
    for (origin, settings) in all {
        let these = settings
            .approve(requests, |_, _| false)
            .map_err(|refusal| BuildError::Unsupported(explain(&refusal, *origin)))?;
        let these: BTreeSet<_> = these.modules().collect();
        let both = allowed.modules().filter(|module| these.contains(module));
        allowed = PublicGoProxy::new(both)?;
    }
    Ok(allowed)
}

/// Why Go settings stop a build, and what the user can do.
fn explain(refusal: &GoRefusal, origin: Origin) -> String {
    let place = match origin {
        Origin::User => "",
        Origin::UserConfig => " in your mise config",
        Origin::Project => " in the project's mise config",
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
