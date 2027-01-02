mod packslip;

use crate::github::GithubAsset as ReleaseAsset;
use console::style;
#[cfg(windows)]
use indoc::formatdoc;
use jdx_err::Result;
use jdx_err::bail;

use crate::cli::version::SelfUpdateSource;
use crate::config::{Settings, SettingsExt};
use crate::env;
#[cfg(windows)]
use crate::file::MAX_PATH;
use crate::platform::{ARCH, OS};
use std::ffi::OsStr;
#[cfg(windows)]
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const AUTO_UPDATE_REEXEC_ENV: &str = "__MISE_AUTO_UPDATE_REEXEC";

// Ceilings for what self-update reads from the release host before any
// signature is checked, so that host cannot fill memory or the temp directory.
// A release archive of mise is a few tens of MiB.
const MAX_RELEASE_BYTES: usize = 16 * 1024 * 1024;
const MAX_PACKSLIP_BYTES: usize = 4 * 1024 * 1024;
const MAX_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;

fn release_archive_name(version: &str, os: &str, arch: &str, build_target: &str) -> String {
    // Rust reports every 32-bit ARM target as `arm`, but our releases use `armv7`.
    // Preserve the build's ARM variant rather than upgrading an unsupported ARM CPU to v7.
    let arch = if arch == "arm" {
        build_target.split('-').next().unwrap_or(arch)
    } else {
        arch
    };
    let libc = if build_target.contains("-musl") {
        "-musl"
    } else {
        ""
    };
    let extension = if os == "windows" { "zip" } else { "tar.gz" };
    format!("mise-{version}-{os}-{arch}{libc}.{extension}")
}

fn release_archive_asset(assets: &[ReleaseAsset], archive_name: &str) -> Option<ReleaseAsset> {
    // The default matcher falls back to architecture/OS substrings when the requested
    // archive is missing, which can select a raw binary or another architecture.
    assets
        .iter()
        .find(|asset| asset.name == archive_name)
        .cloned()
}

pub(crate) use crate::upgrade_hint::{upgrade_instructions_or_hint, upgrade_instructions_text};

/// Checks for and installs an update before an eligible interactive command.
/// Failures are deliberately non-fatal so the requested command still runs.
pub(crate) async fn maybe_auto_update(
    args: &[String],
    original_cwd: Option<&std::path::Path>,
    command_eligible: bool,
) -> Result<()> {
    let Ok(settings) = Settings::try_get() else {
        return Ok(());
    };
    if !auto_update_eligible(AutoUpdateContext {
        enabled: settings.self_update.auto.is_on(),
        offline: settings.offline(),
        prefer_offline: settings.prefer_offline(),
        ci: settings.ci || *mise_util::env::IS_CI,
        attended: console::user_attended_stderr(),
        already_reexecuted: env::var_os(AUTO_UPDATE_REEXEC_ENV).is_some(),
        self_update_available: SelfUpdate::is_available(),
        command_eligible,
    }) {
        return Ok(());
    }

    let lock_path = crate::dirs::CACHE.join("auto-update");
    let update_lock = match crate::lock_file::LockFile::new(&lock_path).try_lock() {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            debug!("skipping auto-update because another mise process is updating");
            return Ok(());
        }
        Err(err) => {
            debug!("automatic mise update could not acquire its lock: {err:#}");
            return Ok(());
        }
    };
    let last_check_path = crate::dirs::CACHE.join("auto-update-last-check");
    let check_duration = match settings.self_update_check_duration() {
        Ok(duration) => duration,
        Err(err) => {
            debug!("automatic mise update has an invalid check duration: {err:#}");
            return Ok(());
        }
    };
    if !auto_update_check_due(&last_check_path, check_duration) {
        return Ok(());
    }
    if let Err(err) = crate::file::write(&last_check_path, "") {
        debug!("automatic mise update could not record its check: {err:#}");
        return Ok(());
    }
    // The marker above is the auto-update throttle. Bypass the separate shared
    // version cache so a shorter-lived `mise version` lookup cannot make this
    // due check accept stale data and advance the marker for another interval.
    let version = match crate::cli::version::lookup_new_version(Duration::ZERO).await {
        Some(Some(version)) => version,
        // Up to date: a mise update that failed before is no longer in the way.
        Some(None) => {
            crate::tool_update::record_result(crate::tool_update::SELF_UPDATE_ID, &Ok(()));
            return Ok(());
        }
        // A failed lookup says nothing about an earlier failed update.
        None => return Ok(()),
    };

    let update = SelfUpdate {
        version: Some(version),
        force: false,
        yes: true,
        no_plugins: true,
        minimum_release_age: None,
    };
    if let Err(err) = update.run_with_age_policy(true).await {
        debug!("automatic mise update failed: {err:#}");
        return Ok(());
    }
    // A failed update recorded for `tool_update.self_update_first` is over.
    crate::tool_update::record_result(crate::tool_update::SELF_UPDATE_ID, &Ok(()));
    drop(update_lock);
    reexec(args, original_cwd)
}

/// Updates mise to the newest release, failing if it can't.
pub(crate) async fn update_now() -> Result<()> {
    SelfUpdate {
        version: None,
        force: false,
        yes: true,
        no_plugins: false,
        minimum_release_age: None,
    }
    .run()
    .await
}

/// Updates mise before an automatic tool update when
/// `tool_update.self_update_first` is on, so the tools update with the new
/// binary. Unlike [`maybe_auto_update`] it never re-executes and reports a
/// failed update, so the caller can skip the tools. Returns whether mise was
/// updated, in which case this process still runs the old code and the caller
/// must continue in a new one.
///
/// A failed update is recorded for `mise doctor` and stays in force until a
/// later check succeeds, so every tool in the interval is skipped, not just
/// the first.
pub(crate) async fn update_before_tools() -> Result<bool> {
    use crate::tool_update::{
        SELF_UPDATE_ID, record_result, recorded_failure, recorded_failure_age,
    };

    let settings = Settings::get();
    if !settings.tool_update.self_update_first
        || !settings.self_update.auto.is_on()
        || settings.offline()
        || settings.prefer_offline()
        || settings.ci
        || *mise_util::env::IS_CI
        || !SelfUpdate::is_available()
    {
        return Ok(false);
    }
    let lock_path = crate::dirs::CACHE.join("auto-update");
    let Some(_lock) = crate::lock_file::LockFile::new(&lock_path).try_lock()? else {
        // The tools must not update under a mise that is being replaced.
        bail!("another mise process is updating mise; skipping the tool updates this time");
    };
    let last_check_path = crate::dirs::CACHE.join("auto-update-last-check");
    let check_duration = settings.self_update_check_duration()?;
    // A check made after the failure that did not clear it (an interactive one
    // whose lookup failed) leaves the failure out of date: check again now
    // instead of skipping the tools until the interval is up.
    let failure_outdated = recorded_failure_age(SELF_UPDATE_ID)
        .zip(crate::file::modified_duration(&last_check_path).ok())
        .is_some_and(|(failure, check)| failure > check);
    if !failure_outdated && !auto_update_check_due(&last_check_path, check_duration) {
        return match recorded_failure(SELF_UPDATE_ID) {
            Some(failure) => bail!("{}", failure.error),
            None => Ok(false),
        };
    }
    let result = async {
        // A failed lookup leaves the check due, so the next pass tries again,
        // and skips the tools meanwhile: they are not updated under a mise
        // that was never checked.
        let Some(version) = crate::cli::version::lookup_new_version(Duration::ZERO).await else {
            bail!("could not check for a new mise release");
        };
        crate::file::write(&last_check_path, "")?;
        let Some(version) = version else {
            return Ok(false);
        };
        let update = SelfUpdate {
            version: Some(version),
            force: false,
            yes: true,
            no_plugins: true,
            minimum_release_age: None,
        };
        update.run_with_age_policy(true).await?;
        Ok(true)
    }
    .await
    .map_err(|err: jdx_err::Report| {
        jdx_err::err!("updating mise before the tools failed: {err:#}")
    });
    record_result(
        SELF_UPDATE_ID,
        &result
            .as_ref()
            .map(|_| ())
            .map_err(|e| jdx_err::err!("{e:#}")),
    );
    result
}

/// Returns whether the automatic-update attempt marker has expired.
fn auto_update_check_due(path: &std::path::Path, duration: Duration) -> bool {
    crate::file::modified_duration(path).map_or(true, |age| age >= duration)
}

/// Runtime conditions that gate automatic updates.
#[derive(Clone, Copy)]
struct AutoUpdateContext {
    enabled: bool,
    offline: bool,
    prefer_offline: bool,
    ci: bool,
    attended: bool,
    already_reexecuted: bool,
    self_update_available: bool,
    command_eligible: bool,
}

/// Applies the automatic-update safety policy without side effects.
fn auto_update_eligible(context: AutoUpdateContext) -> bool {
    context.enabled
        && !context.offline
        && !context.prefer_offline
        && !context.ci
        && context.attended
        && !context.already_reexecuted
        && context.self_update_available
        && context.command_eligible
}

/// Builds the replacement process with the original arguments, directory, and
/// a recursion guard shared by every platform-specific re-exec path.
fn build_reexec_command<I, S>(args: I, original_cwd: Option<&std::path::Path>) -> Command
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut command = Command::new(&*env::MISE_BIN);
    command.args(args).env(AUTO_UPDATE_REEXEC_ENV, "1");
    if let Some(cwd) = original_cwd {
        command.current_dir(cwd);
    }
    command
}

#[cfg(unix)]
fn reexec(_args: &[String], original_cwd: Option<&std::path::Path>) -> Result<()> {
    use std::os::unix::process::CommandExt;

    let mut command = build_reexec_command(std::env::args_os().skip(1), original_cwd);
    // `exec()` runs no destructors, so the guard in `main` would never delete them.
    crate::http::release_invocation_downloads();
    let err = command.exec();
    warn!("mise was updated but could not re-execute the command: {err}");
    Ok(())
}

