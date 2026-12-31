//! `[bootstrap.tools.<account>]`: tools mise bootstrap installs as another account.
//!
//! The bootstrap user cannot write another account's data directory, and often cannot read its
//! home, so mise does not install these itself. It sends the plan to an elevated copy of itself
//! (`mise bootstrap __account-tools-plan`), which starts mise once more as the account: with the
//! account's IDs and groups, an environment built from the account's passwd entry and the
//! declared `env`, `/` as its working directory, and `--no-config`, so neither the bootstrap
//! user's config nor a config in the account's home decides what gets installed.

use std::collections::BTreeMap;

use indexmap::IndexMap;
#[cfg(unix)]
use jdx_err::WrapErr;
use jdx_err::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::host::Config;
pub use mise_config::account_tools::{AccountToolVersions, AccountToolsTomlConfig};

/// The variables mise sets from the account's passwd entry; config cannot replace them.
const RESERVED_ENV: &[&str] = &["HOME", "USER", "LOGNAME"];

/// The search path the account's mise starts with, unless `env` sets `PATH`.
#[cfg(target_os = "macos")]
const DEFAULT_PATH: &str = "/usr/local/bin:/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin";
#[cfg(all(unix, not(target_os = "macos")))]
const DEFAULT_PATH: &str = "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";

/// The tools of one account, as `tool@version` arguments for `mise install`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountToolsRequest {
    pub account: String,
    pub tools: Vec<String>,
    pub env: BTreeMap<String, String>,
    /// The mise executable the account runs; the one running bootstrap when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mise: Option<String>,
}

impl AccountToolsRequest {
    /// Whether two declarations install the same tools with the same environment, whatever
    /// order they list them in.
    fn same_installs(&self, other: &Self) -> bool {
        let sorted = |tools: &[String]| {
            let mut tools = tools.to_vec();
            tools.sort();
            tools
        };
        self.account == other.account
            && self.env == other.env
            && self.mise == other.mise
            && sorted(&self.tools) == sorted(&other.tools)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountToolState {
    Installed,
    Missing,
    Unknown,
}

impl std::fmt::Display for AccountToolState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Installed => "installed",
            Self::Missing => "missing",
            Self::Unknown => "unknown",
        })
    }
}

/// What the account's mise reported for one tool.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountToolStatus {
    pub account: String,
    pub tool: String,
    pub state: AccountToolState,
    /// The install directory, when installed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Why the state is unknown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum PlanMode {
    Inspect,
    Install,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct AccountToolsPlan {
    mode: PlanMode,
    requests: Vec<AccountToolsRequest>,
}

/// The declared accounts. Within one config root the most local declaration of an account wins
/// as a whole; two roots that declare the same account must agree.
pub fn requests_from_config(config: &Config) -> Result<Vec<AccountToolsRequest>> {
    let mut composed: IndexMap<String, AccountToolsRequest> = IndexMap::new();
    for config_files in config.bootstrap_config_maps() {
        let mut declared: IndexMap<String, AccountToolsTomlConfig> = IndexMap::new();
        for cf in config_files.values() {
            if let Some(bootstrap) = cf.bootstrap_config() {
                for (account, tools) in bootstrap.tools {
                    declared.entry(account).or_insert(tools);
                }
            }
        }
        for (account, declaration) in declared {
            let request = request_from_toml(account.clone(), declaration)?;
            match composed.get(&account) {
                Some(existing) if !existing.same_installs(&request) => {
                    bail!("[bootstrap.tools.{account}] is declared differently in two config roots")
                }
                Some(_) => {}
                None => {
                    composed.insert(account, request);
                }
            }
        }
    }
    let requests = composed
        .into_values()
        .filter(|request| !request.tools.is_empty())
        .collect::<Vec<_>>();
    if !requests.is_empty() && !cfg!(unix) {
        bail!("[bootstrap.tools] is only supported on Linux and macOS");
    }
    Ok(requests)
}

