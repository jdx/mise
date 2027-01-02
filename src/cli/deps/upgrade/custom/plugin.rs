//! Run each hook in a child with the same working directory, stdin and
//! credential filtering as project scripts. Lua and its child commands
//! must never inherit the publisher's environment or process directory.
use std::path::Path;

use jdx_err::{Result, WrapErr, bail};

use super::DepsCommand;
use crate::config::SettingsExt;

const ARG: &str = "__mise-deps-upgrade";

fn validate_name(name: &str) -> Result<()> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        bail!("expected an installed plugin name, got {name:?}");
    }
    Ok(())
}

pub(super) fn command(name: &str, phase: &str, root: &Path) -> Result<DepsCommand> {
    validate_name(name)?;
    Ok(DepsCommand {
        inline: false,
        program: std::env::current_exe()?
            .into_os_string()
            .into_string()
            .map_err(|_| jdx_err::err!("mise executable path is not UTF-8"))?,
        args: vec![ARG.into(), name.into(), phase.into()],
        env: Default::default(),
        env_remove: Default::default(),
        cwd: Some(root.to_owned()),
        description: format!("plugin {name} upgrade {phase}"),
    })
}

pub(in crate::cli) async fn try_upgrade_hook(args: &[String]) -> Option<Result<()>> {
    let [_, arg, name, phase] = args else {
        return None;
    };
    if arg != ARG {
        return None;
    }
    Some(run(name, phase).await)
}

async fn run(name: &str, phase: &str) -> Result<()> {
    // Load operator settings only, before the logger and Lua HTTP callbacks.
    // The working directory contains untrusted copies of project files.
    crate::config::Settings::init_upgrade_hook()?;
    crate::logger::init();
    validate_name(name)?;
    crate::config::Settings::ensure_not_safe("dependency upgrade plugins")?;
    let dir = crate::plugins::system_plugins::resolve(name, &crate::dirs::PLUGINS);
    if !dir.join("metadata.lua").is_file() {
        bail!("dependency upgrade plugin {name:?} is not installed");
    }
    let mut vfox = vfox::Vfox::new();
    vfox.plugin_dir = dir.parent().expect("installed plugin directory").to_owned();
    vfox.set_url_rewriter(crate::http::apply_url_replacements);
    vfox.set_http_headers_resolver(crate::http::rewritten_request_netrc_headers);
    let plugin = vfox
        .get_sdk(
            dir.file_name()
                .and_then(|s| s.to_str())
                .ok_or_else(|| jdx_err::err!("invalid plugin directory for {name}"))?,
        )
        .wrap_err_with(|| format!("loading dependency upgrade plugin {name}"))?;
    // Resolve credentials by API host, as for normal vfox plugins. In PR
    // mode the runner also disables lookups from credential stores.
    let anonymous = std::env::var_os("MISE_DEPS_ANONYMOUS").is_some();
    plugin.set_github_token_resolver(std::sync::Arc::new(move |host: &str| {
        if anonymous {
            None
        } else {
            crate::github::resolve_token(host).map(|(token, _)| token)
        }
    }))?;
    let input = serde_json::from_reader(std::io::stdin().lock())?;
    match phase {
        "plan" => {
            let changes = plugin.deps_upgrade_plan(input).await?;
            let path = std::env::var_os("MISE_DEPS_PLAN_OUTPUT")
                .ok_or_else(|| jdx_err::err!("missing upgrade result path"))?;
            serde_json::to_writer(std::fs::File::create_new(path)?, &changes)?;
        }
        "apply" => plugin.deps_upgrade_apply(input).await?,
        _ => bail!("unknown dependency upgrade hook {phase:?}"),
    }
    Ok(())
}
