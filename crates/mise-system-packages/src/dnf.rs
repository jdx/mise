use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;

use async_trait::async_trait;
use jdx_err::{WrapErr, bail};

use super::{InstallOpts, PackageRequest, PackageState, PackageStatus, SystemPackageManager};
use crate::options::ManagerPackageOptions;
use crate::updates::{self, PackageUpdate, UpdateState};
use jdx_err::Result;
use mise_settings::Settings;
use mise_settings::SystemPackagesOstree;
use mise_ui::sudo;

#[derive(Debug, Clone)]
pub struct RpmDownload {
    url: url::Url,
    sha256: String,
}

impl RpmDownload {
    pub fn new(name: &str, url: &str, sha256: &str) -> Result<Self> {
        if name.is_empty()
            || name.starts_with('-')
            || !name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._+-".contains(&c))
        {
            bail!("dnf:{name}: an RPM download requires a package name");
        }
        let parsed =
            url::Url::parse(url).wrap_err_with(|| format!("dnf:{name}: invalid RPM URL"))?;
        if !url.starts_with("https://") || parsed.scheme() != "https" || !parsed.has_host() {
            bail!("dnf:{name}: RPM downloads require HTTPS");
        }
        if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!("dnf:{name}: sha256 must be a 64-character hex digest");
        }
        Ok(Self {
            url: parsed,
            sha256: sha256.to_ascii_lowercase(),
        })
    }

    async fn verify(&self, name: &str, path: &Path, rpm: &str) -> Result<()> {
        mise_util::hash::ensure_checksum(path, &self.sha256, None, "sha256")?;
        let actual = updates::query_stdout(
            rpm,
            &[
                "-qp",
                "--qf",
                "%{NAME}",
                path.to_str()
                    .ok_or_else(|| jdx_err::err!("invalid RPM path"))?,
            ],
        )
        .await?;
        if actual != name {
            bail!("dnf:{name}: downloaded RPM declares package {actual:?}");
        }
        Ok(())
    }
}

fn rpm_for<'a>(options: &'a ManagerPackageOptions, name: &str) -> Option<&'a RpmDownload> {
    match options {
        ManagerPackageOptions::Dnf { rpms, .. } => rpms.get(name),
        _ => None,
    }
}

/// RedHat-family (Fedora, RHEL, CentOS, Rocky, Alma) via dnf
#[derive(Default)]
pub struct DnfManager {}

impl DnfManager {
    pub fn new() -> Self {
        Self::default()
    }
}

/// Set by systemd's ostree integration on a host booted from an ostree image
/// (Silverblue, Kinoite, Bazzite, secureblue, ...). It is absent inside a
/// bootc/Containerfile build, where `dnf` works normally.
const OSTREE_BOOTED: &str = "/run/ostree-booted";

/// Whether this host runs from an ostree image, whatever
/// `system_packages.ostree` says.
pub fn ostree_booted() -> bool {
    ostree_booted_at(Path::new(OSTREE_BOOTED))
}

fn ostree_booted_at(marker: &Path) -> bool {
    marker.exists()
}

fn layering_on(ostree: bool) -> bool {
    ostree && Settings::get().system_packages.ostree == SystemPackagesOstree::Layer
}

fn ostree_error(verb: &str) -> jdx_err::Report {
    jdx_err::err!(
        "cannot {verb} dnf packages: this host is booted from an ostree image, so /usr is read-only\n\
         Bake the packages into the image, install them in a toolbox, or let mise layer them with rpm-ostree:\n  \
         mise settings set system_packages.ostree layer"
    )
}

const PENDING_REBOOT: &str = "pending reboot";

/// One transaction for the whole batch: each rpm-ostree call builds a new
/// deployment. Pins do not apply (see [`SystemPackageManager::supports_version_pins`]).
fn ostree_install_args(pkgs: &[PackageRequest]) -> Vec<String> {
    let mut args = vec![
        "install".to_string(),
        "--idempotent".to_string(),
        "--allow-inactive".to_string(),
    ];
    args.extend(pkgs.iter().map(|p| p.name.clone()));
    args
}

fn ostree_uninstall_args(pkgs: &[PackageRequest]) -> Vec<String> {
    let mut args = vec!["uninstall".to_string()];
    args.extend(pkgs.iter().map(|p| p.name.clone()));
    args
}

/// Layered package requests from `rpm-ostree status --json`.
#[derive(Debug, Default, PartialEq, Eq)]
struct OstreeRequests {
    /// requested by the booted deployment
    booted: Vec<String>,
    /// requested by the deployment the next boot uses
    next: Vec<String>,
    /// actually overlaid in the booted deployment; a request for a package
    /// the base image already provides is inactive and not listed here
    booted_layered: Vec<String>,
    /// actually overlaid in the deployment the next boot uses
    next_layered: Vec<String>,
}

