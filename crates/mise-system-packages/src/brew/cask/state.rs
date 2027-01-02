use super::*;

pub(super) fn installed_version(manager: CaskManager, token: &str) -> Option<String> {
    let versions = installed_versions(manager, token);
    match versions.as_slice() {
        [version] => Some(version.clone()),
        [] => None,
        _ => {
            warn!(
                "{}:{token}: multiple install records found; reinstall to reconcile",
                manager.label()
            );
            None
        }
    }
}

pub(super) fn installed_versions(manager: CaskManager, token: &str) -> Vec<String> {
    // Version discovery excludes mise's transaction directories. Cleanup is
    // intentionally broader: remove_stale_versions removes those stale temp
    // and backup directories after replace_caskroom completes.
    let dir = caskroom_token_dir(manager, token);
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            entry
                .file_type()
                .ok()
                .filter(|ft| ft.is_dir() && name != ".metadata" && !name.starts_with(".mise-"))
                .map(|_| name)
        })
        .collect()
}

/// Versions Homebrew recorded under `.metadata/<version>`. A Caskroom directory
/// without a record is part of the cask's own layout (miniconda's installer
/// writes `base/` there), not an installed version.
pub(super) fn homebrew_installed_versions(token: &str) -> Result<Vec<String>> {
    let dir = caskroom_token_dir(CaskManager::BrewCask, token);
    let entries = std::fs::read_dir(&dir).wrap_err_with(|| {
        format!(
            "brew-cask:{token}: failed to read Homebrew Caskroom directory '{}'",
            dir.display()
        )
    })?;
    let mut versions = Vec::new();
    for entry in entries {
        let entry = entry.wrap_err_with(|| {
            format!(
                "brew-cask:{token}: failed to read an entry in Homebrew Caskroom directory '{}'",
                dir.display()
            )
        })?;
        let path = entry.path();
        let file_type = entry.file_type().wrap_err_with(|| {
            format!(
                "brew-cask:{token}: failed to read type of Homebrew Caskroom entry '{}'",
                path.display()
            )
        })?;
        let name = entry.file_name().into_string().map_err(|_| {
            err!(
                "brew-cask:{token}: Homebrew Caskroom entry name is not valid UTF-8: '{}'",
                path.display()
            )
        })?;
        if file_type.is_dir()
            && name != ".metadata"
            && !name.starts_with(".mise-")
            && dir.join(".metadata").join(&name).is_dir()
        {
            versions.push(name);
        }
    }
    Ok(versions)
}

pub(super) fn homebrew_installed_version(token: &str) -> Result<Option<String>> {
    if !homebrew_metadata_present(token)? {
        return Ok(None);
    }

    let versions = homebrew_installed_versions(token)?;
    match versions.as_slice() {
        [version] => Ok(Some(version.clone())),
        [] => bail!(
            "brew-cask:{token}: Homebrew metadata exists, but no installed Caskroom version was found; repair it with `brew reinstall --cask {token}`"
        ),
        versions => bail!(
            "brew-cask:{token}: Homebrew metadata exists with multiple Caskroom versions ({}); repair it with Homebrew",
            {
                let mut versions = versions.to_vec();
                versions.sort();
                versions.join(", ")
            }
        ),
    }
}

pub(super) fn ensure_homebrew_did_not_take_ownership(token: &str, stage: &Path) -> Result<()> {
    let metadata_present = match homebrew_metadata_present(token) {
        Ok(present) => present,
        Err(err) => {
            file::remove_all(stage).wrap_err_with(|| {
                format!(
                    "failed to remove mise stage after Homebrew ownership check failed: {err:#}"
                )
            })?;
            return Err(err);
        }
    };
    if metadata_present {
        file::remove_all(stage)?;
        bail!(
            "brew-cask:{token}: Homebrew took ownership of this cask while installation was pending"
        );
    }
    Ok(())
}

/// Write the `.metadata` record Homebrew requires before it counts a Caskroom
/// version as installed: `.metadata/<version>/<timestamp>/Casks/<token>.json`.
///
/// Homebrew writes `{}` here for a cask it loaded from its API and reads the
/// definition from the API on demand. Beside the versions it writes
/// `INSTALL_RECEIPT.json` (Homebrew's `Cask::Tab`), which `brew info` reads for
/// the install time and whether the cask was installed on request. The receipt
/// omits `uninstall_artifacts`, so `brew uninstall` still reads the cask
/// definition, as it does for a cask without that key. `config.json` records
/// `appdir`, the directory mise installed apps into, the way Homebrew records
/// `--appdir`, so `brew upgrade` puts the app back there. Once this exists mise
/// treats the cask as Homebrew's (see [`homebrew_metadata_present`]), so
/// `brew upgrade` takes over.
pub(super) fn write_homebrew_metadata(
    token_dir: &Path,
    token: &str,
    version: &str,
    on_request: bool,
    appdir: &Path,
) -> Result<()> {
    let timestamp = jiff::Timestamp::now()
        .strftime("%Y%m%d%H%M%S%.3f")
        .to_string();
    // Built beside `.metadata` and renamed into place, so a failed write never
    // leaves a bare `.metadata` that would read as Homebrew ownership.
    let stage = token_dir.join(format!(
        ".mise-metadata-{}",
        hash::hash_to_str(&format!("{token}-{version}"))
    ));
    file::remove_all(&stage)?;
    let record = stage
        .join(version)
        .join(timestamp)
        .join("Casks")
        .join(format!("{token}.json"));
    let receipt = serde_json::to_vec_pretty(&install_receipt(
        version,
        on_request,
        install_time(&token_dir.join(version)),
    ))?;
    let config = serde_json::to_vec(&serde_json::json!({
        "explicit": { "appdir": appdir.to_string_lossy() },
    }))?;
    let published = write_durable_file(&record, b"{}")
        .and_then(|()| write_durable_file(&stage.join("INSTALL_RECEIPT.json"), &receipt))
        .and_then(|()| write_durable_file(&stage.join("config.json"), &config))
        .and_then(|()| file::rename(&stage, token_dir.join(".metadata")));
    if published.is_err() {
        let _ = file::remove_all(&stage);
    }
    published
}

/// When the version directory was created, so a cask handed over on a later
/// apply keeps its original install date; now when the filesystem has none.
fn install_time(version_dir: &Path) -> i64 {
    version_dir
        .metadata()
        .and_then(|meta| meta.created().or_else(|_| meta.modified()))
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or_else(
            || jiff::Timestamp::now().as_second(),
            |age| age.as_secs() as i64,
        )
}

/// The `INSTALL_RECEIPT.json` body for an official-tap cask. `on_request` is
/// false for a cask installed only as another cask's dependency.
pub(super) fn install_receipt(version: &str, on_request: bool, time: i64) -> serde_json::Value {
    serde_json::json!({
        "installed_as_dependency": !on_request,
        "installed_on_request": on_request,
        "loaded_from_api": true,
        "time": time,
        "source": {
            "path": null,
            "tap": "homebrew/cask",
            "tap_git_head": null,
            "version": version,
        },
        "arch": "arm64",
    })
}

/// Whether a requested name resolves from Homebrew's official cask tap.
///
/// The `{}` metadata record names only the token, so Homebrew would look it up
/// in `homebrew/cask`. A third-party tap cask that shares the token must stay
/// mise-owned.
pub(super) fn is_official_cask_request(name: &str) -> bool {
    match name.split('/').collect::<Vec<_>>()[..] {
        [token] => !token.is_empty(),
        ["homebrew", "cask", token] => !token.is_empty(),
        _ => false,
    }
}

/// Whether the cask's definition came from `homebrew/cask`. A dependency can be
/// named without a tap and still come from its parent's, so the source counts.
/// GitHub ignores case in repository names, and a tap URL may use any.
pub(super) fn is_from_official_tap(cask: &Cask) -> bool {
    cask.tap_name.is_none()
        && cask
            .raw_base
            .as_deref()
            .is_some_and(|base| base.eq_ignore_ascii_case(HOMEBREW_CASK_RAW))
}

/// Whether the Homebrew metadata handoff applies to this cask.
///
/// Homebrew only reads a Caskroom that is its own, and mise records casks under
/// `/opt/homebrew`, which is a real Homebrew prefix only on Apple Silicon.
/// Whether Homebrew would keep the cask's apps where they are is a separate
/// question: see [`homebrew_keeps_app_dir`].
pub(super) fn homebrew_handoff_applies(cask: &Cask, request: &PackageRequest) -> bool {
    cfg!(all(target_os = "macos", target_arch = "aarch64"))
        && cask.manager.uses_homebrew_caskroom()
        && request.tap_url.is_none()
        && is_official_cask_request(&request.name)
        && homebrew_recovers_uninstall_safely()
}

/// Whether `brew upgrade` leaves the cask's apps in `appdir` once the handoff
/// records it.
///
/// Homebrew applies its appdir only to relative targets. mise also relocates a
/// literal `/Applications/...` path, so a cask that has one would move back, or
/// fail to upgrade when the path names the app that was relocated.
pub(super) fn homebrew_keeps_app_dir(cask: &Cask, appdir: &Path) -> bool {
    appdir == Path::new(DEFAULT_APP_DIR) || !hardcodes_default_app_dir(cask)
}

/// Whether a cask that installs an app names a literal `/Applications/...` path
/// in an install artifact. A pkg cask may too, but its pkg chooses where the app
/// goes, whatever the appdir is.
fn hardcodes_default_app_dir(cask: &Cask) -> bool {
    fn names_default_app_dir(value: &serde_json::Value) -> bool {
        match value {
            serde_json::Value::String(value) => Path::new(value).starts_with(DEFAULT_APP_DIR),
            serde_json::Value::Array(values) => values.iter().any(names_default_app_dir),
            serde_json::Value::Object(values) => values.values().any(names_default_app_dir),
            _ => false,
        }
    }
    (has_artifact_type(cask, "app") || is_suite_cask(cask))
        && cask
            .artifacts
            .iter()
            .filter_map(serde_json::Value::as_object)
            .flatten()
            // A `target` beside the stanza is the API's rendering of the default
            // location, not something the cask declares.
            .filter(|(kind, _)| !matches!(kind.as_str(), "target" | "uninstall" | "zap"))
            .any(|(_, value)| names_default_app_dir(value))
}

/// The appdir an installed cask's apps went to, from its receipt: the current
/// setting may have changed since. `None`, which leaves the cask with mise, when
/// installing there would not give the receipt's paths or Homebrew would not
/// keep the apps there.
pub(super) fn installed_app_dir(cask: &Cask, receipt: &CaskReceipt) -> Option<PathBuf> {
    let artifacts = cask_artifacts(cask).ok()?;
    let names = artifacts
        .apps
        .iter()
        .map(|app| app.target_name())
        .collect::<Result<Vec<_>>>()
        .ok()?;
    // Removing an app's path below the appdir from its receipt path leaves the
    // appdir. The API spells a plain `app "Foo.app"` as `/Applications/Foo.app`.
    let below_appdir = names.iter().find_map(|name| {
        let below = match Path::new(name).strip_prefix(DEFAULT_APP_DIR) {
            Ok(below) => below,
            Err(_) if !name.contains('/') => Path::new(name),
            Err(_) => return None,
        };
        Some(below)
    });
    let appdir = match below_appdir {
        Some(below) => receipt
            .apps
            .iter()
            .find(|path| path.ends_with(below))?
            .ancestors()
            .nth(below.components().count())?
            .to_path_buf(),
        // These do not depend on the appdir, so the current one is as good as any.
        None if names.iter().all(|name| {
            name.starts_with(INPUT_METHOD_TARGET_PREFIX) || name.starts_with("$HOMEBREW_PREFIX/")
        }) =>
        {
            cask_target_app_dir(cask).ok()?
        }
        None => return None,
    };
    let mut installed = cask.clone();
    installed.appdir = Some(appdir.clone());
    let reproduces_receipt = artifacts
        .app_target_paths_for(&installed)
        .is_ok_and(|targets| {
            // The cask may list its apps in another order than when installed.
            targets.iter().collect::<BTreeSet<_>>() == receipt.apps.iter().collect()
        });
    (reproduces_receipt && homebrew_keeps_app_dir(cask, &appdir)).then_some(appdir)
}

