//! Run each hook in a child with the same working directory, stdin and
//! credential filtering as project scripts. Lua and its child commands
//! must never inherit the publisher's environment or process directory.
use std::path::Path;

use eyre::{Result, WrapErr, bail};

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
            .map_err(|_| eyre::eyre!("mise executable path is not UTF-8"))?,
        args: vec![ARG.into(), name.into(), phase.into()],
        env: Default::default(),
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
    validate_name(name)?;
    crate::config::Settings::ensure_not_safe("dependency upgrade plugins")?;
    let dir = crate::plugins::system_plugins::resolve(name, &crate::dirs::PLUGINS);
    if !dir.join("metadata.lua").is_file() {
        bail!("dependency upgrade plugin {name:?} is not installed");
    }
    let plugin = vfox::Plugin::from_dir(&dir)
        .wrap_err_with(|| format!("loading dependency upgrade plugin {name}"))?;
    let input = serde_json::from_reader(std::io::stdin().lock())?;
    match phase {
        "plan" => {
            let changes = plugin.deps_upgrade_plan(input).await?;
            serde_json::to_writer(std::io::stdout().lock(), &changes)?;
        }
        "apply" => plugin.deps_upgrade_apply(input).await?,
        _ => bail!("unknown dependency upgrade hook {phase:?}"),
    }
    Ok(())
}
