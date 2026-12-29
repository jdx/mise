use super::*;

pub(super) async fn fetch_cask(req: &PackageRequest, provision_ruby: bool) -> Result<Cask> {
    let name = &req.name;
    let tap_name = split_tap_name(name);
    let (requested_token, official_api) = match tap_name {
        Some(("homebrew", "cask", token)) => (token, true),
        Some((_, _, token)) => (token, false),
        None => (name.as_str(), true),
    };
    validate_cask_path_component("requested token", requested_token)?;
    if tap_name.is_none()
        && let Some(raw_base) = req
            .tap_url
            .as_deref()
            .and_then(super::super::api::github_raw_base)
    {
        let url = format!("{raw_base}/api/cask/{name}.json");
        let raw_base = Some(normalize_cask_raw_base(raw_base));
        match fetch_tap_cask_url(("", ""), req.tap_url.as_deref(), name, &url, raw_base).await {
            Ok(cask) => return Ok(cask),
            Err(err) => debug!(
                "brew-cask: {name} unavailable in parent tap metadata ({err}); falling back to official metadata"
            ),
        }
    }
    // One request for every cask beats one request per cask. Only the official
    // API is bulk-published, so a tap cask falls straight through, as does any
    // token this snapshot does not carry.
    // No `?`: `bulk::cask` is infallible precisely so that a cache problem
    // cannot stop the per-cask request below from running.
    if official_api && let Some(mut cask) = super::bulk::cask(requested_token).await {
        cask.raw_base = Some(HOMEBREW_CASK_RAW.to_string());
        // A cask that fails validation here is evidence the index is wrong about
        // this token, not that the token is bad: a stale range can slice a
        // neighbouring cask, which parses fine and then fails on identity. That
        // is still a cache problem, so it falls back like every other one rather
        // than failing the request the per-cask endpoint would have answered.
        match validate_cask_identity(&cask, requested_token, official_api) {
            Ok(()) => return Ok(cask),
            Err(err) => debug!(
                "brew-cask: bulk index gave a mismatched cask for '{requested_token}' ({err}); falling back to per-cask metadata"
            ),
        }
    }

    let (url, raw_base) = match tap_name {
        Some(("homebrew", "cask", token)) => (
            format!("{API_BASE}/cask/{token}.json"),
            Some(HOMEBREW_CASK_RAW.to_string()),
        ),
        Some((owner, tap, token)) => {
            let Some(base) = super::super::api::tap_raw_base(owner, tap, req.tap_url.as_deref())
            else {
                bail!(
                    "brew-cask: unsupported tap URL for '{name}'; only GitHub tap URLs can be fetched directly"
                );
            };
            (
                format!("{base}/api/cask/{token}.json"),
                Some(normalize_cask_raw_base(base)),
            )
        }
        None => (
            format!("{API_BASE}/cask/{name}.json"),
            Some(HOMEBREW_CASK_RAW.to_string()),
        ),
    };
    let fetched = match tap_name {
        Some((owner, tap, _)) if owner != "homebrew" || tap != "cask" => {
            let tap_url = req.tap_url.as_deref();
            fetch_tap_cask_url(
                (owner, tap),
                tap_url,
                requested_token,
                &url,
                raw_base.clone(),
            )
            .await
        }
        _ => fetch_cask_url(requested_token, &url, raw_base.clone(), official_api).await,
    };
    let requested_tap = tap_name
        .filter(|(owner, tap, _)| *owner != "homebrew" || *tap != "cask")
        .map(|(owner, tap, _)| (owner.to_string(), tap.to_string()));
    match fetched {
        Ok(mut cask) => {
            cask.tap_name = requested_tap;
            Ok(cask)
        }
        Err(api_err) => {
            let (owner, tap) = match tap_name {
                Some((owner, tap, _)) if owner != "homebrew" || tap != "cask" => (owner, tap),
                None if req.tap_url.is_some() => ("", ""),
                _ => return Err(api_err),
            };
            let mut cask = super::super::tap::cask_from_ruby(
                owner,
                tap,
                requested_token,
                req.tap_url.as_deref(),
                provision_ruby,
            )
            .await
            .wrap_err_with(|| {
                format!(
                    "published cask metadata was unavailable ({api_err}) and mise could not evaluate Casks/{requested_token}.rb"
                )
            })?;
            cask.raw_base = req
                .tap_url
                .as_deref()
                .and_then(super::super::api::github_raw_base)
                .map(normalize_cask_raw_base)
                .or(raw_base);
            cask.tap_name = requested_tap;
            validate_cask_identity(&cask, requested_token, false)?;
            Ok(cask)
        }
    }
}

