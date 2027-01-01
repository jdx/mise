use std::collections::BTreeMap;
use std::process::Stdio;

use async_trait::async_trait;
use jdx_err::bail;

use super::{
    InstallOpts, PackageDesiredState, PackageRequest, PackageState, PackageStatus,
    SystemPackageManager,
};
use crate::options::ManagerPackageOptions;
use jdx_err::Result;

// APPINSTALLER_CLI_ERROR_NO_APPLICATIONS_FOUND. WinGet returns the HRESULT as
// a signed process exit code on Windows.
const NO_APPLICATIONS_FOUND: i32 = -1_978_335_212;
const UPDATE_NOT_APPLICABLE: i32 = -1_978_335_189;
// E_ACCESSDENIED, 0x80070005.
const ACCESS_DENIED: i32 = -2_147_024_891;

/// What `winget --scope` takes.
const SCOPES: [&str; 2] = ["user", "machine"];

/// What `winget --installer-type` takes.
const INSTALLER_TYPES: [&str; 12] = [
    "appx", "burn", "exe", "font", "inno", "msi", "msix", "msstore", "nullsoft", "portable", "wix",
    "zip",
];

/// Per-package options from a table-form `[bootstrap.packages]` entry, named
/// after the winget flags they become.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WingetOptions {
    /// Install for the current user or for the whole machine.
    pub scope: Option<String>,
    /// Which of the package's installers to use.
    pub installer_type: Option<String>,
    /// Arguments for the installer, in place of the ones winget would pass.
    pub override_args: Option<String>,
}

impl WingetOptions {
    /// Check the values, so a misspelled one is reported where the entry is
    /// read rather than when winget runs.
    pub fn validate(&self, name: &str) -> jdx_err::Result<()> {
        if let Some(scope) = &self.scope
            && !SCOPES.contains(&scope.as_str())
        {
            bail!("winget:{name}: invalid scope '{scope}'; use \"user\" or \"machine\"");
        }
        if let Some(installer_type) = &self.installer_type
            && !INSTALLER_TYPES.contains(&installer_type.as_str())
        {
            bail!(
                "winget:{name}: invalid installer_type '{installer_type}'; use one of {}",
                INSTALLER_TYPES.join(", ")
            );
        }
        if let Some(args) = &self.override_args
            && args.trim().is_empty()
        {
            bail!("winget:{name}: override must not be empty");
        }
        Ok(())
    }
}

/// The options declared for a package, if it has any.
fn winget_options<'a>(options: &'a ManagerPackageOptions, name: &str) -> Option<&'a WingetOptions> {
    match options {
        ManagerPackageOptions::Winget { packages } => packages.get(name),
        _ => None,
    }
}

/// Rejects two spellings of one package ID whose entries set different options.
/// Both would reach winget, and the one that runs last would win.
pub fn check_option_conflicts(
    pkgs: &[PackageRequest],
    options: &ManagerPackageOptions,
) -> Result<()> {
    for (index, pkg) in pkgs.iter().enumerate() {
        for other in &pkgs[index + 1..] {
            if pkg.desired == PackageDesiredState::Present
                && pkg.name.eq_ignore_ascii_case(&other.name)
                && winget_options(options, &pkg.name) != winget_options(options, &other.name)
            {
                bail!(
                    "[bootstrap.packages]: 'winget:{}' and 'winget:{}' name the same package but \
                     set a different scope, installer_type or override; declare it once",
                    pkg.name,
                    other.name
                );
            }
        }
    }
    Ok(())
}

/// Options keyed by package ID, as [`ManagerPackageOptions::Winget`] holds them.
pub type WingetPackages = BTreeMap<String, WingetOptions>;

/// Windows Package Manager via winget.
pub(crate) struct WingetManager {}

impl WingetManager {
    /// Creates a WinGet package manager.
    pub(crate) fn new() -> Self {
        Self {}
    }