fn request_from_toml(
    account: String,
    config: AccountToolsTomlConfig,
) -> Result<AccountToolsRequest> {
    validate_account(&account)?;
    let mut tools = vec![];
    for (tool, versions) in config.tools {
        // Bracket options may hold quoted spaces, as in "node[postinstall='corepack enable']";
        // the name before them may not.
        let name = tool.split_once('[').map_or(tool.as_str(), |(name, _)| name);
        if name.trim().is_empty()
            || tool.starts_with('-')
            || name.chars().any(char::is_whitespace)
            || tool.chars().any(char::is_control)
        {
            bail!("[bootstrap.tools.{account}] has an invalid tool name '{tool}'");
        }
        // `mise install` reads a tarball URL as the whole tool, with no version after it.
        if name.starts_with("npm:http://") || name.starts_with("npm:https://") {
            bail!(
                "[bootstrap.tools.{account}] cannot install the npm tarball URL '{tool}'; use a package name and version"
            );
        }
        let versions = versions.versions();
        if versions.is_empty() {
            bail!("[bootstrap.tools.{account}] lists no version for '{tool}'");
        }
        for version in versions {
            if version.is_empty() || version.chars().any(|c| c.is_whitespace() || c.is_control()) {
                bail!(
                    "[bootstrap.tools.{account}] has an invalid version '{version}' for '{tool}'"
                );
            }
            let arg = format!("{tool}@{version}");
            if !tools.contains(&arg) {
                tools.push(arg);
            }
        }
    }
    let mut env = BTreeMap::new();
    for (key, value) in config.env {
        let valid = key
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !valid {
            bail!("[bootstrap.tools.{account}].env has an invalid variable name '{key}'");
        }
        if RESERVED_ENV.contains(&key.as_str()) {
            bail!(
                "[bootstrap.tools.{account}].env cannot set {key}; mise takes it from the account"
            );
        }
        if value.contains('\0') {
            bail!("[bootstrap.tools.{account}].env.{key} contains a NUL byte");
        }
        env.insert(key, value);
    }
    if let Some(mise) = &config.mise
        && (!std::path::Path::new(mise).is_absolute() || mise.contains('\0'))
    {
        bail!("[bootstrap.tools.{account}].mise must be an absolute path, not '{mise}'");
    }
    Ok(AccountToolsRequest {
        account,
        tools,
        env,
        mise: config.mise,
    })
}

fn validate_account(account: &str) -> Result<()> {
    let body = account.strip_suffix('$').unwrap_or(account);
    let valid = body
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && body
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        && account.len() <= 255;
    if !valid {
        bail!("[bootstrap.tools] has an invalid account name '{account}'");
    }
    Ok(())
}

/// Ask each account's mise whether its tools are installed. Read-only, but it needs elevation;
/// when that is unavailable every tool is reported as unknown with the reason.
pub fn inspect(requests: &[AccountToolsRequest]) -> Vec<AccountToolStatus> {
    if requests.is_empty() {
        return vec![];
    }
    match run_helper(PlanMode::Inspect, requests) {
        Ok(statuses) => statuses,
        Err(err) => unknown_statuses(requests, &format!("{err:#}")),
    }
}

fn unknown_statuses(requests: &[AccountToolsRequest], reason: &str) -> Vec<AccountToolStatus> {
    requests
        .iter()
        .flat_map(|request| {
            request.tools.iter().map(|tool| AccountToolStatus {
                account: request.account.clone(),
                tool: tool.clone(),
                state: AccountToolState::Unknown,
                path: None,
                reason: Some(reason.to_string()),
            })
        })
        .collect()
}

/// Install each account's missing tools, or say which ones would be installed.
pub fn apply(requests: &[AccountToolsRequest], dry_run: bool) -> Result<()> {
    if requests.is_empty() {
        return Ok(());
    }
    if dry_run {
        preview(requests, &inspect(requests));
        return Ok(());
    }
    let before = run_helper(PlanMode::Inspect, requests)?;
    // Every declared tool goes to `mise install`, which skips the ones installed with
    // exactly these options and resolves a version like "latest" upstream. `mise where`
    // can answer for an install made with other options, or for an older release of
    // "latest", so it only decides what is reported, by comparing before and after.
    run_helper(PlanMode::Install, requests)?;
    let after = match run_helper(PlanMode::Inspect, requests) {
        Ok(after) => after,
        Err(err) => {
            for request in requests {
                info!(
                    "installed or kept {} for {} (could not check which: {err:#})",
                    request.tools.join(", "),
                    request.account
                );
            }
            return Ok(());
        }
    };
    for request in requests {
        let mut installed = vec![];
        let mut unchecked = vec![];
        for status in before
            .iter()
            .filter(|status| status.account == request.account)
        {
            let now = after
                .iter()
                .find(|after| after.account == status.account && after.tool == status.tool);
            match now {
                // Paths are compared only when both checks found the tool.
                Some(now) if now.state == AccountToolState::Installed => {
                    if status.state != AccountToolState::Installed || now.path != status.path {
                        installed.push(status.tool.clone());
                    }
                }
                now => {
                    let reason = now
                        .and_then(|now| now.reason.clone())
                        .unwrap_or_else(|| "mise where did not find it".to_string());
                    unchecked.push(format!("{} ({reason})", status.tool));
                }
            }
        }
        if !installed.is_empty() {
            info!("installed {} for {}", installed.join(", "), request.account);
        }
        if !unchecked.is_empty() {
            info!(
                "installed or kept {} for {}, but could not check which",
                unchecked.join(", "),
                request.account
            );
        }
        if installed.is_empty() && unchecked.is_empty() {
            info!("tools for {}: already installed", request.account);
        }
    }
    Ok(())
}