/// A tap's published cask metadata at `url`, which names the tap's `HEAD`.
/// A tap that had none at its current head is not asked again until it moves;
/// see [`super::super::tap::published_metadata_url`]. `(owner, tap)` is empty
/// when `tap_url` names the repository.
async fn fetch_tap_cask_url(
    (owner, tap): (&str, &str),
    tap_url: Option<&str>,
    requested_token: &str,
    url: &str,
    raw_base: Option<String>,
) -> Result<Cask> {
    use super::super::tap;
    let probe = tap::published_metadata_url(owner, tap, tap_url, url).await;
    let Some(probe_url) = &probe.url else {
        bail!("the tap publishes no API metadata for '{requested_token}'");
    };
    let fetched = fetch_cask_url(requested_token, probe_url, raw_base, false).await;
    tap::remember_no_published_metadata(&probe, url, fetched.as_ref().err());
    fetched
}

pub(super) fn normalize_cask_raw_base(mut raw_base: String) -> String {
    if raw_base.ends_with("/HEAD") {
        raw_base.truncate(raw_base.len() - "/HEAD".len());
    }
    raw_base
}

pub(super) async fn fetch_cask_url(
    requested_token: &str,
    url: &str,
    raw_base: Option<String>,
    official_api: bool,
) -> Result<Cask> {
    let json = HTTP_FETCH
        .json_cached::<Value, _>(url)
        .await
        // Context only. What to do about it depends on which caller failed, and
        // each of them already says: the parent-tap probe logs and moves on, the
        // tap path reports that the Ruby definition could not be evaluated
        // either, and an official cask has no tap story to tell. Mirrors
        // `api::formula`.
        .wrap_err_with(|| format!("failed to fetch Homebrew cask '{requested_token}'"))?;
    let mut cask = cask_from_api_json(json, super::super::tag::cask_variation_tag().as_deref())
        .wrap_err_with(|| format!("failed to fetch Homebrew cask '{requested_token}'"))?;
    cask.raw_base = raw_base;
    validate_cask_identity(&cask, requested_token, official_api)?;
    Ok(cask)
}

/// Build a `Cask` from API metadata as the given platform tag sees it.
///
/// The top-level `url`, `version`, and `sha256` describe the newest macOS
/// only. Older releases and Linux get theirs from `variations`, keyed by
/// bottle tag (`arm64_sequoia`, `x86_64_linux`, ...). Like Homebrew's
/// `API.merge_variations`, the host's exact tag is merged shallowly over the
/// top level; there is no fallback to an older tag, because the API writes an
/// entry for every tag whose values differ. With no tag (a macOS release mise
/// does not know yet), the top level applies.
pub(super) fn cask_from_api_json(mut json: Value, tag: Option<&str>) -> Result<Cask> {
    if let Some(fields) = json.as_object_mut()
        && let Some(Value::Object(variation)) = fields
            .remove("variations")
            .and_then(|mut variations| Some(variations.get_mut(tag?)?.take()))
    {
        fields.extend(variation);
    }
    // A variation nulls these for platforms the cask does not support
    if ["url", "version"]
        .iter()
        .any(|key| json.get(key).is_none_or(Value::is_null))
    {
        bail!(
            "brew-cask: not available for this platform ({})",
            tag.unwrap_or("unknown")
        );
    }
    Ok(serde_json::from_value(json)?)
}

pub(super) fn validate_cask_identity(
    cask: &Cask,
    requested_token: &str,
    official_api: bool,
) -> Result<()> {
    validate_cask_path_component("API token", &cask.token)?;
    validate_cask_path_component("version", &cask.version)?;
    let trusted_alias = official_api
        && cask
            .aliases
            .iter()
            .chain(&cask.old_tokens)
            .any(|alias| alias == requested_token);
    if cask.token != requested_token && !trusted_alias {
        bail!(
            "brew-cask: requested token '{requested_token}' does not match API token '{}'",
            cask.token
        );
    }
    Ok(())
}