#[cfg(windows)]
fn reexec(_args: &[String], original_cwd: Option<&std::path::Path>) -> Result<()> {
    let mut command = build_reexec_command(std::env::args_os().skip(1), original_cwd);
    let status = command.status()?;
    Err(crate::request_exit(status.code().unwrap_or(1)))
}

#[cfg(not(any(unix, windows)))]
fn reexec(args: &[String], original_cwd: Option<&std::path::Path>) -> Result<()> {
    let mut command = build_reexec_command(&args[1..], original_cwd);
    let status = command.status()?;
    Err(crate::request_exit(status.code().unwrap_or(1)))
}

/// Update mise itself
///
/// Installs the newest stable release, or VERSION, from GitHub Releases and
/// verifies its signature before replacing the running binary. Without VERSION,
/// releases younger than the minimum release age are skipped: the
/// `self_update.minimum_release_age` setting, then `minimum_release_age`, else
/// 24h. Installed plugins are updated too unless you pass `--no-plugins`. Set
/// `self_update.auto` to update automatically.
///
/// If a package manager such as Homebrew or apt installed mise, update it with
/// that package manager instead: https://mise.jdx.dev/installing-mise.html#updating
/// Packagers can disable this command: https://mise.jdx.dev/packaging.html
#[derive(Debug, Default, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example(
        r###"mise self-update"###,
        help = "Update to the newest eligible release"
    ),
    example(
        r###"mise self-update 2026.10.4"###,
        help = "Install a specific release"
    ),
    example(
        r###"mise self-update -y --no-plugins"###,
        help = "Update without prompting or touching plugins"
    )
)]
pub(crate) struct SelfUpdate {
    /// Update to a specific version, skipping the minimum release age
    version: Option<String>,

    /// Minimum release age for this update, such as 7d
    ///
    /// Defaults to the self_update.minimum_release_age setting, then the
    /// minimum_release_age setting, else 24h.
    #[usage(long)]
    minimum_release_age: Option<String>,

    /// Update even if already up to date
    ///
    /// Also updates when the package that installed mise has disabled
    /// self-update.
    #[usage(long, short)]
    force: bool,

    /// Skip confirmation prompt
    #[usage(long, short)]
    yes: bool,

    /// Do not update installed plugins
    #[usage(long)]
    no_plugins: bool,
}

/// Whether replacing the running binary would destroy the install with `TEMP` set to `tmp`.
///
/// `self-replace` renames the running mise.exe out of its install directory *first*, then
/// launches a copy of it from `TEMP` to finish the swap. When that copy's path exceeds
/// `MAX_PATH` the launch fails — `CreateProcess` has no `\\?\` escape hatch the way the file
/// APIs do — and nothing puts mise back: the install directory is left empty and the binary is
/// stranded in `TEMP` under a generated name. The crate declares executable paths that long out
/// of scope (self-replace-1.5.0/src/windows.rs, in `self_delete_on_init`), so the only place to
/// stop this is before it starts.
#[cfg(windows)]
fn temp_dir_breaks_self_replace(tmp: &std::path::Path, exe_stem: Option<&str>) -> bool {
    helper_path_len(tmp, exe_stem) >= MAX_PATH
}

/// Length in UTF-16 code units of the helper's full path. MAX_PATH counts UTF-16 code units
/// and includes the terminating NUL, so a total of exactly MAX_PATH is already one too many.
/// `OsStr::len()` would be the wrong unit: it counts WTF-8 bytes.
#[cfg(windows)]
fn helper_path_len(tmp: &std::path::Path, exe_stem: Option<&str>) -> usize {
    use std::os::windows::ffi::OsStrExt;

    // `Path::join` only inserts a separator when there is not one already, and Windows'
    // `temp_dir()` always comes back with a trailing backslash.
    let separator = usize::from(!ends_with_separator(tmp));
    tmp.as_os_str().encode_wide().count() + separator + helper_name_len(exe_stem)
}

/// Length in UTF-16 code units of the name `self-replace` generates for the helper:
/// `.` + the running executable's file stem + `.` + 32 random characters +
/// `.__selfdelete__.exe`, with the stem included only when it is valid UTF-8. Mirrors
/// `get_temp_executable_name` in self-replace-1.5.0/src/windows.rs. This is 57 for
/// `mise.exe` and longer whenever the binary has been renamed, so it cannot be a constant.
#[cfg(windows)]
fn helper_name_len(exe_stem: Option<&str>) -> usize {
    let suffix_len = env::SELF_REPLACE_SUFFIXES[0].len();

    // The stem is followed by a second `.`, and dropped entirely when it is not UTF-8.
    let stem = exe_stem.map_or(0, |s| s.encode_utf16().count() + 1);
    1 + stem + env::SELF_REPLACE_RANDOM_LEN + suffix_len
}

/// Delete the copies of mise that earlier updates left in `TEMP`.
///
/// `self-replace` moves the running binary aside and spawns a copy of it to delete the leftovers.
/// When that copy does not delete itself the deletion never happens and a **full copy of mise.exe**
/// stays in `TEMP` for good. Nothing else collects them: they are not under the cache, so
/// `mise cache clear` does not reach them, and their names mean nothing to anyone else.
///
/// A long `TEMP` is not the only trigger, though it was the one this was first written for
/// (measured at 199 and 201 characters, just under the length #12062 refuses outright). Measured
/// again on a `TEMP` of 31: a successful update leaves **both** copies — the `__relocated__`
/// original and the `__selfdelete__` helper — and neither is locked afterwards, so any later mise
/// can remove them. That is what this exists to do.
///
/// Best effort by design. A copy another mise is still using cannot be deleted on Windows, which is
/// the outcome we want, so failures are ignored rather than warned about.
#[cfg(windows)]
fn sweep_helper_orphans() {
    for (path, _) in helper_orphans() {
        match std::fs::remove_file(&path) {
            Ok(()) => debug!("removed stale self-update copy: {}", path.display()),
            Err(e) => trace!("could not remove {}: {e}", path.display()),
        }
    }
}

/// The copies an earlier update left in `TEMP`, with their sizes.
///
/// Shared with `mise doctor` so that "what counts as a leftover" has one definition rather than two
/// that can drift: the predicate stays [`env::is_self_replace_helper`], and this is only the walk.
/// A file whose size cannot be read is still reported, at 0 — it exists, which is the part that
/// matters, and the size is decoration.
#[cfg(windows)]
pub(crate) fn helper_orphans() -> Vec<(PathBuf, u64)> {
    let Some(stem) = current_exe_stem() else {
        return Vec::new();
    };
    helper_orphans_in(&std::env::temp_dir(), &stem)
}

#[cfg(windows)]
fn helper_orphans_in(dir: &std::path::Path, stem: &str) -> Vec<(PathBuf, u64)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| env::is_self_replace_helper(name, stem))
        })
        .map(|entry| {
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            (entry.path(), size)
        })
        .collect()
}

#[cfg(windows)]
fn ends_with_separator(path: &std::path::Path) -> bool {
    use std::os::windows::ffi::OsStrExt;

    path.as_os_str()
        .encode_wide()
        .last()
        .is_some_and(|c| c == u16::from(b'\\') || c == u16::from(b'/'))
}

/// The file stem `self-replace` would put in the helper's name: the running executable's.
#[cfg(windows)]
fn current_exe_stem() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    exe.file_stem().and_then(|s| s.to_str()).map(str::to_owned)
}

/// Put `new_binary` in place of the running mise.exe.
///
/// Antivirus briefly holds a binary that was just written or just started, so a step of
/// `self-replace` can fail with `ERROR_ACCESS_DENIED` (5) or `ERROR_SHARING_VIOLATION` (32) that
/// would succeed a moment later. Its first step renames the running mise.exe aside and nothing
/// after it puts the binary back, so trying again is only safe while mise.exe is still at its
/// path: then nothing has moved. A failure after the move has left no mise.exe at all, so the new
/// one is put there instead, which is what the update was about to leave there anyway.
#[cfg(windows)]
fn replace_running_binary(new_binary: &Path) -> Result<()> {
    let exe = std::env::current_exe()?.canonicalize()?;
    replace_binary_at(
        &exe,
        new_binary,
        || self_replace::self_replace(new_binary),
        &LOCK_RETRY_DELAYS,
    )
}

/// [`replace_running_binary`] with the swap and its delays passed in, so a test can make the swap
/// fail before or after it moves `exe` aside.
#[cfg(windows)]
fn replace_binary_at(
    exe: &Path,
    new_binary: &Path,
    swap: impl FnMut() -> std::io::Result<()>,
    delays: &[Duration],
) -> Result<()> {
    use jdx_err::WrapErr;

    let result = retry_while_locked(swap, || exe.exists(), delays);
    match result {
        Ok(()) => Ok(()),
        Err(err) if exe.exists() => Err(err.into()),
        Err(err) => {
            warn!(
                "replacing {} failed after moving it aside ({err}); copying the new binary there",
                exe.display()
            );
            install_binary_at(exe, new_binary, delays)
                .wrap_err_with(|| format!("failed to put the new mise at {}", exe.display()))
        }
    }
}

/// Copy `new_binary` beside `exe` and rename it into place, so `exe` never holds a partial copy.
///
/// The copy is a new file in the install directory, so it takes that directory's permissions.
/// Renaming `new_binary` itself out of `TEMP` would keep the ones of `TEMP`.
#[cfg(windows)]
fn install_binary_at(exe: &Path, new_binary: &Path, delays: &[Duration]) -> std::io::Result<()> {
    let staged = exe.with_file_name(format!(
        ".{}.{}.__install__.exe",
        exe.file_stem().and_then(|s| s.to_str()).unwrap_or("mise"),
        std::process::id()
    ));
    let result = retry_while_locked(|| fs::copy(new_binary, &staged), || true, delays)
        .and_then(|_| retry_while_locked(|| fs::rename(&staged, exe), || true, delays));
    if result.is_err() {
        let _ = fs::remove_file(&staged);
    }
    result
}