/// Oldest Homebrew that loads the signed cask definition when it recovers
/// uninstall steps for a receipt without `uninstall_artifacts`
/// (GHSA-rg9r-ppxp-87hm). 6.0.12 patched the advisory but still falls back to
/// the unsigned per-cask endpoint; 6.0.22 removed that fallback.
pub(super) const MIN_SAFE_HOMEBREW: (u64, u64, u64) = (6, 0, 22);

/// Whether the installed Homebrew is new enough to receive a receipt that omits
/// `uninstall_artifacts`. Older releases recover those directives from an
/// unsigned endpoint and run them under `sudo` on uninstall, so the handoff
/// stays off when brew is missing or its version cannot be read.
fn homebrew_recovers_uninstall_safely() -> bool {
    static SAFE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SAFE.get_or_init(|| {
        let brew = super::super::prefix::prefix().join("bin/brew");
        let Ok(output) = std::process::Command::new(brew)
            .arg("--version")
            .env("HOMEBREW_NO_AUTO_UPDATE", "1")
            .output()
        else {
            return false;
        };
        homebrew_version_at_least(&String::from_utf8_lossy(&output.stdout), MIN_SAFE_HOMEBREW)
    })
}

/// Parses the first line of `brew --version` ("Homebrew 6.0.12-3-gabc"), which
/// is dotted numerics, not an arbitrary tool version. Unparseable counts as old.
pub(super) fn homebrew_version_at_least(output: &str, min: (u64, u64, u64)) -> bool {
    let Some(version) = output
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("Homebrew "))
    else {
        return false;
    };
    let mut parts = version
        .split(['.', '-', ' '])
        .map(|part| part.parse::<u64>().ok());
    let (Some(Some(major)), Some(Some(minor)), Some(Some(patch))) =
        (parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    (major, minor, patch) >= min
}

pub(super) fn homebrew_metadata_present(token: &str) -> Result<bool> {
    let path = caskroom_token_dir(CaskManager::BrewCask, token).join(".metadata");
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err).wrap_err_with(|| {
            format!(
                "brew-cask:{token}: failed to inspect Homebrew metadata at '{}'",
                path.display()
            )
        }),
    }
}

pub(super) fn pkg_id_installed(pkg_id: &str) -> Result<bool> {
    #[cfg(not(target_os = "macos"))]
    bail!("brew-cask: pkgutil receipt check for '{pkg_id}' is only available on macOS");

    #[cfg(target_os = "macos")]
    // Homebrew's pkgutil metadata is a regular expression, not a literal ID.
    // Match it with pkgutil itself to preserve its nonstandard regexp semantics.
    // Like Homebrew, use the returned IDs rather than the exit status because a
    // query with no matches may exit unsuccessfully.
    let output = std::process::Command::new("pkgutil")
        .arg(format!("--pkgs={pkg_id}"))
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()?;
    #[cfg(target_os = "macos")]
    Ok(pkgutil_output_has_match(&output.stdout))
}

#[cfg(any(target_os = "macos", test))]
pub(super) fn pkgutil_output_has_match(output: &[u8]) -> bool {
    output.iter().any(|byte| !byte.is_ascii_whitespace())
}

/// Narrows a cask's declared `uninstall pkgutil` patterns to those that match
/// a receipt the installed pkg registered. Homebrew treats that list as IDs to
/// remove if present, so it can cover other architectures or optional
/// components that never register here; requiring every pattern to match would
/// report the cask missing forever. The patterns themselves are kept rather
/// than the IDs they matched, so a self-updating package that replaces a
/// receipt with a newer matching ID is still found. When nothing matches, the
/// declared patterns are kept so an unverifiable install is still reported
/// missing.
pub(super) fn installed_pkg_receipt_ids(declared: &[String]) -> Vec<String> {
    if !cfg!(target_os = "macos") {
        return declared.to_vec();
    }
    resolve_installed_pkg_ids(declared, pkgutil_matching_ids_checked)
}

/// `matching_ids` returns `None` when the lookup itself failed. Such a pattern
/// is kept, because a failed query says nothing about whether it matches.
pub(super) fn resolve_installed_pkg_ids(
    declared: &[String],
    mut matching_ids: impl FnMut(&str) -> Option<Vec<String>>,
) -> Vec<String> {
    let matched = declared
        .iter()
        .filter(|pattern| matching_ids(pattern).is_none_or(|ids| !ids.is_empty()))
        .cloned()
        .collect::<Vec<_>>();
    if matched.is_empty() {
        declared.to_vec()
    } else {
        matched
    }
}

/// Returns the recorded version of every installed package receipt matching
/// `pkg_ids`, which are Homebrew's pkgutil patterns rather than literal IDs.
pub(super) fn pkg_receipt_versions(pkg_ids: &[String]) -> Result<Vec<String>> {
    if !cfg!(target_os = "macos") {
        bail!(
            "brew-cask: pkgutil receipt versions for {} are only available on macOS",
            pkg_ids.join(", ")
        );
    }
    let mut versions = Vec::new();
    for pattern in pkg_ids {
        let ids = pkgutil_matching_ids(pattern);
        versions.extend(pkg_receipt_versions_from_ids(
            ids.iter().map(String::as_str),
            |id| pkgutil(&["--pkg-info-plist", id]),
        ));
    }
    Ok(versions)
}

/// Lists the receipt IDs matching a Homebrew pkgutil pattern. As in
/// `pkg_id_installed`, the printed IDs are authoritative and the exit status
/// is ignored, because a query can exit unsuccessfully either way.
fn pkgutil_matching_ids(pattern: &str) -> Vec<String> {
    pkgutil_matching_ids_checked(pattern).unwrap_or_default()
}

/// Like `pkgutil_matching_ids`, but `None` means `pkgutil` could not be run,
/// as opposed to running and matching nothing.
fn pkgutil_matching_ids_checked(pattern: &str) -> Option<Vec<String>> {
    std::process::Command::new("pkgutil")
        .arg(format!("--pkgs={pattern}"))
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .map(|output| {
            String::from_utf8_lossy(&output.stdout)
                .split_whitespace()
                .map(str::to_string)
                .collect()
        })
}

/// Runs a per-receipt `pkgutil` query and returns its stdout, or `None` if it
/// could not run or exited unsuccessfully.
fn pkgutil(args: &[&str]) -> Option<Vec<u8>> {
    std::process::Command::new("pkgutil")
        .args(args)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| output.stdout)
}

pub(super) fn pkg_receipt_versions_from_ids<'a>(
    ids: impl IntoIterator<Item = &'a str>,
    read_info: impl FnMut(&str) -> Option<Vec<u8>>,
) -> Vec<String> {
    ids.into_iter()
        .filter_map(read_info)
        .filter_map(|info| pkg_info_version(&info).ok())
        .collect()
}

/// Extracts `pkg-version` from `pkgutil --pkg-info-plist` output.
pub(super) fn pkg_info_version(plist: &[u8]) -> Result<String> {
    plist::Value::from_reader(std::io::Cursor::new(plist))?
        .as_dictionary()
        .and_then(|info| info.get("pkg-version"))
        .and_then(plist::Value::as_string)
        .map(str::to_string)
        .ok_or_else(|| err!("brew-cask: pkgutil receipt has no pkg-version"))
}

/// Returns the app bundles installed by the package receipts matching
/// `pkg_ids`. A pkg cask declares no app artifact, so this is how an upgrade
/// finds what might be running. Unreadable receipts contribute nothing.
pub(super) fn pkg_receipt_apps(pkg_ids: &[String]) -> Vec<PathBuf> {
    if !cfg!(target_os = "macos") {
        return Vec::new();
    }
    let mut apps = Vec::new();
    for pattern in pkg_ids {
        for id in &pkgutil_matching_ids(pattern) {
            let location = pkgutil(&["--pkg-info-plist", id])
                .and_then(|info| pkg_info_string(&info, "install-location"));
            let dirs = pkgutil(&["--only-dirs", "--files", id]);
            if let (Some(location), Some(dirs)) = (location, dirs) {
                apps.extend(receipt_app_bundles(
                    &location,
                    &String::from_utf8_lossy(&dirs),
                ));
            }
        }
    }
    apps.sort();
    apps.dedup();
    apps
}

/// Picks the outermost `.app` bundles from `pkgutil --only-dirs --files`
/// output, which lists paths relative to the receipt's install location. The
/// install location can itself be inside a bundle (a payload of `Contents/...`
/// installed to `/Applications/Foo.app`), so the full path is searched.
pub(super) fn receipt_app_bundles(install_location: &str, dirs: &str) -> Vec<PathBuf> {
    let root = Path::new("/").join(install_location);
    let outermost_app = |path: &Path| {
        let mut prefix = PathBuf::new();
        for component in path.components() {
            prefix.push(component);
            if prefix.extension().is_some_and(|ext| ext == "app") {
                return Some(prefix);
            }
        }
        None
    };
    let mut apps = std::iter::once(root.clone())
        .chain(
            dirs.lines()
                .map(str::trim)
                .filter(|dir| !dir.is_empty())
                .map(|dir| root.join(dir)),
        )
        .filter_map(|path| outermost_app(&path))
        .collect::<Vec<_>>();
    apps.sort();
    apps.dedup();
    apps
}

fn pkg_info_string(plist: &[u8], key: &str) -> Option<String> {
    plist::Value::from_reader(std::io::Cursor::new(plist))
        .ok()?
        .as_dictionary()?
        .get(key)?
        .as_string()
        .map(str::to_string)
}

