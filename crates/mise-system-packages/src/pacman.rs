use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;

use async_trait::async_trait;
use jdx_err::bail;

use super::{InstallOpts, PackageRequest, PackageState, PackageStatus, SystemPackageManager};
use crate::options::ManagerPackageOptions;
use crate::updates::{self, PackageUpdate};
use jdx_err::Result;
use mise_settings::Settings;
use mise_ui::sudo;

/// Arch-family (Arch, Manjaro, EndeavourOS) via pacman
pub(crate) struct PacmanManager {}

impl PacmanManager {
    pub(crate) fn new() -> Self {
        Self {}
    }

    fn refresh(&self, opts: &InstallOpts) -> Result<()> {
        if full_upgrade_enabled() {
            return full_upgrade(opts);
        }
        let args = vec!["-Sy".to_string()];
        if opts.dry_run {
            miseprintln!("{}", sudo::argv("pacman", &args).join(" "));
            return Ok(());
        }
        sudo::run("pacman", &args, &[])
    }
}

/// fresh container case: no sync databases, any install would fail
pub(super) fn dbs_missing() -> bool {
    let sync = Path::new("/var/lib/pacman/sync");
    !mise_util::file::ls(sync)
        .unwrap_or_default()
        .iter()
        .any(|p| {
            p.extension()
                .map(|e| e.to_string_lossy() == "db")
                .unwrap_or(false)
        })
}

pub(super) fn full_upgrade_enabled() -> bool {
    Settings::get().system_packages.pacman_full_upgrade
}