pub(super) fn validate_cask_path_component(kind: &str, value: &str) -> Result<()> {
    let mut components = Path::new(value).components();
    let valid = !value.is_empty()
        && !value.contains('\0')
        && !value.contains('\\')
        && matches!(components.next(), Some(Component::Normal(_)))
        && components.next().is_none()
        && value != ".metadata"
        && !value.starts_with(".mise-");
    if !valid {
        bail!("brew-cask: invalid {kind} '{value}'");
    }
    Ok(())
}

/// Cache directory for a staged download, scoped to the manager that owns it.
///
/// Keyed on the manager as well as the token and version: `brew-cask` and
/// `macos-app` can declare the same token at the same version from different
/// URLs, and staging runs before `lock_app_mutations`, so a shared path lets
/// two concurrent installs `remove_all` each other's tree and stage the wrong
/// payload. Install records are already split per manager for this reason.
///
/// The downloaded archive needs no such split: its name already includes a hash
/// of the URL, so two managers share that file only when it is the same
/// download, and each still verifies it against its own `sha256`.
pub(super) fn cask_staging_dir(cask: &Cask, kind: &str) -> PathBuf {
    mise_util::dirs::CACHE
        .join("system-brew")
        .join(kind)
        .join(format!(
            "{}-{}-{}",
            cask.manager.label(),
            cask.token,
            cask.version
        ))
}

fn git_only_path(cask: &Cask) -> Option<&Path> {
    cask.url_specs
        .only_path
        .as_deref()
        .map(Path::new)
        .filter(|path| path.components().any(|part| part != Component::CurDir))
}

pub(super) fn fetch_git_clone_and_stage(
    cask: &Cask,
    pr: Option<&dyn SingleReport>,
) -> Result<tempfile::TempDir> {
    // Each install owns its checkout and stage. Download scratch survives
    // cache pruning and a later invocation sweeps interrupted installs.
    let scratch = mise_util::http::invocation_scratch()?;
    let stage = tempfile::tempdir_in(&scratch)?;
    let workspace = tempfile::tempdir_in(&scratch)?;
    let clone_dir = workspace.path().join("checkout");
    clone_cask(cask, &clone_dir, pr)?;
    let source = match git_only_path(cask) {
        Some(path) => git_only_path_source(cask, &clone_dir, path)?,
        None => clone_dir,
    };
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        if entry.file_name() != ".git" {
            file::rename(entry.path(), stage.path().join(entry.file_name()))?;
        }
    }
    // Relative links can resolve differently after moving only a subtree.
    // Check them before any installer can follow them into the host cache.
    let root = stage.path().canonicalize()?;
    for entry in WalkDir::new(&root).follow_links(false) {
        let entry = entry?;
        if entry.file_type().is_symlink() {
            let target = entry
                .path()
                .parent()
                .unwrap()
                .join(std::fs::read_link(entry.path())?);
            if staged_relative_path(&root, &target).is_none()
                || !path_starts_with_resolved_root(&target, &root)
            {
                bail!(
                    "brew-cask:{}: Git symlink escapes staging directory: {}",
                    cask.token,
                    entry.path().display()
                );
            }
        }
    }
    Ok(stage)
}

pub(super) fn clone_cask(
    cask: &Cask,
    clone_dir: &Path,
    pr: Option<&dyn SingleReport>,
) -> Result<()> {
    let mut clone_opts = CloneOptions::default().disable_hooks();
    if let Some(branch) = cask.url_specs.branch.as_deref() {
        clone_opts = clone_opts.branch(branch);
    }
    if let Some(pr) = pr {
        clone_opts = clone_opts.pr(pr);
    }
    let only_path = git_only_path(cask);
    if let Some(path) = only_path {
        validate_git_only_path(cask, path)?;
    }
    if let Some(path) = only_path
        && !cask
            .url_specs
            .branch
            .as_deref()
            .is_some_and(mise_util::git::looks_like_sha)
    {
        // Older clients can reject --filter, and some servers accept the
        // initial clone but refuse the subsequent requests for missing blobs.
        match Git::new(clone_dir).clone(&cask.url, clone_opts.clone().only_path(path)) {
            Ok(()) => return Ok(()),
            Err(err) => {
                debug!(
                    "brew-cask:{}: partial clone failed, retrying full clone: {err:#}",
                    cask.token
                );
                file::remove_all(clone_dir)?;
            }
        }
    }
    Git::new(clone_dir)
        .clone(&cask.url, clone_opts)
        .wrap_err_with(|| format!("brew-cask:{}: failed to clone {}", cask.token, cask.url))
}