/// How long to wait before each retry of a step Windows refused with a transient lock: about six
/// seconds in all, which covers an antivirus scan of mise.exe.
#[cfg(windows)]
const LOCK_RETRY_DELAYS: [Duration; 6] = [
    Duration::from_millis(100),
    Duration::from_millis(200),
    Duration::from_millis(400),
    Duration::from_millis(800),
    Duration::from_millis(1600),
    Duration::from_millis(3200),
];

/// Run `op`, and again after each of `delays` while it fails with `ERROR_ACCESS_DENIED` (5) or
/// `ERROR_SHARING_VIOLATION` (32) and `can_retry` says running it again is safe.
#[cfg(windows)]
fn retry_while_locked<T>(
    mut op: impl FnMut() -> std::io::Result<T>,
    can_retry: impl Fn() -> bool,
    delays: &[Duration],
) -> std::io::Result<T> {
    let mut delays = delays.iter();
    loop {
        match op() {
            Err(err) if matches!(err.raw_os_error(), Some(5) | Some(32)) && can_retry() => {
                let Some(delay) = delays.next() else {
                    return Err(err);
                };
                debug!("{err}; retrying in {delay:?}");
                std::thread::sleep(*delay);
            }
            result => return result,
        }
    }
}

/// Refresh the installed plugins, best effort.
///
/// This runs after the binary has already been replaced, so a failure here says nothing about
/// whether the update worked. Propagating it made a successful update print `Updated mise to X`
/// and then exit non-zero, which reads as "the update failed" — on Windows that is a bad enough
/// misreading to send someone looking for a mise that is not broken. Warned about instead, the way
/// the two housekeeping steps above it already are.
///
/// The message names the step because the error often cannot. `duct` attaches the command only
/// when the child exits non-zero; a child that never starts comes back as the bare OS error, so an
/// `ACCESS_DENIED` from spawning the freshly written binary arrives as nothing but
/// "Access is denied. (os error 5)".
///
/// Takes the binary to run rather than reading [`env::MISE_BIN`] itself, so a test can drive the
/// failure without a real update.
fn update_plugins(bin: &std::path::Path) {
    if let Err(err) = cmd!(bin, "plugins", "update").run() {
        warn!("Failed to update plugins: {err}");
    }
}

/// Whether a failed write probe of the install directory means the update cannot proceed.
///
/// Only the errors that say "this user cannot write here" stop the update. Anything else -- a
/// directory that has gone missing, an exotic filesystem error -- is left to the update itself,
/// which is where the real operation and the error that describes it are.
fn write_probe_is_fatal(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
    )
}

/// Create and remove a file in `dir`, the way replacing the binary is about to.
fn probe_install_dir(dir: &Path) -> std::io::Result<()> {
    tempfile::Builder::new()
        .prefix(".mise-self-update-probe")
        .tempfile_in(dir)
        .map(|_| ())
}

/// Whether a sticky directory stops this user from renaming a file in it.
///
/// On a sticky directory (`S_ISVTX`, the bit `/tmp` carries) creating a file is allowed but
/// renaming or removing one is restricted to the file's owner, the directory's owner, and root.
/// Replacing mise renames the *existing* binary out of the way, so a bindir that is group-writable
/// and sticky with a root-owned mise in it passes the write probe -- the probe's own file belongs
/// to the prober -- and then fails at the rename. Taking the four facts as arguments keeps the
/// rule testable without a second user to own the file.
#[cfg(unix)]
fn sticky_blocks_rename(dir_mode: u32, dir_uid: u32, file_uid: u32, euid: u32) -> bool {
    const S_ISVTX: u32 = 0o1000;

    dir_mode & S_ISVTX != 0 && euid != 0 && dir_uid != euid && file_uid != euid
}

/// [`sticky_blocks_rename`] against the real directory and binary. A stat that fails says nothing,
/// so it reports no obstruction and leaves the outcome to the update.
#[cfg(unix)]
fn sticky_dir_blocks_replacing(dir: &Path, exe: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;

    let (Ok(dir_meta), Ok(exe_meta)) = (std::fs::metadata(dir), std::fs::metadata(exe)) else {
        return false;
    };
    sticky_blocks_rename(
        dir_meta.mode(),
        dir_meta.uid(),
        exe_meta.uid(),
        nix::unistd::geteuid().as_raw(),
    )
}

/// Why the running binary cannot be replaced.
#[derive(Clone, Copy)]
enum Unreplaceable {
    /// The install directory refuses writes from this user.
    DirectoryNotWritable,
    /// The install directory is sticky and the binary belongs to someone else, so only its owner
    /// can rename it.
    #[cfg(unix)]
    StickyForeignBinary,
}

/// What to print when the install directory cannot be written to.
///
/// Names the binary as well as the directory: the install that is stuck is frequently not the one
/// the user thinks they are running -- a root-owned `/usr/local/bin/mise` shadowing a packaged
/// `/usr/bin/mise` produces exactly this failure, and the path is what gives that away.
fn install_dir_not_writable_message(exe: &Path, dir: &Path, why: Unreplaceable) -> String {
    let cause = match why {
        Unreplaceable::DirectoryNotWritable => {
            format!("{} is not writable by the current user", dir.display())
        }
        #[cfg(unix)]
        Unreplaceable::StickyForeignBinary => format!(
            "{} is sticky and {} belongs to another user, so only its owner can replace it",
            dir.display(),
            exe.display()
        ),
    };
    let elevate = if cfg!(windows) {
        "run mise self-update again from an elevated (Administrator) prompt"
    } else {
        "run `sudo mise self-update` to update this install"
    };
    let mut msg = format!(
        "cannot replace {exe}: {cause}\n\nEither {elevate}, or update mise the same way you installed it.",
        exe = exe.display(),
    );
    if let Some(instructions) = upgrade_instructions_text() {
        msg.push_str("\n\n");
        msg.push_str(&instructions);
    }
    msg
}

/// Stage a verified executable without touching the installed binary.
fn stage_update_binary(archive: &Path, dest: &Path, keys: &[[u8; 32]]) -> Result<()> {
    verify_update_archive(archive, keys)?;
    extract_update_binary(archive, dest)
}

/// Verify the embedded signature and archive filename before extracting anything.
fn verify_update_archive(path: &Path, keys: &[[u8; 32]]) -> Result<()> {
    jdx_err::ensure!(!keys.is_empty(), "self-update requires a verification key");
    let context = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| jdx_err::err!("non-UTF8 archive path"))?;
    let keys = zipsign_api::verify::collect_keys(keys.iter().copied().map(Ok))
        .map_err(|err| jdx_err::err!("invalid verification keys: {err}"))?;
    let mut archive = std::fs::File::open(path)?;
    if context.ends_with(".tar.gz") {
        zipsign_api::verify::verify_tar(&mut archive, &keys, Some(context.as_bytes()))
            .map_err(|err| jdx_err::err!("release signature verification failed: {err}"))?;
    } else if context.ends_with(".zip") {
        zipsign_api::verify::verify_zip(&mut archive, &keys, Some(context.as_bytes()))
            .map_err(|err| jdx_err::err!("release signature verification failed: {err}"))?;
    } else {
        bail!("unsupported self-update archive: {context}");
    }
    Ok(())
}

/// Extract only the expected regular executable to a fixed temporary path.
fn extract_update_binary(archive: &Path, dest: &Path) -> Result<()> {
    let file = std::fs::File::open(archive)?;
    if archive.extension().is_some_and(|ext| ext == "zip") {
        let mut archive = zip::ZipArchive::new(file)?;
        let mut entry = archive.by_name("mise/bin/mise.exe")?;
        jdx_err::ensure!(
            entry.is_file() && !entry.is_symlink(),
            "release executable is not a regular file"
        );
        std::io::copy(&mut entry, &mut std::fs::File::create(dest)?)?;
    } else {
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(file));
        for entry in archive.entries()? {
            let mut entry = entry?;
            if entry.path()? == Path::new("mise/bin/mise") {
                jdx_err::ensure!(
                    entry.header().entry_type().is_file(),
                    "release executable is not a regular file"
                );
                std::io::copy(&mut entry, &mut std::fs::File::create(dest)?)?;
                return Ok(());
            }
        }
        bail!("release archive has no mise/bin/mise executable");
    }
    Ok(())
}

// A fresh explicitly installed release must survive an unpinned update, even
// with --force. Explicit targets still allow intentional downgrades.
fn skip_selected_update(target: &str, current: &str, explicit: bool, force: bool) -> Result<bool> {
    Ok((!explicit
        && crate::cli::version::mise_release_key(target)?
            < crate::cli::version::mise_release_key(current)?)
        || (!force && target == current))
}

/// A completed update. Keeps the download directory alive so work staged from the
/// verified archive (the Windows shim) can be used after the binary is replaced.
struct Updated {
    version: String,
    #[cfg(windows)]
    staged_shim: Result<Option<PathBuf>>,
    _dir: tempfile::TempDir,
}

/// Extract `mise-shim.exe` from an already verified release archive.
#[cfg(windows)]
fn extract_update_shim(archive: &Path, dest: &Path) -> Result<Option<PathBuf>> {
    let mut archive = zip::ZipArchive::new(std::fs::File::open(archive)?)?;
    let mut entry = match archive.by_name("mise/bin/mise-shim.exe") {
        Ok(entry) => entry,
        Err(_) => {
            warn!("mise-shim.exe not found in release archive, skipping");
            return Ok(None);
        }
    };
    jdx_err::ensure!(
        entry.is_file() && !entry.is_symlink(),
        "release mise-shim.exe is not a regular file"
    );
    std::io::copy(&mut entry, &mut std::fs::File::create(dest)?)?;
    Ok(Some(dest.to_path_buf()))
}

impl SelfUpdate {
    pub(crate) async fn run(self) -> Result<()> {
        let enforce_age = self.version.is_none();
        self.run_with_age_policy(enforce_age).await
    }