fn full_upgrade_args() -> Vec<String> {
    vec!["-Syu".to_string(), "--noconfirm".to_string()]
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum SystemUpgrade {
    Done,
    Declined,
    Failed,
}

/// How this run's one system upgrade went, once it has been tried.
static UPGRADE: OnceLock<SystemUpgrade> = OnceLock::new();

/// Errors once the system upgrade has failed. A failed `-Syu` can leave newer
/// sync databases behind, so no later install in this run may use them, even
/// one that would not have upgraded first.
pub(super) fn check_upgrade_not_failed() -> Result<()> {
    if UPGRADE.get() == Some(&SystemUpgrade::Failed) {
        bail!("pacman -Syu already failed in this run");
    }
    Ok(())
}

pub(super) fn upgrade_declined() -> bool {
    UPGRADE.get() == Some(&SystemUpgrade::Declined)
}

/// `pacman -Syu`, at most once per run: `pacman` and `aur`, and the install
/// and upgrade passes of `mise bootstrap --upgrade`, all share one upgrade.
///
/// An attended run asks first, whichever manager gets here: the package prompt
/// names only that manager's packages. A declined upgrade stays declined for
/// the run, and the packages install against the databases already on disk.
/// A failed upgrade is not retried, and fails every later caller.
pub(super) fn full_upgrade(opts: &InstallOpts) -> Result<()> {
    check_upgrade_not_failed()?;
    if UPGRADE.get().is_some() {
        return Ok(());
    }
    let mut outcome = SystemUpgrade::Done;
    let args = full_upgrade_args();
    if opts.dry_run {
        miseprintln!("{}", sudo::argv("pacman", &args).join(" "));
    } else if !opts.ask
        || mise_ui::prompt::confirm("pacman: upgrade the whole system (pacman -Syu)?")?.is_yes()
    {
        sudo::run("pacman", &args, &[]).inspect_err(|_| {
            let _ = UPGRADE.set(SystemUpgrade::Failed);
        })?;
    } else {
        info!("pacman: system upgrade skipped");
        outcome = SystemUpgrade::Declined;
    }
    let _ = UPGRADE.set(outcome);
    Ok(())
}

fn parse_pacman_query(output: &str, requests: &[PackageRequest]) -> Vec<PackageStatus> {
    let mut installed: HashMap<&str, &str> = HashMap::new();
    for line in output.lines() {
        if let Some((name, version)) = line.split_once(' ') {
            installed.insert(name, version);
        }
    }
    requests
        .iter()
        .map(|req| {
            let state = match installed.get(req.name.as_str()) {
                Some(version) => package_state(req, version),
                None => PackageState::Missing,
            };
            PackageStatus {
                request: req.clone(),
                state,
                display_name: None,
            }
        })
        .collect()
}

fn package_state(req: &PackageRequest, version: &str) -> PackageState {
    // a pin matches the full version-pkgrel or just the version part (any
    // pkgrel)
    match &req.version {
        Some(requested)
            if version != requested && !version.starts_with(&format!("{requested}-")) =>
        {
            PackageState::VersionMismatch {
                installed: version.to_string(),
            }
        }
        _ => PackageState::Installed {
            version: version.to_string(),
        },
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct PacmanProvide {
    name: String,
    version: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
struct PacmanPackageMetadata {
    name: String,
    version: String,
    provides: HashSet<PacmanProvide>,
}

fn parse_pacman_info(output: &str) -> Vec<PacmanPackageMetadata> {
    let mut packages = Vec::new();
    let mut name = None;
    let mut version = None;
    let mut provides = HashSet::new();
    let mut reading_provides = false;
    for line in output.lines().chain(std::iter::once("")) {
        if line.trim().is_empty() {
            if let (Some(name), Some(version)) = (name.take(), version.take()) {
                packages.push(PacmanPackageMetadata {
                    name,
                    version,
                    provides: std::mem::take(&mut provides),
                });
            }
            reading_provides = false;
            continue;
        }
        if let Some((key, value)) = line.split_once(':') {
            reading_provides = false;
            match key.trim() {
                "Name" => name = Some(value.trim().to_string()),
                "Version" => version = Some(value.trim().to_string()),
                "Provides" => {
                    reading_provides = true;
                    provides.extend(parse_provides(value));
                }
                _ => {}
            }
        } else if reading_provides {
            provides.extend(parse_provides(line));
        }
    }
    packages
}

fn parse_provides(value: &str) -> impl Iterator<Item = PacmanProvide> + '_ {
    value
        .split_whitespace()
        .filter(|provide| *provide != "None")
        .map(|provide| {
            let (name, version) = provide
                .split_once('=')
                .map(|(name, version)| (name, Some(version.to_string())))
                .unwrap_or_else(|| (provide.split(['<', '>']).next().unwrap_or(provide), None));
            PacmanProvide {
                name: name.to_string(),
                version,
            }
        })
}

fn find_provider<'a>(
    packages: &'a [PacmanPackageMetadata],
    request: &PackageRequest,
    constraint_satisfied: bool,
    eligible: impl Fn(&PacmanPackageMetadata) -> bool,
) -> Option<&'a PacmanPackageMetadata> {
    packages
        .iter()
        .filter(|package| eligible(package))
        .find(|package| {
            package.name == request.name
                && (!constraint_satisfied
                    || request
                        .version
                        .as_ref()
                        .is_none_or(|version| pacman_version_matches(version, &package.version)))
        })
        .or_else(|| {
            packages
                .iter()
                .filter(|package| eligible(package))
                .find(|package| {
                    package.provides.iter().any(|provide| {
                        provide.name == request.name
                            && (!constraint_satisfied
                                || request.version.as_ref().is_none_or(|version| {
                                    provide.version.as_ref().is_some_and(|provided| {
                                        pacman_version_matches(version, provided)
                                    })
                                }))
                    })
                })
        })
}

fn matching_provider_names(packages: &[PacmanPackageMetadata], requested: &str) -> Vec<String> {
    packages
        .iter()
        .filter(|package| {
            package.name == requested
                || package
                    .provides
                    .iter()
                    .any(|provide| provide.name == requested)
        })
        .map(|package| package.name.clone())
        .collect()
}

fn pacman_version_matches(requested: &str, provided: &str) -> bool {
    // vercmp ships with pacman and uses the same libalpm version ordering as
    // dependency resolution. It intentionally considers e.g. 2.0 and
    // 2.0-13 equal, which a textual comparison cannot model correctly.
    match std::process::Command::new("vercmp")
        .args([provided, requested])
        .stdin(Stdio::null())
        .output()
    {
        Ok(output) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).trim() == "0"
        }
        // Unit tests and non-Arch development hosts do not necessarily have
        // vercmp. A real pacman installation always supplies it.
        _ => provided == requested || provided.starts_with(&format!("{requested}-")),
    }
}

/// Whether `version` is newer than `than` by pacman's rules. Unlike
/// [`pacman_version_matches`] this has no fallback: a wrong order would report
/// an update that is not one.
pub(super) async fn version_is_newer(version: &str, than: &str) -> Result<bool> {
    let output = updates::query("vercmp", &[version, than]).await?;
    let order = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<i32>();
    match order {
        Ok(order) if output.status.success() => Ok(order > 0),
        _ => bail!("vercmp could not compare {version} with {than}"),
    }
}