fn validate_git_only_path(cask: &Cask, only_path: &Path) -> Result<()> {
    if only_path.as_os_str().is_empty()
        || only_path.is_absolute()
        || only_path
            .components()
            .any(|component| matches!(component, Component::ParentDir | Component::Prefix(_)))
    {
        bail!(
            "brew-cask:{}: git only_path must stay within the checkout",
            cask.token
        );
    }
    Ok(())
}

pub(super) fn git_only_path_source(
    cask: &Cask,
    clone_dir: &Path,
    only_path: &Path,
) -> Result<PathBuf> {
    validate_git_only_path(cask, only_path)?;
    let clone_root = clone_dir.canonicalize()?;
    let source = clone_dir.join(only_path).canonicalize().wrap_err_with(|| {
        format!(
            "brew-cask:{}: git only_path does not exist: {}",
            cask.token,
            only_path.display()
        )
    })?;
    if !source.starts_with(&clone_root) || !source.is_dir() {
        bail!(
            "brew-cask:{}: git only_path must name a directory within the checkout",
            cask.token
        );
    }
    Ok(source)
}

pub(super) async fn fetch_archive(cask: &Cask, pr: Option<&dyn SingleReport>) -> Result<PathBuf> {
    let filename = archive_filename(&cask.url)
        .ok_or_else(|| eyre!("{}:{}: URL has no file name", cask.label(), cask.token))?;
    let cache_dir = mise_util::dirs::CACHE.join("system-brew").join("casks");
    file::create_dir_all(&cache_dir)?;
    let url_hash = &hash::hash_sha256_to_str(&cask.url)[..12];
    let archive = cache_dir.join(format!(
        "{}-{}-{url_hash}-{filename}",
        cask.token, cask.version
    ));
    if !archive.exists() {
        if let Some(pr) = pr {
            pr.set_message(format!("download {filename}"));
        }
        HTTP.download_file(&cask.url, &archive, pr).await?;
        // Strip macOS quarantine so it doesn't propagate into extracted/copied artifacts.
        let _ = std::process::Command::new("xattr")
            .args(["-d", "com.apple.quarantine"])
            .arg(&archive)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    match cask.sha256.as_deref() {
        Some("no_check") => {}
        Some(sha256) => {
            if let Some(pr) = pr {
                pr.set_message(format!("checksum {filename}"));
                // The download left the position at the full size.
                pr.set_position(0);
            }
            hash::ensure_checksum(&archive, sha256, pr, "sha256")?
        }
        None => bail!(
            "{}:{}: no sha256 to verify the download against",
            cask.label(),
            cask.token
        ),
    }
    Ok(archive)
}

pub(super) fn extract_archive(
    cask: &Cask,
    archive: &Path,
    pr: Option<&dyn SingleReport>,
) -> Result<PathBuf> {
    let extract_dir = cask_staging_dir(cask, "cask-extract");
    extract_archive_into(cask, archive, &extract_dir, pr)?;
    Ok(extract_dir)
}

/// Extracts `archive` into `extract_dir`, replacing whatever was there.
///
/// A cask's `container nested:` names an archive inside the download; only what
/// that inner archive holds is staged, as Homebrew does it.
pub(super) fn extract_archive_into(
    cask: &Cask,
    archive: &Path,
    extract_dir: &Path,
    pr: Option<&dyn SingleReport>,
) -> Result<()> {
    if let Some(nested) = &cask.container.nested {
        let outer = staging_sibling(extract_dir, "container");
        let result = unpack_cask_container(cask, archive, &outer, pr)
            .and_then(|()| extract_declared_nested_archive(cask, &outer, nested, extract_dir, pr));
        let cleanup = file::remove_all(&outer);
        result?;
        cleanup?;
    } else {
        unpack_cask_container(cask, archive, extract_dir, pr)?;
    }
    // A `:naked` download is the artifact itself, even if it is an archive.
    if cask.container.nested.is_some() || cask.container.kind.as_deref() != Some("naked") {
        extract_nested_cask_archives(extract_dir, pr)?;
    }
    normalize_cask_permissions(extract_dir, cask)?;
    Ok(())
}

/// A hidden directory next to `extract_dir`, for trees that must not be staged.
fn staging_sibling(extract_dir: &Path, suffix: &str) -> PathBuf {
    let name = extract_dir
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("cask");
    extract_dir.with_file_name(format!(".{name}-{suffix}"))
}

/// Unpacks the download itself into `dest`, replacing whatever was there.
fn unpack_cask_container(
    cask: &Cask,
    archive: &Path,
    dest: &Path,
    pr: Option<&dyn SingleReport>,
) -> Result<()> {
    file::remove_all(dest)?;
    file::create_dir_all(dest)?;
    let filename = archive
        .file_name()
        .and_then(|f| f.to_str())
        .unwrap_or_default();
    // A declared `container type:` wins over the name and content, which can
    // say nothing: Steam's zip is named after a hash and does not open with
    // the zip signature.
    let format = match cask.container.kind.as_deref() {
        None if is_dmg_archive(archive, filename)? => return file::un_dmg(archive, dest, pr),
        None => ExtractionFormat::detect(archive, filename)?,
        Some("dmg") => return file::un_dmg(archive, dest, pr),
        Some("naked") => ExtractionFormat::Raw,
        Some("zip") => ExtractionFormat::Zip,
        Some("seven_zip") => ExtractionFormat::SevenZip,
        Some("tar") => declared_tar_format(archive)?,
        Some(kind) => bail!(
            "{}:{}: unsupported container type :{kind}",
            cask.label(),
            cask.token
        ),
    };
    // A `.pkg` is not unpacked here: the installer runs the file itself.
    if format == ExtractionFormat::Raw || format == ExtractionFormat::Pkg {
        // A direct pkg download may have an opaque URL path while the response's
        // Content-Disposition and the cask artifact supply its real name. Stage
        // XAR installers under the declared artifact name; other raw downloads
        // are executable binaries and normally retain the URL filename.
        let (stage_filename, executable) = raw_cask_artifact_name(cask, archive, filename)?;
        let dest = dest.join(stage_filename);
        file::copy(archive, &dest)?;
        if executable {
            file::make_executable(&dest)?;
        }
    } else if !format.is_archive() {
        bail!(
            "{}:{}: unsupported archive type for {}",
            cask.label(),
            cask.token,
            filename
        );
    } else {
        file::extract_archive(
            archive,
            dest,
            format,
            &ExtractOptions {
                pr,
                ..Default::default()
            },
        )?;
    }
    Ok(())
}

/// The compression of a download declared as `type: :tar`, which the cask does
/// not name, read from the content.
fn declared_tar_format(archive: &Path) -> Result<ExtractionFormat> {
    if let Some(format) = ExtractionFormat::from_magic(archive)? {
        return Ok(format);
    }
    // `from_magic` wants a ustar header, which an old-style tar does not have,
    // so fall back to the compression signature alone.
    let mut magic = Vec::with_capacity(6);
    std::fs::File::open(archive)?
        .take(6)
        .read_to_end(&mut magic)?;
    Ok(if magic.starts_with(&[0x1f, 0x8b]) {
        ExtractionFormat::TarGz
    } else if magic.starts_with(b"\xfd7zXZ\0") {
        ExtractionFormat::TarXz
    } else if magic.starts_with(b"BZh") {
        ExtractionFormat::TarBz2
    } else if magic.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        ExtractionFormat::TarZst
    } else {
        ExtractionFormat::Tar
    })
}