    async fn run_with_age_policy(self, enforce_age: bool) -> Result<()> {
        if !Self::is_available() && !self.force {
            if let Some(instructions) = upgrade_instructions_text() {
                warn!("{}", instructions);
            }
            bail!("mise is installed via a package manager, cannot update");
        }
        // Before the update, not after: this run is about to create a copy of its own, and that one
        // is in use rather than stale. Before the length check too, and that ordering is the whole
        // point: a `TEMP` long enough to refuse the update is the case the leftovers come from, so
        // running the sweep afterwards means the only machines that accumulate them are the only
        // machines that never reach the code that collects them.
        #[cfg(windows)]
        sweep_helper_orphans();
        #[cfg(windows)]
        Self::ensure_temp_dir_can_replace_binary()?;
        let updated = self.do_update(enforce_age).await?;

        if let Some(updated) = updated {
            let version = updated.version.clone();
            let styled_version = style(&version).bright().yellow();
            miseprintln!("Updated mise to {styled_version}");
            // On Windows, "exe"/"hardlink" shims are copies of mise-shim.exe and
            // go stale after an update. Refresh mise-shim.exe, and ONLY if that
            // succeeds rebuild the shim copies from it. Reshimming on failure
            // would re-copy the OLD mise-shim.exe yet still stamp the new version
            // in the `.version` marker, masking the staleness from future
            // (non-forced) reshims. Best-effort. See discussion #10022.
            #[cfg(windows)]
            match Self::install_staged_shim(updated.staged_shim) {
                Ok(()) => {
                    if let Err(e) = Self::reshim_after_update().await {
                        warn!("Failed to reshim after self-update: {e}");
                    }
                }
                Err(e) => warn!("Failed to update mise-shim.exe: {e}"),
            }
        } else {
            miseprintln!("mise is already up to date");
        }
        crate::cli::version::show_auto_update_hint();
        if !self.no_plugins {
            update_plugins(&env::MISE_BIN);
        }

        Ok(())
    }

    /// Stop before anything is downloaded or moved when `TEMP` is long enough that
    /// replacing the binary would leave no mise installed at all.
    #[cfg(windows)]
    fn ensure_temp_dir_can_replace_binary() -> Result<()> {
        use std::os::windows::ffi::OsStrExt;

        let tmp = std::env::temp_dir();
        let stem = current_exe_stem();
        if !temp_dir_breaks_self_replace(&tmp, stem.as_deref()) {
            return Ok(());
        }
        let msg = formatdoc! {r#"
            TEMP is too long to replace mise.exe safely ({len} UTF-16 code units)

              TEMP = {tmp}

            Updating moves the running mise.exe aside and then launches a helper from TEMP to
            put the new one in place. That helper's path would be {helper} UTF-16 code units,
            and Windows cannot launch an executable whose path reaches {max}. The move happens
            first, so going ahead would leave no mise installed at all.

            Point TEMP and TMP at a shorter directory and run mise self-update again:

              $env:TEMP = 'C:\Temp'; $env:TMP = 'C:\Temp'"#,
            len = tmp.as_os_str().encode_wide().count(),
            tmp = tmp.display(),
            helper = helper_path_len(&tmp, stem.as_deref()),
            max = MAX_PATH,
        };
        bail!("{msg}");
    }

    /// Stop before anything is downloaded when the running binary cannot be replaced.
    ///
    /// `self-replace` renames the running mise out of its directory and writes the new binary in
    /// its place, so an update needs write permission on the *directory*, not on the file. A
    /// root-owned install being updated by a normal user -- `/usr/local/bin/mise`, an install
    /// under `/opt` -- therefore fails, but only after the release has been downloaded, and with
    /// a message that names a temp file nobody asked for and no directory at all:
    /// `Permission denied (os error 13) at path "/usr/local/bin/.mise.__temp__XKV5Oz"`. Probing
    /// first turns that into the two things the user needs: which install is stuck, and what to
    /// do about it.
    ///
    /// Deliberately after the up-to-date comparison, so a mise that has nothing to update still
    /// reports that rather than a permission problem it was never going to hit.
    fn ensure_install_dir_writable() -> Result<()> {
        let exe = std::env::current_exe().unwrap_or_else(|_| env::MISE_BIN.clone());
        let Some(dir) = exe.parent() else {
            return Ok(());
        };
        match probe_install_dir(dir) {
            // Writing to the directory is necessary but not sufficient: the update also renames
            // the binary that is already there, which a sticky directory reserves to its owner.
            Ok(()) => {
                #[cfg(unix)]
                if sticky_dir_blocks_replacing(dir, &exe) {
                    bail!(
                        "{}",
                        install_dir_not_writable_message(
                            &exe,
                            dir,
                            Unreplaceable::StickyForeignBinary
                        )
                    );
                }
                Ok(())
            }
            Err(err) if write_probe_is_fatal(&err) => {
                bail!(
                    "{}",
                    install_dir_not_writable_message(
                        &exe,
                        dir,
                        Unreplaceable::DirectoryNotWritable
                    )
                )
            }
            Err(err) => {
                debug!("could not probe {} for writability: {err}", dir.display());
                Ok(())
            }
        }
    }

    async fn do_update(&self, enforce_age: bool) -> Result<Option<Updated>> {
        let settings = Settings::get();
        let source = SelfUpdateSource::from_settings(&settings);
        source.validate()?;
        source.repository_parts()?;
        let explicit = self.version.is_some();
        let version = match &self.version {
            Some(version) => version.trim_start_matches('v').to_string(),
            None => {
                crate::cli::version::eligible_self_update_version(
                    &source,
                    self.minimum_release_age.as_deref(),
                )
                .await?
            }
        };
        if !explicit {
            miseprintln!(
                "Selected mise {version} (minimum release age: {})",
                crate::cli::version::self_update_release_age(self.minimum_release_age.as_deref())
            );
        }
        if skip_selected_update(&version, env!("CARGO_PKG_VERSION"), explicit, self.force)? {
            return Ok(None);
        }
        Self::ensure_install_dir_writable()?;
        let client = Self::http_client()?;
        let release = Self::fetch_release(&client, &source, &version).await?;
        let manifest = Self::release_packslip(&client, &source, &release, &version).await?;
        let before = enforce_age
            .then(|| {
                crate::duration::parse_into_timestamp(
                    &crate::cli::version::self_update_release_age(
                        self.minimum_release_age.as_deref(),
                    ),
                )
            })
            .transpose()?;
        let archive_name = release_archive_name(
            &format!("v{version}"),
            &OS,
            &ARCH,
            crate::build_time::TARGET,
        );
        let asset = release_archive_asset(&release.assets, &archive_name)
            .ok_or_else(|| jdx_err::err!("release v{version} has no asset named {archive_name}"))?;
        if !(self.yes
            || settings.yes
            || crate::ui::prompt::confirm(format!("Update mise to {version}?"))?.is_yes())
        {
            bail!("self-update cancelled; use --yes to update non-interactively");
        }
        let dir = tempfile::tempdir()?;
        let archive_path = dir.path().join(&archive_name);
        Self::download_archive(&client, &source, source.asset_url(&asset), &archive_path).await?;
        let binary = dir
            .path()
            .join(if cfg!(windows) { "mise.exe" } else { "mise" });
        let new_binary = binary.clone();
        let selected_version = version.clone();
        #[cfg(windows)]
        let shim_path = dir.path().join("mise-shim.exe");
        // Verification and archive I/O are blocking; no unverified contents are
        // extracted, and the running executable is untouched on any failure.
        let staged_shim =
            tokio::task::spawn_blocking(move || -> Result<Result<Option<PathBuf>>> {
                if let Some(manifest) = manifest {
                    packslip::verify(&manifest, &selected_version, &archive_path, before)?;
                }
                stage_update_binary(
                    &archive_path,
                    &new_binary,
                    &[*include_bytes!("../../zipsign.pub")],
                )?;
                #[cfg(target_os = "macos")]
                Self::verify_macos_signature(&new_binary)?;
                // Staged from the archive just verified, so it is downloaded once.
                #[cfg(windows)]
                let staged_shim = extract_update_shim(&archive_path, &shim_path);
                #[cfg(windows)]
                replace_running_binary(&new_binary)?;
                #[cfg(not(windows))]
                self_replace::self_replace(&new_binary)?;
                #[cfg(not(windows))]
                let staged_shim = Ok(None);
                Ok(staged_shim)
            })
            .await??;
        #[cfg(not(windows))]
        drop(staged_shim);
        Ok(Some(Updated {
            version,
            #[cfg(windows)]
            staged_shim,
            _dir: dir,
        }))
    }

    /// Release `v{version}` of the source repository. For mise's own releases
    /// it comes from mise-versions, so updating doesn't spend the GitHub API's
    /// rate limit (60 requests an hour without a token). The release data
    /// needn't be trusted: the archive is checked against its packslip and its
    /// zipsign signature, and mise-versions' download URLs are pinned to
    /// github.com/jdx/mise. A configured `self_update.api_url` or `repository`
    /// is asked directly, since it may be private or not on github.com.
    async fn fetch_release(
        client: &reqwest::Client,
        source: &SelfUpdateSource,
        version: &str,
    ) -> Result<crate::github::GithubRelease> {
        let tag = format!("v{version}");
        if source.uses_versions_host() {
            return crate::github::get_release_with_versions_host(&source.repository, &tag, true)
                .await;
        }
        let mut url = url::Url::parse(&format!(
            "{}/repos/{}/releases/tags/",
            source.api_url, source.repository
        ))?;
        url.path_segments_mut()
            .map_err(|()| jdx_err::err!("invalid release API URL"))?
            .pop_if_empty()
            .push(&tag);
        let headers = Self::request_headers(source, url.as_str())?;
        let response = Self::get_checked(client, url.as_str(), headers).await?;
        let body = Self::read_body_limited(response, MAX_RELEASE_BYTES, "release").await?;
        serde_json::from_slice(&body)
            .map_err(|err| jdx_err::err!("error decoding release {tag} from {url}: {err}"))
    }

    fn request_headers(source: &SelfUpdateSource, url: &str) -> Result<reqwest::header::HeaderMap> {
        source.request_headers(url)
    }