    /// Refreshes configured WinGet sources before a mutating operation.
    async fn refresh(&self, dry_run: bool) -> Result<()> {
        let args = source_update_args();
        if dry_run {
            miseprintln!("winget {}", args.join(" "));
            return Ok(());
        }
        run_winget(&args, "source update", &[]).await
    }
}

/// Builds the non-interactive source refresh arguments.
fn source_update_args() -> Vec<String> {
    ["source", "update", "--disable-interactivity"]
        .into_iter()
        .map(str::to_string)
        .collect()
}

/// Builds a query that accepts source agreements before a mutating operation.
fn accept_source_agreements_args(request: &PackageRequest) -> Vec<String> {
    let mut args = list_args(request, None);
    args.insert(args.len() - 1, "--accept-source-agreements".to_string());
    args
}

/// Builds a side-effect-free exact-ID installed-state query. With a declared
/// scope, a package installed only in the other one does not match.
fn list_args(request: &PackageRequest, options: Option<&WingetOptions>) -> Vec<String> {
    let mut args = vec!["list", "--id", request.name.as_str(), "--exact"];
    if let Some(scope) = options.and_then(|options| options.scope.as_deref()) {
        args.extend(["--scope", scope]);
    }
    args.push("--disable-interactivity");
    args.into_iter().map(str::to_string).collect()
}

/// Builds exact-ID install or upgrade arguments for a package request.
fn package_args(
    command: &str,
    request: &PackageRequest,
    options: Option<&WingetOptions>,
) -> Vec<String> {
    let mut args = vec![
        command.to_string(),
        "--id".to_string(),
        request.name.clone(),
        "--exact".to_string(),
    ];
    if let Some(version) = &request.version {
        args.extend(["--version".to_string(), version.clone()]);
    }
    if let Some(options) = options {
        for (flag, value) in [
            ("--scope", &options.scope),
            ("--installer-type", &options.installer_type),
            ("--override", &options.override_args),
        ] {
            if let Some(value) = value {
                args.extend([flag.to_string(), value.clone()]);
            }
        }
    }
    args.extend([
        "--silent".to_string(),
        "--accept-source-agreements".to_string(),
        "--accept-package-agreements".to_string(),
        "--disable-interactivity".to_string(),
    ]);
    args
}

/// Compares installed versions with an optional opaque version pin.
fn package_state(request: &PackageRequest, installed: &[String]) -> PackageState {
    if let Some(requested) = &request.version
        && installed.iter().any(|version| version == requested)
    {
        return PackageState::Installed {
            version: requested.clone(),
        };
    }

    let installed = installed[0].clone();
    match &request.version {
        Some(_) => PackageState::VersionMismatch { installed },
        None => PackageState::Installed { version: installed },
    }
}

/// Extracts every installed version from exact-ID WinGet list rows. WinGet
/// prints an ID in its own spelling, which can differ in case from the request.
fn parse_list_rows(output: &str, package_id: &str) -> Vec<String> {
    let folded_id = package_id.to_ascii_lowercase();
    output
        .lines()
        .filter_map(|line| {
            line.to_ascii_lowercase()
                .match_indices(&folded_id)
                .filter_map(|(offset, _)| {
                    let before = &line[..offset];
                    let after = &line[offset + package_id.len()..];
                    let bounded_before = before.chars().next_back().is_none_or(char::is_whitespace);
                    let bounded_after = after.chars().next().is_none_or(char::is_whitespace);
                    if bounded_before && bounded_after {
                        after.split_whitespace().next().map(str::to_string)
                    } else {
                        None
                    }
                })
                .last()
        })
        .collect()
}

/// Classifies WinGet list output as installed, missing, or failed.
fn query_state(
    code: Option<i32>,
    stdout: &str,
    stderr: &str,
    request: &PackageRequest,
) -> Result<PackageState> {
    match code {
        Some(0) => {
            let installed = parse_list_rows(stdout, &request.name);
            if installed.is_empty() {
                return Err(jdx_err::err!(
                    "winget list succeeded but returned no parseable row for '{}'",
                    request.name
                ));
            }
            Ok(package_state(request, &installed))
        }
        Some(NO_APPLICATIONS_FOUND) => Ok(PackageState::Missing),
        _ => {
            let detail = [stdout.trim(), stderr.trim()]
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            bail!("winget list failed for '{}': {}", request.name, detail);
        }
    }
}