/// What a dry run reports. `mise where` answers from the installs that exist, so a
/// version such as "latest" counts as installed while any release of it is.
fn preview(requests: &[AccountToolsRequest], statuses: &[AccountToolStatus]) {
    for request in requests {
        let statuses = statuses
            .iter()
            .filter(|status| status.account == request.account)
            .collect::<Vec<_>>();
        if statuses
            .iter()
            .all(|status| status.state == AccountToolState::Installed)
        {
            info!("tools for {}: already installed", request.account);
            continue;
        }
        for status in statuses {
            match status.state {
                AccountToolState::Installed => {}
                AccountToolState::Missing => {
                    info!("would install {} for {}", status.tool, status.account)
                }
                AccountToolState::Unknown => info!(
                    "would install {} for {} unless already installed (could not check: {})",
                    status.tool,
                    status.account,
                    status.reason.as_deref().unwrap_or("unknown")
                ),
            }
        }
    }
}

fn run_helper(mode: PlanMode, requests: &[AccountToolsRequest]) -> Result<Vec<AccountToolStatus>> {
    let input = serde_json::to_vec(&AccountToolsPlan {
        mode,
        requests: requests.to_vec(),
    })?;
    let executable = std::env::current_exe()?.to_string_lossy().to_string();
    let output = crate::sudo::run_with_input_output(
        &executable,
        &[
            "--no-config".to_string(),
            "--no-env".to_string(),
            "--no-hooks".to_string(),
            "bootstrap".to_string(),
            "__account-tools-plan".to_string(),
        ],
        &input,
    )?;
    Ok(serde_json::from_slice(&output)?)
}

/// The elevated side: read the plan from stdin, run mise as each account, and write the
/// statuses to stdout as JSON.
#[cfg(unix)]
pub fn run_privileged_plan_from_stdin() -> Result<()> {
    let plan: AccountToolsPlan = serde_json::from_reader(std::io::stdin().lock())?;
    let mut statuses = vec![];
    for request in &plan.requests {
        let account = match AccountCredentials::lookup(&request.account) {
            Ok(account) => account,
            Err(err) if plan.mode == PlanMode::Inspect => {
                statuses.extend(unknown_statuses(
                    std::slice::from_ref(request),
                    &format!("{err:#}"),
                ));
                continue;
            }
            Err(err) => return Err(err),
        };
        match plan.mode {
            PlanMode::Inspect => {
                for tool in &request.tools {
                    statuses.push(account.inspect(request, tool));
                }
            }
            PlanMode::Install => account.install(request)?,
        }
    }
    let stdout = serde_json::to_string(&statuses)?;
    mise_util::stdoutln!("{stdout}")?;
    Ok(())
}

#[cfg(not(unix))]
pub fn run_privileged_plan_from_stdin() -> Result<()> {
    bail!("[bootstrap.tools] is only supported on Linux and macOS");
}

#[cfg(unix)]
struct AccountCredentials {
    name: String,
    uid: nix::unistd::Uid,
    gid: nix::unistd::Gid,
    groups: Vec<nix::libc::gid_t>,
    home: std::path::PathBuf,
}

#[cfg(unix)]
impl AccountCredentials {
    fn lookup(name: &str) -> Result<Self> {
        let Some(user) = mise_util::unix_accounts::user_by_name(name)? else {
            bail!(
                "account '{name}' does not exist; declare it in [bootstrap.users] or create it first"
            );
        };
        let groups = supplementary_groups(name, user.gid.as_raw())?;
        Ok(Self {
            name: user.name,
            uid: user.uid,
            gid: user.gid,
            groups,
            home: user.dir,
        })
    }