    async fn release_packslip(
        client: &reqwest::Client,
        source: &SelfUpdateSource,
        release: &crate::github::GithubRelease,
        version: &str,
    ) -> Result<Option<String>> {
        match release
            .assets
            .iter()
            .find(|asset| asset.name == "packslip.sigstore.json")
        {
            Some(asset) => Ok(Some(
                Self::download_packslip(client, source, source.asset_url(asset)).await?,
            )),
            None if packslip::required(version)? => {
                bail!("release v{version} is missing its required packslip.sigstore.json")
            }
            None => Ok(None),
        }
    }

    async fn download_packslip(
        client: &reqwest::Client,
        source: &SelfUpdateSource,
        url: &str,
    ) -> Result<String> {
        debug!("GET {url}");
        let mut headers = Self::request_headers(source, url)?;
        headers.insert(reqwest::header::ACCEPT, "application/octet-stream".parse()?);
        let response = Self::get_checked(client, url, headers).await?;
        let bytes = Self::read_body_limited(response, MAX_PACKSLIP_BYTES, "packslip").await?;
        Ok(String::from_utf8(bytes)?)
    }

    /// Sends a GET and fails on an error status, retrying transient failures.
    /// reqwest's `error_for_status` lets a status outside 100–599 through, so
    /// the `618 jwt:expired` that GitHub's release CDN sometimes answers with
    /// would be read as the release, packslip or archive. `check_status`
    /// rejects it, and a fresh request gets a fresh redirect.
    async fn get_checked(
        client: &reqwest::Client,
        url: &str,
        headers: reqwest::header::HeaderMap,
    ) -> Result<reqwest::Response> {
        let parsed = url::Url::parse(url)?;
        crate::http::retry_async("GET", &parsed, || async {
            let response = client.get(url).headers(headers.clone()).send().await?;
            crate::http::check_status(&response)?;
            Ok(response)
        })
        .await
    }

    /// Buffers a body that must stay small. The release host decides how much
    /// it sends, so stop at `limit` bytes instead of trusting it.
    async fn read_body_limited(
        mut response: reqwest::Response,
        limit: usize,
        what: &str,
    ) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            jdx_err::ensure!(
                bytes.len() + chunk.len() <= limit,
                "self-update {what} exceeds {} MiB",
                limit / (1024 * 1024)
            );
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }

    fn http_client() -> Result<reqwest::Client> {
        Ok(mise_tls::build_client(Self::http_client_builder)?)
    }

    fn http_client_builder() -> reqwest::ClientBuilder {
        let settings = Settings::get();
        reqwest::Client::builder()
            .user_agent(format!("mise/{}", env!("CARGO_PKG_VERSION")))
            .https_only(true)
            .redirect(Self::redirect_policy())
            .connect_timeout(settings.http_timeout())
            .read_timeout(settings.http_timeout())
            .timeout(settings.http_download_timeout())
            .http2_initial_stream_window_size(32 * 1024 * 1024)
            .http2_initial_connection_window_size(64 * 1024 * 1024)
            // Every decoder, not only the two mise's own Cargo.toml asks reqwest
            // for: other dependencies enable brotli and deflate, and a decoder
            // that is compiled in is on by default. A few hundred bytes from the
            // host would otherwise inflate to gigabytes before any signature is
            // checked.
            .no_gzip()
            .no_zstd()
            .no_brotli()
            .no_deflate()
    }

    async fn download_archive(
        client: &reqwest::Client,
        source: &SelfUpdateSource,
        url: &str,
        path: &Path,
    ) -> Result<()> {
        debug!("GET {url}");
        let mut headers = Self::request_headers(source, url)?;
        headers.insert(reqwest::header::ACCEPT, "application/octet-stream".parse()?);
        let progress =
            crate::ui::multi_progress_report::MultiProgressReport::get().add("self-update");
        progress.set_message("downloading release".into());
        let parsed = url::Url::parse(url)?;
        // The body is part of the attempt: a connection reset while streaming
        // retries the whole download instead of failing after the headers.
        crate::http::retry_async("GET", &parsed, || async {
            progress.set_position(0);
            Self::download_archive_once(client, url, &headers, path, progress.as_ref()).await
        })
        .await?;
        progress.finish();
        Ok(())
    }

    async fn download_archive_once(
        client: &reqwest::Client,
        url: &str,
        headers: &reqwest::header::HeaderMap,
        path: &Path,
        progress: &dyn crate::ui::progress_report::SingleReport,
    ) -> Result<()> {
        use tokio::io::AsyncWriteExt;
        // No `get_checked` here: the caller's retry loop owns retries.
        let mut response = client.get(url).headers(headers.clone()).send().await?;
        crate::http::check_status(&response)?;
        // Set every attempt so a retry without Content-Length drops a stale total.
        progress.set_length(response.content_length().unwrap_or(0));
        let too_large = || {
            jdx_err::err!(
                "self-update archive exceeds {} MiB",
                MAX_ARCHIVE_BYTES / (1024 * 1024)
            )
        };
        if response
            .content_length()
            .is_some_and(|length| length > MAX_ARCHIVE_BYTES)
        {
            return Err(too_large());
        }
        let mut file = tokio::fs::File::create(path).await?;
        let mut written = 0u64;
        while let Some(chunk) = response.chunk().await? {
            written += chunk.len() as u64;
            if written > MAX_ARCHIVE_BYTES {
                return Err(too_large());
            }
            file.write_all(&chunk).await?;
            progress.inc(chunk.len() as u64);
        }
        file.flush().await?;
        Ok(())
    }

    fn redirect_policy() -> reqwest::redirect::Policy {
        use reqwest::redirect::Policy;

        Policy::custom(|attempt| {
            if crate::http::is_https_downgrade(attempt.previous(), attempt.url()) {
                attempt.error(std::io::Error::other(
                    "refusing to redirect a self-update request from HTTPS to an insecure URL",
                ))
            } else {
                Policy::default().redirect(attempt)
            }
        })
    }

    // Rebuild the Windows shim copies in-process instead of shelling out to
    // `mise reshim --force`. Mirrors `cli::reshim::Reshim::run`.
    #[cfg(windows)]
    async fn reshim_after_update() -> Result<()> {
        use crate::config::Config;
        use crate::toolset::ToolsetBuilder;

        let config = Config::get().await?;
        let ts = ToolsetBuilder::new().build(&config).await?;
        crate::shims::reshim_for(&config, &ts, true, crate::shims::ShimScope::User).await?;
        let user_shims = crate::dirs::shims();
        let system_shims = crate::dirs::system_shims();
        if system_shims.is_dir() && !crate::file::storage_paths_eq(&user_shims, &system_shims) {
            crate::shims::reshim_for(&config, &ts, true, crate::shims::ShimScope::System).await?;
        }
        Ok(())
    }

    /// Put the shim staged from the verified release archive beside the real mise.exe.
    #[cfg(windows)]
    fn install_staged_shim(staged: Result<Option<PathBuf>>) -> Result<()> {
        let Some(staged) = staged? else {
            return Ok(());
        };
        // mise-shim.exe ships beside the real mise.exe. MISE_BIN may be a link to it (winget puts
        // one in WinGet/Links), and renaming over a link beside it would replace the link with a
        // copy and leave the real mise-shim.exe stale.
        let real_bin =
            dunce::canonicalize(&*env::MISE_BIN).unwrap_or_else(|_| env::MISE_BIN.clone());
        let dest = real_bin
            .parent()
            .expect("MISE_BIN should have a parent directory")
            .join("mise-shim.exe");
        install_binary_at(&dest, &staged, &LOCK_RETRY_DELAYS)?;
        debug!("Updated mise-shim.exe at {}", dest.display());
        Ok(())
    }

    pub(crate) fn is_available() -> bool {
        crate::upgrade_hint::self_update_available()
    }

    #[cfg(target_os = "macos")]
    fn verify_macos_signature(binary_path: &Path) -> Result<()> {
        use std::process::Command;

        debug!(
            "Verifying macOS code signature for: {}",
            binary_path.display()
        );

        // Check if codesign is available
        let codesign_check = Command::new("which").arg("codesign").output();

        if codesign_check.is_err() || !codesign_check.unwrap().status.success() {
            warn!("codesign command not found in PATH, skipping binary signature verification");
            warn!("This is unusual on macOS - consider verifying your system installation");
            return Ok(());
        }

        // Verify signature and identifier in one step using --test-requirement
        let output = Command::new("codesign")
            .args([
                "--verify",
                "--deep",
                "--strict",
                "-R=identifier \"dev.jdx.mise\"",
            ])
            .arg(binary_path)
            .output()?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!(
                "macOS binary signature verification failed (invalid signature or incorrect identifier): {}",
                stderr.trim()
            );
        }

        debug!("macOS binary signature verified successfully");
        Ok(())
    }
}

#[cfg(test)]
mod release_asset_tests {
    use super::*;

    #[test]
    fn age_filter_never_implicitly_downgrades() {
        assert!(skip_selected_update("2026.9.15", "2026.9.16", false, false).unwrap());
        assert!(skip_selected_update("2026.9.15", "2026.9.16", false, true).unwrap());
        assert!(!skip_selected_update("2026.9.15", "2026.9.16", true, false).unwrap());
        assert!(skip_selected_update("2026.9.16", "2026.9.16", false, false).unwrap());
        assert!(!skip_selected_update("2026.9.16", "2026.9.16", false, true).unwrap());
        assert!(!skip_selected_update("2026.10.0", "2026.9.30", false, false).unwrap());
    }

