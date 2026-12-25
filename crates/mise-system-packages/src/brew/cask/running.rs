use super::*;

/// Whether any process runs an executable inside `app`. Reads `ps -axo comm=`,
/// which reports each executable path as launched, so helpers nested under
/// `Contents/Frameworks` count. App extensions do not: see
/// [`app_has_live_process`]. An installed app counts as running when the
/// processes cannot be listed, since replacing a running app breaks it.
#[cfg(target_os = "macos")]
pub(super) fn app_is_running(app: &Path) -> bool {
    use std::process::{Command, Stdio};

    let error = match Command::new("ps")
        .args(["-axo", "comm="])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        Ok(output) if output.status.success() => {
            return app_has_live_process(app, &output.stdout);
        }
        Ok(output) => format!("ps exited with {}", output.status),
        Err(err) => format!("{err:#}"),
    };
    let installed = app.try_exists().unwrap_or(true);
    if installed {
        warn!(
            "brew-cask: could not list processes ({error}), so {} counts as running",
            app.display()
        );
    }
    installed
}

#[cfg(not(target_os = "macos"))]
pub(super) fn app_is_running(_app: &Path) -> bool {
    false
}

/// Matches one executable path per line against `app` by path component, so
/// `Foo.app` does not claim `Foo.app 2`. Lines that are not UTF-8 are ignored.
///
/// A process inside an app extension (a `.appex` bundle, usually under
/// `Contents/PlugIns`) is not the app running. macOS starts and stops
/// extensions on its own, for example a notification service extension that
/// handles pushes while the app is closed, so counting them would hold back
/// an `auto_updates` cask indefinitely.
#[cfg(any(target_os = "macos", test))]
pub(super) fn app_has_live_process(app: &Path, ps_output: &[u8]) -> bool {
    ps_output
        .split(|byte| *byte == b'\n')
        .filter_map(|line| std::str::from_utf8(line.trim_ascii()).ok())
        .filter(|line| !line.is_empty())
        .filter_map(|line| Path::new(line).strip_prefix(app).ok())
        .any(|inside| !inside.components().any(is_app_extension))
}

#[cfg(any(target_os = "macos", test))]
fn is_app_extension(component: std::path::Component<'_>) -> bool {
    Path::new(component.as_os_str())
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("appex"))
}