    /// `mise` as this account: its IDs and groups, a clean environment, and `/` as the
    /// working directory, which every account can enter whatever the caller's cwd was.
    fn command(
        &self,
        request: &AccountToolsRequest,
        args: &[&str],
    ) -> Result<std::process::Command> {
        use std::os::unix::process::CommandExt;

        let mut cmd = std::process::Command::new(account_mise(request)?);
        cmd.arg("--no-config").args(args);
        cmd.env_clear();
        cmd.env("HOME", &self.home)
            .env("USER", &self.name)
            .env("LOGNAME", &self.name)
            // the account may have no login shell, such as /usr/bin/false
            .env("SHELL", "/bin/sh")
            .env("PATH", DEFAULT_PATH)
            .env("MISE_YES", "1");
        for key in ["TERM", "NO_COLOR", "CLICOLOR", "CLICOLOR_FORCE"] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        cmd.envs(&request.env);
        cmd.current_dir("/");
        cmd.stdin(std::process::Stdio::null());
        let uid = self.uid;
        let gid = self.gid;
        let groups = self.groups.clone();
        let current = nix::unistd::geteuid();
        // A root helper sets the account's groups even when the account is root: the
        // caller's group and supplementary groups are not the account's.
        let switch = current != uid || current.is_root();
        if switch && !current.is_root() {
            bail!(
                "installing tools for '{}' needs root, and this helper runs as uid {current}",
                self.name
            );
        }
        // A declared mise is not one this helper chose, so on Linux exec must not grant it
        // privileges through setuid or setgid bits or file capabilities either.
        let no_new_privs = request.mise.is_some();
        if switch || no_new_privs {
            // SAFETY: only async-signal-safe syscalls run between fork and exec. The group
            // list was built before the fork.
            unsafe {
                cmd.pre_exec(move || {
                    if switch {
                        drop_privileges(uid, gid, &groups)?;
                    }
                    if no_new_privs {
                        set_no_new_privs()?;
                    }
                    Ok(())
                });
            }
        }
        Ok(cmd)
    }

    fn inspect(&self, request: &AccountToolsRequest, tool: &str) -> AccountToolStatus {
        let status = |state, path: Option<String>, reason: Option<String>| AccountToolStatus {
            account: request.account.clone(),
            tool: tool.to_string(),
            state,
            path,
            reason,
        };
        let output = self.command(request, &["where", tool]).and_then(|mut cmd| {
            let program = cmd.get_program().to_owned();
            self.spawn_error(request, &program, cmd.output())
        });
        match output {
            Ok(output) if output.status.success() => {
                let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
                status(AccountToolState::Installed, Some(path), None)
            }
            Ok(output) => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                if stderr.contains("not installed") {
                    status(AccountToolState::Missing, None, None)
                } else {
                    let reason = stderr
                        .lines()
                        .map(str::trim)
                        .rfind(|line| !line.is_empty())
                        .unwrap_or("mise where failed")
                        .to_string();
                    status(AccountToolState::Unknown, None, Some(reason))
                }
            }
            Err(err) => status(AccountToolState::Unknown, None, Some(format!("{err:#}"))),
        }
    }

    fn install(&self, request: &AccountToolsRequest) -> Result<()> {
        let mut args = vec!["install"];
        args.extend(request.tools.iter().map(String::as_str));
        let mut cmd = self.command(request, &args)?;
        // stdout carries this helper's JSON answer, so the install's output goes to stderr
        cmd.stdout(std::io::stderr());
        let program = cmd.get_program().to_owned();
        let status = self.spawn_error(request, &program, cmd.status())?;
        if !status.success() {
            bail!(
                "installing {} for {} failed with {status}",
                request.tools.join(", "),
                self.name
            );
        }
        Ok(())
    }

    fn spawn_error<T>(
        &self,
        request: &AccountToolsRequest,
        program: &std::ffi::OsStr,
        result: std::io::Result<T>,
    ) -> Result<T> {
        result.map_err(|err| {
            // the executable the command ran, not the configured path resolved again
            let exe = std::path::Path::new(program).display().to_string();
            if err.kind() == std::io::ErrorKind::PermissionDenied && request.mise.is_none() {
                jdx_err::err!(
                    "account '{}' cannot run {exe}; install mise where every account can run it, such as /usr/local/bin/mise, or set [bootstrap.tools.{}].mise to one",
                    self.name,
                    self.name
                )
            } else if err.kind() == std::io::ErrorKind::PermissionDenied {
                jdx_err::err!(
                    "account '{}' cannot run {exe}, which [bootstrap.tools.{}].mise names",
                    self.name,
                    self.name
                )
            } else {
                jdx_err::err!("failed to run {exe} as '{}': {err}", self.name)
            }
        })
    }
}