    #[test]
    fn archive_names_match_release_platforms() {
        for (os, arch, build_target, platform) in [
            (
                "linux",
                "arm",
                "armv7-unknown-linux-gnueabihf",
                "linux-armv7.tar.gz",
            ),
            (
                "linux",
                "arm",
                "armv7-unknown-linux-musleabi",
                "linux-armv7-musl.tar.gz",
            ),
            (
                "linux",
                "arm",
                "arm-unknown-linux-gnueabi",
                "linux-arm.tar.gz",
            ),
            (
                "linux",
                "arm64",
                "aarch64-unknown-linux-gnu",
                "linux-arm64.tar.gz",
            ),
            (
                "linux",
                "arm64",
                "aarch64-unknown-linux-musl",
                "linux-arm64-musl.tar.gz",
            ),
            (
                "linux",
                "x64",
                "x86_64-unknown-linux-gnu",
                "linux-x64.tar.gz",
            ),
            (
                "linux",
                "x64",
                "x86_64-unknown-linux-musl",
                "linux-x64-musl.tar.gz",
            ),
            (
                "macos",
                "arm64",
                "aarch64-apple-darwin",
                "macos-arm64.tar.gz",
            ),
            ("macos", "x64", "x86_64-apple-darwin", "macos-x64.tar.gz"),
            (
                "freebsd",
                "x64",
                "x86_64-unknown-freebsd",
                "freebsd-x64.tar.gz",
            ),
            (
                "windows",
                "arm64",
                "aarch64-pc-windows-msvc",
                "windows-arm64.zip",
            ),
            (
                "windows",
                "x64",
                "x86_64-pc-windows-msvc",
                "windows-x64.zip",
            ),
        ] {
            assert_eq!(
                release_archive_name("v2026.9.3", os, arch, build_target),
                format!("mise-v2026.9.3-{platform}"),
                "{build_target}",
            );
        }
    }

    fn release_with_assets(names: &[&str]) -> Vec<ReleaseAsset> {
        names
            .iter()
            .map(|name| ReleaseAsset {
                name: (*name).into(),
                url: String::new(),
                browser_download_url: String::new(),
                digest: None,
                updated_at: None,
                from_versions_host: false,
            })
            .collect()
    }

    #[test]
    fn armv7_selects_its_archive_with_arm64_and_raw_binaries_present() {
        let release = release_with_assets(&[
            "mise-v2026.9.3-linux-arm64",
            "mise-v2026.9.3-linux-arm64.tar.gz",
            "mise-v2026.9.3-linux-armv7",
            "mise-v2026.9.3-linux-armv7-musl.tar.gz",
            "mise-v2026.9.3-linux-armv7.tar.gz",
        ]);
        for build_target in [
            "armv7-unknown-linux-gnueabihf",
            "armv7-unknown-linux-musleabi",
        ] {
            let name = release_archive_name("v2026.9.3", "linux", "arm", build_target);
            let asset = release_archive_asset(&release, &name).unwrap();
            assert_eq!(asset.name, name);
        }
    }

    #[test]
    fn missing_archive_does_not_fall_back_to_other_assets() {
        let release = release_with_assets(&[
            "mise-v2026.9.3-linux-arm64",
            "mise-v2026.9.3-linux-arm64.tar.gz",
            "mise-v2026.9.3-linux-armv7",
            "mise-v2026.9.3-linux-armv7-musl.tar.gz",
            "mise-v2026.9.3-linux-armv7.tar.xz",
            "mise-v2026.9.3-linux-armv7.tar.gz.sig",
            "mise-v2026.9.2-linux-armv7.tar.gz",
        ]);
        let name =
            release_archive_name("v2026.9.3", "linux", "arm", "armv7-unknown-linux-gnueabihf");
        assert!(release_archive_asset(&release, &name).is_none());
    }
}

#[cfg(test)]
mod archive_tests {
    use super::*;
    use std::io::{Cursor, Write};

    fn signed_archive(dir: &Path, zip: bool) -> (PathBuf, [u8; 32]) {
        let key = zipsign_api::SigningKey::from_bytes(&[7; 32]);
        let public_key = key.verifying_key().to_bytes();
        let path = dir.join(if zip {
            "mise-test.zip"
        } else {
            "mise-test.tar.gz"
        });
        let mut output = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        if zip {
            let mut archive = zip::ZipWriter::new(Cursor::new(Vec::new()));
            archive
                .start_file(
                    "mise/bin/mise.exe",
                    zip::write::SimpleFileOptions::default(),
                )
                .unwrap();
            archive.write_all(b"new executable").unwrap();
            let mut input = archive.finish().unwrap();
            zipsign_api::sign::copy_and_sign_zip(
                &mut input,
                &mut output,
                &[key],
                Some(b"mise-test.zip"),
            )
            .unwrap();
        } else {
            let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            let mut archive = tar::Builder::new(encoder);
            let mut header = tar::Header::new_gnu();
            header.set_size(14);
            header.set_mode(0o755);
            header.set_cksum();
            archive
                .append_data(&mut header, "mise/bin/mise", &b"new executable"[..])
                .unwrap();
            let bytes = archive.into_inner().unwrap().finish().unwrap();
            zipsign_api::sign::copy_and_sign_tar(
                &mut Cursor::new(bytes),
                &mut output,
                &[key],
                Some(b"mise-test.tar.gz"),
            )
            .unwrap();
        }
        (path, public_key)
    }

    #[test]
    fn signed_tar_and_zip_extract_only_the_executable() {
        for zip in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (archive, key) = signed_archive(dir.path(), zip);
            let dest = dir.path().join("staged-binary");
            stage_update_binary(&archive, &dest, &[key]).unwrap();
            assert_eq!(std::fs::read(&dest).unwrap(), b"new executable");
            assert!(!dir.path().join("mise").exists());
        }
    }

    #[test]
    fn invalid_signatures_cannot_overwrite_the_destination() {
        for zip in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (archive, key) = signed_archive(dir.path(), zip);
            let dest = dir.path().join("existing-binary");
            std::fs::write(&dest, b"existing executable").unwrap();
            let wrong_key = zipsign_api::SigningKey::from_bytes(&[8; 32])
                .verifying_key()
                .to_bytes();
            assert!(stage_update_binary(&archive, &dest, &[wrong_key]).is_err());
            assert!(stage_update_binary(&archive, &dest, &[]).is_err());
            let renamed = dir
                .path()
                .join(if zip { "other.zip" } else { "other.tar.gz" });
            std::fs::copy(&archive, &renamed).unwrap();
            assert!(stage_update_binary(&renamed, &dest, &[key]).is_err());
            let mut bytes = std::fs::read(&archive).unwrap();
            bytes[20] ^= 1;
            std::fs::write(&archive, bytes).unwrap();
            assert!(stage_update_binary(&archive, &dest, &[key]).is_err());
            assert_eq!(std::fs::read(&dest).unwrap(), b"existing executable");
        }
    }

    #[test]
    fn tar_executable_must_be_a_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("symlink.tar.gz");
        let encoder = flate2::write::GzEncoder::new(
            std::fs::File::create(&path).unwrap(),
            flate2::Compression::default(),
        );
        let mut archive = tar::Builder::new(encoder);
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        header.set_mode(0o755);
        archive
            .append_link(&mut header, "mise/bin/mise", "../../outside")
            .unwrap();
        archive.into_inner().unwrap().finish().unwrap();
        let dest = dir.path().join("staged-binary");
        assert!(extract_update_binary(&path, &dest).is_err());
        assert!(!dest.exists());
    }

    #[tokio::test]
    async fn limited_body_reads_stop_at_the_limit() {
        let response =
            |body: Vec<u8>| reqwest::Response::from(http::Response::builder().body(body).unwrap());
        assert_eq!(
            SelfUpdate::read_body_limited(response(vec![b' '; 8]), 8, "release")
                .await
                .unwrap(),
            vec![b' '; 8]
        );
        let err = SelfUpdate::read_body_limited(response(vec![b' '; 9]), 8, "release")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("self-update release exceeds"));
    }

    #[tokio::test]
    async fn self_update_transport_takes_bodies_as_sent() {
        // A body labelled with an encoding mise never asked for. Decoded, these
        // bytes would be a decompression bomb, or here a decoding error.
        let body = b"not compressed".to_vec();
        let mut server = mockito::Server::new_async().await;
        let mut mocks = vec![];
        for encoding in ["gzip", "zstd", "br", "deflate"] {
            mocks.push(
                server
                    .mock("GET", format!("/{encoding}").as_str())
                    .match_header("accept-encoding", mockito::Matcher::Missing)
                    .with_header("content-encoding", encoding)
                    .with_body(&body)
                    .create_async()
                    .await,
            );
        }
        // The real client is HTTPS-only; the mock server is not.
        let client = SelfUpdate::http_client_builder()
            .https_only(false)
            .build()
            .unwrap();
        for encoding in ["gzip", "zstd", "br", "deflate"] {
            let response = client
                .get(format!("{}/{encoding}", server.url()))
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
            assert_eq!(
                SelfUpdate::read_body_limited(response, 1024, "release")
                    .await
                    .unwrap(),
                body,
                "{encoding}"
            );
        }
        for mock in mocks {
            mock.assert_async().await;
        }
    }

    #[tokio::test]
    async fn self_update_requests_retry_a_nonstandard_status() {
        let mut server = mockito::Server::new_async().await;
        // GitHub's release CDN answers a lapsed signed redirect with 618.
        let expired = server
            .mock("GET", "/packslip.sigstore.json")
            .with_status(618)
            .with_body("jwt:expired")
            .expect(1)
            .create_async()
            .await;
        // mockito answers with the first mock still owed a hit, so the
        // retry gets this one.
        let bundle = server
            .mock("GET", "/packslip.sigstore.json")
            .with_body("{}")
            .expect(1)
            .create_async()
            .await;
        let client = SelfUpdate::http_client_builder()
            .https_only(false)
            .build()
            .unwrap();
        let url = format!("{}/packslip.sigstore.json", server.url());
        let response = SelfUpdate::get_checked(&client, &url, Default::default())
            .await
            .unwrap();
        let body = SelfUpdate::read_body_limited(response, 1024, "packslip")
            .await
            .unwrap();
        assert_eq!(body, b"{}");
        bundle.assert_async().await;
        expired.assert_async().await;
    }

    #[tokio::test]
    async fn self_update_transport_requires_https() {
        assert!(
            SelfUpdate::http_client()
                .unwrap()
                .get("http://127.0.0.1:1/release")
                .send()
                .await
                .is_err()
        );
    }
}

#[cfg(test)]
mod auto_update_tests {
    use super::*;