/// Extracts the `container nested:` archive found under `outer`.
fn extract_declared_nested_archive(
    cask: &Cask,
    outer: &Path,
    nested: &str,
    extract_dir: &Path,
    pr: Option<&dyn SingleReport>,
) -> Result<()> {
    let relative = Path::new(nested);
    if !relative
        .components()
        .all(|component| matches!(component, Component::Normal(_)))
    {
        bail!(
            "{}:{}: nested container path must stay inside the download: {nested}",
            cask.label(),
            cask.token
        );
    }
    let path = outer.join(relative).canonicalize().wrap_err_with(|| {
        format!(
            "{}:{}: nested container '{nested}' was not found in the download",
            cask.label(),
            cask.token
        )
    })?;
    // The download can contain symlinks, so check where the path really leads.
    if !path.starts_with(outer.canonicalize()?) || !path.is_file() {
        bail!(
            "{}:{}: nested container '{nested}' is not a file inside the download",
            cask.label(),
            cask.token
        );
    }
    file::remove_all(extract_dir)?;
    file::create_dir_all(extract_dir)?;
    let filename = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    if !is_dmg_archive(&path, filename)? && !ExtractionFormat::detect(&path, filename)?.is_archive()
    {
        bail!(
            "{}:{}: unsupported nested container '{nested}'",
            cask.label(),
            cask.token
        );
    }
    extract_nested_cask_archive(&path, extract_dir, filename, pr)
}