fn parse_pacman_deptest(output: &str) -> HashSet<&str> {
    output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect()
}

fn deptest_requirement(req: &PackageRequest) -> String {
    match &req.version {
        Some(version) => format!("{}={version}", req.name),
        None => req.name.clone(),
    }
}

pub(super) fn remove_args(names: &[String]) -> Vec<String> {
    let mut args = vec![
        "-R".to_string(),
        "--noconfirm".to_string(),
        "--".to_string(),
    ];
    args.extend(names.iter().cloned());
    args
}

async fn concrete_remove_names(pkgs: &[PackageRequest]) -> Result<Vec<String>> {
    let info = pacman_info().await?;
    let packages = parse_pacman_info(&info);
    let mut names = Vec::new();
    for pkg in pkgs {
        let providers = matching_provider_names(&packages, &pkg.name);
        if providers.is_empty() {
            return Err(jdx_err::err!(
                "pacman -Qi returned no provider for satisfied requirement '{}'",
                pkg.name
            ));
        }
        for provider in providers {
            if !names.contains(&provider) {
                names.push(provider);
            }
        }
    }
    Ok(names)
}

fn apply_provider_query<'a>(
    status: &mut PackageStatus,
    packages: &'a [PacmanPackageMetadata],
    constraint_satisfied: bool,
) -> Result<&'a PacmanPackageMetadata> {
    let provider = find_provider(packages, &status.request, constraint_satisfied, |_| true)
        .ok_or_else(|| {
            jdx_err::err!(
                "pacman -Qi returned no provider for satisfied requirement '{}'",
                status.request.name
            )
        })?;
    // The provider's package version is display metadata; pacman -T evaluates
    // the requested version against the version declared in Provides.
    status.state = if constraint_satisfied {
        PackageState::Installed {
            version: provider.version.clone(),
        }
    } else {
        PackageState::VersionMismatch {
            installed: provider.version.clone(),
        }
    };
    Ok(provider)
}