pub(super) fn pkg_ids_installed(pkg_ids: &[String]) -> Result<bool> {
    for pkg_id in pkg_ids {
        if !pkg_id_installed(pkg_id)? {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(super) fn previous_binary_targets(cask: &Cask) -> Result<Vec<PathBuf>> {
    Ok(previous_receipt(cask)?
        .map(|receipt| receipt.binaries)
        .unwrap_or_default())
}

pub(super) fn previous_flight_symlink_targets(cask: &Cask) -> Result<Vec<PathBuf>> {
    let Some(receipt) = previous_receipt(cask)? else {
        return Ok(Vec::new());
    };
    receipt_flight_symlink_targets(&receipt)
}

pub(super) fn previous_flight_directory_targets(cask: &Cask) -> Result<Vec<PathBuf>> {
    Ok(previous_receipt(cask)?
        .map(|receipt| receipt.flight_directories)
        .unwrap_or_default())
}

pub(super) fn remove_obsolete_flight_directories(
    previous: &BTreeSet<PathBuf>,
    current: &[PathBuf],
) -> Result<()> {
    for directory in previous {
        if !current.contains(directory) {
            remove_empty_directory_elevating(directory)?;
        }
    }
    Ok(())
}

pub(super) fn receipt_flight_symlink_targets(receipt: &CaskReceipt) -> Result<Vec<PathBuf>> {
    let standard_targets = receipt.standard_targets().collect::<BTreeSet<_>>();
    let mut targets = Vec::new();
    for record in &receipt.targets {
        if record.fingerprint.kind == CaskTargetKind::Symlink
            && !standard_targets.contains(&record.path)
            && record.uninstall.unwrap_or(true)
            && cask_target_record_matches(record)?
        {
            targets.push(record.path.clone());
        }
    }
    Ok(targets)
}

pub(super) fn remove_obsolete_binary_links(
    cask: &Cask,
    previous_targets: &[PathBuf],
    current_targets: &[PathBuf],
) -> Result<()> {
    let token_dir = file::desymlink_path(&caskroom_token_dir(cask.manager, &cask.token));
    for target in previous_targets {
        if current_targets.contains(target) {
            continue;
        }
        let Ok(metadata) = target.symlink_metadata() else {
            continue;
        };
        if !metadata.file_type().is_symlink() {
            continue;
        }
        let Ok(link_target) = std::fs::read_link(target) else {
            continue;
        };
        // Only the link mise made is read: an `$APPDIR` binary's Caskroom entry
        // is itself a link, into the installed app.
        let entry = resolve_symlink_target(target, link_target);
        let (Ok(parent), Some(name)) = (resolved_parent(&entry), entry.file_name()) else {
            continue;
        };
        if path_is_below(&parent.join(name), &token_dir) {
            remove_artifact_target_elevating(target)?;
        }
    }
    Ok(())
}

#[cfg(not(test))]
pub(super) fn mise_installed_cask_version(cask: &Cask) -> Result<Option<String>> {
    installed_cask_version_in(cask, &mise_util::dirs::STATE)
}

#[cfg(test)]
pub(super) fn mise_installed_cask_version(cask: &Cask) -> Result<Option<String>> {
    installed_cask_version_in(cask, &prefix::prefix().join(".mise-test-state"))
}

pub(super) fn installed_cask_version_in(cask: &Cask, state_dir: &Path) -> Result<Option<String>> {
    if cask_journal_pending_in(state_dir, cask.manager, &cask.token) {
        return Ok(None);
    }
    match previous_receipt(cask)? {
        Some(receipt) => {
            if receipt.schema_version > 3 {
                return Ok(None);
            }
            if receipt.schema_version >= 2 {
                // Presence only. Content fingerprints are for prune/adopt safety
                // and must not mark a cask "missing": replacing an .app because a
                // file inside it changed resets macOS TCC grants, and hashing
                // every app tree on status/apply is expensive.
                let targets_present = receipt.targets.iter().all(cask_target_present);
                let pkgs_installed = pkg_ids_installed(&receipt.pkg_ids)?;
                return Ok((targets_present && pkgs_installed).then_some(receipt.version));
            }

            // Legacy receipts remain usable only from the historical facts they
            // actually contain. Never fill omitted fields from today's API.
            let targets_exist = receipt.standard_targets().all(|target| target.exists());
            let pkgs_installed = pkg_ids_installed(&receipt.pkg_ids)?;
            Ok((targets_exist && pkgs_installed).then_some(receipt.version))
        }
        None => Ok(None),
    }
}

pub(super) fn state_for_version(
    req: &PackageRequest,
    cask: &Cask,
    version: String,
) -> PackageState {
    match &req.version {
        Some(requested) if version != *requested => {
            PackageState::VersionMismatch { installed: version }
        }
        _ if cask.auto_updates => PackageState::InstalledAutoUpdates { version },
        _ => PackageState::Installed { version },
    }
}

/// `blocked` says why the cask cannot be installed here, as
/// [`blocked_reason`] does. An installed version stays installed then.
pub(super) fn package_state(
    req: &PackageRequest,
    cask: &Cask,
    blocked: Option<&str>,
) -> Result<PackageState> {
    // Only the Homebrew-backed manager shares the Caskroom. For macos-app a
    // same-named Homebrew cask is a different install in a different state
    // root, so consulting it here would report Homebrew's version as this
    // package's state — or fail the whole status query with a brew-cask
    // error raised from leftover Caskroom metadata.
    if cask.manager.uses_homebrew_caskroom()
        && let Some(version) = homebrew_installed_version(&cask.token)?
    {
        return Ok(state_for_version(req, cask, version));
    }
    let artifacts = cask_artifacts(cask);
    match &artifacts {
        Ok(artifacts) => {
            if let Some(state) = platform_unavailable_state(cask, artifacts) {
                return Ok(state);
            }
        }
        // Linux installs only font casks, so a cask whose artifacts mise cannot
        // parse (an AppImage, say) is unavailable there, not a failure that
        // hides the state of every other package in the list.
        Err(err) if cfg!(target_os = "linux") => {
            return Ok(PackageState::unavailable(err.to_string()));
        }
        Err(_) => {}
    }
    let installed = mise_installed_cask_version(cask)?;
    if let Some(reason) = blocked {
        // Neither a repair nor a changed artifact can be installed, so what is
        // there counts as it is.
        return Ok(match installed {
            Some(version) => state_for_version(req, cask, version),
            None => PackageState::incompatible(blocked_message(cask, reason)),
        });
    }
    let artifacts = artifacts?;
    // Older receipts can record the wrapper link even when the executable it
    // invokes was never copied from the staging directory.
    if installed.as_deref() == Some(cask.version.as_str())
        && command_wrapper_needs_repair(cask, &artifacts)?
    {
        return Ok(PackageState::Missing);
    }
    // A retarget leaves the recorded version matching while the declared app
    // is not installed anywhere, so reporting it installed would hide work
    // that apply still has to do.
    if installed.is_some()
        && !declared_apps_are_owned(cask, &artifacts, previous_receipt(cask)?.as_ref())?
    {
        return Ok(PackageState::Missing);
    }
    Ok(installed
        .map(|version| state_for_version(req, cask, version))
        .unwrap_or(PackageState::Missing))
}

pub(super) fn cask_prune_blocker(cask: &Cask, artifacts: &CaskArtifacts) -> Option<String> {
    if cask.appdir.is_some() {
        return Some("per-cask app directories are not supported for pruning".to_string());
    }
    if !artifacts.pkgs.is_empty() {
        return Some("pkg artifacts require uninstall support".to_string());
    }
    if !artifacts.installers.is_empty() {
        return Some("installer artifacts may have untracked side effects".to_string());
    }
    if !artifacts.command_wrappers.is_empty() {
        return Some("command wrapper artifacts are not supported for pruning".to_string());
    }
    if !artifacts.generic.is_empty() {
        return Some("generic artifacts may install external trees".to_string());
    }
    if !artifacts.preflight_steps.is_empty()
        || !artifacts.postflight_steps.is_empty()
        || has_lifecycle_hook(cask, "preflight")
        || has_lifecycle_hook(cask, "postflight")
    {
        return Some("install lifecycle actions may have untracked side effects".to_string());
    }
    if cask.artifacts.iter().any(|artifact| {
        matches!(
            artifact_type(artifact).as_str(),
            "uninstall"
                | "uninstall_preflight"
                | "uninstall_preflight_steps"
                | "uninstall_postflight"
                | "uninstall_postflight_steps"
        )
    }) {
        return Some("uninstall lifecycle actions are not supported".to_string());
    }
    None
}

pub(super) fn write_receipt_with_flight_targets(
    caskroom: &Path,
    cask: &Cask,
    artifacts: &CaskArtifacts,
    flight_targets: &[PathBuf],
    flight_uninstall_targets: &BTreeMap<PathBuf, bool>,
    flight_directories: &[PathBuf],
    metadata_only_apps: &[PathBuf],
) -> Result<()> {
    let mut target_paths = artifacts.app_target_paths_for(cask)?;
    target_paths.extend(artifacts.binary_targets_for(cask)?);
    target_paths.extend(artifacts.font_target_paths()?);
    target_paths.extend(artifacts.completion_target_paths(cask)?);
    target_paths.extend(flight_targets.iter().cloned());
    target_paths.sort();
    target_paths.dedup();
    let targets = target_paths
        .iter()
        .map(|path| {
            Ok(CaskTargetRecord {
                path: path.clone(),
                fingerprint: cask_target_fingerprint(path)?,
                uninstall: flight_uninstall_targets.get(path).copied(),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let metadata_only_apps = if cask.auto_updates {
        artifacts.app_target_paths_for(cask)?
    } else {
        metadata_only_apps.to_vec()
    };
    let prune_blocker = cask_prune_blocker(cask, artifacts).or_else(|| {
        (!metadata_only_apps.is_empty()).then(|| {
            "metadata-only app ownership cannot be proven safely during pruning".to_string()
        })
    });
    let receipt = CaskReceipt {
        schema_version: 3,
        version: cask.version.clone(),
        auto_updates: cask.auto_updates,
        metadata_only_apps,
        apps: artifacts.app_target_paths_for(cask)?,
        binaries: artifacts.binary_targets_for(cask)?,
        fonts: artifacts.font_target_paths()?,
        completions: artifacts.completion_target_paths(cask)?,
        flight_directories: flight_directories.to_vec(),
        generic: artifacts.generic_artifact_targets()?,
        pkg_ids: artifacts.pkg_ids.clone(),
        targets,
        prune_safe: prune_blocker.is_none(),
        prune_blocker,
        zap: Some(CaskZapRecord::from_cask(cask)),
        official_tap: Some(is_from_official_tap(cask)),
    };
    let body = toml::to_string_pretty(&receipt)?;
    write_durable_file(&caskroom.join(".mise-cask.toml"), body.as_bytes())?;
    Ok(())
}

pub(super) fn cask_target_record_matches(record: &CaskTargetRecord) -> Result<bool> {
    let Ok(actual) = cask_target_fingerprint(&record.path) else {
        return Ok(false);
    };
    Ok(actual == record.fingerprint)
}

/// Whether a receipt target still exists at the recorded path and kind.
///
/// Directory and file targets ignore content drift so status/apply stay cheap
/// and do not reinstall app bundles (which resets macOS TCC grants). Symlink
/// targets still compare the recorded link destination — that is a cheap
/// `readlink` — and require the link to resolve, so dangling or retargeted
/// binaries/completions stay repairable on apply.
pub(super) fn cask_target_present(record: &CaskTargetRecord) -> bool {
    let Ok(metadata) = record.path.symlink_metadata() else {
        return false;
    };
    match record.fingerprint.kind {
        CaskTargetKind::Symlink => {
            if !metadata.file_type().is_symlink() {
                return false;
            }
            let Ok(target) = std::fs::read_link(&record.path) else {
                return false;
            };
            let digest = hex::encode(Sha256::digest(target.as_os_str().as_encoded_bytes()));
            if digest != record.fingerprint.digest {
                return false;
            }
            // Follow the link so a dangling binary/completion is not "present".
            std::fs::metadata(&record.path).is_ok()
        }
        CaskTargetKind::File => metadata.is_file(),
        CaskTargetKind::Directory => metadata.is_dir(),
    }
}

pub(super) fn cask_target_fingerprint(path: &Path) -> Result<CaskTargetFingerprint> {
    let metadata = path
        .symlink_metadata()
        .wrap_err_with(|| format!("failed to fingerprint {}", path.display()))?;
    if metadata.file_type().is_symlink() {
        let target = std::fs::read_link(path)?;
        return Ok(CaskTargetFingerprint {
            kind: CaskTargetKind::Symlink,
            digest: hex::encode(Sha256::digest(target.as_os_str().as_encoded_bytes())),
        });
    }
    if metadata.is_file() {
        return Ok(CaskTargetFingerprint {
            kind: CaskTargetKind::File,
            digest: hash::file_hash_sha256(path, None)?,
        });
    }
    if metadata.is_dir() {
        return Ok(CaskTargetFingerprint {
            kind: CaskTargetKind::Directory,
            digest: cask_directory_digest(path)?,
        });
    }
    bail!("brew-cask: unsupported target type '{}'", path.display())
}

/// Content identity intentionally excludes timestamps, ownership, and modes.
/// It hashes stable relative paths, entry kinds, file bytes, and link targets
/// without following symlinks.
pub(super) fn cask_directory_digest(root: &Path) -> Result<String> {
    let mut entries = WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .collect::<std::result::Result<Vec<_>, _>>()?;
    entries.sort_by(|a, b| a.path().cmp(b.path()));
    let paths = entries
        .iter()
        .map(|entry| entry.path())
        .filter(|path| *path != root)
        .collect::<Vec<_>>();
    // Hashing file bytes dominates for a large bundle, so entries are measured
    // on several threads. Each thread owns a contiguous chunk and the results
    // are folded into the digest in sorted order, so the digest is unchanged.
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(8);
    let chunk_size = paths.len().div_ceil(threads).max(1);
    let measured = std::thread::scope(|scope| {
        let handles = paths
            .chunks(chunk_size)
            .map(|chunk| {
                scope.spawn(move || {
                    chunk
                        .iter()
                        .map(|path| measure_entry(root, path))
                        .collect::<Result<Vec<_>>>()
                })
            })
            .collect::<Vec<_>>();
        // Join every worker before looking at any result, so an early error
        // does not leave a later worker to be joined (and re-panicked) by the
        // scope itself.
        let joined = handles
            .into_iter()
            .map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|_| bail!("brew-cask: fingerprint thread panicked"))
            })
            .collect::<Vec<_>>();
        joined.into_iter().collect::<Result<Vec<_>>>()
    })?;
    let mut digest = Sha256::new();
    for (relative, entry) in measured.into_iter().flatten() {
        digest.update([match entry {
            DigestEntry::Symlink(_) => b'l',
            DigestEntry::Directory => b'd',
            DigestEntry::File(_) => b'f',
        }]);
        hash_digest_field(&mut digest, relative.as_os_str().as_encoded_bytes());
        match entry {
            DigestEntry::Symlink(target) => hash_digest_field(&mut digest, &target),
            DigestEntry::Directory => {}
            DigestEntry::File(hash) => hash_digest_field(&mut digest, hash.as_bytes()),
        }
    }
    Ok(hex::encode(digest.finalize()))
}

/// Measure one entry under `root` for [`cask_directory_digest`].
fn measure_entry(root: &Path, path: &Path) -> Result<(PathBuf, DigestEntry)> {
    let relative = path.strip_prefix(root)?.to_path_buf();
    let metadata = path.symlink_metadata()?;
    let entry = if metadata.file_type().is_symlink() {
        DigestEntry::Symlink(
            std::fs::read_link(path)?
                .as_os_str()
                .as_encoded_bytes()
                .to_vec(),
        )
    } else if metadata.is_dir() {
        DigestEntry::Directory
    } else if metadata.is_file() {
        DigestEntry::File(hash::file_hash_sha256(path, None)?)
    } else {
        bail!(
            "brew-cask: unsupported directory entry '{}'",
            path.display()
        );
    };
    Ok((relative, entry))
}

/// What a directory entry contributes to the digest.
enum DigestEntry {
    Directory,
    File(String),
    Symlink(Vec<u8>),
}

/// Fingerprint a target through a directory descriptor.
///
/// Produces the same digest as [`cask_target_fingerprint`] — the receipts on
/// disk record these, so the two must agree exactly — but resolves no pathname
/// along the way. Every step is `fstatat`, `openat` or `readlinkat` relative to
/// a descriptor, so a component replaced part-way through the walk cannot make
/// this measure a different tree from the one the caller found and is about to
/// act on. `cask_target_fingerprint` stays for callers that hold no descriptor.
pub(super) fn cask_target_fingerprint_at<Fd: std::os::fd::AsFd>(
    parent: Fd,
    name: &std::ffi::OsStr,
) -> Result<CaskTargetFingerprint> {
    let stat = nix::sys::stat::fstatat(&parent, name, nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW)
        .wrap_err_with(|| format!("failed to fingerprint {}", Path::new(name).display()))?;
    let kind = nix::sys::stat::SFlag::from_bits_truncate(stat.st_mode);
    if kind.contains(nix::sys::stat::SFlag::S_IFLNK) {
        let target = read_link_verified_at(&parent, name, &stat)?;
        return Ok(CaskTargetFingerprint {
            kind: CaskTargetKind::Symlink,
            digest: hex::encode(Sha256::digest(&target)),
        });
    }
    if kind.contains(nix::sys::stat::SFlag::S_IFREG) {
        return Ok(CaskTargetFingerprint {
            kind: CaskTargetKind::File,
            digest: file_digest_at(&parent, name, &stat)?,
        });
    }
    if kind.contains(nix::sys::stat::SFlag::S_IFDIR) {
        let mut entries = Vec::new();
        let dir = nix::dir::Dir::from_fd(open_verified_at(
            &parent,
            name,
            &stat,
            nix::fcntl::OFlag::O_DIRECTORY,
        )?)?;
        collect_digest_entries_at(dir, Path::new(""), &mut entries)?;
        return Ok(CaskTargetFingerprint {
            kind: CaskTargetKind::Directory,
            digest: digest_from_entries(entries),
        });
    }
    bail!(
        "brew-cask: unsupported target type '{}'",
        Path::new(name).display()
    )
}

/// Open `name` under `parent` and confirm the descriptor is the entry that was
/// just classified.
///
/// `O_NOFOLLOW` refuses a symlink, but not a directory or file swapped for
/// another of the same kind between the `fstatat` that classified it and this
/// open. Rechecking device and inode from the descriptor itself closes that,
/// the same way `remove_staging_dir_at` guards the staging directory.
pub(super) fn open_verified_at<Fd: std::os::fd::AsFd>(
    parent: Fd,
    name: &std::ffi::OsStr,
    classified: &nix::sys::stat::FileStat,
    flags: nix::fcntl::OFlag,
) -> Result<std::os::fd::OwnedFd> {
    let fd = nix::fcntl::openat(
        parent,
        name,
        flags | nix::fcntl::OFlag::O_RDONLY | nix::fcntl::OFlag::O_NOFOLLOW,
        nix::sys::stat::Mode::empty(),
    )?;
    let opened = nix::sys::stat::fstat(&fd)?;
    if opened.st_dev != classified.st_dev || opened.st_ino != classified.st_ino {
        bail!(
            "brew-cask: '{}' was replaced while being fingerprinted",
            Path::new(name).display()
        );
    }
    Ok(fd)
}

/// Read a symlink's target and confirm the entry did not change around it.
///
/// A symlink cannot be pinned by a descriptor the way a directory or file can:
/// there is no portable way to open the link itself — macOS has neither
/// `O_PATH` nor `AT_EMPTY_PATH` — so `readlinkat` resolves the name again. This
/// detects a replacement rather than preventing one, and the detection is
/// defeatable: renaming the original aside, planting a substitute for the read,
/// then renaming the original back preserves its inode, so the recheck passes.
///
/// Closing that would need per-entry atomicity a tree walk over a mutable
/// directory cannot provide. What bounds it is the directory itself:
/// `open_trusted_directory` refuses an app directory that is world-writable or
/// owned by anyone but root or the invoking user, so an attacker able to run
/// this race is already able to edit the bundle outright, before or after the
/// walk. The check is kept because it costs nothing and catches the ordinary
/// case — a concurrent install or an interrupted one — not because it is a
/// boundary.
pub(super) fn read_link_verified_at<Fd: std::os::fd::AsFd>(
    parent: Fd,
    name: &std::ffi::OsStr,
    classified: &nix::sys::stat::FileStat,
) -> Result<Vec<u8>> {
    let target = nix::fcntl::readlinkat(&parent, name)?;
    let after = nix::sys::stat::fstatat(&parent, name, nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW)?;
    let kind = nix::sys::stat::SFlag::from_bits_truncate;
    if after.st_dev != classified.st_dev
        || after.st_ino != classified.st_ino
        || kind(after.st_mode) != kind(classified.st_mode)
    {
        bail!(
            "brew-cask: '{}' was replaced while being fingerprinted",
            Path::new(name).display()
        );
    }
    Ok(target.as_os_str().as_encoded_bytes().to_vec())
}

/// Hash a regular file opened relative to `parent`.
///
/// Always hashes in process, where the path-based form shells out to
/// `sha256sum` above 50MB. The digest is identical either way; only the large
/// file shortcut is lost, and it cannot be kept without naming a path.
fn file_digest_at<Fd: std::os::fd::AsFd>(
    parent: Fd,
    name: &std::ffi::OsStr,
    classified: &nix::sys::stat::FileStat,
) -> Result<String> {
    use std::io::Read;

    let fd = open_verified_at(parent, name, classified, nix::fcntl::OFlag::empty())?;
    let mut file = std::fs::File::from(fd);
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buf)?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Walk `dir` depth-first, recording each entry against its path relative to
/// the fingerprint root. Descends only through descriptors.
fn collect_digest_entries_at(
    dir: nix::dir::Dir,
    prefix: &Path,
    out: &mut Vec<(PathBuf, DigestEntry)>,
) -> Result<()> {
    let mut dir = dir;
    let names = dir
        .iter()
        .map(|entry| entry.map(|entry| entry.file_name().to_owned()))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for name in names {
        if name.as_bytes() == b"." || name.as_bytes() == b".." {
            continue;
        }
        let name = std::ffi::OsStr::from_bytes(name.to_bytes());
        let relative = prefix.join(name);
        let stat = nix::sys::stat::fstatat(&dir, name, nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW)?;
        let kind = nix::sys::stat::SFlag::from_bits_truncate(stat.st_mode);
        if kind.contains(nix::sys::stat::SFlag::S_IFLNK) {
            out.push((
                relative,
                DigestEntry::Symlink(read_link_verified_at(&dir, name, &stat)?),
            ));
        } else if kind.contains(nix::sys::stat::SFlag::S_IFDIR) {
            let child = nix::dir::Dir::from_fd(open_verified_at(
                &dir,
                name,
                &stat,
                nix::fcntl::OFlag::O_DIRECTORY,
            )?)?;
            out.push((relative.clone(), DigestEntry::Directory));
            collect_digest_entries_at(child, &relative, out)?;
        } else if kind.contains(nix::sys::stat::SFlag::S_IFREG) {
            out.push((
                relative,
                DigestEntry::File(file_digest_at(&dir, name, &stat)?),
            ));
        } else {
            bail!(
                "brew-cask: unsupported directory entry '{}'",
                relative.display()
            );
        }
    }
    Ok(())
}

/// Emit the digest bytes in the order and shape [`cask_directory_digest`] uses.
fn digest_from_entries(mut entries: Vec<(PathBuf, DigestEntry)>) -> String {
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut digest = Sha256::new();
    for (relative, entry) in entries {
        digest.update([match entry {
            DigestEntry::Symlink(_) => b'l',
            DigestEntry::Directory => b'd',
            DigestEntry::File(_) => b'f',
        }]);
        hash_digest_field(&mut digest, relative.as_os_str().as_encoded_bytes());
        match entry {
            DigestEntry::Symlink(target) => hash_digest_field(&mut digest, &target),
            DigestEntry::Directory => {}
            DigestEntry::File(hash) => hash_digest_field(&mut digest, hash.as_bytes()),
        }
    }
    hex::encode(digest.finalize())
}

pub(super) fn hash_digest_field(digest: &mut Sha256, value: &[u8]) {
    digest.update((value.len() as u64).to_le_bytes());
    digest.update(value);
}

/// Transaction journals are per-manager, like the install records they guard.
/// Sharing them across managers would let one manager's pending or failed
/// transaction hide or clean up the other's install of the same token.
/// `brew-cask`'s label is unchanged, so its existing journals stay in place.
pub(super) fn cask_journal_dir_in(state_dir: &Path, manager: CaskManager, token: &str) -> PathBuf {
    state_dir.join(manager.label()).join(token)
}

pub(super) fn cask_journal_path_in(
    state_dir: &Path,
    manager: CaskManager,
    token: &str,
    version: &str,
) -> PathBuf {
    cask_journal_dir_in(state_dir, manager, token).join(format!("{version}.json"))
}

pub(super) fn cask_journal_pending_in(state_dir: &Path, manager: CaskManager, token: &str) -> bool {
    cask_journal_dir_in(state_dir, manager, token)
        .read_dir()
        .is_ok_and(|mut entries| entries.next().is_some())
}

pub(super) fn write_cask_journal(
    manager: CaskManager,
    journal: &CaskTransactionJournal<'_>,
) -> Result<()> {
    write_cask_journal_in(&mise_util::dirs::STATE, manager, journal)
}

pub(super) fn write_cask_journal_in(
    state_dir: &Path,
    manager: CaskManager,
    journal: &CaskTransactionJournal<'_>,
) -> Result<()> {
    let path = cask_journal_path_in(state_dir, manager, journal.token, journal.version);
    let body = serde_json::to_vec_pretty(journal)?;
    write_durable_file(&path, &body)
}

pub(super) fn record_cask_action(
    manager: CaskManager,
    journal: &mut CaskTransactionJournal<'_>,
    action: &str,
) -> Result<()> {
    record_cask_action_in(&mise_util::dirs::STATE, manager, journal, action)
}

pub(super) fn record_cask_action_in(
    state_dir: &Path,
    manager: CaskManager,
    journal: &mut CaskTransactionJournal<'_>,
    action: &str,
) -> Result<()> {
    journal.completed.push(action.to_string());
    write_cask_journal_in(state_dir, manager, journal)
}

pub(super) fn remove_cask_journals(manager: CaskManager, token: &str) -> Result<()> {
    remove_cask_journals_in(&mise_util::dirs::STATE, manager, token)
}

pub(super) fn remove_cask_journals_in(
    state_dir: &Path,
    manager: CaskManager,
    token: &str,
) -> Result<()> {
    let path = cask_journal_dir_in(state_dir, manager, token);
    if path.symlink_metadata().is_ok() {
        file::remove_all(&path)?;
        if let Some(parent) = path.parent() {
            std::fs::File::open(parent)?.sync_all()?;
        }
    }
    Ok(())
}

pub(super) fn write_durable_file(path: &Path, body: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| err!("brew-cask: durable file has no parent"))?;
    file::create_dir_all(parent)?;
    let tmp = path.with_extension("tmp");
    {
        let mut output = std::fs::File::create(&tmp)?;
        std::io::Write::write_all(&mut output, body)?;
        output.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    std::fs::File::open(parent)?.sync_all()?;
    Ok(())
}

pub(super) fn read_receipt(caskroom: &Path) -> Result<Option<CaskReceipt>> {
    let path = caskroom.join(".mise-cask.toml");
    if !path.exists() {
        return Ok(None);
    }
    let body = mise_util::file::read_to_string(&path)?;
    toml::from_str(&body)
        .map(Some)
        .wrap_err_with(|| format!("failed to parse {}", path.display()))
}

pub async fn cask_prune_plan(configured: &[PackageRequest], force: bool) -> Result<CaskPrunePlan> {
    let closure = resolve_cask_dependency_closure(configured).await?;
    let keep = closure.casks.into_values().collect();
    let mut plan = cask_prune_plan_from_tokens(&keep, &mise_util::dirs::STATE, force)?;
    if !force {
        skip_possible_dependencies(&mut plan, &closure.held);
    }
    Ok(plan)
}

/// Leaves every cask in place that one of the `held` casks may depend on. Which
/// ones it does is not known, so that is all of them.
pub(super) fn skip_possible_dependencies(plan: &mut CaskPrunePlan, held: &BTreeSet<String>) {
    if held.is_empty() {
        return;
    }
    let held = held.iter().cloned().collect::<Vec<_>>().join(", ");
    plan.skipped
        .extend(plan.remove.drain(..).map(|candidate| CaskPruneSkip {
            token: candidate.token,
            reason: format!("the installed version of {held} may depend on it"),
            forceable: true,
        }));
    plan.skipped.sort_by(|a, b| a.token.cmp(&b.token));
}

/// The formulae that the configured casks depend on.
#[derive(Debug, Default)]
pub struct CaskFormulae {
    pub formulae: Vec<PackageRequest>,
    /// Casks that stay at an older version, whose formulae are not known.
    pub held: Vec<String>,
}

pub async fn cask_formula_dependencies(configured: &[PackageRequest]) -> Result<CaskFormulae> {
    let closure = resolve_cask_dependency_closure(configured).await?;
    Ok(CaskFormulae {
        formulae: closure.formulae.into_values().collect(),
        held: closure.held.into_iter().collect(),
    })
}

pub(super) async fn resolve_cask_dependency_closure(
    configured: &[PackageRequest],
) -> Result<CaskDependencyClosure> {
    let mut closure = CaskDependencyClosure::default();
    let mut pending = configured.to_vec();
    while let Some(request) = pending.pop() {
        if closure.casks.contains_key(&cask_dependency_key(&request)) {
            continue;
        }
        let cask = fetch_cask(&request, false).await?;
        if is_held(&cask).await {
            closure.held.insert(cask.token.clone());
        }
        extend_cask_dependency_closure(&mut closure, &mut pending, &request, cask);
    }
    Ok(closure)
}

/// Whether mise keeps an older version of this cask because the current one
/// cannot run here.
async fn is_held(cask: &Cask) -> bool {
    let older = match mise_installed_cask_version(cask) {
        Ok(installed) => installed.is_some_and(|installed| installed != cask.version),
        Err(_) => true,
    };
    older && blocked_reason(cask, false).await.is_some()
}

pub(super) fn cask_request_token(name: &str) -> &str {
    split_tap_name(name)
        .map(|(_, _, token)| token)
        .unwrap_or(name)
}

pub(super) fn cask_dependency_key(request: &PackageRequest) -> (String, Option<String>) {
    (
        cask_request_token(&request.name).to_string(),
        request_tap_url(request),
    )
}

pub(super) fn request_tap_url(request: &PackageRequest) -> Option<String> {
    request.tap_url.clone().or_else(|| {
        split_tap_name(&request.name).and_then(|(owner, tap, _)| {
            (owner != "homebrew" || tap != "cask")
                .then(|| format!("https://github.com/{owner}/homebrew-{tap}.git"))
        })
    })
}

pub(super) fn extend_cask_dependency_closure(
    closure: &mut CaskDependencyClosure,
    pending: &mut Vec<PackageRequest>,
    request: &PackageRequest,
    cask: Cask,
) {
    if closure
        .casks
        .insert(cask_dependency_key(request), cask.token)
        .is_some()
    {
        return;
    }
    for name in cask.depends_on.formula {
        let request = PackageRequest {
            tap_url: dependency_tap_url(request, &name),
            name,
            version: None,
            desired: super::super::super::PackageDesiredState::Present,
        };
        closure
            .formulae
            .entry((request.name.clone(), request_tap_url(&request)))
            .or_insert(request);
    }
    pending.extend(cask.depends_on.cask.into_iter().map(|name| PackageRequest {
        tap_url: dependency_tap_url(request, &name),
        name,
        version: None,
        desired: super::super::super::PackageDesiredState::Present,
    }));
}

pub(super) fn dependency_tap_url(parent: &PackageRequest, dependency: &str) -> Option<String> {
    let parent_tap = split_tap_name(&parent.name)
        .and_then(|(owner, tap, _)| (owner != "homebrew" || tap != "cask").then_some((owner, tap)));
    if let Some((owner, tap, _)) = split_tap_name(dependency)
        && parent_tap != Some((owner, tap))
    {
        return None;
    }
    parent.tap_url.clone().or_else(|| {
        parent_tap.map(|(owner, tap)| format!("https://github.com/{owner}/homebrew-{tap}.git"))
    })
}

pub(super) fn cask_prune_plan_from_tokens(
    keep: &BTreeSet<String>,
    state_dir: &Path,
    force: bool,
) -> Result<CaskPrunePlan> {
    let mut plan = CaskPrunePlan::default();
    let mut candidates = Vec::new();
    let mut claims = BTreeMap::<PathBuf, BTreeSet<String>>::new();
    let mut claims_complete = true;
    let caskroom = prefix::prefix().join("Caskroom");
    let Ok(tokens) = std::fs::read_dir(&caskroom) else {
        return Ok(plan);
    };

    for entry in tokens {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                claims_complete = false;
                plan.skipped.push(CaskPruneSkip {
                    token: "Caskroom".to_string(),
                    reason: format!("Caskroom entry could not be read: {err}"),
                    forceable: false,
                });
                continue;
            }
        };
        let kind = match entry.file_type() {
            Ok(kind) => kind,
            Err(err) => {
                claims_complete = false;
                plan.skipped.push(CaskPruneSkip {
                    token: entry.file_name().to_string_lossy().to_string(),
                    reason: format!("Caskroom entry type could not be read: {err}"),
                    forceable: false,
                });
                continue;
            }
        };
        if !kind.is_dir() {
            continue;
        }
        let Some(token) = entry.file_name().to_str().map(str::to_string) else {
            claims_complete = false;
            plan.skipped.push(CaskPruneSkip {
                token: entry.file_name().to_string_lossy().to_string(),
                reason: "Caskroom token name is not valid UTF-8".to_string(),
                forceable: false,
            });
            continue;
        };
        if token.starts_with('.') {
            continue;
        }
        let configured = keep.contains(&token);
        let Ok(version_entries) = std::fs::read_dir(entry.path()) else {
            claims_complete = false;
            if !configured {
                plan.skipped.push(CaskPruneSkip {
                    token,
                    reason: "Caskroom directory could not be read".to_string(),
                    forceable: false,
                });
            }
            continue;
        };
        let mut versions = Vec::new();
        let mut version_error = None;
        for version in version_entries {
            let version = match version {
                Ok(version) => version,
                Err(err) => {
                    claims_complete = false;
                    version_error =
                        Some(format!("Caskroom version entry could not be read: {err}"));
                    continue;
                }
            };
            let kind = match version.file_type() {
                Ok(kind) => kind,
                Err(err) => {
                    claims_complete = false;
                    version_error = Some(format!(
                        "Caskroom version entry type could not be read: {err}"
                    ));
                    continue;
                }
            };
            if kind.is_dir() && !version.file_name().to_string_lossy().starts_with('.') {
                versions.push(version);
            }
        }
        if let Some(reason) = version_error {
            if !configured {
                plan.skipped.push(CaskPruneSkip {
                    token,
                    reason,
                    forceable: false,
                });
            }
            continue;
        }
        let mut receipts = BTreeMap::new();
        let mut receipt_error = None;
        for version in &versions {
            match read_receipt(&version.path()) {
                Ok(Some(receipt)) => {
                    for target in &receipt.targets {
                        claims
                            .entry(target.path.clone())
                            .or_default()
                            .insert(token.clone());
                    }
                    receipts.insert(version.path(), receipt);
                }
                Ok(None) => {}
                Err(err) => {
                    claims_complete = false;
                    receipt_error =
                        Some(format!("mise ownership receipt could not be read: {err:#}"));
                }
            }
        }
        if let Some(reason) = receipt_error {
            if !configured {
                plan.skipped.push(CaskPruneSkip {
                    token,
                    reason,
                    forceable: false,
                });
            }
            continue;
        }
        if entry.path().join(".metadata").symlink_metadata().is_ok() {
            if !configured {
                plan.skipped.push(CaskPruneSkip {
                    token,
                    reason: "Homebrew owns this cask".to_string(),
                    forceable: false,
                });
            }
            continue;
        }
        let [version] = versions.as_slice() else {
            if !configured {
                plan.skipped.push(CaskPruneSkip {
                    token,
                    reason: "expected exactly one installed Caskroom version".to_string(),
                    forceable: false,
                });
            }
            continue;
        };
        let version_dir = version.path();
        let Some(receipt) = receipts.remove(&version_dir) else {
            if !configured {
                plan.skipped.push(CaskPruneSkip {
                    token,
                    reason: "mise ownership receipt is missing".to_string(),
                    forceable: false,
                });
            }
            continue;
        };
        if configured {
            continue;
        }
        if cask_journal_pending_in(state_dir, CaskManager::BrewCask, &token) {
            plan.skipped.push(CaskPruneSkip {
                token,
                reason: "an incomplete cask transaction is pending".to_string(),
                forceable: false,
            });
            continue;
        }
        if !receipt.pkg_ids.is_empty() {
            plan.skipped.push(CaskPruneSkip {
                token,
                reason: "mise cannot uninstall pkg artifacts. Follow the vendor's uninstall instructions"
                    .to_string(),
                forceable: false,
            });
            continue;
        }
        // Schema 2 is the first to record every target with its fingerprint,
        // which a forced removal needs to tell what is still the cask's.
        let schema_records_targets = matches!(receipt.schema_version, 2 | 3);
        let version = version.file_name().to_string_lossy().to_string();
        let mut candidate = CaskPruneCandidate {
            token,
            version,
            forced: None,
            zap: None,
            version_dir,
            receipt,
        };
        let blocker = if candidate.receipt.schema_version != 3 {
            Some("receipt predates safe prune metadata; upgrade or reinstall first".to_string())
        } else if !candidate.receipt.prune_safe {
            Some(
                candidate
                    .receipt
                    .prune_blocker
                    .clone()
                    .unwrap_or_else(|| "receipt does not permit pruning".to_string()),
            )
        } else {
            validate_cask_prune_candidate(&candidate)
                .err()
                .map(|reason| format!("recorded artifacts cannot be removed safely: {reason:#}"))
        };
        if let Some(reason) = blocker {
            if !schema_records_targets {
                plan.skipped.push(CaskPruneSkip {
                    token: candidate.token,
                    reason,
                    forceable: false,
                });
                continue;
            }
            // Whether `--force` may override this is decided below, once the
            // ownership checks that `--force` never overrides have passed.
            candidate.forced = Some(reason);
        }
        candidates.push(candidate);
    }

    let all_claims = if claims_complete {
        CaskClaims::read_in(state_dir)
            .inspect_err(|err| debug!("brew-cask: failed to index cask claims: {err:#}"))
            .ok()
    } else {
        None
    };
    for candidate in candidates {
        let Some(all_claims) = &all_claims else {
            plan.skipped.push(CaskPruneSkip {
                token: candidate.token,
                reason: "cask ownership receipts could not be indexed completely".to_string(),
                forceable: false,
            });
            continue;
        };
        let shared = candidate
            .receipt
            .targets
            .iter()
            .filter_map(|target| {
                claims
                    .get(&target.path)
                    .filter(|tokens| tokens.len() > 1)
                    .map(|_| target.path.clone())
            })
            .collect::<Vec<_>>();
        if !shared.is_empty() {
            plan.skipped.push(CaskPruneSkip {
                token: candidate.token,
                reason: format!(
                    "recorded artifact target is also claimed by another cask: {}",
                    shared
                        .iter()
                        .map(|path| path.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                forceable: false,
            });
            continue;
        }
        if let Err(reason) = validate_cask_prune_claims(&candidate, all_claims) {
            plan.skipped.push(CaskPruneSkip {
                token: candidate.token,
                reason: format!("{reason:#}"),
                forceable: false,
            });
            continue;
        }
        match candidate.forced {
            Some(reason) if !force => plan.skipped.push(CaskPruneSkip {
                token: candidate.token,
                reason,
                forceable: true,
            }),
            _ => plan.remove.push(candidate),
        }
    }
    plan.remove.sort_by(|a, b| a.token.cmp(&b.token));
    plan.skipped.sort_by(|a, b| a.token.cmp(&b.token));
    Ok(plan)
}

pub fn apply_cask_prune_plan(plan: &CaskPrunePlan, dry_run: bool) -> Result<usize> {
    apply_cask_prune_plan_in(plan, dry_run, &mise_util::dirs::STATE)
}

pub(super) fn apply_cask_prune_plan_in(
    plan: &CaskPrunePlan,
    dry_run: bool,
    state_dir: &Path,
) -> Result<usize> {
    if dry_run {
        for candidate in &plan.remove {
            miseprintln!("remove brew-cask:{}@{}", candidate.token, candidate.version);
            for action in candidate.zap.iter().flat_map(CaskZapPlan::describe) {
                miseprintln!("  zap: {action}");
            }
        }
        return Ok(0);
    }

    // Prune removes app targets, so it takes the shared app lock first, in the
    // same order as the install path. Prune itself is brew-cask only;
    // macos-app reports that it does not support it.
    let _app_lock = lock_app_mutations()?;
    let _caskroom_lock = lock_caskroom(CaskManager::BrewCask)?;
    let all_claims = CaskClaims::read_in(state_dir)?;
    let mut removed = Vec::new();
    let mut left = Vec::new();
    for candidate in &plan.remove {
        let validated = if candidate.forced.is_some() {
            validate_cask_prune_ownership(candidate)
        } else {
            validate_cask_prune_candidate(candidate)
        };
        if let Err(reason) =
            validated.and_then(|_| validate_cask_prune_claims(candidate, &all_claims))
        {
            warn!(
                "brew-cask:{}: skipped because recorded artifacts changed after planning: {reason:#}",
                candidate.token
            );
            continue;
        }
        // The plan may predate another transaction's journal; recheck under
        // the locks so the journal written below is exclusively this attempt's.
        if cask_journal_pending_in(state_dir, CaskManager::BrewCask, &candidate.token) {
            warn!(
                "brew-cask:{}: skipped because an incomplete cask transaction is pending",
                candidate.token
            );
            continue;
        }
        let mut journal = CaskTransactionJournal {
            schema_version: 1,
            token: &candidate.token,
            version: &candidate.version,
            completed: Vec::new(),
        };
        // What each target looked like before this attempt: the receipt's
        // fingerprint when validation just confirmed it, a fresh one for a
        // forced prune (its targets may already differ, e.g. self-updated apps).
        let baseline: Vec<Option<CaskTargetFingerprint>> = candidate
            .receipt
            .targets
            .iter()
            .map(|target| {
                if candidate.forced.is_some() {
                    cask_target_fingerprint(&target.path).ok()
                } else {
                    Some(target.fingerprint.clone())
                }
            })
            .collect();
        let caskroom_started = std::cell::Cell::new(false);
        let mut remove = || -> Result<()> {
            write_cask_journal_in(state_dir, CaskManager::BrewCask, &journal)?;
            for (index, target) in candidate.receipt.targets.iter().enumerate() {
                if candidate.forced.is_none() || forced_prune_target_removable(candidate, target)? {
                    remove_artifact_target_elevating(&target.path)?;
                } else {
                    warn!(
                        "brew-cask:{}: kept {} because mise cannot confirm it belongs to the cask",
                        candidate.token,
                        target.path.display()
                    );
                    left.push(target.path.clone());
                }
                record_cask_action_in(
                    state_dir,
                    CaskManager::BrewCask,
                    &mut journal,
                    &format!("prune_target[{index}]"),
                )?;
            }
            caskroom_started.set(true);
            file::remove_all(&candidate.version_dir)?;
            record_cask_action_in(
                state_dir,
                CaskManager::BrewCask,
                &mut journal,
                "prune_caskroom",
            )?;
            if let Some(token_dir) = candidate.version_dir.parent()
                && let Err(err) = file::remove_dir(token_dir)
            {
                debug!(
                    "brew-cask:{}: kept non-empty Caskroom token directory: {err:#}",
                    candidate.token
                );
            }
            remove_cask_journals_in(state_dir, CaskManager::BrewCask, &candidate.token)
        };
        match remove() {
            Ok(()) => removed.push(candidate),
            Err(err) => {
                warn!(
                    "brew-cask:{}: failed to apply planned removal; continuing: {err:#}",
                    candidate.token
                );
                // A removal that failed before touching anything has nothing to
                // resume; a leftover journal would make the cask look missing.
                // An empty `completed` list alone does not prove that: a
                // recursive removal can fail halfway through its first target,
                // so every target must still match its pre-attempt fingerprint.
                // Only this attempt's own journal (and its temp file) is deleted.
                // Once the Caskroom removal has started it may be partial.
                if journal.completed.is_empty()
                    && !caskroom_started.get()
                    && candidate.receipt.targets.iter().zip(&baseline).all(
                        |(target, before)| match (before, cask_target_fingerprint(&target.path)) {
                            (Some(before), Ok(now)) => *before == now,
                            _ => false,
                        },
                    )
                {
                    let path = cask_journal_path_in(
                        state_dir,
                        CaskManager::BrewCask,
                        &candidate.token,
                        &candidate.version,
                    );
                    // A failed first write can leave only the temp file behind.
                    for stale in [path.clone(), path.with_extension("tmp")] {
                        if let Err(err) = std::fs::remove_file(&stale)
                            && err.kind() != std::io::ErrorKind::NotFound
                        {
                            debug!(
                                "brew-cask:{}: could not remove unused journal: {err:#}",
                                candidate.token
                            );
                        }
                    }
                    // Drops the token directory only when no other journal is left.
                    let _ = path.parent().map(file::remove_dir);
                }
            }
        }
    }
    // Only now is it known which casks stayed, and so what they share.
    for candidate in &removed {
        if let Some(zap) = &candidate.zap {
            apply_cask_zap(&candidate.token, zap, state_dir, &left);
        }
    }
    Ok(removed.len())
}

/// Serialize every app-directory mutation, across managers.
///
/// `brew-cask` and `macos-app` keep separate records but install into the same
/// application directory, so a per-manager lock alone would let two mise
/// processes interleave the rename sequence on one bundle. This lives in
/// mise's state directory rather than Homebrew's prefix, so a machine without
/// Homebrew never has to create one to take it.
///
/// Taken before [`lock_caskroom`] wherever both are held, so the order is the
/// same on every path.
pub(super) fn lock_app_mutations() -> Result<fslock::LockFile> {
    file::create_dir_all(*mise_util::dirs::STATE)?;
    let path = mise_util::dirs::STATE.join("cask-apps.lock");
    let mut lock = fslock::LockFile::open(&path)?;
    if !lock.try_lock()? {
        debug!("waiting for cask app lock on {}", path.display());
        lock.lock()?;
    }
    Ok(lock)
}

/// Serialize installs within one manager's own records.
///
/// `brew-cask` keeps its historical Caskroom lock so a concurrently running
/// older mise still excludes it. `macos-app` writes nothing under Homebrew's
/// prefix, so locking there would create — and on a machine without Homebrew,
/// need to elevate to create — a Caskroom it never touches.
pub(super) fn lock_caskroom(manager: CaskManager) -> Result<fslock::LockFile> {
    let root = match manager {
        CaskManager::BrewCask => prefix::prefix().join("Caskroom"),
        CaskManager::MacosApp => cask_state_root(manager),
    };
    file::create_dir_all(&root)?;
    let path = root.join(".mise.lock");
    let mut lock = fslock::LockFile::open(&path)?;
    if !lock.try_lock()? {
        debug!("waiting for brew-cask lock on {}", path.display());
        lock.lock()?;
    }
    Ok(lock)
}

/// Fail when another cask, under either manager, claims one of the
/// candidate's targets. A `macos-app` entry can own the same app a
/// `brew-cask` receipt recorded, so the Caskroom alone is not enough.
pub(super) fn validate_cask_prune_claims(
    candidate: &CaskPruneCandidate,
    claims: &CaskClaims,
) -> Result<()> {
    for target in &candidate.receipt.targets {
        if claims.claimed_by_another(CaskManager::BrewCask, &candidate.token, &target.path) {
            bail!(
                "artifact target is claimed by another cask: {}",
                target.path.display()
            );
        }
    }
    Ok(())
}

/// Whether a different cask's durable receipt currently claims `target`.
///
/// Callers hold [`lock_app_mutations`] while querying this, so a concurrent
/// installation cannot claim the target between this check and removal.
pub(super) fn cask_target_claimed_by_another(
    manager: CaskManager,
    token: &str,
    target: &Path,
) -> Result<bool> {
    Ok(CaskClaims::read_in(&mise_util::dirs::STATE)?.claimed_by_another(manager, token, target))
}

/// Every path a receipt claims, across both managers.
///
/// Reading every receipt is the expensive part of a claim check, so a prune
/// reads them once and checks all its candidates against the result. Each
/// path is canonicalised up front too, which keeps a check against it from
/// touching the filesystem again.
pub(super) struct CaskClaims(Vec<CaskClaim>);

struct CaskClaim {
    manager: CaskManager,
    token: String,
    path: PathBuf,
    canonical: Option<PathBuf>,
}

impl CaskClaims {
    pub(super) fn read_in(state_dir: &Path) -> Result<Self> {
        let mut claims = Vec::new();
        for manager in [CaskManager::BrewCask, CaskManager::MacosApp] {
            let root = cask_state_root_in(state_dir, manager);
            let entries = match std::fs::read_dir(&root) {
                Ok(entries) => entries,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => {
                    return Err(err)
                        .wrap_err_with(|| format!("failed to read cask state {}", root.display()));
                }
            };
            for entry in entries {
                let entry = entry?;
                if !entry.file_type()?.is_dir() {
                    continue;
                }
                let token = entry.file_name().to_string_lossy().to_string();
                for version in std::fs::read_dir(entry.path())? {
                    let version = version?;
                    if !version.file_type()?.is_dir() {
                        continue;
                    }
                    let Some(receipt) = read_receipt(&version.path())? else {
                        continue;
                    };
                    let paths = receipt
                        .apps
                        .into_iter()
                        .chain(receipt.metadata_only_apps)
                        .chain(receipt.targets.into_iter().map(|record| record.path));
                    claims.extend(paths.map(|path| CaskClaim {
                        manager,
                        token: token.clone(),
                        canonical: path.canonicalize().ok(),
                        path,
                    }));
                }
            }
        }
        Ok(Self(claims))
    }

    /// Whether a `brew-cask` token outside `removing`, or any `macos-app`,
    /// claims `path`, something inside it, or a directory around it
    pub(super) fn overlaps_other(&self, removing: &BTreeSet<String>, path: &Path) -> bool {
        self.0
            .iter()
            .filter(|claim| {
                claim.manager != CaskManager::BrewCask || !removing.contains(&claim.token)
            })
            .any(|claim| {
                overlaps_file(path, &claim.path)
                    || claim
                        .canonical
                        .as_ref()
                        .is_some_and(|claimed| paths_overlap(claimed, path))
            })
    }

    /// Whether a cask other than `manager:token` claims `target`, with the
    /// same matching as [`paths_resolve_to_same_target`].
    pub(super) fn claimed_by_another(
        &self,
        manager: CaskManager,
        token: &str,
        target: &Path,
    ) -> bool {
        let canonical = target.canonicalize().ok();
        self.0.iter().any(|claim| {
            !(claim.manager == manager && claim.token == token)
                && (claim.path == target
                    || claim.canonical.is_some() && claim.canonical == canonical)
        })
    }
}

/// The checks `--force` never overrides: mise, not Homebrew, still owns the
/// cask, and its receipt is the one the plan was made from.
pub(super) fn validate_cask_prune_ownership(candidate: &CaskPruneCandidate) -> Result<()> {
    if homebrew_metadata_present(&candidate.token)? {
        bail!("Homebrew now owns this cask");
    }
    if read_receipt(&candidate.version_dir)?.as_ref() != Some(&candidate.receipt) {
        bail!("ownership receipt has changed");
    }
    Ok(())
}

/// Whether a forced prune may remove `record`.
///
/// Forcing accepts that a target's contents changed, such as an app that
/// updated itself, but not that something else took its place. So an app or
/// font must still be a directory or file in its install location, and a
/// binary or completion link must still point where mise left it. Targets a
/// cask's install scripts recorded are never removed, because mise cannot
/// tell what they are.
pub(super) fn forced_prune_target_removable(
    candidate: &CaskPruneCandidate,
    record: &CaskTargetRecord,
) -> Result<bool> {
    let path = &record.path;
    let Ok(metadata) = path.symlink_metadata() else {
        return Ok(true);
    };
    let receipt = &candidate.receipt;
    if receipt.apps.contains(path) {
        return Ok(metadata.is_dir()
            && allowed_app_target_roots()?
                .iter()
                .any(|root| path_is_below(path, root)));
    }
    if receipt.fonts.contains(path) {
        return Ok(metadata.is_file() && path_is_below(path, &font_dir()));
    }
    let roots = if receipt.binaries.contains(path) {
        allowed_binary_target_roots()
    } else if receipt.completions.contains(path) {
        [
            CompletionShell::Bash,
            CompletionShell::Fish,
            CompletionShell::Zsh,
            CompletionShell::Pwsh,
        ]
        .map(default_completion_dir)
        .to_vec()
    } else {
        return Ok(false);
    };
    Ok(roots.iter().any(|root| path_is_below(path, root)) && cask_target_record_matches(record)?)
}

pub(super) fn validate_cask_prune_candidate(candidate: &CaskPruneCandidate) -> Result<()> {
    validate_cask_prune_ownership(candidate)?;
    let receipt = &candidate.receipt;
    if receipt.schema_version != 3 || !receipt.prune_safe || !receipt.pkg_ids.is_empty() {
        bail!("receipt is not marked safe for direct-artifact pruning");
    }
    if !receipt.metadata_only_apps.is_empty() {
        bail!("metadata-only app ownership cannot be proven safely during pruning");
    }
    let records = receipt
        .targets
        .iter()
        .map(|record| (record.path.clone(), record))
        .collect::<BTreeMap<_, _>>();
    let expected = receipt.standard_targets().cloned().collect::<BTreeSet<_>>();
    if expected.is_empty()
        || records.len() != receipt.targets.len()
        || records.len() != expected.len()
        || receipt
            .metadata_only_apps
            .iter()
            .any(|path| !receipt.apps.contains(path))
    {
        bail!("receipt target inventory is incomplete or duplicated");
    }
    if records.keys().any(|path| !expected.contains(path)) {
        bail!("receipt target inventory contains an unclassified path");
    }

    for path in &receipt.apps {
        let record = records
            .get(path)
            .ok_or_else(|| err!("missing app target record"))?;
        if record.fingerprint.kind != CaskTargetKind::Directory
            || !allowed_app_target_roots()?
                .iter()
                .any(|root| path_is_below(path, root))
            || !path.file_name().is_some_and(|name| {
                staged_app_matches_target(record, &candidate.version_dir.join(name))
            })
        {
            bail!(
                "app target is outside an allowed Applications directory: {}",
                path.display()
            );
        }
    }
    for path in &receipt.binaries {
        let record = records
            .get(path)
            .ok_or_else(|| err!("missing binary target record"))?;
        if record.fingerprint.kind != CaskTargetKind::Symlink
            || !allowed_binary_target_roots()
                .iter()
                .any(|root| path_is_below(path, root))
            || !binary_link_is_owned(path, &candidate.version_dir, &receipt.apps)
        {
            bail!(
                "binary target is not an owned Caskroom symlink: {}",
                path.display()
            );
        }
    }
    for path in &receipt.fonts {
        let record = records
            .get(path)
            .ok_or_else(|| err!("missing font target record"))?;
        let fonts = font_dir();
        if record.fingerprint.kind != CaskTargetKind::File
            || !path_is_below(path, &fonts)
            || !path.strip_prefix(&fonts).is_ok_and(|relative| {
                staged_target_matches(record, &candidate.version_dir.join(relative))
            })
        {
            bail!(
                "font target is outside the platform font directory: {}",
                path.display()
            );
        }
    }
    let completion_roots = [
        CompletionShell::Bash,
        CompletionShell::Fish,
        CompletionShell::Zsh,
        CompletionShell::Pwsh,
    ]
    .map(default_completion_dir);
    for path in &receipt.completions {
        let record = records
            .get(path)
            .ok_or_else(|| err!("missing completion target record"))?;
        if record.fingerprint.kind != CaskTargetKind::Symlink
            || !completion_roots
                .iter()
                .any(|root| path_is_below(path, root))
            || !symlink_resolves_below(path, &candidate.version_dir)
        {
            bail!(
                "completion target is not an owned Caskroom symlink: {}",
                path.display()
            );
        }
    }
    for record in &receipt.targets {
        if !cask_target_record_matches(record)? {
            bail!("artifact target has changed: {}", record.path.display());
        }
    }
    Ok(())
}

pub(super) fn path_is_below(path: &Path, root: &Path) -> bool {
    path.strip_prefix(root).is_ok_and(|relative| {
        relative.components().next().is_some()
            && !relative
                .components()
                .any(|component| component == Component::ParentDir)
    })
}

pub(super) fn staged_target_matches(record: &CaskTargetRecord, staged: &Path) -> bool {
    cask_target_fingerprint(staged).is_ok_and(|fingerprint| fingerprint == record.fingerprint)
}

pub(super) fn staged_app_matches_target(record: &CaskTargetRecord, staged: &Path) -> bool {
    let Ok(metadata) = staged.symlink_metadata() else {
        return false;
    };
    if !metadata.file_type().is_symlink() {
        // Preserve pruning support for casks installed before app artifacts
        // switched from retained copies to Homebrew-compatible symlinks.
        return staged_target_matches(record, staged);
    }
    std::fs::read_link(staged)
        .map(|target| resolve_symlink_target(staged, target) == record.path)
        .unwrap_or(false)
}

/// Whether a binary link leads to something the cask installed.
///
/// Either the whole chain stays in the versioned Caskroom directory, or it is
/// the two links mise makes for an `$APPDIR` binary: the target points to an
/// entry in that directory, and the entry points into one of the receipt's own
/// apps, which the caller verifies separately. The second link is read rather
/// than resolved, because an app may ship the binary as a link of its own.
pub(super) fn binary_link_is_owned(path: &Path, version_dir: &Path, apps: &[PathBuf]) -> bool {
    if symlink_resolves_below(path, version_dir) {
        return true;
    }
    let Some(staged) = symlink_destination(path) else {
        return false;
    };
    if !path_is_below(&staged, version_dir)
        || !staged
            .parent()
            .is_some_and(|parent| path_starts_with_resolved_root(parent, version_dir))
    {
        return false;
    }
    symlink_destination(&staged)
        .is_some_and(|source| apps.iter().any(|app| path_is_below(&source, app)))
}

/// Where the link at `path` points, following only that one link.
fn symlink_destination(path: &Path) -> Option<PathBuf> {
    std::fs::read_link(path)
        .ok()
        .map(|target| resolve_symlink_target(path, target))
}

pub(super) fn symlink_resolves_below(path: &Path, root: &Path) -> bool {
    symlink_destination(path).is_some_and(|target| path_starts_with_resolved_root(&target, root))
}

/// Root holding `manager`'s per-token install records.
///
/// `brew-cask` uses Homebrew's Caskroom: mise writes its own `.mise-cask.toml`
/// receipt beside the versioned bundle so an installed Homebrew and mise
/// observe the same records and can arbitrate ownership of a token.
///
/// `macos-app` installs nothing through Homebrew, so its records live under
/// mise's own state directory. That keeps a Homebrew-shaped path free of
/// non-Homebrew state, and keeps `macos-app:<token>` from colliding with
/// `brew-cask:<token>` over one directory.
pub(super) fn cask_state_root(manager: CaskManager) -> PathBuf {
    cask_state_root_in(&mise_util::dirs::STATE, manager)
}

pub(super) fn cask_state_root_in(state_dir: &Path, manager: CaskManager) -> PathBuf {
    match manager {
        CaskManager::BrewCask => prefix::prefix().join("Caskroom"),
        CaskManager::MacosApp => state_dir.join("macos-apps"),
    }
}

pub(super) fn caskroom_token_dir(manager: CaskManager, token: &str) -> PathBuf {
    cask_state_root(manager).join(token)
}

pub(super) fn caskroom_version_dir(manager: CaskManager, token: &str, version: &str) -> PathBuf {
    caskroom_token_dir(manager, token).join(version)
}

pub(super) fn caskroom_tmp_dir(cask: &Cask) -> PathBuf {
    let key = format!("{}-{}", cask.token, cask.version);
    caskroom_token_dir(cask.manager, &cask.token)
        .join(format!(".mise-tmp-{}", hash::hash_to_str(&key)))
}

pub(super) fn caskroom_backup_dir(cask: &Cask) -> PathBuf {
    let key = format!("{}-{}", cask.token, cask.version);
    caskroom_token_dir(cask.manager, &cask.token)
        .join(format!(".mise-backup-{}", hash::hash_to_str(&key)))
}

#[derive(Debug)]
pub(super) struct ArtifactLinkBackup {
    pub(super) target: PathBuf,
    pub(super) backup: Option<PathBuf>,
    pub(super) target_parent: PathBuf,
    pub(super) backup_parent: Option<PathBuf>,
    pub(super) elevate: bool,
}

#[derive(Debug)]
pub(super) struct ArtifactLinkTransaction {
    backups: Vec<ArtifactLinkBackup>,
}

impl ArtifactLinkTransaction {
    pub(super) fn begin(mut targets: Vec<PathBuf>) -> Result<Self> {
        targets.sort();
        targets.dedup();
        let mut transaction = Self {
            backups: Vec::with_capacity(targets.len()),
        };
        for target in targets {
            let entry = (|| -> Result<ArtifactLinkBackup> {
                let backup = if target.symlink_metadata().is_ok() {
                    let parent = target
                        .parent()
                        .ok_or_else(|| err!("brew-cask: artifact target has no parent"))?;
                    let backup = parent.join(format!(
                        ".mise-link-backup-{}",
                        hash::hash_to_str(&target.display().to_string())
                    ));
                    remove_artifact_target_elevating(&backup)?;
                    rename_elevating(&target, &backup)?;
                    Some(backup)
                } else {
                    None
                };
                let target_parent = resolved_parent(&target)?;
                let backup_parent = backup.as_deref().map(resolved_parent).transpose()?;
                Ok(ArtifactLinkBackup {
                    target,
                    backup,
                    target_parent,
                    backup_parent,
                    elevate: true,
                })
            })();
            match entry {
                Ok(entry) => transaction.backups.push(entry),
                Err(err) => {
                    if let Err(rollback_err) = transaction.rollback() {
                        return Err(err.wrap_err(format!(
                            "failed to restore artifact targets after backup failed: {rollback_err:#}"
                        )));
                    }
                    return Err(err);
                }
            }
        }
        Ok(transaction)
    }

    pub(super) fn rollback(&mut self) -> Result<()> {
        let mut first_error = None;
        for entry in self.backups.iter().rev() {
            match remove_artifact_target_elevating(&entry.target) {
                Ok(()) => {
                    if let Some(backup) = &entry.backup
                        && let Err(err) = rename_elevating(backup, &entry.target)
                    {
                        first_error.get_or_insert(err);
                    }
                }
                Err(err) => {
                    first_error.get_or_insert(err);
                }
            }
        }
        if let Some(err) = first_error {
            Err(err)
        } else {
            self.backups.clear();
            Ok(())
        }
    }

    pub(super) fn commit(&mut self) -> Result<()> {
        for entry in &self.backups {
            if let Some(backup) = &entry.backup {
                remove_artifact_target_elevating(backup)?;
            }
        }
        self.backups.clear();
        Ok(())
    }
}

pub(super) fn replace_caskroom(
    cask: &Cask,
    staged: &Path,
    destination: &Path,
    link_artifacts: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let backup = caskroom_backup_dir(cask);
    file::remove_all(&backup)?;
    let had_previous = destination.symlink_metadata().is_ok();
    if had_previous {
        file::rename(destination, &backup)?;
    }
    if let Err(err) = file::rename(staged, destination) {
        if had_previous {
            file::rename(&backup, destination)?;
        }
        return Err(err);
    }
    if let Err(err) = link_artifacts() {
        let rollback = (|| -> Result<()> {
            file::remove_all(destination)?;
            if had_previous {
                file::rename(&backup, destination)?;
            }
            Ok(())
        })();
        if let Err(rollback_err) = rollback {
            return Err(err.wrap_err(format!(
                "failed to restore previous cask after activation failed: {rollback_err:#}"
            )));
        }
        return Err(err);
    }
    file::remove_all(backup)?;
    Ok(())
}

pub(super) fn remove_stale_versions(token_dir: &Path, current_version: &str) -> Result<()> {
    let Ok(entries) = std::fs::read_dir(token_dir) else {
        return Ok(());
    };
    for entry in entries.filter_map(|entry| entry.ok()) {
        let name = entry.file_name();
        if entry.file_type().is_ok_and(|ft| ft.is_dir())
            && name.to_str() != Some(current_version)
            && name != ".metadata"
        {
            file::remove_all(entry.path())?;
        }
    }
    Ok(())
}

/// The last path segment of `raw`, percent-decoded.
///
/// Cask URLs escape characters that are literal in the artifact the cask
/// declares: Google Fonts serves `MPLUS1Code%5Bwght%5D.ttf` for
/// font-m-plus-1-code's `font "MPLUS1Code[wght].ttf"`. A raw (non-archive)
/// download is staged under this name, so an encoded one never matches the
/// artifact lookup. Homebrew unescapes the same basename.
///
/// Decoding can also produce a name that would escape the staging directory
/// (`%2F`, `%2E%2E`) or that no filesystem accepts, so an unusable result falls
/// back to the encoded segment — which is the value this returned before
/// decoding, and is inert as a path component.
pub(super) fn archive_filename(raw: &str) -> Option<String> {
    let url = url::Url::parse(raw).ok()?;
    let segment = url.path_segments()?.next_back()?;
    Some(decoded_path_segment(segment).unwrap_or_else(|| segment.to_string()))
}

fn decoded_path_segment(segment: &str) -> Option<String> {
    let decoded = urlencoding::decode(segment).ok()?.into_owned();
    (!is_unusable_file_name(&decoded)).then_some(decoded)
}

/// Whether `name` cannot stand as a single path component under the staging
/// directory.
///
/// The first group is about containment rather than platform convention: each
/// would put the staged artifact somewhere other than the name the cask
/// declares, and `%2F` in particular survives URL normalization. The second is
/// Windows path syntax and applies only there — `Foo?.ttf` is an ordinary file
/// name on macOS and Linux, and rejecting it would strand the cask on the
/// mismatching encoded basename this decoding exists to avoid.
fn is_unusable_file_name(name: &str) -> bool {
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\0']) {
        return true;
    }
    cfg!(windows)
        && (name.ends_with([' ', '.'])
            || name.chars().any(|c| {
                c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '\\' | '|' | '?' | '*')
            }))
}

pub(super) fn split_tap_name(name: &str) -> Option<(&str, &str, &str)> {
    super::super::api::split_tap_name(name)
}