/// The mise the account runs: the declared one, or the one running this helper.
#[cfg(unix)]
fn account_mise(request: &AccountToolsRequest) -> Result<std::path::PathBuf> {
    match &request.mise {
        Some(mise) => {
            // Resolve links once and run the resolved file, so a link retargeted after the
            // check cannot change what runs.
            // A path that does not resolve fails here rather than skipping the checks below:
            // whoever could create it before exec would choose what runs.
            let path = std::fs::canonicalize(mise)
                .wrap_err_with(|| format!("[bootstrap.tools] mise {mise} cannot be found"))?;
            // As root, only root may be able to change the file or anything on the way to
            // it, or someone could swap in another executable between the check and exec.
            if nix::unistd::geteuid().is_root() {
                crate::pull::check_root_only_path(&path).wrap_err_with(|| {
                    format!("{mise} must be root's alone to run for another account")
                })?;
            }
            refuse_setid(&path)?;
            Ok(path)
        }
        None => Ok(std::env::current_exe()?),
    }
}

/// Stops exec from granting privileges, such as through setuid or setgid bits. Linux only;
/// elsewhere [`refuse_setid`] is the check.
#[cfg(unix)]
fn set_no_new_privs() -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use nix::libc;
        // SAFETY: a plain syscall with constant arguments.
        if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// A setuid or setgid executable would not run with only the account's privileges.