pub(super) async fn pacman_info() -> Result<String> {
    let args = ["-Qi"];
    debug!("$ pacman {}", args.join(" "));
    let output = tokio::process::Command::new("pacman")
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await?;
    if !output.status.success() {
        bail!(
            "pacman -Qi failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn is_missing_sync_db_warning(line: &str) -> bool {
    line.starts_with("warning: database file for '")
        && line.ends_with("' does not exist (use '-Sy' to download)")
}

async fn pacman_query(names: &[String]) -> Result<String> {
    if names.is_empty() {
        return Ok(String::new());
    }
    let mut args = vec!["-Q", "--"];
    args.extend(names.iter().map(String::as_str));
    debug!("$ pacman {}", args.join(" "));
    let output = tokio::process::Command::new("pacman")
        .args(&args)
        // pacman localizes diagnostics, so matching requires untranslated output
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await?;
    // pacman -Q exits 1 for missing packages while still printing installed ones to stdout
    // It also suggests -p/--file when a missing name is a readable file or directory
    let stderr = String::from_utf8_lossy(&output.stderr);
    // `-Q` reads only the local database. A fresh container has no sync
    // databases yet, which pacman warns about before the install downloads them.
    let diagnostics = stderr
        .lines()
        .filter(|line| !is_missing_sync_db_warning(line))
        .collect::<Vec<_>>();
    let missing = diagnostics
        .iter()
        .filter_map(|line| {
            line.strip_prefix("error: package '")?
                .strip_suffix("' was not found")
        })
        .filter(|name| names.iter().any(|requested| requested == name))
        .collect::<HashSet<_>>();
    let only_missing = !missing.is_empty()
        && diagnostics.iter().all(|line| {
            line.trim().is_empty()
                || missing.iter().any(|name| {
                    *line == format!("error: package '{name}' was not found")
                        || *line
                            == format!(
                                "warning: '{name}' is a file, you might want to use -p/--file."
                            )
                })
        });
    let valid_result = (output.status.success() && diagnostics.is_empty())
        || (output.status.code() == Some(1) && only_missing);
    if !valid_result {
        bail!("pacman -Q failed: {}", stderr.trim());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

async fn pacman_deptest(names: &[String]) -> Result<String> {
    if names.is_empty() {
        return Ok(String::new());
    }
    let mut args = vec!["-T", "--"];
    args.extend(names.iter().map(String::as_str));
    debug!("$ pacman {}", args.join(" "));
    let output = tokio::process::Command::new("pacman")
        .args(&args)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await?;
    // deptest returns 127 when at least one requirement is unsatisfied and
    // prints those requirements to stdout. Both 0 and 127 are normal.
    if !matches!(output.status.code(), Some(0 | 127)) {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("pacman -T failed: {}", stderr.trim());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

pub(super) async fn resolve_installed_provider(
    request: &PackageRequest,
    eligible_names: &HashSet<String>,
) -> Result<Option<(String, PackageState)>> {
    let requirement = deptest_requirement(request);
    let deptest = pacman_deptest(&[requirement]).await?;
    let unsatisfied = parse_pacman_deptest(&deptest);
    let constraint_satisfied = unsatisfied.is_empty();
    if !constraint_satisfied {
        if request.version.is_none() {
            return Ok(None);
        }
        let bare_deptest = pacman_deptest(std::slice::from_ref(&request.name)).await?;
        let bare_missing = parse_pacman_deptest(&bare_deptest);
        if !bare_missing.is_empty() {
            return Ok(None);
        }
    }

    let info = pacman_info().await?;
    let packages = parse_pacman_info(&info);
    let Some(provider) = find_provider(&packages, request, constraint_satisfied, |package| {
        eligible_names.contains(&package.name)
    }) else {
        return Ok(None);
    };
    let state = if constraint_satisfied {
        PackageState::Installed {
            version: provider.version.clone(),
        }
    } else {
        PackageState::VersionMismatch {
            installed: provider.version.clone(),
        }
    };
    Ok(Some((provider.name.clone(), state)))
}

/// Match the `name old -> new` rows of `pacman -Qu` or `checkupdates` to the
/// installed packages. `local` is `pacman -Q` and `foreign` is `pacman -Qm`,
/// the packages no database has. `pacman -Qu` says nothing about those, nor
/// about a name that another package provides. `keeps_ignored` is whether
/// `upgrade` leaves an ignored package alone: naming it overrides `IgnorePkg`.
fn parse_pacman_updates(
    updates: &str,
    local: &str,
    foreign: &str,
    keeps_ignored: bool,
    installed: &[PackageStatus],
) -> Vec<PackageUpdate> {
    let names = |output| -> HashSet<&str> {
        str::lines(output)
            .filter_map(|line| line.split_whitespace().next())
            .collect()
    };
    let (local, foreign) = (names(local), names(foreign));
    let updates = updates
        .lines()
        .filter_map(|line| {
            let columns = line.split_whitespace().collect::<Vec<_>>();
            match columns.as_slice() {
                [name, _, "->", available, marks @ ..] => {
                    Some((*name, (*available, marks.contains(&"[ignored]"))))
                }
                _ => None,
            }
        })
        .collect::<HashMap<_, _>>();
    installed
        .iter()
        .map(|status| {
            let name = status.request.name.as_str();
            if let Some((available, ignored)) = updates.get(name) {
                if *ignored && keeps_ignored {
                    PackageUpdate::held("pacman.conf ignores it", *available)
                } else {
                    PackageUpdate::outdated(*available)
                }
            } else if !local.contains(name) {
                PackageUpdate::unknown("another installed package provides it")
            } else if foreign.contains(name) {
                PackageUpdate::unknown("not in a pacman database on this machine")
            } else {
                PackageUpdate::current(status)
            }
        })
        .collect()
}

/// The options that choose the databases to compare with.
///
/// `pacman -Sy` without an upgrade leads to partial upgrades, so mise never
/// refreshes the databases for this. `checkupdates` from pacman-contrib syncs
/// a private copy instead, which needs fakeroot. Without it, the answer is as
/// old as the last sync.
async fn update_databases() -> Result<Vec<String>> {
    let has = |program| mise_util::file::which(program).is_some();
    let Some(db) = checkupdates_db().filter(|_| has("checkupdates") && has("fakeroot")) else {
        return Ok(vec![]);
    };
    let env = [("CHECKUPDATES_DB", db.as_os_str())];
    let output = updates::query_script("checkupdates", &env).await?;
    // 2: no updates
    if !matches!(output.status.code(), Some(0 | 2)) {
        return Err(updates::query_error("checkupdates", &[], &output));
    }
    // Its list leaves out ignored packages and says nothing about packages the
    // repositories dropped, so the caller asks pacman about the same databases.
    Ok(vec!["--dbpath".to_string(), db.to_string_lossy().into()])
}

/// Where `checkupdates` keeps its databases by default. pacman downloads as
/// another user when mise runs as root, so this has to be a place that every
/// user can reach, which mise's own cache is not.
fn checkupdates_db() -> Option<PathBuf> {
    if let Some(db) = std::env::var_os("CHECKUPDATES_DB").filter(|db| !db.is_empty()) {
        return Some(db.into());
    }
    #[cfg(unix)]
    {
        let name = format!("checkup-db-{}", nix::unistd::getuid());
        Some(std::env::temp_dir().join(name))
    }
    #[cfg(not(unix))]
    None
}

/// Pending updates as `name old -> new` rows, with ignored packages marked.
async fn pending_updates(databases: &[&str]) -> Result<String> {
    let args = [&["-Qu"], databases].concat();
    let output = updates::query("pacman", &args).await?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    // 1 with nothing on stderr: no updates. A package of a database that is
    // missing counts as foreign, so the warning about it is not a failure.
    let failed = stderr
        .lines()
        .any(|line| !line.trim().is_empty() && !is_missing_sync_db_warning(line));
    if !matches!(output.status.code(), Some(0 | 1)) || failed {
        bail!("pacman -Qu failed: {}", stderr.trim());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[async_trait(?Send)]
impl SystemPackageManager for PacmanManager {
    fn name(&self) -> &str {
        "pacman"
    }

    fn is_available(&self) -> bool {
        cfg!(target_os = "linux") && mise_util::file::which("pacman").is_some()
    }

    fn unavailable_reason(&self) -> String {
        if cfg!(target_os = "linux") {
            "pacman not found".to_string()
        } else {
            "only available on linux".to_string()
        }
    }

    async fn installed(&self, pkgs: &[PackageRequest]) -> Result<Vec<PackageStatus>> {
        if pkgs.is_empty() {
            return Ok(vec![]);
        }
        let names = pkgs.iter().map(|pkg| pkg.name.clone()).collect::<Vec<_>>();
        let stdout = pacman_query(&names).await?;
        let mut statuses = parse_pacman_query(&stdout, pkgs);
        let apparent_missing = statuses
            .iter()
            .filter(|status| matches!(status.state, PackageState::Missing))
            .map(|status| deptest_requirement(&status.request))
            .collect::<Vec<_>>();
        if apparent_missing.is_empty() {
            return Ok(statuses);
        }

        // Deptest tells us which apparent misses are genuinely unsatisfied.
        // Package metadata below maps satisfied virtual names back to their
        // concrete installed providers.
        let deptest = pacman_deptest(&apparent_missing).await?;
        let unsatisfied = parse_pacman_deptest(&deptest);
        // A failed version constraint can still have a provider for the bare
        // name. Distinguish that mismatch from a genuinely missing package.
        let versioned_unsatisfied = statuses
            .iter()
            .filter(|status| {
                status.request.version.is_some()
                    && unsatisfied.contains(deptest_requirement(&status.request).as_str())
            })
            .map(|status| status.request.name.clone())
            .collect::<Vec<_>>();
        let bare_deptest = pacman_deptest(&versioned_unsatisfied).await?;
        let bare_missing = parse_pacman_deptest(&bare_deptest);
        let info = pacman_info().await?;
        let packages = parse_pacman_info(&info);
        for status in statuses
            .iter_mut()
            .filter(|status| matches!(status.state, PackageState::Missing))
        {
            let constraint_satisfied =
                !unsatisfied.contains(deptest_requirement(&status.request).as_str());
            if !constraint_satisfied
                && (status.request.version.is_none()
                    || bare_missing.contains(status.request.name.as_str()))
            {
                continue;
            }
            let provider = apply_provider_query(status, &packages, constraint_satisfied)?;
            debug!(
                "pacman: {} is satisfied by installed provider {}",
                status.request.name, provider.name,
            );
        }
        Ok(statuses)
    }

    fn supports_version_pins(&self) -> bool {
        false
    }

    async fn updates(
        &self,
        installed: &[PackageStatus],
        _manager_options: &ManagerPackageOptions,
    ) -> Result<Vec<PackageUpdate>> {
        let databases = update_databases().await?;
        let databases = databases.iter().map(String::as_str).collect::<Vec<_>>();
        let pending = pending_updates(&databases).await?;
        let local = updates::query_stdout("pacman", &["-Q"]).await?;
        let (foreign, _) = super::aur::query_foreign_packages_in(&databases).await?;
        Ok(parse_pacman_updates(
            &pending,
            &local,
            &foreign,
            full_upgrade_enabled(),
            installed,
        ))
    }

    async fn install(&self, pkgs: &[PackageRequest], opts: &InstallOpts) -> Result<()> {
        // Arch repos only carry the latest version — pacman has no syntax to
        // install an older one, so a pin can be checked (status) but not
        // satisfied here; the CLI filters pinned requests out before calling
        if let Some(p) = pkgs.iter().find(|p| p.version.is_some()) {
            bail!(
                "pacman cannot install a pinned version ('{p}'): Arch repositories only \
                 provide the latest version"
            );
        }
        check_upgrade_not_failed()?;
        if opts.update || dbs_missing() {
            self.refresh(opts)?;
        }
        let mut args = vec![
            "-S".to_string(),
            "--noconfirm".to_string(),
            "--needed".to_string(),
            // `--` keeps package operands from being parsed as pacman options
            "--".to_string(),
        ];
        args.extend(pkgs.iter().map(|p| p.name.clone()));
        if opts.dry_run {
            miseprintln!("{}", sudo::argv("pacman", &args).join(" "));
            return Ok(());
        }
        sudo::run("pacman", &args, &[])
    }

    fn supports_remove(&self) -> bool {
        true
    }

    async fn remove(&self, pkgs: &[PackageRequest], opts: &InstallOpts) -> Result<()> {
        // A request may name a virtual capability satisfied through Provides.
        // Resolve each target through the local database immediately before
        // removal so pacman receives the concrete installed package identity.
        let names = concrete_remove_names(pkgs).await?;
        let args = remove_args(&names);
        if opts.dry_run {
            miseprintln!("{}", sudo::argv("pacman", &args).join(" "));
            return Ok(());
        }
        sudo::run("pacman", &args, &[])
    }

    fn upgrade_declined(&self) -> bool {
        upgrade_declined()
    }

    async fn upgrade(&self, pkgs: &[PackageRequest], opts: &InstallOpts) -> Result<()> {
        // The full upgrade covers every configured package. Naming them in a
        // following `-S --noconfirm` would also override `IgnorePkg`.
        if full_upgrade_enabled() {
            return full_upgrade(opts);
        }
        let names = pkgs.iter().map(|pkg| pkg.name.clone()).collect::<Vec<_>>();
        let stdout = pacman_query(&names).await?;
        let installed_names = stdout
            .lines()
            .filter_map(|line| line.split_once(' ').map(|(name, _)| name))
            .collect::<HashSet<_>>();
        let pkgs = pkgs
            .iter()
            .filter(|pkg| installed_names.contains(pkg.name.as_str()))
            .collect::<Vec<_>>();
        let skipped = names.len() - pkgs.len();
        if skipped > 0 {
            warn!(
                "pacman: {skipped} package(s) satisfied by an installed provider; skipping targeted upgrade"
            );
        }
        if pkgs.is_empty() {
            return Ok(());
        }
        // refresh sync DBs, then -S --needed upgrades exactly the named
        // packages that are outdated. Note: Arch officially supports only
        // full-system upgrades (-Syu); upgrading individual packages is a
        // partial upgrade — documented as a caveat in the pacman docs page.
        self.refresh(opts)?;
        let mut args = vec![
            "-S".to_string(),
            "--noconfirm".to_string(),
            "--needed".to_string(),
            "--".to_string(),
        ];
        args.extend(pkgs.iter().map(|p| p.name.clone()));
        if opts.dry_run {
            miseprintln!("{}", sudo::argv("pacman", &args).join(" "));
            return Ok(());
        }
        sudo::run("pacman", &args, &[])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(name: &str, version: Option<&str>) -> PackageRequest {
        PackageRequest {
            name: name.to_string(),
            version: version.map(str::to_string),
            tap_url: None,
            desired: crate::PackageDesiredState::Present,
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_pacman_query_file_advisory() {
        let dir = tempfile::tempdir().unwrap();
        let pacman = dir.path().join("pacman");
        let mut env = mise_util::testing::EnvVarGuard::new();
        let path = std::env::join_paths(std::iter::once(dir.path().to_path_buf()).chain(
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
        ))
        .unwrap();
        env.set("PATH", path);
        let missing = "error: package 'fish' was not found\n";
        let advisory = "warning: 'fish' is a file, you might want to use -p/--file.\n";
        let no_db = "warning: database file for 'core' does not exist (use '-Sy' to download)\n";
        let cases = [
            (0, String::new(), true),
            (0, no_db.to_string(), true),
            (1, format!("{no_db}{missing}"), true),
            (1, no_db.to_string(), false),
            (0, advisory.to_string(), false),
            (1, missing.to_string(), true),
            (1, format!("{missing}{advisory}"), true),
            (1, advisory.to_string(), false),
            (
                1,
                format!("{missing}error: could not open database\n"),
                false,
            ),
            (
                1,
                format!("{missing}warning: 'git' is a file, you might want to use -p/--file.\n"),
                false,
            ),
            (2, format!("{missing}{advisory}"), false),
        ];
        for (code, stderr, accepted) in cases {
            std::fs::write(
                &pacman,
                format!(
                    "#!/bin/sh\n\
                     [ \"$LC_ALL\" = C ] || exit 99\n\
                     [ \"$*\" = '-Q -- curl fish' ] || exit 98\n\
                     printf 'curl 8.19.0-1\\n'\n\
                     cat >&2 <<'STDERR'\n{stderr}STDERR\n\
                     exit {code}\n"
                ),
            )
            .unwrap();
            mise_util::file::make_executable(&pacman).unwrap();
            let result = pacman_query(&["curl".to_string(), "fish".to_string()]).await;
            if accepted {
                assert_eq!(result.unwrap(), "curl 8.19.0-1\n");
            } else {
                assert!(result.is_err(), "accepted exit {code}: {stderr}");
            }
        }
    }

    #[test]
    fn test_full_upgrade_args_are_noninteractive() {
        assert_eq!(full_upgrade_args(), ["-Syu", "--noconfirm"]);
    }

    #[test]
    fn test_parse_pacman_query() {
        let requests = vec![
            req("bc", None),
            req("nonexistent", None),
            req("zsh", Some("5.9")),
            req("tmux", Some("3.3")),
        ];
        let output = "bc 1.08.2-1\nzsh 5.9-5\ntmux 3.4-2\n";
        let statuses = parse_pacman_query(output, &requests);
        assert_eq!(
            statuses[0].state,
            PackageState::Installed {
                version: "1.08.2-1".to_string()
            }
        );
        assert_eq!(statuses[1].state, PackageState::Missing);
        // a version-only pin matches any pkgrel
        assert_eq!(
            statuses[2].state,
            PackageState::Installed {
                version: "5.9-5".to_string()
            }
        );
        // a different installed version must not satisfy a pin
        assert_eq!(
            statuses[3].state,
            PackageState::VersionMismatch {
                installed: "3.4-2".to_string()
            }
        );
    }

    #[test]
    fn test_apply_provider_query() {
        let mut status = PackageStatus {
            request: req("mariadb-clients", Some("12.3.2")),
            state: PackageState::Missing,
            display_name: None,
        };

        // pacman -T validated the version declared by Provides even though the
        // provider package has a different version of its own.
        let packages = parse_pacman_info(
            "Name            : percona-server-clients\n\
             Version         : 9.7.1_1-1\n\
             Provides        : mariadb-clients=12.3.2\n\
                               mysql-clients\n\
             Description     : database clients\n",
        );
        let provider = apply_provider_query(&mut status, &packages, true).unwrap();

        assert_eq!(provider.name, "percona-server-clients");
        assert!(
            provider
                .provides
                .iter()
                .any(|provide| provide.name == "mariadb-clients")
        );
        assert!(
            provider
                .provides
                .iter()
                .any(|provide| provide.name == "mysql-clients")
        );
        assert_eq!(
            status.state,
            PackageState::Installed {
                version: "9.7.1_1-1".to_string()
            }
        );
    }

    #[test]
    fn test_find_provider_prefers_exact_package_name() {
        let packages = parse_pacman_info(
            "Name            : alternate-foo\n\
             Version         : 2.0-1\n\
             Provides        : foo\n\
             \n\
             Name            : foo\n\
             Version         : 1.0-1\n\
             Provides        : None\n",
        );

        assert_eq!(
            find_provider(&packages, &req("foo", None), true, |_| true)
                .unwrap()
                .name,
            "foo"
        );
    }

    #[test]
    fn test_find_provider_matches_virtual_version() {
        let packages = parse_pacman_info(
            "Name            : foo-one\n\
             Version         : 10.0-1\n\
             Provides        : foo=1\n\
             \n\
             Name            : foo-two\n\
             Version         : 20.0-1\n\
             Provides        : foo=2.0-13\n",
        );

        assert_eq!(
            find_provider(&packages, &req("foo", Some("2.0")), true, |_| true)
                .unwrap()
                .name,
            "foo-two"
        );
    }

    #[test]
    fn test_find_provider_filters_ineligible_exact_match() {
        let packages = parse_pacman_info(
            "Name            : foo\n\
             Version         : 1.0-1\n\
             Provides        : None\n\
             \n\
             Name            : aur-foo\n\
             Version         : 2.0-1\n\
             Provides        : foo\n",
        );

        assert_eq!(
            find_provider(&packages, &req("foo", None), true, |package| {
                package.name == "aur-foo"
            })
            .unwrap()
            .name,
            "aur-foo"
        );
    }

    #[test]
    fn test_matching_provider_names_returns_every_provider() {
        let packages = parse_pacman_info(
            "Name            : foo-one\n\
             Version         : 1.0-1\n\
             Provides        : foo\n\
             \n\
             Name            : foo-two\n\
             Version         : 2.0-1\n\
             Provides        : foo\n",
        );

        assert_eq!(
            matching_provider_names(&packages, "foo"),
            ["foo-one", "foo-two"]
        );
    }

    #[test]
    fn test_remove_args_remove_exact_packages_without_cascading() {
        assert_eq!(
            remove_args(&["omarchy".to_string(), "omarchy-settings".to_string()]),
            ["-R", "--noconfirm", "--", "omarchy", "omarchy-settings"]
        );
    }

    #[test]
    fn test_apply_provider_query_version_mismatch() {
        let mut status = PackageStatus {
            request: req("virtual-package", Some("2.0")),
            state: PackageState::Missing,
            display_name: None,
        };

        let packages = parse_pacman_info(
            "Name            : provider-package\n\
             Version         : 2.0-1\n\
             Provides        : virtual-package=1.0\n",
        );
        apply_provider_query(&mut status, &packages, false).unwrap();

        assert_eq!(
            status.state,
            PackageState::VersionMismatch {
                installed: "2.0-1".to_string()
            }
        );
    }

    #[test]
    fn test_deptest_requirement_includes_version() {
        assert_eq!(
            deptest_requirement(&req("virtual-package", Some("2.0"))),
            "virtual-package=2.0"
        );
        assert_eq!(
            deptest_requirement(&req("virtual-package", None)),
            "virtual-package"
        );
    }

    #[test]
    fn test_parse_pacman_deptest() {
        let missing = parse_pacman_deptest("missing-one\nmissing-two\n");
        assert_eq!(missing, HashSet::from(["missing-one", "missing-two"]));
    }

    #[test]
    fn updates_are_unknown_without_a_database() {
        use crate::updates::testing::installed;
        let packages = [
            installed("glibc", "2.44-1"),
            installed("linux", "7.0-1"),
            installed("bash", "5.3.20-1"),
            installed("sh", "5.3.20-1"),
            installed("yay", "13.0.0-1"),
        ];
        let updates = "glibc 2.44-1 -> 2.44+r118-1\nlinux 7.0-1 -> 7.1-1 [ignored]\n";
        let local = "bash 5.3.20-1\nglibc 2.44-1\nlinux 7.0-1\nyay 13.0.0-1\n";
        let foreign = "yay 13.0.0-1\n";
        // a full upgrade respects IgnorePkg, and naming a package overrides it
        assert_eq!(
            parse_pacman_updates(updates, local, foreign, true, &packages)[1],
            PackageUpdate::held("pacman.conf ignores it", "7.1-1")
        );
        assert_eq!(
            parse_pacman_updates(updates, local, foreign, false, &packages),
            [
                PackageUpdate::outdated("2.44+r118-1"),
                PackageUpdate::outdated("7.1-1"),
                PackageUpdate::current(&packages[2]),
                PackageUpdate::unknown("another installed package provides it"),
                PackageUpdate::unknown("not in a pacman database on this machine"),
            ]
        );
    }
}