/// Clears the group and other write bits on everything under `root`, which
/// mise just extracted. Some vendors ship archives with world-writable entries
/// (WhatsApp's zip stores its directories as 777), and installing those modes
/// as-is lets any local process modify the app, and makes mise's own trusted
/// directory checks refuse to read the bundle on the next upgrade. Clearing
/// write bits does not change a code signature. Symlinks are skipped: their
/// mode is not used, and changing it would follow the link.
#[cfg(unix)]
pub(super) fn normalize_cask_permissions(root: &Path, cask: &Cask) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    // Resolve the same sources as install_app: a cask may rename a directory
    // without an .app suffix when installing it.
    let apps = if cfg!(target_os = "macos")
        && cask.manager == CaskManager::BrewCask
        && !cask.artifacts.is_empty()
    {
        cask_artifacts(cask)?
            .apps
            .iter()
            .filter_map(|app| find_app(root, &app.source))
            .filter(|path| path.starts_with(root))
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    for entry in walkdir::WalkDir::new(root).follow_links(false) {
        let entry = entry?;
        let metadata = entry.path().symlink_metadata()?;
        if metadata.file_type().is_symlink() {
            continue;
        }
        let mode = metadata.permissions().mode();
        let mut normalized = mode & !0o022;
        // Homebrew adds owner write access when propagating quarantine. Even
        // without that attribute, a postflight xattr -dr fails on read-only
        // bundle entries. Do this before ditto copies their modes into the app.
        if mode & 0o200 == 0 && apps.iter().any(|app| entry.path().starts_with(app)) {
            normalized |= 0o200;
        }
        if normalized != mode {
            std::fs::set_permissions(entry.path(), std::fs::Permissions::from_mode(normalized))
                .wrap_err_with(|| {
                    format!(
                        "brew-cask: cannot normalize permissions on {}",
                        entry.path().display()
                    )
                })?;
        }
    }
    Ok(())
}

#[cfg(not(unix))]
pub(super) fn normalize_cask_permissions(_root: &Path, _cask: &Cask) -> Result<()> {
    Ok(())
}

pub(super) fn extract_nested_cask_archives(
    extract_dir: &Path,
    pr: Option<&dyn SingleReport>,
) -> Result<()> {
    for depth in 0..MAX_NESTED_CASK_ARCHIVES {
        let Some(archive) = single_nested_cask_archive(extract_dir)? else {
            return Ok(());
        };
        let filename = archive
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| eyre!("brew-cask: nested archive name is not valid UTF-8"))?
            .to_string();
        let nested = staging_sibling(extract_dir, &format!("nested-{depth}"));
        file::remove_all(&nested)?;
        file::rename(&archive, &nested)?;
        file::remove_all(extract_dir)?;
        file::create_dir_all(extract_dir)?;
        let result = extract_nested_cask_archive(&nested, extract_dir, &filename, pr);
        let cleanup = file::remove_all(&nested);
        result?;
        cleanup?;
    }
    if single_nested_cask_archive(extract_dir)?.is_some() {
        bail!("brew-cask: nested archive depth exceeds {MAX_NESTED_CASK_ARCHIVES}");
    }
    Ok(())
}