/// The output of a `winget list` query.
struct ListOutput {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl ListOutput {
    fn state(&self, request: &PackageRequest) -> Result<PackageState> {
        query_state(self.code, &self.stdout, &self.stderr, request)
    }

    fn versions(&self, request: &PackageRequest) -> Vec<String> {
        parse_list_rows(&self.stdout, &request.name)
    }
}

/// The state of a package in the machine scope, worked out from what is
/// installed in any scope and what is installed for the user.
fn machine_state(
    request: &PackageRequest,
    any: &ListOutput,
    user: &ListOutput,
) -> Result<PackageState> {
    if any.state(request)? == PackageState::Missing {
        return Ok(PackageState::Missing);
    }
    let mut machine = any.versions(request);
    if user.state(request)? != PackageState::Missing {
        for version in user.versions(request) {
            if let Some(index) = machine.iter().position(|other| *other == version) {
                machine.remove(index);
            }
        }
    }
    Ok(if machine.is_empty() {
        PackageState::Missing
    } else {
        package_state(request, &machine)
    })
}

/// Queries one package without accepting agreements or changing WinGet state.
///
/// Some WinGet versions refuse `list --scope machine` without administrator
/// rights, because they also look for packages provisioned for every user.
/// Status must not need elevation, so those fall back to the other queries.
async fn query_package(
    request: &PackageRequest,
    options: Option<&WingetOptions>,
) -> Result<PackageStatus> {
    let scoped = run_list(list_args(request, options)).await?;
    let machine = options.is_some_and(|options| options.scope.as_deref() == Some("machine"));
    let state = if machine && scoped.code == Some(ACCESS_DENIED) {
        let user = WingetOptions {
            scope: Some("user".to_string()),
            ..Default::default()
        };
        let any = run_list(list_args(request, None)).await?;
        let user = run_list(list_args(request, Some(&user))).await?;
        machine_state(request, &any, &user)?
    } else {
        scoped.state(request)?
    };
    Ok(PackageStatus {
        request: request.clone(),
        state,
        display_name: None,
    })
}

/// Runs one `winget list` query.
async fn run_list(args: Vec<String>) -> Result<ListOutput> {
    debug!("$ winget {}", args.join(" "));
    let output = tokio::process::Command::new("winget")
        .args(args)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await?;
    Ok(ListOutput {
        code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

/// Returns whether an exit code is successful for the current operation.
fn command_succeeded(code: Option<i32>, accepted_exit_codes: &[i32]) -> bool {
    code == Some(0) || code.is_some_and(|code| accepted_exit_codes.contains(&code))
}

/// Runs WinGet and accepts only zero plus explicitly allowed no-op codes.
async fn run_winget(args: &[String], action: &str, accepted_exit_codes: &[i32]) -> Result<()> {
    debug!("$ winget {}", shell_words::join(args));
    let status = tokio::process::Command::new("winget")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .await?;
    if !command_succeeded(status.code(), accepted_exit_codes) {
        bail!("winget {action} failed with {status}");
    }
    Ok(())
}

/// Applies a WinGet command to each requested package in order.
async fn run_packages(
    command: &str,
    pkgs: &[PackageRequest],
    dry_run: bool,
    options: &ManagerPackageOptions,
    accepted_exit_codes: &[i32],
) -> Result<()> {
    for pkg in pkgs {
        let args = package_args(command, pkg, winget_options(options, &pkg.name));
        if dry_run {
            miseprintln!("winget {}", shell_words::join(&args));
        } else {
            run_winget(
                &args,
                &format!("{command} {}", pkg.name),
                accepted_exit_codes,
            )
            .await?;
        }
    }
    Ok(())
}

/// Warns when WinGet installed a package and still does not list it as
/// requested: the next apply would install it again, without saying why.
async fn warn_about_repeated_install(
    pkg: &PackageRequest,
    manager_options: &ManagerPackageOptions,
) {
    let options = winget_options(manager_options, &pkg.name);
    match query_package(pkg, options).await {
        Ok(status) => {
            if let Some(message) = repeated_install(&status, options) {
                warn!("{message}");
            }
        }
        // The install itself worked, so this must not fail the run.
        Err(err) => debug!("winget: could not check '{}' again: {err}", pkg.name),
    }
}

/// Why the next apply would install a package again that was just installed.
fn repeated_install(status: &PackageStatus, options: Option<&WingetOptions>) -> Option<String> {
    let name = &status.request.name;
    let seen = match &status.state {
        PackageState::Missing => match options.and_then(|options| options.scope.as_deref()) {
            Some(scope) => format!("does not list it in the {scope} scope"),
            None => "does not list it".to_string(),
        },
        PackageState::VersionMismatch { installed } => {
            format!("lists version {installed} instead of the pinned one")
        }
        _ => return None,
    };
    Some(format!(
        "winget installed '{name}' but {seen}, so mise will install it again next time; see https://mise.jdx.dev/bootstrap/packages/winget.html#packages-installed-on-every-run"
    ))
}

#[async_trait(?Send)]
impl SystemPackageManager for WingetManager {
    fn name(&self) -> &str {
        "winget"
    }

    fn is_available(&self) -> bool {
        cfg!(windows) && mise_util::file::which_spawnable("winget").is_some()
    }

    fn unavailable_reason(&self) -> String {
        if cfg!(windows) {
            "winget not found".to_string()
        } else {
            "only available on windows".to_string()
        }
    }

    /// WinGet matches `--id --exact` case-insensitively, so two spellings of
    /// one package ID are one package.
    fn package_identity(&self, name: &str) -> Option<String> {
        Some(name.to_ascii_lowercase())
    }

    async fn installed(&self, pkgs: &[PackageRequest]) -> Result<Vec<PackageStatus>> {
        self.installed_with_options(pkgs, &ManagerPackageOptions::None)
            .await
    }

    async fn installed_with_options(
        &self,
        pkgs: &[PackageRequest],
        manager_options: &ManagerPackageOptions,
    ) -> Result<Vec<PackageStatus>> {
        let mut statuses = Vec::with_capacity(pkgs.len());
        for pkg in pkgs {
            let options = winget_options(manager_options, &pkg.name);
            statuses.push(query_package(pkg, options).await?);
        }
        Ok(statuses)
    }

    async fn prepare_mutation(&self, pkgs: &[PackageRequest], _opts: &InstallOpts) -> Result<()> {
        let Some(pkg) = pkgs.first() else {
            return Ok(());
        };
        let args = accept_source_agreements_args(pkg);
        debug!("$ winget {}", args.join(" "));
        let output = tokio::process::Command::new("winget")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .status()
            .await?;
        if !command_succeeded(output.code(), &[NO_APPLICATIONS_FOUND]) {
            bail!("winget source agreement preparation failed with {output}");
        }
        Ok(())
    }

    async fn install(&self, pkgs: &[PackageRequest], opts: &InstallOpts) -> Result<()> {
        self.install_with_options(pkgs, opts, &ManagerPackageOptions::None)
            .await
    }

    async fn install_with_options(
        &self,
        pkgs: &[PackageRequest],
        opts: &InstallOpts,
        manager_options: &ManagerPackageOptions,
    ) -> Result<()> {
        if opts.update && !pkgs.is_empty() {
            self.refresh(opts.dry_run).await?;
        }
        for pkg in pkgs {
            let one = std::slice::from_ref(pkg);
            run_packages("install", one, opts.dry_run, manager_options, &[]).await?;
            // Right after each install: a later one can fail and end the run.
            if !opts.dry_run {
                warn_about_repeated_install(pkg, manager_options).await;
            }
        }
        Ok(())
    }

    async fn upgrade(&self, pkgs: &[PackageRequest], opts: &InstallOpts) -> Result<()> {
        self.upgrade_with_options(pkgs, opts, &ManagerPackageOptions::None)
            .await
    }

    /// An upgrade runs the package's installer again, so it gets the same
    /// options as the install.
    async fn upgrade_with_options(
        &self,
        pkgs: &[PackageRequest],
        opts: &InstallOpts,
        manager_options: &ManagerPackageOptions,
    ) -> Result<()> {
        if !pkgs.is_empty() {
            self.refresh(opts.dry_run).await?;
        }
        run_packages(
            "upgrade",
            pkgs,
            opts.dry_run,
            manager_options,
            &[UPDATE_NOT_APPLICABLE],
        )
        .await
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

    #[test]
    fn parses_version_after_exact_id() {
        let output = "Name                      Id                  Version Available Source\n\
                      ------------------------------------------------------------------------\n\
                      PowerToys (Preview) ARM64 Microsoft.PowerToys 0.86.0  0.101.0   winget\n";
        assert_eq!(
            parse_list_rows(output, "Microsoft.PowerToys"),
            vec!["0.86.0"]
        );
    }

    #[test]
    fn parses_row_when_name_contains_the_id() {
        let output = "Example.Tool Example.Tool 1.2.3 winget\n";
        assert_eq!(parse_list_rows(output, "Example.Tool"), vec!["1.2.3"]);
    }

    #[test]
    fn parses_id_column_when_source_name_matches_the_id() {
        let output = "Example Example.Tool 1.2.3 Example.Tool\n";
        assert_eq!(parse_list_rows(output, "Example.Tool"), vec!["1.2.3"]);
    }

    #[test]
    fn explains_why_a_package_would_be_installed_again() {
        let message = |state, scope: Option<&str>| {
            let status = PackageStatus {
                request: req("NASM.NASM", Some("3.02")),
                state,
                display_name: None,
            };
            let options = WingetOptions {
                scope: scope.map(str::to_string),
                ..Default::default()
            };
            repeated_install(&status, Some(&options))
        };
        let missing = message(PackageState::Missing, None).unwrap();
        assert!(missing.starts_with("winget installed 'NASM.NASM' but does not list it, so"));
        let scoped = message(PackageState::Missing, Some("machine")).unwrap();
        assert!(scoped.contains("does not list it in the machine scope, so"));
        let other = PackageState::VersionMismatch {
            installed: "3.2".to_string(),
        };
        let other = message(other, None).unwrap();
        assert!(other.contains("lists version 3.2 instead of the pinned one, so"));
        let installed = PackageState::Installed {
            version: "3.02".to_string(),
        };
        assert_eq!(message(installed, None), None);
    }

    #[test]
    fn compares_pins_as_opaque_strings() {
        let request = req("Example.Tool", Some("2026-preview.1"));
        assert_eq!(
            package_state(&request, &["2026-preview.1".to_string()]),
            PackageState::Installed {
                version: "2026-preview.1".to_string()
            }
        );
        assert_eq!(
            package_state(&request, &["2026-preview.2".to_string()]),
            PackageState::VersionMismatch {
                installed: "2026-preview.2".to_string()
            }
        );
    }

    #[test]
    fn finds_requested_version_in_a_later_duplicate_row() {
        let output = "Example Example.Tool 1.0.0 winget\n\
                      Example Example.Tool 2.0.0 winget\n";
        assert_eq!(
            query_state(Some(0), output, "", &req("Example.Tool", Some("2.0.0")),).unwrap(),
            PackageState::Installed {
                version: "2.0.0".to_string()
            }
        );
    }

    #[test]
    fn conflicting_duplicate_rows_fall_back_to_the_first_version() {
        let output = "Example Example.Tool 2.0.0 winget\n\
                      Example Example.Tool 1.0.0 winget\n";
        assert_eq!(
            query_state(Some(0), output, "", &req("Example.Tool", Some("3.0.0"))).unwrap(),
            PackageState::VersionMismatch {
                installed: "2.0.0".to_string()
            }
        );
    }

    #[test]
    fn builds_exact_non_interactive_install_args_with_pin() {
        assert_eq!(
            package_args("install", &req("Example.Tool", Some("1.2.3")), None),
            vec![
                "install",
                "--id",
                "Example.Tool",
                "--exact",
                "--version",
                "1.2.3",
                "--silent",
                "--accept-source-agreements",
                "--accept-package-agreements",
                "--disable-interactivity",
            ]
        );
    }

    #[test]
    fn list_is_non_interactive_without_accepting_agreements() {
        assert_eq!(
            list_args(&req("Example.Tool", None), None),
            vec![
                "list",
                "--id",
                "Example.Tool",
                "--exact",
                "--disable-interactivity",
            ]
        );
    }

    fn options(scope: &str, installer_type: &str, override_args: &str) -> WingetOptions {
        let value = |value: &str| (!value.is_empty()).then(|| value.to_string());
        WingetOptions {
            scope: value(scope),
            installer_type: value(installer_type),
            override_args: value(override_args),
        }
    }

    #[test]
    fn options_become_the_flags_of_install_and_upgrade() {
        let options = options("machine", "exe", "--quiet --add \"A B\"");
        for command in ["install", "upgrade"] {
            let args = package_args(command, &req("Example.Tool", Some("1.2.3")), Some(&options));
            assert_eq!(
                args[4..13],
                [
                    "--version",
                    "1.2.3",
                    "--scope",
                    "machine",
                    "--installer-type",
                    "exe",
                    "--override",
                    "--quiet --add \"A B\"",
                    "--silent",
                ]
            );
        }
    }

    #[test]
    fn only_the_scope_narrows_the_installed_query() {
        let request = req("Example.Tool", None);
        assert_eq!(
            list_args(&request, Some(&options("machine", "exe", "/S"))),
            [
                "list",
                "--id",
                "Example.Tool",
                "--exact",
                "--scope",
                "machine",
                "--disable-interactivity",
            ]
        );
        assert_eq!(
            list_args(&request, Some(&options("", "exe", "/S"))),
            list_args(&request, None)
        );
    }

    fn listed(versions: &[&str]) -> ListOutput {
        ListOutput {
            code: Some(if versions.is_empty() {
                NO_APPLICATIONS_FOUND
            } else {
                0
            }),
            stdout: versions
                .iter()
                .map(|version| format!("Example Example.Tool {version} winget\n"))
                .collect(),
            stderr: String::new(),
        }
    }

    #[test]
    fn machine_scope_can_be_told_without_administrator_rights() {
        assert_eq!(ACCESS_DENIED as u32, 0x8007_0005);
        let request = req("Example.Tool", None);
        let state =
            |any: &[&str], user: &[&str]| machine_state(&request, &listed(any), &listed(user));
        let installed = |version: &str| PackageState::Installed {
            version: version.to_string(),
        };
        assert_eq!(state(&[], &[]).unwrap(), PackageState::Missing);
        assert_eq!(state(&["1.0"], &[]).unwrap(), installed("1.0"));
        assert_eq!(state(&["1.0"], &["1.0"]).unwrap(), PackageState::Missing);
        assert_eq!(state(&["1.0", "2.0"], &["1.0"]).unwrap(), installed("2.0"));
        assert_eq!(state(&["1.0", "1.0"], &["1.0"]).unwrap(), installed("1.0"));
    }

    #[test]
    fn parses_a_row_that_spells_the_id_in_another_case() {
        let output = "Git  Git.Git 2.55.0.5 winget\n";
        assert_eq!(parse_list_rows(output, "git.git"), vec!["2.55.0.5"]);
    }

    #[test]
    fn rejects_two_spellings_with_different_options() {
        let pkgs = [req("Example.Tool", None), req("example.tool", None)];
        let with = |entries: &[(&str, WingetOptions)]| ManagerPackageOptions::Winget {
            packages: entries
                .iter()
                .map(|(name, options)| (name.to_string(), options.clone()))
                .collect(),
        };
        let machine = options("machine", "", "");
        let one = with(&[("Example.Tool", machine.clone())]);
        let error = check_option_conflicts(&pkgs, &one).unwrap_err().to_string();
        assert!(
            error.contains("'winget:Example.Tool' and 'winget:example.tool'"),
            "{error}"
        );
        let both = with(&[("Example.Tool", machine.clone()), ("example.tool", machine)]);
        check_option_conflicts(&pkgs, &both).unwrap();
        check_option_conflicts(&pkgs[..1], &one).unwrap();
    }

    #[test]
    fn options_are_looked_up_by_package() {
        let wanted = options("user", "", "");
        let manager_options = ManagerPackageOptions::Winget {
            packages: WingetPackages::from([("Example.Tool".to_string(), wanted.clone())]),
        };
        assert_eq!(
            winget_options(&manager_options, "Example.Tool"),
            Some(&wanted)
        );
        assert_eq!(winget_options(&manager_options, "Example.Other"), None);
    }

    #[test]
    fn rejects_values_that_winget_would_not_take() {
        let error = |options: WingetOptions| options.validate("Example.Tool").unwrap_err();
        for valid in ["user", "machine"] {
            options(valid, "wix", "/S")
                .validate("Example.Tool")
                .unwrap();
        }
        assert!(
            error(options("system", "", ""))
                .to_string()
                .contains("winget:Example.Tool: invalid scope 'system'")
        );
        assert!(
            error(options("", "setup", ""))
                .to_string()
                .contains("invalid installer_type 'setup'; use one of appx, burn")
        );
        assert!(
            error(options("", "", " "))
                .to_string()
                .contains("override must not be empty")
        );
    }

    #[test]
    fn source_update_uses_only_supported_noninteractive_flags() {
        assert_eq!(
            source_update_args(),
            vec!["source", "update", "--disable-interactivity"]
        );
    }

    #[test]
    fn mutation_preparation_accepts_source_agreements_via_list() {
        assert_eq!(
            accept_source_agreements_args(&req("Example.Tool", None)),
            vec![
                "list",
                "--id",
                "Example.Tool",
                "--exact",
                "--accept-source-agreements",
                "--disable-interactivity",
            ]
        );
    }

    #[test]
    fn builds_upgrade_args_without_latest_as_a_literal_version() {
        let args = package_args("upgrade", &req("Example.Tool", None), None);
        assert_eq!(
            args,
            vec![
                "upgrade",
                "--id",
                "Example.Tool",
                "--exact",
                "--silent",
                "--accept-source-agreements",
                "--accept-package-agreements",
                "--disable-interactivity",
            ]
        );
    }

    #[test]
    fn documents_the_no_applications_hresult() {
        assert_eq!(NO_APPLICATIONS_FOUND, -1_978_335_212);
        assert_eq!(NO_APPLICATIONS_FOUND as u32, 0x8A15_0014);
    }

    #[test]
    fn upgrade_not_applicable_is_an_accepted_no_op() {
        assert_eq!(UPDATE_NOT_APPLICABLE as u32, 0x8A15_002B);
        assert!(command_succeeded(
            Some(UPDATE_NOT_APPLICABLE),
            &[UPDATE_NOT_APPLICABLE]
        ));
        assert!(!command_succeeded(Some(UPDATE_NOT_APPLICABLE), &[]));
        assert!(!command_succeeded(Some(-1_978_335_188), &[]));
    }

    #[test]
    fn missing_hresult_is_a_missing_package() {
        assert_eq!(
            query_state(
                Some(NO_APPLICATIONS_FOUND),
                "No installed package found matching input criteria.",
                "",
                &req("Example.Missing", None),
            )
            .unwrap(),
            PackageState::Missing
        );
    }

    #[test]
    fn other_query_failures_are_propagated() {
        let err = query_state(
            Some(-1_978_335_211),
            "",
            "No sources are configured.",
            &req("Example.Tool", None),
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "winget list failed for 'Example.Tool': No sources are configured."
        );
    }
}
