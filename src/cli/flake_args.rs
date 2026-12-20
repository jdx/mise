//! `--flake`, `--no-flake` and `--hook`: select a flake development shell as
//! the top layer of a command's environment. See [crate::toolset::FlakeEnv].
use crate::config::Config;
use eyre::Result;
use std::sync::Arc;

#[derive(Debug, Default, Clone, usage_rs::Args)]
pub(crate) struct FlakeArgs {
    /// [experimental] Add a local flake's development shell to the environment
    ///
    /// FLAKE is a local directory with an optional #name, as for `mise flake
    /// develop`. Without a value, the nearest flake's default shell. Its
    /// stdenv setup runs once in a sandbox, and what it exports becomes the
    /// top layer of the environment: its variables win over every tool,
    /// [env] and task variable, and its PATH entries come first. The shell
    /// hook does not run unless `mise x` is given --hook.
    #[usage(
        long,
        value_name = "FLAKE",
        num_args = 0..=1,
        require_equals = true,
        default_missing = ".",
        verbatim_doc_comment
    )]
    pub flake: Option<String>,

    /// Run without a flake development shell
    #[usage(long, conflicts = "flake")]
    pub no_flake: bool,

    /// [experimental] Run the flake shell's hook on the host before the command
    ///
    /// Only `mise x` runs the hook. For tasks, use
    /// `mise x --flake --hook -- mise run TASK`, which runs them
    /// inside the shell, below the project's tools and [env]. The hook is
    /// project code. It runs with your permissions, files and network, in
    /// bash, after you approve its exact text, and what it exports
    /// reaches the command.
    #[usage(long, requires = ["flake"], verbatim_doc_comment)]
    pub hook: bool,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use crate::backend::nix_flake::FlakeLayer;

/// No flake layer is available off Unix.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) enum FlakeLayer {}

impl FlakeArgs {
    /// The selected flake, if any.
    pub(crate) fn selected(&self) -> Option<&str> {
        if self.no_flake {
            return None;
        }
        self.flake.as_deref()
    }

    /// Evaluate the selected shell, realize its inputs and capture its
    /// environment. An untrusted flake prompts on a terminal.
    pub(crate) async fn prepare(&self, config: &Arc<Config>) -> Result<Option<FlakeLayer>> {
        let Some(reference) = self.selected() else {
            return Ok(None);
        };
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            use crate::backend::nix_flake;
            let request = nix_flake::Request {
                reference: reference.to_string(),
                large_eval: false,
                build_import: Vec::new(),
                downloads: nix_flake::local_builds_enabled(false),
                prompt_trust: true,
            };
            let layer = nix_flake::prepare_layer(config.clone(), request, self.hook).await?;
            if self.hook
                && let Some(hook) = layer.hook.as_deref()
            {
                nix_flake::approve_hook(
                    &layer.dir,
                    &layer.attribute,
                    hook,
                    &layer.functions,
                    &nix_flake::code_bearing(&layer.env.variables),
                )?;
            }
            Ok(Some(layer))
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (config, reference);
            eyre::bail!("--flake requires Linux or macOS")
        }
    }
}

/// The layer's environment, for a toolset's [crate::toolset::Toolset::flake].
pub(crate) fn env(layer: &FlakeLayer) -> Arc<crate::toolset::FlakeEnv> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        layer.env.clone()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    match *layer {}
}

/// Put the layer's environment into `ts`, above everything else in it.
pub(crate) fn apply(layer: &FlakeLayer, ts: &mut crate::toolset::Toolset) {
    ts.flake = Some(env(layer));
}

/// Run the shell hook in bash on the host, with stdenv's functions defined,
/// then replace bash with `argv`, in the complete environment `env`. The
/// shell is the top layer, so nothing else is set again after its hook. As
/// for mise's own hooks, a `mise run` the hook starts refuses task secrets;
/// the command after it keeps its own, unless a launcher outside mise
/// already refused them. mise
/// waits for the command and exits with its status. The command inherits
/// the inputs' lock too, so they stay in place should mise exit first.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) async fn run_with_hook(
    layer: &FlakeLayer,
    hook: &str,
    argv: Vec<std::ffi::OsString>,
    env: std::collections::BTreeMap<std::ffi::OsString, std::ffi::OsString>,
) -> Result<()> {
    use mise_pkg_nix_build::{DevShellLaunch, DevShellProgram};
    use std::os::unix::fs::PermissionsExt;
    let cwd = crate::dirs::CWD.clone().unwrap_or_default();
    // The shell's own bash comes first on its PATH.
    let bash = which::which_in("bash", env.get(std::ffi::OsStr::new("PATH")), &cwd)
        .unwrap_or_else(|_| "/bin/bash".into());
    let runtime = tempfile::Builder::new()
        .prefix("mise-flake-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let mut env = env;
    let mut above = std::collections::BTreeMap::new();
    let marker = std::ffi::OsStr::new(crate::secrets::DENIED_MARKER);
    if env.get(marker).is_none_or(|value| value.is_empty()) {
        env.insert(
            marker.into(),
            crate::secrets::SecretsDenied::FlakeHook.marker().into(),
        );
        // Empty is unmarked: set again after the hook, for the command.
        above.insert(marker.into(), std::ffi::OsString::new());
    }
    let launch = DevShellLaunch {
        env: &env,
        bash: &bash,
        hook: Some(hook),
        functions: &layer.functions,
        above: &above,
        record: false,
        runtime: runtime.path(),
    };
    let mut command = launch.command(DevShellProgram::Command(&argv))?;
    debug!(
        "running the {} hook in {} before {:?}",
        layer.attribute,
        bash.display(),
        argv
    );
    layer.share_with_children()?;
    // mise outlives the command, so the inputs stay in place until it exits.
    let status =
        tokio::task::spawn_blocking(move || super::flake::supervise(&mut command)).await???;
    drop(runtime);
    super::flake::exit_status(status)
}