pub(super) fn single_nested_cask_archive(root: &Path) -> Result<Option<PathBuf>> {
    let mut entries = std::fs::read_dir(root)?.filter(|entry| match entry {
        Ok(entry) => entry.file_name() != "__MACOSX",
        Err(_) => true,
    });
    let Some(entry) = entries.next().transpose()? else {
        return Ok(None);
    };
    if entries.next().is_some() || !entry.file_type()?.is_file() {
        return Ok(None);
    }
    let path = entry.path();
    let filename = entry.file_name();
    let filename = filename
        .to_str()
        .ok_or_else(|| eyre!("brew-cask: nested archive name is not valid UTF-8"))?;
    if is_dmg_archive(&path, filename)? {
        return Ok(Some(path));
    }
    let format = ExtractionFormat::detect(&path, filename)?;
    Ok(matches!(
        format,
        ExtractionFormat::TarGz
            | ExtractionFormat::TarXz
            | ExtractionFormat::TarBz2
            | ExtractionFormat::TarZst
            | ExtractionFormat::Tar
            | ExtractionFormat::Zip
            | ExtractionFormat::SevenZip
    )
    .then_some(path))
}

pub(super) fn extract_nested_cask_archive(
    archive: &Path,
    extract_dir: &Path,
    filename: &str,
    pr: Option<&dyn SingleReport>,
) -> Result<()> {
    if is_dmg_archive(archive, filename)? {
        file::un_dmg(archive, extract_dir, pr)
    } else {
        file::extract_archive(
            archive,
            extract_dir,
            ExtractionFormat::detect(archive, filename)?,
            &ExtractOptions {
                pr,
                ..Default::default()
            },
        )
    }
}

pub(super) async fn execute_lifecycle_hook(
    cask: &Cask,
    staged_path: &Path,
    appdir: &Path,
    hook: &str,
    pr: Option<&dyn SingleReport>,
) -> Result<()> {
    if !has_lifecycle_hook(cask, hook) {
        return Ok(());
    }
    let ruby = cask_ruby_bin().await?;
    let cask_rb = fetch_cask_rb(cask, pr).await?;
    let shim_path = mise_util::dirs::CACHE
        .join("system-brew")
        .join("casks")
        .join("mise-brew-cask-shim.rb");
    ensure_cask_shim(&shim_path)?;
    if let Some(pr) = pr {
        pr.set_message(format!("run cask {hook}"));
    }
    let runner = CmdLineRunner::new(&ruby).arg(&shim_path).envs([
        ("MISE_BREW_CASK_FILE", cask_rb.display().to_string()),
        ("MISE_BREW_CASK_TOKEN", cask.token.clone()),
        ("MISE_BREW_CASK_VERSION", cask.version.clone()),
        (
            "MISE_BREW_CASK_STAGED_PATH",
            staged_path.display().to_string(),
        ),
        ("MISE_BREW_CASK_APPDIR", appdir.display().to_string()),
        ("MISE_BREW_PREFIX", prefix::prefix().display().to_string()),
        ("MISE_BREW_CASK_HOOK", hook.to_string()),
        ("MISE_BREW_CASK_SUDO", sudo::subprocess_mode().to_string()),
    ]);
    let runner = match pr {
        Some(pr) => runner.with_pr(pr),
        None => runner,
    };
    runner
        .execute_async()
        .await
        .wrap_err_with(|| format!("brew-cask:{}: failed to run {hook}", cask.token))
}

pub(super) async fn cask_ruby_bin() -> Result<PathBuf> {
    if let Some(ruby) = file::which("ruby")
        && tokio::process::Command::new(&ruby)
            .args(["-e", "exit 0"])
            .status()
            .await
            .is_ok_and(|status| status.success())
    {
        return Ok(ruby);
    }
    crate::host::provision_ruby().await
}

pub(super) fn ensure_cask_shim(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        file::create_dir_all(parent)?;
    }
    if file::read_to_string(path).is_ok_and(|contents| contents == CASK_SHIM_RB) {
        return Ok(());
    }
    file::write(path, CASK_SHIM_RB)
}

