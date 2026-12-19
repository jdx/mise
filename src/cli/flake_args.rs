//! `--flake`, `--no-flake` and `--hook`: select a flake development shell as
//! one layer of a command's environment. See [crate::toolset::FlakeEnv] for
//! where the layer goes.
use crate::config::Config;
use eyre::Result;
use std::sync::Arc;

#[derive(Debug, Default, Clone, usage_rs::Args)]
pub(crate) struct FlakeArgs {
    /// [experimental] Add a local flake's development shell to the environment
    ///
    /// FLAKE is a local directory with an optional #name, as for `mise flake
    /// develop`. Without a value, the nearest flake's default shell. Its
    /// stdenv setup runs once in a sandbox, and what it exports becomes a
    /// layer above the inherited environment and tools from global or parent
    /// configs, and below this project's tools and every [env]. The shell
    /// hook does not run unless --hook is given.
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
    /// The hook is project code. It runs with your permissions, files and
    /// network, in bash, and what it exports reaches the command.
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
                nix_flake::approve_hook(layer.env.root(), &layer.attribute, hook)?;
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

/// Put the layer's environment into `ts`, between its outer and project tools.
pub(crate) fn apply(layer: &FlakeLayer, ts: &mut crate::toolset::Toolset) {
    ts.flake = Some(env(layer));
}

/// Run the shell hook in bash on the host, with stdenv's functions defined,
/// set `above` (what the layers above the shell set) again, then replace
/// bash with `argv`, in the complete environment `env`. mise waits for the command, keeping
/// the layer's inputs in place, and exits with its status.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) async fn run_with_hook(
    layer: &FlakeLayer,
    hook: &str,
    argv: Vec<std::ffi::OsString>,
    env: std::collections::BTreeMap<std::ffi::OsString, std::ffi::OsString>,
    above: std::collections::BTreeMap<std::ffi::OsString, std::ffi::OsString>,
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
    // The terminal's interrupt goes to the command. mise outlives it, so
    // the inputs stay in place until it exits.
    crate::ui::ctrlc::exit_on_ctrl_c(false);
    let status = tokio::task::spawn_blocking(move || command.status()).await??;
    drop(runtime);
    super::flake::exit_status(status)
}