    fn eligible_context() -> AutoUpdateContext {
        AutoUpdateContext {
            enabled: true,
            offline: false,
            prefer_offline: false,
            ci: false,
            attended: true,
            already_reexecuted: false,
            self_update_available: true,
            command_eligible: true,
        }
    }

    #[test]
    fn eligible_interactive_command_updates() {
        assert!(auto_update_eligible(eligible_context()));
    }

    #[test]
    fn safety_conditions_disable_auto_update() {
        let context = eligible_context();
        for ineligible in [
            AutoUpdateContext {
                enabled: false,
                ..context
            },
            AutoUpdateContext {
                offline: true,
                ..context
            },
            AutoUpdateContext {
                prefer_offline: true,
                ..context
            },
            AutoUpdateContext {
                ci: true,
                ..context
            },
            AutoUpdateContext {
                attended: false,
                ..context
            },
            AutoUpdateContext {
                already_reexecuted: true,
                ..context
            },
            AutoUpdateContext {
                self_update_available: false,
                ..context
            },
        ] {
            assert!(!auto_update_eligible(ineligible));
        }
    }

    #[test]
    fn ineligible_commands_do_not_update() {
        assert!(!auto_update_eligible(AutoUpdateContext {
            command_eligible: false,
            ..eligible_context()
        }));
    }

    #[test]
    fn reexec_preserves_arguments_directory_and_guard() {
        use std::ffi::OsString;

        let cwd = std::path::Path::new("a directory");
        let args = [OsString::from("install"), OsString::from("node@22 beta")];
        let command = build_reexec_command(&args, Some(cwd));

        assert_eq!(command.get_args().collect::<Vec<_>>(), args);
        assert_eq!(command.get_current_dir(), Some(cwd));
        assert!(command.get_envs().any(|(key, value)| {
            key == AUTO_UPDATE_REEXEC_ENV && value == Some(OsStr::new("1"))
        }));
    }

    #[test]
    fn automatic_update_attempts_are_throttled() {
        let temp = tempfile::tempdir().unwrap();
        let marker = temp.path().join("last-check");
        assert!(auto_update_check_due(&marker, Duration::from_secs(60)));
        std::fs::write(&marker, "").unwrap();
        assert!(!auto_update_check_due(&marker, Duration::from_secs(60)));
        assert!(auto_update_check_due(&marker, Duration::ZERO));
    }
}

#[cfg(test)]
mod post_update_tests {
    use super::*;

    /// By the time plugins are refreshed the new binary is already in place, so a failure there
    /// must not turn a successful update into a failed command. Driving a real spawn failure
    /// rather than a stub: a binary that cannot be started is what Windows produces while an AV
    /// scanner still holds the file mise just wrote, and what discussion #8827 produces over SSH.
    #[test]
    fn a_plugins_update_that_cannot_run_is_not_fatal() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("mise-that-is-not-there");

        // Control: without this the test would pass just as well on a spawn that quietly
        // succeeded, and prove nothing. `run()` has to actually fail for the line below to mean
        // anything.
        assert!(cmd!(&missing, "plugins", "update").run().is_err());

        // And the step swallows it. There is no error here to propagate — which is exactly what
        // the `?` this replaces used to do.
        update_plugins(&missing);
    }
}

#[cfg(test)]
mod install_dir_tests {
    use super::*;

    #[test]
    fn a_writable_directory_probes_clean() {
        let dir = tempfile::tempdir().unwrap();
        probe_install_dir(dir.path()).unwrap();
        // The probe cleans up after itself; an update that then fails must not leave a 40MB
        // artifact of its own behind either, so the directory has to come back empty.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn only_a_permission_failure_stops_the_update() {
        use std::io::{Error, ErrorKind};

        assert!(write_probe_is_fatal(&Error::from(
            ErrorKind::PermissionDenied
        )));
        assert!(write_probe_is_fatal(&Error::from(
            ErrorKind::ReadOnlyFilesystem
        )));
        // Everything else belongs to the update itself, which reports the operation that really
        // failed rather than a probe standing in for it.
        assert!(!write_probe_is_fatal(&Error::from(ErrorKind::NotFound)));
        assert!(!write_probe_is_fatal(&Error::other("something else")));
    }

    #[cfg(unix)]
    #[test]
    fn an_unwritable_directory_is_a_permission_failure() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("bin");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();