pub(super) async fn fetch_cask_rb(cask: &Cask, pr: Option<&dyn SingleReport>) -> Result<PathBuf> {
    let rb_path = cask.ruby_source_path.as_ref().ok_or_else(|| {
        eyre!(
            "brew-cask:{}: lifecycle hooks require ruby_source_path in API metadata",
            cask.token
        )
    })?;
    let sha256 = cask
        .ruby_source_checksum
        .as_ref()
        .and_then(|c| c.sha256.as_deref())
        .ok_or_else(|| {
            eyre!(
                "brew-cask:{}: lifecycle hooks require ruby_source_checksum in API metadata",
                cask.token
            )
        })?;
    let commit = cask.tap_git_head.as_deref().ok_or_else(|| {
        eyre!(
            "brew-cask:{}: lifecycle hooks require tap_git_head in API metadata",
            cask.token
        )
    })?;
    let raw_base = cask.raw_base.as_deref().ok_or_else(|| {
        eyre!(
            "brew-cask:{}: lifecycle hooks require a GitHub raw source URL",
            cask.token
        )
    })?;
    let cache_dir = mise_util::dirs::CACHE
        .join("system-brew")
        .join("cask-source");
    file::create_dir_all(&cache_dir)?;
    let short_sha = sha256.get(..12).unwrap_or(sha256);
    let dest = cache_dir.join(format!("{}-{short_sha}.rb", cask.token));
    if dest.exists() && hash::ensure_checksum(&dest, sha256, None, "sha256").is_ok() {
        return Ok(dest);
    }
    let url = format!("{raw_base}/{commit}/{rb_path}");
    if let Some(pr) = pr {
        pr.set_message(format!("download {rb_path}"));
    }
    HTTP_FETCH.download_file(&url, &dest, pr).await?;
    hash::ensure_checksum(&dest, sha256, pr, "sha256")?;
    Ok(dest)
}

pub(super) fn is_dmg_archive(archive: &Path, filename: &str) -> Result<bool> {
    if filename.to_ascii_lowercase().ends_with(".dmg") {
        return Ok(true);
    }
    if ExtractionFormat::from_file_name(filename) != ExtractionFormat::Raw {
        return Ok(false);
    }

    // UDIF images end with a 512-byte resource footer containing this prefix.
    const UDIF_TRAILER_SIZE: i64 = 512;
    const UDIF_TRAILER_PREFIX: &[u8; 12] = b"koly\0\0\0\x04\0\0\x02\0";
    let mut file = std::fs::File::open(archive)?;
    if file.metadata()?.len() < UDIF_TRAILER_SIZE as u64 {
        return Ok(false);
    }
    file.seek(SeekFrom::End(-UDIF_TRAILER_SIZE))?;
    let mut prefix = [0; UDIF_TRAILER_PREFIX.len()];
    file.read_exact(&mut prefix)?;
    Ok(&prefix == UDIF_TRAILER_PREFIX)
}

pub(super) fn raw_cask_artifact_name(
    cask: &Cask,
    archive: &Path,
    fallback: &str,
) -> Result<(String, bool)> {
    let mut magic = [0; 4];
    let len = std::fs::File::open(archive)?.read(&mut magic)?;
    if magic[..len].starts_with(b"xar!") {
        let pkgs = cask_artifacts(cask)?.pkgs;
        if let [pkg] = pkgs.as_slice() {
            let mut components = Path::new(&pkg.source).components();
            if matches!(components.next(), Some(Component::Normal(_)))
                && components.next().is_none()
            {
                return Ok((pkg.source.clone(), false));
            }
        }
    }
    // A URL whose path ends in a separator, or only in dot segments that
    // normalization collapses, has no final segment to name the staged file;
    // `extract_dir.join("")` would target the staging directory itself.
    let filename = archive_filename(&cask.url).filter(|name| !name.is_empty());
    if filename.is_none()
        && let Ok(artifacts) = cask_artifacts(cask)
        && let [binary] = artifacts.binaries.as_slice()
        && !binary.source.contains(['/', '\\', '$'])
        && validate_cask_path_component("binary source", &binary.source).is_ok()
    {
        // With no URL filename, a single bare binary declaration supplies an
        // unambiguous name. Keep metadata paths and templates out of staging.
        return Ok((binary.source.clone(), true));
    }
    Ok((filename.unwrap_or_else(|| fallback.to_string()), true))
}