fn parse_requests(json: &str) -> Result<OstreeRequests> {
    let status = serde_json::from_str::<serde_json::Value>(json)
        .wrap_err("could not parse `rpm-ostree status --json`")?;
    let Some(deployments) = status["deployments"].as_array() else {
        bail!("`rpm-ostree status --json` listed no deployments");
    };
    let names = |d: &serde_json::Value, key: &str| -> Vec<String> {
        d[key]
            .as_array()
            .map(|pkgs| {
                pkgs.iter()
                    .filter_map(|p| p.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    let flag = |d: &serde_json::Value, key: &str| d[key].as_bool().unwrap_or(false);
    let booted = deployments.iter().find(|d| flag(d, "booted"));
    // deployments are listed in boot order, so the first one boots next: the
    // staged deployment, or a rollback target that was never staged
    let next = deployments.first().or(booted);
    let of =
        |d: Option<&serde_json::Value>, key: &str| d.map(|d| names(d, key)).unwrap_or_default();
    Ok(OstreeRequests {
        booted: of(booted, "requested-packages"),
        next: of(next, "requested-packages"),
        booted_layered: of(booted, "packages"),
        next_layered: of(next, "packages"),
    })
}

async fn ostree_requests() -> Result<OstreeRequests> {
    let output = tokio::process::Command::new("rpm-ostree")
        .args(["status", "--json"])
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .wrap_err("failed to run rpm-ostree status")?;
    if !output.status.success() {
        bail!(
            "rpm-ostree status failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    parse_requests(&String::from_utf8_lossy(&output.stdout))
}

/// `rpm -q` sees only the booted image, so fold in what the next deployment
/// will hold:
/// - a package requested for the next deployment but not yet booted counts as
///   installed (`pending reboot`), so later runs do not request it again; a
///   pinned request is left alone, since the pin cannot be checked or honored
/// - a package overlaid in the booted deployment whose request was dropped is
///   pending removal and counts as missing, so declaring it present requests
///   it again and declaring it absent does not uninstall it twice; an inactive
///   request for a package the base provides stays installed
fn apply_requests(statuses: &mut [PackageStatus], requests: &OstreeRequests) {
    for status in statuses {
        let name = &status.request.name;
        let wanted_next = requests.next.contains(name);
        match &status.state {
            PackageState::Missing if wanted_next && status.request.version.is_none() => {
                status.state = PackageState::Installed {
                    version: PENDING_REBOOT.to_string(),
                };
            }
            PackageState::Installed { .. }
                if requests.booted_layered.contains(name) && !wanted_next =>
            {
                status.state = PackageState::Missing;
            }
            _ => {}
        }
    }
}

// Never add `--` here: DNF5 rejects it on subcommands like install/upgrade.
// Pins use rpm NEVRA syntax (name-version) which dnf accepts positionally.
fn pkg_operand(p: &PackageRequest) -> String {
    if group_id(p).is_some() {
        // groups have no version; `dnf install @group` works on dnf4 and dnf5
        return p.name.clone();
    }
    match &p.version {
        Some(v) => format!("{}-{v}", p.name),
        None => p.name.clone(),
    }
}

fn install_args(pkgs: &[PackageRequest], opts: &InstallOpts) -> Vec<String> {
    let mut args = vec!["install".to_string(), "-y".to_string()];
    if opts.update {
        args.push("--refresh".to_string());
    }
    args.extend(pkgs.iter().map(pkg_operand));
    args
}

/// `@development-tools` names a comps group rather than an rpm package.
fn group_id(p: &PackageRequest) -> Option<&str> {
    p.name.strip_prefix('@')
}

fn upgrade_args(pkgs: &[PackageRequest]) -> Vec<String> {
    // --refresh: expire cached metadata so "upgrade" actually sees new
    // versions; `dnf upgrade <pkg>` only touches already-installed
    // packages (a pin downgrade would need `dnf install name-version`,
    // which the install path already provides)
    let mut args = vec![
        "upgrade".to_string(),
        "-y".to_string(),
        "--refresh".to_string(),
    ];
    args.extend(
        pkgs.iter()
            .filter(|p| group_id(p).is_none())
            .map(pkg_operand),
    );
    args
}

fn group_upgrade_args(pkgs: &[PackageRequest]) -> Vec<String> {
    let mut args = vec![
        "group".to_string(),
        "upgrade".to_string(),
        "-y".to_string(),
        "--refresh".to_string(),
    ];
    args.extend(pkgs.iter().filter_map(group_id).map(str::to_string));
    args
}

/// Ids of installed groups from `dnf group list --installed`. dnf5 prints a
/// table whose first column is the id; dnf4 with `-v` prints `Name (id)`.
fn parse_group_list(output: &str, dnf5: bool) -> Vec<String> {
    let mut ids = vec![];
    for line in output.lines().skip(usize::from(dnf5)) {
        let line = line.trim();
        if dnf5 {
            if let Some(first) = line.split_whitespace().next() {
                ids.push(first.to_string());
            }
        } else if let Some(rest) = line.strip_suffix(')')
            && let Some((_, id)) = rest.rsplit_once('(')
        {
            ids.push(id.to_string());
        }
    }
    ids
}

fn parse_group_query(output: &str, requests: &[PackageRequest], dnf5: bool) -> Vec<PackageStatus> {
    let installed = parse_group_list(output, dnf5);
    requests
        .iter()
        .map(|req| PackageStatus {
            request: req.clone(),
            state: match group_id(req) {
                Some(id) if installed.iter().any(|i| i == id) => PackageState::Installed {
                    version: "group".to_string(),
                },
                _ => PackageState::Missing,
            },
            display_name: None,
        })
        .collect()
}

fn parse_rpm_query(output: &str, requests: &[PackageRequest]) -> Vec<PackageStatus> {
    let mut installed: HashMap<&str, &str> = HashMap::new();
    for line in output.lines() {
        if let Some((name, version)) = line.split_once('\t') {
            installed.insert(name, version);
        }
    }
    requests
        .iter()
        .map(|req| {
            let state = match installed.get(req.name.as_str()) {
                // a pin must match the installed version-release exactly, or
                // its version part (a version-only pin matches any release)
                Some(version) => match &req.version {
                    Some(requested)
                        if *version != requested
                            && !version.starts_with(&format!("{requested}-")) =>
                    {
                        PackageState::VersionMismatch {
                            installed: version.to_string(),
                        }
                    }
                    _ => PackageState::Installed {
                        version: version.to_string(),
                    },
                },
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

impl DnfManager {
    /// The tool that changes packages here: rpm-ostree when layering on an
    /// ostree host, dnf everywhere else.
    fn backend(&self) -> &'static str {
        if layering_on(ostree_booted()) {
            "rpm-ostree"
        } else {
            "dnf"
        }
    }

    async fn installed_rpms(&self, pkgs: &[PackageRequest]) -> Result<Vec<PackageStatus>> {
        let mut args = vec![
            "-q".to_string(),
            "--qf".to_string(),
            "%{NAME}\\t%{VERSION}-%{RELEASE}\\n".to_string(),
        ];
        args.extend(pkgs.iter().map(|p| p.name.clone()));
        debug!("$ rpm {}", args.join(" "));
        let output = tokio::process::Command::new("rpm")
            .args(&args)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await?;
        // rpm -q exits nonzero when any package is not installed; "package X
        // is not installed" goes to stdout or stderr depending on rpm version
        // and won't match the \t format either way — absent packages parse as
        // Missing. Only fail on rpm errors unrelated to missing packages.
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !output.status.success()
            && !stderr.is_empty()
            && !stderr.lines().all(|l| {
                l.trim().is_empty() || l.contains("is not installed") || l.contains("no packages")
            })
        {
            bail!("rpm -q failed: {}", stderr.trim());
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut statuses = parse_rpm_query(&stdout, pkgs);
        // without layering, status stays on `rpm -q` and needs no rpm-ostree
        if layering_on(ostree_booted()) {
            apply_requests(&mut statuses, &ostree_requests().await?);
        }
        Ok(statuses)
    }

    async fn installed_groups(&self, groups: &[PackageRequest]) -> Result<Vec<PackageStatus>> {
        // dnf4 only prints group ids with -v; dnf5 has no such flag and
        // always prints the id column
        let version = tokio::process::Command::new("dnf")
            .arg("--version")
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output()
            .await?;
        if !version.status.success() {
            bail!(
                "dnf --version failed: {}",
                String::from_utf8_lossy(&version.stderr).trim()
            );
        }
        let dnf5 = String::from_utf8_lossy(&version.stdout).contains("dnf5");
        let mut args = vec!["group", "list", "--installed", "--hidden"];
        if !dnf5 {
            args.push("-v");
        }
        debug!("$ dnf {}", args.join(" "));
        let output = tokio::process::Command::new("dnf")
            .args(&args)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await?;
        if !output.status.success() {
            bail!(
                "dnf group list failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(parse_group_query(
            &String::from_utf8_lossy(&output.stdout),
            groups,
            dnf5,
        ))
    }
}

/// A line of `dnf versionlock list`.
#[derive(Debug, PartialEq, Eq)]
enum Lock<'a> {
    /// dnf 4: only what this pattern matches may be installed
    Only(&'a str),
    /// dnf 4: everything but what this pattern matches may be installed
    Not(&'a str),
    /// dnf 5, which applies its locks to queries by itself
    Applied,
}

/// The locked packages. dnf 4 prints `name-epoch:version-release.arch`, with
/// `!` before a version it leaves out; dnf 5 prints `Package name: name`.
fn parse_locks(locks: &str) -> Vec<(&str, Lock<'_>)> {
    locks
        .lines()
        .filter_map(|line| {
            if let Some(name) = line.strip_prefix("Package name:") {
                return Some((name.trim(), Lock::Applied));
            }
            let line = line.trim();
            let pattern = line.strip_prefix('!').unwrap_or(line);
            let (name, epoch) = pattern.split_once(':')?.0.rsplit_once('-')?;
            let lock = if pattern == line {
                Lock::Only(pattern)
            } else {
                Lock::Not(pattern)
            };
            let is_epoch = epoch.chars().all(|c| c.is_ascii_digit());
            is_epoch.then_some((name, lock))
        })
        .collect()
}

/// The `name version-release` rows of `newer` that are not in `allowed`, as the
/// operands that name them.
fn ruled_out(newer: &str, allowed: &str) -> Vec<String> {
    let allowed = query_rows(allowed);
    query_rows(newer)
        .into_iter()
        .flat_map(|(name, versions)| versions.into_iter().map(move |version| (name, version)))
        .filter(|(name, version)| !allowed.get(name).is_some_and(|all| all.contains(version)))
        .map(|(name, version)| format!("{name}-{version}"))
        .collect()
}

/// The `name version-release` rows of `dnf repoquery`. A name can have several,
/// such as one per architecture.
fn query_rows(output: &str) -> HashMap<&str, Vec<&str>> {
    let mut rows: HashMap<&str, Vec<&str>> = HashMap::new();
    for (name, version) in output.lines().filter_map(|l| l.trim().split_once(' ')) {
        rows.entry(name).or_default().push(version);
    }
    rows
}

/// Match the rows of `dnf repoquery` runs to the installed packages: `offered`
/// has everything in the repositories, and the others only what dnf would
/// upgrade to. That is `unlocked` for the locked packages if they weren't, and
/// `pinned` for the versions that pins allow.
fn parse_dnf_updates(
    upgrades: &str,
    offered: &str,
    unlocked: &str,
    pinned: &str,
    installed: &[PackageStatus],
) -> Vec<PackageUpdate> {
    let [upgrades, offered, unlocked, pinned] =
        [upgrades, offered, unlocked, pinned].map(query_rows);
    let newest = |rows: &HashMap<&str, Vec<&str>>, name| {
        let version = rows.get(name)?.last()?;
        Some(version.to_string())
    };
    installed
        .iter()
        .map(|status| {
            let name = status.request.name.as_str();
            if group_id(&status.request).is_some() {
                return PackageUpdate::unknown("dnf groups have no version");
            }
            // a lock can allow some of the newer versions
            let update = if let Some(available) = newest(&upgrades, name) {
                PackageUpdate::outdated(available)
            } else if let Some(available) = newest(&unlocked, name) {
                PackageUpdate::held("dnf versionlock locks it", available)
            } else if let Some(versions) = offered.get(name) {
                // another architecture can be at another version
                let installed = status.state.installed_version().unwrap_or_default();
                if versions.contains(&installed) {
                    PackageUpdate::current(status)
                } else {
                    PackageUpdate::new(UpdateState::Current, versions[0])
                }
            } else {
                PackageUpdate::unknown("not in an enabled dnf repository")
            };
            let pin = status.request.version.as_ref();
            update.with_pinned(pin.and_then(|_| newest(&pinned, name)))
        })
        .collect()
}

#[async_trait(?Send)]
impl SystemPackageManager for DnfManager {
    fn name(&self) -> &str {
        "dnf"
    }

    fn is_available(&self) -> bool {
        cfg!(target_os = "linux") && mise_util::file::which(self.backend()).is_some()
    }

    fn unavailable_reason(&self) -> String {
        if cfg!(target_os = "linux") {
            format!("{} not found", self.backend())
        } else {
            "only available on linux".to_string()
        }
    }

    async fn apply_sources(
        &self,
        manager_options: &ManagerPackageOptions,
        opts: &InstallOpts,
    ) -> Result<()> {
        let ManagerPackageOptions::Dnf { repos, .. } = manager_options else {
            return Ok(());
        };
        // an ostree host that does not layer packages refuses to install
        // them, so nothing would use the repositories
        let ostree = ostree_booted();
        if ostree && !layering_on(ostree) {
            return Ok(());
        }
        let mut failures = super::dnf_repos::apply(repos, opts.dry_run, opts.ask).await?;
        match failures.len() {
            0 => Ok(()),
            1 => Err(failures.remove(0)),
            count => {
                let details = failures
                    .iter()
                    .map(|err| format!("  {err:#}"))
                    .collect::<Vec<_>>();
                bail!("{count} dnf repositories failed:\n{}", details.join("\n"))
            }
        }
    }

    async fn installed(&self, pkgs: &[PackageRequest]) -> Result<Vec<PackageStatus>> {
        if pkgs.is_empty() {
            return Ok(vec![]);
        }
        if let Some(p) = pkgs
            .iter()
            .find(|p| group_id(p).is_some() && p.version.is_some())
        {
            bail!(
                "dnf group {} cannot be pinned to a version; use \"latest\"",
                p.name
            );
        }
        if pkgs.iter().any(|p| p.name.starts_with("@^")) {
            bail!("dnf environment groups (@^name) are not supported; use the group ids instead");
        }
        let (groups, plain): (Vec<_>, Vec<_>) =
            pkgs.iter().cloned().partition(|p| group_id(p).is_some());
        let mut statuses = if groups.is_empty() {
            vec![]
        } else if layering_on(ostree_booted()) {
            // rpm-ostree has no groups, and dnf may not even be installed
            bail!("rpm-ostree cannot layer the dnf group {}", groups[0].name);
        } else {
            self.installed_groups(&groups).await?
        };
        if !plain.is_empty() {
            statuses.extend(self.installed_rpms(&plain).await?);
        }
        // restore the caller's order, one status per request even with
        // duplicate names
        let mut by_name: HashMap<String, Vec<PackageStatus>> = HashMap::new();
        for st in statuses {
            by_name.entry(st.request.name.clone()).or_default().push(st);
        }
        Ok(pkgs
            .iter()
            .filter_map(|p| {
                let list = by_name.get_mut(&p.name)?;
                (!list.is_empty()).then(|| list.remove(0))
            })
            .collect())
    }

    fn supports_version_pins(&self) -> bool {
        // rpm-ostree layering cannot pin: it would fight base-image updates.
        // Without layering, pins must reach `install` so it can explain the error.
        !layering_on(ostree_booted())
    }

    fn supports_remove(&self) -> bool {
        layering_on(ostree_booted())
    }

    async fn remove(&self, pkgs: &[PackageRequest], opts: &InstallOpts) -> Result<()> {
        // only packages requested for the next deployment can be uninstalled,
        // which includes an inactive request for a package the base image
        // provides; a base package with no request is never touched
        let layered = ostree_requests().await?.next;
        let (pkgs, base): (Vec<_>, Vec<_>) = pkgs
            .iter()
            .cloned()
            .partition(|p| layered.contains(&p.name));
        if !pkgs.is_empty() {
            let args = ostree_uninstall_args(&pkgs);
            if opts.dry_run {
                miseprintln!("{}", sudo::argv("rpm-ostree", &args).join(" "));
            } else {
                sudo::run("rpm-ostree", &args, &[])?;
                miseprintln!("dnf: reboot to finish removing the layered packages");
            }
        }
        // the layered packages above are already queued; report the rest
        // rather than let the driver say they were removed
        if !base.is_empty() {
            bail!(
                "cannot remove {}: part of the base image and not requested as a layered package",
                base.iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        Ok(())
    }

    async fn updates(
        &self,
        installed: &[PackageStatus],
        manager_options: &ManagerPackageOptions,
    ) -> Result<Vec<PackageUpdate>> {
        if ostree_booted() {
            let reason = "rpm-ostree updates packages together with the system image";
            return Ok(vec![PackageUpdate::unknown(reason); installed.len()]);
        }
        // Repository candidates say nothing about the declared artifact.
        let direct = |s: &PackageStatus| rpm_for(manager_options, &s.request.name).is_some();
        let parse = |upgrades: &str, offered: &str, unlocked: &str, pinned: &str| {
            let mut results = parse_dnf_updates(upgrades, offered, unlocked, pinned, installed);
            for (status, result) in installed.iter().zip(&mut results) {
                if direct(status) {
                    *result = PackageUpdate::unknown("direct RPM downloads are checked on upgrade");
                }
            }
            results
        };
        let names = installed
            .iter()
            .filter(|status| group_id(&status.request).is_none() && !direct(status))
            .map(|status| status.request.name.as_str())
            .collect::<Vec<_>>();
        if names.is_empty() {
            return Ok(parse("", "", "", ""));
        }
        // As a normal user, dnf keeps metadata in a cache of that user's own.
        // dnf 5 prints `\t` as it is, so the columns are separated by a space.
        let format = ["--qf", "%{name} %{version}-%{release}\\n"];
        let query = [&["-q", "repoquery"][..], &format].concat();
        let offered = [&query[..], &["--latest-limit=1"], &names].concat();
        let offered = updates::query_stdout("dnf", &offered).await?;
        // dnf 4 fails here when its versionlock plugin is not installed
        let locks = updates::query("dnf", &["-q", "versionlock", "list"]).await?;
        let locks = if locks.status.success() {
            String::from_utf8_lossy(&locks.stdout).into_owned()
        } else {
            debug!(
                "dnf versionlock list failed ({}), so no locks",
                locks.status
            );
            String::new()
        };
        let mut locks = parse_locks(&locks);
        locks.retain(|(name, _)| names.contains(name));

        // dnf knows what it would upgrade to, by epoch and architecture too
        let query = [&query[..], &["--upgrades"]].concat();
        let latest = [&query[..], &["--latest-limit=1"]].concat();
        // what there is without the locks
        let unlocked = if locks.is_empty() {
            String::new()
        } else {
            let locked = locks.iter().map(|(name, _)| *name).collect::<Vec<_>>();
            let unlocked = [&latest[..], &["--setopt=disable_excludes=*"], &locked].concat();
            updates::query_stdout("dnf", &unlocked).await?
        };
        // dnf 4 ignores its locks in queries, so what they rule out is excluded
        let mut excludes = vec![];
        let (mut only, mut patterns) = (vec![], vec![]);
        for (name, lock) in &locks {
            match lock {
                Lock::Only(pattern) => {
                    only.push(*name);
                    patterns.push(*pattern);
                }
                Lock::Not(pattern) => excludes.push(pattern.to_string()),
                Lock::Applied => {}
            }
        }
        if !only.is_empty() {
            let newer = updates::query_stdout("dnf", &[&query[..], &only].concat()).await?;
            let allowed = updates::query_stdout("dnf", &[&query[..], &patterns].concat()).await?;
            excludes.extend(ruled_out(&newer, &allowed));
        }
        let excludes = excludes.iter().map(|spec| format!("--exclude={spec}"));
        let excludes = excludes.collect::<Vec<_>>();
        let excludes = excludes.iter().map(String::as_str).collect::<Vec<_>>();
        let latest = [&latest[..], &excludes].concat();

        let upgrades = updates::query_stdout("dnf", &[&latest[..], &names].concat()).await?;
        // the same operands as for `upgrade`
        let pinned = installed
            .iter()
            .filter(|status| status.request.version.is_some())
            .filter(|status| group_id(&status.request).is_none() && !direct(status))
            .map(|status| pkg_operand(&status.request))
            .collect::<Vec<_>>();
        let pinned = if pinned.is_empty() {
            String::new()
        } else {
            let pinned = pinned.iter().map(String::as_str).collect::<Vec<_>>();
            updates::query_stdout("dnf", &[&latest[..], &pinned].concat()).await?
        };
        Ok(parse(&upgrades, &offered, &unlocked, &pinned))
    }

    async fn install_with_options(
        &self,
        pkgs: &[PackageRequest],
        opts: &InstallOpts,
        options: &ManagerPackageOptions,
    ) -> Result<()> {
        self.transaction(pkgs, opts, options, false).await
    }

    async fn upgrade_with_options(
        &self,
        pkgs: &[PackageRequest],
        opts: &InstallOpts,
        options: &ManagerPackageOptions,
    ) -> Result<()> {
        self.transaction(pkgs, opts, options, true).await
    }

    async fn install(&self, pkgs: &[PackageRequest], opts: &InstallOpts) -> Result<()> {
        self.install_on(ostree_booted(), pkgs, opts)
    }

    async fn upgrade(&self, pkgs: &[PackageRequest], opts: &InstallOpts) -> Result<()> {
        self.upgrade_on(ostree_booted(), pkgs, opts)
    }
}

impl DnfManager {
    // Keep the original names for status, removal and post-upgrade checks.
    // Only the transaction sees local paths. Verify the whole batch before sudo.
    async fn transaction(
        &self,
        pkgs: &[PackageRequest],
        opts: &InstallOpts,
        options: &ManagerPackageOptions,
        upgrade: bool,
    ) -> Result<()> {
        let ostree = ostree_booted();
        let mut operands = pkgs.to_vec();
        let mut staging: Option<tempfile::TempDir> = None;
        for (index, pkg) in operands.iter_mut().enumerate() {
            let Some(download) = rpm_for(options, &pkg.name) else {
                continue;
            };
            if ostree {
                bail!("rpm-ostree cannot layer a direct RPM download");
            }
            if opts.dry_run {
                miseprintln!(
                    "dnf:{}: download from {} and verify SHA-256 {} and RPM name",
                    pkg.name,
                    download.url.origin().ascii_serialization(),
                    download.sha256
                );
                pkg.name = format!("<verified-{}.rpm>", pkg.name);
                continue;
            }
            let dir = match &staging {
                Some(dir) => dir,
                None => staging.insert(tempfile::tempdir()?),
            };
            let path = dir.path().canonicalize()?.join(format!("{index}.rpm"));
            mise_util::http::HTTP
                .download_file(download.url.clone(), &path, None)
                .await?;
            download.verify(&pkg.name, &path, "rpm").await?;
            pkg.name = path.display().to_string();
        }
        if upgrade {
            self.upgrade_on(ostree, &operands, opts)
        } else {
            self.install_on(ostree, &operands, opts)
        }
    }

    fn install_on(&self, ostree: bool, pkgs: &[PackageRequest], opts: &InstallOpts) -> Result<()> {
        if ostree {
            return Self::layer(pkgs, opts);
        }
        let args = install_args(pkgs, opts);
        if opts.dry_run {
            miseprintln!("{}", sudo::argv("dnf", &args).join(" "));
            return Ok(());
        }
        sudo::run("dnf", &args, &[])
    }

    fn layer(pkgs: &[PackageRequest], opts: &InstallOpts) -> Result<()> {
        if !layering_on(true) {
            return Err(ostree_error("install"));
        }
        if let Some(g) = pkgs.iter().find(|p| group_id(p).is_some()) {
            bail!("rpm-ostree cannot layer the dnf group {}", g.name);
        }
        // the driver already skips pinned entries (supports_version_pins)
        let refresh = vec!["refresh-md".to_string()];
        let args = ostree_install_args(pkgs);
        if opts.dry_run {
            if opts.update {
                miseprintln!("{}", sudo::argv("rpm-ostree", &refresh).join(" "));
            }
            miseprintln!("{}", sudo::argv("rpm-ostree", &args).join(" "));
            return Ok(());
        }
        if opts.update {
            sudo::run("rpm-ostree", &refresh, &[])?;
        }
        sudo::run("rpm-ostree", &args, &[])?;
        miseprintln!("dnf: reboot to start using the layered packages");
        Ok(())
    }

    fn upgrade_on(&self, ostree: bool, pkgs: &[PackageRequest], opts: &InstallOpts) -> Result<()> {
        if ostree {
            if !layering_on(true) {
                return Err(ostree_error("upgrade"));
            }
            // an Ok here would make the driver report the packages as already
            // up to date
            bail!(
                "cannot upgrade layered dnf packages one by one: they update together with the base image\n\
                 Run `rpm-ostree upgrade` to update this host"
            );
        }
        let mut runs = vec![];
        if pkgs.iter().any(|p| group_id(p).is_none()) {
            runs.push(upgrade_args(pkgs));
        }
        if pkgs.iter().any(|p| group_id(p).is_some()) {
            runs.push(group_upgrade_args(pkgs));
        }
        for args in runs {
            if opts.dry_run {
                miseprintln!("{}", sudo::argv("dnf", &args).join(" "));
            } else {
                sudo::run("dnf", &args, &[])?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rpm_download_requires_https_checksum_and_name() {
        let digest = "ab".repeat(32);
        let url = "https://example.org/tool.rpm";
        for name in ["@tools", "-y", "/tmp/tool.rpm", "tool*"] {
            assert!(RpmDownload::new(name, url, &digest).is_err());
        }
        assert!(RpmDownload::new("tool", "http://example.org/tool.rpm", &digest).is_err());
        for bad in ["no_check", &"x".repeat(64)] {
            assert!(RpmDownload::new("tool", url, bad).is_err());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rpm_download_checks_digest_before_querying_name() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("fixture.rpm");
        let rpm = dir.path().join("rpm");
        let rpm = rpm.to_str().unwrap();
        std::fs::write(
            rpm,
            r#"#!/bin/sh
[ "$1 $2 $3" = "-qp --qf %{NAME}" ] && cat "$4"
"#,
        )?;
        std::fs::set_permissions(rpm, std::fs::Permissions::from_mode(0o700))?;
        std::fs::write(&path, "tool")?;
        let digest = mise_util::hash::file_hash_sha256(&path, None)?;
        let spec = RpmDownload::new("tool", "https://example.org/tool.rpm", &digest)?;
        spec.verify("tool", &path, rpm).await?;
        assert!(
            spec.verify("other", &path, rpm)
                .await
                .unwrap_err()
                .to_string()
                .contains("declares package")
        );
        std::fs::write(&path, "changed")?;
        assert!(
            spec.verify("tool", &path, "nonexistent-rpm")
                .await
                .unwrap_err()
                .to_string()
                .to_lowercase()
                .contains("checksum")
        );
        Ok(())
    }

    fn req(name: &str, version: Option<&str>) -> PackageRequest {
        PackageRequest {
            name: name.to_string(),
            version: version.map(str::to_string),
            tap_url: None,
            desired: crate::PackageDesiredState::Present,
        }
    }

    #[test]
    fn test_ostree_error_names_the_setting() {
        let msg = ostree_error("install").to_string();
        assert!(msg.contains("ostree"));
        assert!(msg.contains("system_packages.ostree layer"));
    }

    #[test]
    fn test_ostree_marker_decides_booted() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ostree-booted");
        assert!(!ostree_booted_at(&marker));
        std::fs::write(&marker, "").unwrap();
        assert!(ostree_booted_at(&marker));
    }

    #[test]
    fn test_ostree_args() {
        let pkgs = vec![req("gimp", None), req("htop", None)];
        assert_eq!(
            ostree_install_args(&pkgs),
            vec![
                "install",
                "--idempotent",
                "--allow-inactive",
                "gimp",
                "htop"
            ]
        );
        assert_eq!(
            ostree_uninstall_args(&pkgs),
            vec!["uninstall", "gimp", "htop"]
        );
    }

    #[test]
    fn test_requests_follow_the_next_boot_deployment() {
        let json = r#"{"deployments":[
            {"staged":true,"requested-packages":["gimp"],"packages":["gimp"]},
            {"booted":true,"requested-packages":["old","inactive"],"packages":["old"]}]}"#;
        assert_eq!(
            parse_requests(json).unwrap(),
            OstreeRequests {
                booted: vec!["old".to_string(), "inactive".to_string()],
                next: vec!["gimp".to_string()],
                booted_layered: vec!["old".to_string()],
                next_layered: vec!["gimp".to_string()],
            }
        );
        // after a rollback the first deployment boots next without being staged
        let json = r#"{"deployments":[
            {"requested-packages":["rolled"]},
            {"booted":true,"requested-packages":["old"]}]}"#;
        assert_eq!(parse_requests(json).unwrap().next, vec!["rolled"]);
        let json = r#"{"deployments":[{"booted":true,"requested-packages":["old"]}]}"#;
        assert_eq!(parse_requests(json).unwrap().next, vec!["old"]);
        // unreadable state is an error, not an empty request list
        assert!(parse_requests("not json").is_err());
        assert!(parse_requests("{}").is_err());
    }

    #[test]
    fn test_pending_installs_and_removals() {
        let requests = OstreeRequests {
            booted: vec!["old".to_string(), "base".to_string()],
            next: vec!["gimp".to_string(), "pinned".to_string()],
            // "base" was requested inactively: the base image provides it
            booted_layered: vec!["old".to_string()],
            next_layered: vec!["gimp".to_string(), "pinned".to_string()],
        };
        let mut statuses = parse_rpm_query(
            "old\t1-1\nbase\t1-1\n",
            &[
                req("gimp", None),
                req("htop", None),
                req("old", None),
                req("base", None),
                req("pinned", Some("1.0")),
            ],
        );
        apply_requests(&mut statuses, &requests);
        assert_eq!(
            statuses[0].state,
            PackageState::Installed {
                version: "pending reboot".to_string()
            }
        );
        assert_eq!(statuses[1].state, PackageState::Missing);
        // layered in the booted deployment, request dropped: pending removal
        assert_eq!(statuses[2].state, PackageState::Missing);
        // an inactive request for a base-image package stays installed
        assert!(statuses[3].state.is_installed());
        // a pinned request is not satisfied by a pending unpinned one
        assert_eq!(statuses[4].state, PackageState::Missing);
    }

    #[test]
    fn test_ostree_host_rejects_install_unless_layering() {
        let mgr = DnfManager::new();
        let pkgs = vec![req("gimp", None)];
        let opts = InstallOpts {
            dry_run: true,
            update: false,
            ask: false,
        };
        let err = mgr.install_on(true, &pkgs, &opts).unwrap_err().to_string();
        assert!(err.contains("system_packages.ostree layer"));
        // upgrade fails the same way, rather than reporting success
        let err = mgr.upgrade_on(true, &pkgs, &opts).unwrap_err().to_string();
        assert!(err.contains("cannot upgrade"));
        // without the marker, a dry run goes on to print the dnf command
        assert!(mgr.install_on(false, &pkgs, &opts).is_ok());
        assert!(mgr.upgrade_on(false, &pkgs, &opts).is_ok());
    }

    #[test]
    fn test_install_args_no_separator() {
        let pkgs = vec![req("ripgrep", None), req("bat", Some("0.24.0"))];
        let opts = InstallOpts {
            dry_run: false,
            update: false,
            ask: false,
        };
        let args = install_args(&pkgs, &opts);
        // DNF5 rejects a bare `--` on subcommands; it must never appear
        assert!(args.iter().all(|a| a != "--"));
        assert_eq!(args, vec!["install", "-y", "ripgrep", "bat-0.24.0"]);
    }

    #[test]
    fn test_install_args_update_adds_refresh() {
        let pkgs = vec![req("ripgrep", None)];
        let opts = InstallOpts {
            dry_run: false,
            update: true,
            ask: false,
        };
        let args = install_args(&pkgs, &opts);
        assert!(args.iter().all(|a| a != "--"));
        // --refresh precedes the operands, after the subcommand flags
        assert_eq!(args, vec!["install", "-y", "--refresh", "ripgrep"]);
    }

    #[test]
    fn test_upgrade_args_no_separator() {
        let pkgs = vec![req("ripgrep", None), req("bat", Some("0.24.0"))];
        let args = upgrade_args(&pkgs);
        assert!(args.iter().all(|a| a != "--"));
        assert_eq!(
            args,
            vec!["upgrade", "-y", "--refresh", "ripgrep", "bat-0.24.0"]
        );
    }

    #[test]
    fn test_group_requests() {
        let pkgs = vec![req("@development-tools", None), req("bat", None)];
        let opts = InstallOpts {
            dry_run: false,
            update: false,
            ask: false,
        };
        assert_eq!(
            install_args(&pkgs, &opts),
            vec!["install", "-y", "@development-tools", "bat"]
        );
        assert_eq!(
            upgrade_args(&pkgs),
            vec!["upgrade", "-y", "--refresh", "bat"]
        );
        assert_eq!(
            group_upgrade_args(&pkgs),
            vec!["group", "upgrade", "-y", "--refresh", "development-tools"]
        );
    }

    #[test]
    fn test_parse_group_query() {
        let requests = vec![
            req("@development-tools", None),
            req("@virtualization", None),
        ];
        // dnf5 table
        let dnf5 = "ID                Name              Installed\ndevelopment-tools Development Tools yes\n";
        let st = parse_group_query(dnf5, &requests, true);
        assert!(matches!(st[0].state, PackageState::Installed { .. }));
        assert_eq!(st[1].state, PackageState::Missing);
        // dnf4 -v
        let dnf4 = "Installed Groups:\n   Development Tools (development-tools)\n";
        let st = parse_group_query(dnf4, &requests, false);
        assert!(matches!(st[0].state, PackageState::Installed { .. }));
        assert_eq!(st[1].state, PackageState::Missing);
    }

    #[test]
    fn test_parse_rpm_query() {
        let requests = vec![
            req("bc", None),
            req("nonexistent", None),
            req("bash", Some("5.2.26-3.fc40")),
            req("glib2-devel", None),
            req("zsh", Some("5.8-1.fc40")),
            req("tmux", Some("3.4")),
        ];
        let output = "bc\t1.07.1-14.fc39\npackage nonexistent is not installed\nbash\t5.2.26-3.fc40\nglib2\t2.80.0-1.fc40\nzsh\t5.9-2.fc40\ntmux\t3.4-3.fc40\n";
        let statuses = parse_rpm_query(output, &requests);
        assert_eq!(
            statuses[0].state,
            PackageState::Installed {
                version: "1.07.1-14.fc39".to_string()
            }
        );
        assert_eq!(statuses[1].state, PackageState::Missing);
        // a version-release pin matches the full installed version-release
        assert_eq!(
            statuses[2].state,
            PackageState::Installed {
                version: "5.2.26-3.fc40".to_string()
            }
        );
        // an installed "glib2" must not satisfy a "glib2-devel" request
        assert_eq!(statuses[3].state, PackageState::Missing);
        // a different installed version must not satisfy a pin
        assert_eq!(
            statuses[4].state,
            PackageState::VersionMismatch {
                installed: "5.9-2.fc40".to_string()
            }
        );
        // a version-only pin matches any release
        assert_eq!(
            statuses[5].state,
            PackageState::Installed {
                version: "3.4-3.fc40".to_string()
            }
        );
    }

    #[test]
    fn updates_need_a_repository_that_offers_the_package() {
        use crate::updates::testing::installed;
        let packages = [
            installed("glibc", "2.34-83.el9"),
            installed("setup", "2.13.7-10.el9"),
            installed("local", "1.0-1"),
            installed("@development", "installed"),
        ];
        // dnf 4 ends each row with an empty line
        assert_eq!(
            parse_dnf_updates(
                "glibc 2.34-290.el9_9.3\n\n",
                "glibc 2.34-290.el9_9.3\n\nsetup 2.13.7-10.el9\n\n",
                "",
                "",
                &packages
            ),
            [
                PackageUpdate::outdated("2.34-290.el9_9.3"),
                PackageUpdate::current(&packages[1]),
                PackageUpdate::unknown("not in an enabled dnf repository"),
                PackageUpdate::unknown("dnf groups have no version"),
            ]
        );
    }

    #[test]
    fn locked_packages_are_held() {
        use crate::updates::testing::installed;
        let packages = [
            installed("bash", "5.1.8-6.el9_1"),
            installed("curl", "8.9.1-2.fc41"),
        ];
        // dnf 4
        assert_eq!(
            parse_locks("bash-0:5.1.8-6.el9_1.*\n!curl-0:8.9.1-3.fc41.*\n"),
            [
                ("bash", Lock::Only("bash-0:5.1.8-6.el9_1.*")),
                ("curl", Lock::Not("curl-0:8.9.1-3.fc41.*")),
            ]
        );
        // dnf 5
        let locked = parse_locks(
            "# Added by 'versionlock add' command on 2026-12-31 21:53:14\n\
             Package name: curl\nevr = 8.9.1-2.fc41\n",
        );
        assert_eq!(locked, [("curl", Lock::Applied)]);
        // which leaves the update out
        let offered = "bash 5.1.8-9.el9\ncurl 8.9.1-4.fc41\n";
        let unlocked = "curl 8.9.1-4.fc41\n";
        assert_eq!(
            parse_dnf_updates("bash 5.1.8-9.el9\n", offered, unlocked, "", &packages),
            [
                PackageUpdate::outdated("5.1.8-9.el9"),
                PackageUpdate::held("dnf versionlock locks it", "8.9.1-4.fc41"),
            ]
        );
        // a lock can allow some of the newer versions
        let newer = "bash 5.3-1\nbash 5.2-1\n";
        assert_eq!(ruled_out(newer, "bash 5.2-1\n"), ["bash-5.3-1"]);
        assert_eq!(ruled_out(newer, ""), ["bash-5.3-1", "bash-5.2-1"]);
        let allowed = &parse_dnf_updates("bash 5.2-1\n", offered, "bash 5.3-1\n", "", &packages)[0];
        assert_eq!(*allowed, PackageUpdate::outdated("5.2-1"));
        // a lock on the newest version, or a newer one, keeps nothing back
        let current = &parse_dnf_updates("", "curl 8.9.1-1.fc41\n", "", "", &packages[1..])[0];
        assert_eq!(current.state, UpdateState::Current);
    }

    #[test]
    fn dnf_answers_for_pins_and_architectures() {
        use crate::updates::testing::installed;
        let mut pinned = installed("openssl", "3.0.7-24.el9");
        pinned.request.version = Some("3.5.9".to_string());
        // the i686 package is not installed, so dnf has no upgrade to it
        let packages = [pinned, installed("glibc", "2.34-1.el9")];
        let offered = "openssl 3.5.10-1.el9_9\nglibc 2.34-2.el9\nglibc 2.34-1.el9\n";
        assert_eq!(
            parse_dnf_updates(
                "openssl 3.5.10-1.el9_9\n",
                offered,
                "",
                "openssl 3.5.9-1.el9_9\n",
                &packages
            ),
            [
                PackageUpdate::outdated("3.5.10-1.el9_9")
                    .with_pinned(Some("3.5.9-1.el9_9".to_string())),
                PackageUpdate::current(&packages[1]),
            ]
        );
    }
}