        match probe_install_dir(&dir) {
            // Root ignores the mode bits, so under a root test runner there is nothing to assert.
            Ok(()) => assert_eq!(nix::unistd::geteuid().as_raw(), 0),
            Err(err) => assert!(write_probe_is_fatal(&err), "{err:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_sticky_directory_reserves_renaming_to_the_owner() {
        const STICKY: u32 = 0o41777;
        const PLAIN: u32 = 0o40755;

        // The shape the write probe cannot see: a group-writable, sticky bindir holding a
        // root-owned mise. Creating a file there works; renaming root's does not.
        assert!(sticky_blocks_rename(STICKY, 0, 0, 1000));

        // Not sticky: ordinary directory permissions decide, and the probe already covered them.
        assert!(!sticky_blocks_rename(PLAIN, 0, 0, 1000));
        // The sticky rule exempts the file's owner, the directory's owner, and root.
        assert!(!sticky_blocks_rename(STICKY, 0, 1000, 1000));
        assert!(!sticky_blocks_rename(STICKY, 1000, 0, 1000));
        assert!(!sticky_blocks_rename(STICKY, 0, 0, 0));
    }

    #[cfg(unix)]
    #[test]
    fn a_users_own_binary_in_a_sticky_directory_is_replaceable() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o1777)).unwrap();
        let exe = dir.path().join("mise");
        std::fs::write(&exe, b"#!/bin/sh\n").unwrap();

        // Both the file and the temporary directory belong to the test runner, so the sticky bit
        // takes nothing away here -- the check must not fire merely because the bit is set.
        assert!(!sticky_dir_blocks_replacing(dir.path(), &exe));
    }

    #[test]
    fn the_message_names_the_binary_and_its_directory() {
        let msg = install_dir_not_writable_message(
            Path::new("/usr/local/bin/mise"),
            Path::new("/usr/local/bin"),
            Unreplaceable::DirectoryNotWritable,
        );
        // The binary is the part that identifies which of several mise installs is stuck.
        assert!(msg.contains("/usr/local/bin/mise"), "{msg}");
        assert!(msg.contains("/usr/local/bin is not writable"), "{msg}");
        if cfg!(windows) {
            assert!(msg.contains("Administrator"), "{msg}");
        } else {
            assert!(msg.contains("sudo mise self-update"), "{msg}");
        }
        assert!(msg.contains("the same way you installed it"), "{msg}");
    }

    #[cfg(unix)]
    #[test]
    fn the_sticky_message_says_why_the_binary_cannot_be_replaced() {
        let msg = install_dir_not_writable_message(
            Path::new("/usr/local/bin/mise"),
            Path::new("/usr/local/bin"),
            Unreplaceable::StickyForeignBinary,
        );
        assert!(msg.contains("/usr/local/bin is sticky"), "{msg}");
        assert!(msg.contains("belongs to another user"), "{msg}");
        // Still writable, so the directory wording from the other case would be wrong here.
        assert!(!msg.contains("not writable"), "{msg}");
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    /// What `env::temp_dir()` hands back on Windows: a directory path of exactly `len`
    /// UTF-16 code units, trailing backslash included.
    fn temp_dir_of_len(len: usize) -> PathBuf {
        let mut s = String::from("C:\\");
        while s.len() < len - 1 {
            s.push('t');
        }
        s.push('\\');
        assert_eq!(s.len(), len, "test helper built the wrong length");
        PathBuf::from(s)
    }

    fn breaks(len: usize) -> bool {
        temp_dir_breaks_self_replace(&temp_dir_of_len(len), Some("mise"))
    }

    /// Runs `retry_while_locked` over `errors`, one per call and `Ok` once they run out, and
    /// returns the result and how many calls it made.
    fn retried(errors: &[i32], can_retry: bool, delays: usize) -> (std::io::Result<()>, usize) {
        let mut calls = 0;
        let delays = vec![Duration::ZERO; delays];
        let result = retry_while_locked(
            || {
                calls += 1;
                match errors.get(calls - 1) {
                    Some(&code) => Err(std::io::Error::from_raw_os_error(code)),
                    None => Ok(()),
                }
            },
            || can_retry,
            &delays,
        );
        (result, calls)
    }

    #[test]
    fn a_transient_lock_is_retried_until_it_clears() {
        let (result, calls) = retried(&[32, 5, 32], true, 6);
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(calls, 4);
    }

    #[test]
    fn a_lock_that_outlasts_the_delays_is_returned() {
        let (result, calls) = retried(&[32; 10], true, 2);
        assert_eq!(result.unwrap_err().raw_os_error(), Some(32));
        assert_eq!(calls, 3);
    }

    /// The case that matters: once mise.exe has been moved aside, running `self-replace` again
    /// would move nothing back, so the first error has to come out.
    #[test]
    fn a_lock_is_not_retried_once_retrying_is_unsafe() {
        let (result, calls) = retried(&[32], false, 6);
        assert_eq!(result.unwrap_err().raw_os_error(), Some(32));
        assert_eq!(calls, 1);
    }

    /// A directory holding `mise.exe` with `old` in it and a staged `new.exe` with `new`.
    fn install_dir(old: &[u8], new: &[u8]) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("mise.exe");
        let new_binary = dir.path().join("new.exe");
        fs::write(&exe, old).unwrap();
        fs::write(&new_binary, new).unwrap();
        (dir, exe, new_binary)
    }

    /// A swap that moves `exe` aside, as `self-replace` does first, and then fails on a lock.
    fn moves_aside_then_locks(exe: &Path) -> impl FnMut() -> std::io::Result<()> {
        let exe = exe.to_path_buf();
        move || {
            fs::rename(&exe, exe.with_extension("relocated"))?;
            Err(std::io::Error::from_raw_os_error(32))
        }
    }

    #[test]
    fn a_failure_after_the_move_leaves_the_new_binary_in_place() {
        let (_dir, exe, new_binary) = install_dir(b"old", b"new");
        replace_binary_at(
            &exe,
            &new_binary,
            moves_aside_then_locks(&exe),
            &[Duration::ZERO; 2],
        )
        .unwrap();
        assert_eq!(fs::read(&exe).unwrap(), b"new");
        assert_eq!(
            staged_copies(&exe),
            0,
            "the staged copy was renamed, not left behind"
        );
    }

    /// The `__install__` copies `install_binary_at` staged beside `exe`.
    fn staged_copies(exe: &Path) -> usize {
        fs::read_dir(exe.parent().unwrap())
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .ends_with(".__install__.exe")
            })
            .count()
    }

    #[test]
    fn a_failed_recovery_copy_is_reported() {
        let (_dir, exe, new_binary) = install_dir(b"old", b"new");
        fs::remove_file(&new_binary).unwrap();
        let err = replace_binary_at(
            &exe,
            &new_binary,
            moves_aside_then_locks(&exe),
            &[Duration::ZERO],
        )
        .unwrap_err();
        assert!(
            format!("{err}").contains("failed to put the new mise at"),
            "{err}"
        );
        assert!(!exe.exists());
        assert_eq!(staged_copies(&exe), 0);
    }

    /// Runs `icacls` on `path` and returns what it printed after the path: the access list.
    fn icacls(path: &Path, args: &[&str]) -> String {
        let output = Command::new("icacls")
            .arg(path)
            .args(args)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(output.status.success(), "{stdout}");
        stdout
            .replacen(&*path.to_string_lossy(), "", 1)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// An elevated update stages the shim in the user's own `TEMP` and installs it where only
    /// administrators may write, so the shim must not bring the permissions of `TEMP` with it.
    #[test]
    fn an_installed_binary_takes_the_permissions_of_its_directory() {
        let temp = tempfile::tempdir().unwrap();
        let install = tempfile::tempdir().unwrap();
        // Everyone, by SID because the name is translated
        icacls(temp.path(), &["/grant", "*S-1-1-0:(OI)(CI)F"]);
        let staged = temp.path().join("mise-shim.exe");
        fs::write(&staged, b"new").unwrap();
        let sibling = install.path().join("sibling.exe");
        fs::write(&sibling, b"sibling").unwrap();
        let expected = icacls(&sibling, &[]);
        assert_ne!(
            icacls(&staged, &[]),
            expected,
            "the directories must differ"
        );

        let dest = install.path().join("mise-shim.exe");
        // The first install creates the shim. The second replaces one that an older mise moved
        // here with the permissions of `TEMP`.
        for replaces_moved_shim in [false, true] {
            if replaces_moved_shim {
                let moved = temp.path().join("moved.exe");
                fs::write(&moved, b"old").unwrap();
                fs::rename(&moved, &dest).unwrap();
                assert_ne!(icacls(&dest, &[]), expected, "a rename keeps permissions");
            }
            install_binary_at(&dest, &staged, &[]).unwrap();
            assert_eq!(icacls(&dest, &[]), expected);
            assert_eq!(fs::read(&dest).unwrap(), b"new");
            assert_eq!(staged_copies(&dest), 0);
        }
    }

    /// NTFS refuses to replace a program that is running, and ReFS replaces it. Either way the
    /// file has to be whole: the old one after a failure, the new one otherwise.
    #[test]
    fn a_running_binary_is_replaced_whole_or_not_at_all() {
        let (_dir, exe, new_binary) = install_dir(b"", b"new");
        let system = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32");
        fs::copy(system.join("sort.exe"), &exe).unwrap();
        let old = fs::read(&exe).unwrap();
        // Reads its input until the pipe is closed
        let mut child = Command::new(&exe)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let result = install_binary_at(&exe, &new_binary, &[Duration::ZERO]);
        let installed = fs::read(&exe).unwrap();
        assert!(child.try_wait().unwrap().is_none(), "it stopped too early");
        drop(child.stdin.take());
        child.wait().unwrap();

        match result {
            Ok(()) => assert_eq!(installed, b"new"),
            Err(err) => {
                assert_eq!(err.raw_os_error(), Some(5));
                assert!(installed == old, "the running program changed");
            }
        }
        assert_eq!(staged_copies(&exe), 0);
    }

    /// While `exe` is still in place nothing has moved, so the swap's own error comes out and the
    /// old binary is left alone.
    #[test]
    fn a_failure_before_the_move_leaves_the_old_binary_alone() {
        let (_dir, exe, new_binary) = install_dir(b"old", b"new");
        let mut calls = 0;
        let err = replace_binary_at(
            &exe,
            &new_binary,
            || {
                calls += 1;
                Err(std::io::Error::from_raw_os_error(32))
            },
            &[Duration::ZERO; 2],
        )
        .unwrap_err();
        assert_eq!(calls, 3, "a lock while mise.exe is in place is retried");
        assert!(format!("{err}").contains("os error 32"), "{err}");
        assert_eq!(fs::read(&exe).unwrap(), b"old");
    }

    #[test]
    fn other_errors_are_not_retried() {
        // ERROR_FILE_NOT_FOUND
        let (result, calls) = retried(&[2], true, 6);
        assert_eq!(result.unwrap_err().raw_os_error(), Some(2));
        assert_eq!(calls, 1);
    }

    #[test]
    fn an_ordinary_temp_dir_is_left_alone() {
        let tmp = Path::new("C:\\Users\\u\\AppData\\Local\\Temp\\");
        assert!(!temp_dir_breaks_self_replace(tmp, Some("mise")));
    }

    #[test]
    fn the_boundary_matches_what_windows_actually_does() {
        // Measured on Windows 11 26200 with LongPathsEnabled=0, running self-update against
        // a copy of mise.exe: with TEMP at 201 it succeeds and the binary survives, at 202 it
        // fails with `os error 3` and the install directory is left empty. `temp_dir()`
        // appends a backslash to both, which is why these are 202 and 203 here.
        assert!(!breaks(202));
        assert!(breaks(203));
    }

    #[test]
    fn temp_dirs_measured_as_destructive_are_rejected() {
        assert!(breaks(206)); // TEMP=205
        assert!(breaks(244)); // TEMP=243
    }

    #[test]
    fn a_long_temp_dir_that_still_works_is_not_rejected() {
        // Control: length alone is not the trigger. TEMP=190 was measured as succeeding, so a
        // guard that fired here would block updates that work.
        assert!(!breaks(191));
    }

    #[test]
    fn a_trailing_separator_is_not_counted_twice() {
        // `env::temp_dir()` always ends in a separator on Windows and `Path::join` does not
        // add a second one, so both spellings of the same directory have to agree.
        assert_eq!(
            helper_path_len(Path::new("C:\\Temp\\"), Some("mise")),
            helper_path_len(Path::new("C:\\Temp"), Some("mise"))
        );
    }

    #[test]
    fn the_helper_name_follows_the_running_executable() {
        // `.` + stem + `.` + 32 random characters + `.__selfdelete__.exe`
        assert_eq!(helper_name_len(Some("mise")), 57);
        assert_eq!(helper_name_len(Some("mise-dev")), 61);
        // self-replace leaves the stem out when it is not valid UTF-8
        assert_eq!(helper_name_len(None), 52);
    }

    #[test]
    fn a_renamed_binary_lowers_the_ceiling() {
        // A TEMP that is safe for `mise.exe` is not safe once the binary has been renamed to
        // something longer, so the guard cannot assume the stem.
        let tmp = temp_dir_of_len(202);
        assert!(!temp_dir_breaks_self_replace(&tmp, Some("mise")));
        assert!(temp_dir_breaks_self_replace(&tmp, Some("mise-dev")));
    }

    /// The walk, not the predicate — `env::is_self_replace_helper` has its own tests. What matters
    /// here is that `doctor` and the sweep see the same set, and that a directory full of unrelated
    /// files does not turn into a warning about mise.
    #[test]
    fn only_the_generated_copies_are_collected() {
        let dir = tempfile::tempdir().unwrap();
        let rand = "a".repeat(env::SELF_REPLACE_RANDOM_LEN);
        let collected = [
            format!(".mise.{rand}.__selfdelete__.exe"),
            format!(".mise.{rand}.__relocated__.exe"),
        ];
        let ignored = [
            "mise.exe".to_string(),
            // a different binary's leftovers are not ours to delete
            format!(".other.{rand}.__selfdelete__.exe"),
            // near-misses on the random segment: too short, and not lowercase
            format!(".mise.{}.__selfdelete__.exe", "a".repeat(31)),
            format!(".mise.{}A.__selfdelete__.exe", "a".repeat(31)),
            "setup-x64.exe".to_string(),
        ];
        for name in collected.iter().chain(ignored.iter()) {
            std::fs::write(dir.path().join(name), b"xyz").unwrap();
        }

        let found = helper_orphans_in(dir.path(), "mise");
        let mut names = found
            .iter()
            .map(|(p, _)| p.file_name().unwrap().to_str().unwrap().to_string())
            .collect::<Vec<_>>();
        names.sort();
        let mut want = collected.to_vec();
        want.sort();
        assert_eq!(names, want);
        // the size is what `doctor` adds up, so it has to come from the files rather than a count
        assert_eq!(found.iter().map(|(_, size)| size).sum::<u64>(), 6);
    }

    #[test]
    fn a_missing_directory_is_not_an_error() {
        // `TEMP` pointing at something unreadable must not take `self-update` or `doctor` down.
        assert!(helper_orphans_in(Path::new("C:\\nope\\nope\\nope"), "mise").is_empty());
    }

    #[test]
    fn the_length_is_counted_in_utf16_code_units() {
        // Control against the `OsStr::len()` trap: this path is 202 UTF-16 code units, the
        // longest that works, but 598 WTF-8 bytes. Counting bytes would reject it.
        let mut s = String::from("C:\\");
        while s.chars().count() < 201 {
            s.push('あ');
        }
        s.push('\\');
        let tmp = PathBuf::from(s);
        assert_eq!(tmp.as_os_str().len(), 598);
        assert!(!temp_dir_breaks_self_replace(&tmp, Some("mise")));
    }
}