#[cfg(unix)]
fn refuse_setid(path: &std::path::Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::metadata(path).wrap_err_with(|| format!("checking {}", path.display()))?;
    if meta.permissions().mode() & 0o6000 != 0 {
        bail!(
            "{} is setuid or setgid; the account's mise must run with only the account's privileges",
            path.display()
        );
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn drop_privileges(
    uid: nix::unistd::Uid,
    gid: nix::unistd::Gid,
    groups: &[nix::libc::gid_t],
) -> std::io::Result<()> {
    use nix::libc;
    // SAFETY: plain syscalls on values owned by the caller.
    unsafe {
        // the count is a c_int on the BSDs and macOS and a size_t on Linux
        if libc::setgroups(groups.len() as _, groups.as_ptr()) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        if libc::setgid(gid.as_raw()) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        if libc::setuid(uid.as_raw()) != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// The account's groups, primary group first, as `initgroups` would set them.
#[cfg(unix)]
pub(crate) fn supplementary_groups(
    name: &str,
    gid: nix::libc::gid_t,
) -> Result<Vec<nix::libc::gid_t>> {
    use nix::libc;
    let cname = std::ffi::CString::new(name)?;
    let mut capacity: libc::c_int = 32;
    loop {
        let mut count = capacity;
        #[cfg(target_os = "macos")]
        {
            let mut groups = vec![0 as libc::c_int; capacity as usize];
            // SAFETY: `groups` holds `count` entries.
            let ret = unsafe {
                libc::getgrouplist(
                    cname.as_ptr(),
                    gid as libc::c_int,
                    groups.as_mut_ptr(),
                    &mut count,
                )
            };
            if ret != -1 {
                groups.truncate(count as usize);
                // macOS accepts at most NGROUPS_MAX groups in setgroups
                groups.truncate(16);
                return Ok(groups.into_iter().map(|g| g as libc::gid_t).collect());
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let mut groups = vec![0 as libc::gid_t; capacity as usize];
            // SAFETY: `groups` holds `count` entries.
            let ret =
                unsafe { libc::getgrouplist(cname.as_ptr(), gid, groups.as_mut_ptr(), &mut count) };
            if ret != -1 {
                groups.truncate(count as usize);
                return Ok(groups);
            }
        }
        if capacity >= 65536 {
            bail!("account '{name}' is in too many groups");
        }
        capacity = (capacity * 2).max(count);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(toml: &str) -> AccountToolsTomlConfig {
        toml::from_str(toml).unwrap()
    }

    #[test]
    fn versions_become_install_arguments() {
        let request = request_from_toml(
            "mise-ci".to_string(),
            parse(
                r#"
                tools = { rust = "1.91.1", "rust[profile=minimal]" = "stable", node = ["22", "24", "22"] }
                env = { CARGO_HOME = "/opt/mise-ci/cargo", RUSTUP_HOME = "/opt/mise-ci/rustup" }
                "#,
            ),
        )
        .unwrap();
        assert_eq!(
            request.tools,
            [
                "rust@1.91.1",
                "rust[profile=minimal]@stable",
                "node@22",
                "node@24"
            ]
        );
        assert_eq!(request.env["CARGO_HOME"], "/opt/mise-ci/cargo");
        assert_eq!(request.env["RUSTUP_HOME"], "/opt/mise-ci/rustup");
    }

    #[test]
    fn the_account_decides_home_and_user() {
        let err = request_from_toml(
            "mise-ci".to_string(),
            parse(
                r#"tools = { rust = "1" }
env = { HOME = "/tmp" }"#,
            ),
        )
        .unwrap_err();
        assert!(err.to_string().contains("cannot set HOME"), "{err}");
    }

    #[test]
    fn rejects_arguments_that_would_read_as_flags() {
        for tools in [
            r#"{ "--help" = "1" }"#,
            r#"{ rust = "" }"#,
            r#"{ rust = "1 2" }"#,
            r#"{ rust = [] }"#,
            r#"{ "my tool" = "1" }"#,
            r#"{ "npm:https://example.com/tool.tgz" = "latest" }"#,
        ] {
            let config = parse(&format!("tools = {tools}"));
            assert!(
                request_from_toml("mise-ci".to_string(), config).is_err(),
                "{tools}"
            );
        }
    }

    #[test]
    fn bracket_options_may_hold_spaces() {
        let config = parse(r#"tools = { "node[postinstall='corepack enable']" = "24" }"#);
        let request = request_from_toml("mise-ci".to_string(), config).unwrap();
        assert_eq!(request.tools, ["node[postinstall='corepack enable']@24"]);
    }

    #[test]
    fn order_does_not_make_two_declarations_differ() {
        let request = |tools: &str| {
            request_from_toml("ci".to_string(), parse(&format!("tools = {tools}"))).unwrap()
        };
        let a = request(r#"{ node = "22", jq = "1.7.1" }"#);
        assert!(a.same_installs(&request(r#"{ jq = "1.7.1", node = "22" }"#)));
        assert!(!a.same_installs(&request(r#"{ jq = "1.7.1", node = "24" }"#)));
    }

    #[cfg(unix)]
    #[test]
    fn the_account_can_run_another_mise() {
        let request = |extra: &str| {
            request_from_toml(
                "mise-ci".to_string(),
                parse(&format!("tools = {{ rust = \"stable\" }}\n{extra}")),
            )
        };
        let declared = request(r#"mise = "/usr/local/libexec/mise""#).unwrap();
        assert_eq!(declared.mise.as_deref(), Some("/usr/local/libexec/mise"));
        // a declared mise that does not resolve is refused, not run unchecked
        let missing = request(r#"mise = "/nonexistent/mise-account-tools/mise""#).unwrap();
        let err = format!("{:#}", account_mise(&missing).unwrap_err());
        assert!(err.contains("cannot be found"), "{err}");
        let default = request("").unwrap();
        assert_eq!(default.mise, None);
        assert_eq!(
            account_mise(&default).unwrap(),
            std::env::current_exe().unwrap()
        );
        // two config roots must agree on which mise the account runs
        assert!(!declared.same_installs(&default));
        // a setuid or setgid mise is refused
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().unwrap();
            let bin = dir.path().join("mise");
            std::fs::write(&bin, "").unwrap();
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o4755)).unwrap();
            // checked directly: as root, account_mise refuses a file under the sticky /tmp
            // before it gets this far
            let err = refuse_setid(&bin).unwrap_err().to_string();
            assert!(err.contains("setuid or setgid"), "{err}");
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
            refuse_setid(&bin).unwrap();
        }
        for mise in ["mise", "bin/mise", "~/bin/mise", ""] {
            let err = request(&format!("mise = \"{mise}\"")).unwrap_err();
            assert!(
                err.to_string().contains("must be an absolute path"),
                "{err}"
            );
        }
    }

    #[test]
    fn validates_account_names() {
        for name in ["mise-ci", "_www", "first.last", "machine$"] {
            validate_account(name).unwrap();
        }
        for name in ["", "-u", "a b", "../etc", "9lives"] {
            assert!(validate_account(name).is_err(), "{name}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_current_account_belongs_to_its_primary_group() {
        let user = mise_util::unix_accounts::user_by_uid(nix::unistd::getuid())
            .unwrap()
            .unwrap();
        let groups = supplementary_groups(&user.name, user.gid.as_raw()).unwrap();
        assert!(groups.contains(&user.gid.as_raw()), "{groups:?}");
    }
}
