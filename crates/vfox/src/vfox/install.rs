use super::*;
use crate::extract::{TarCompression, extract_limit, untar};
use crate::unzip::extract_zip;

impl Vfox {
    pub async fn install<ID: AsRef<Path>>(
        &self,
        sdk: &str,
        version: &str,
        install_dir: ID,
    ) -> Result<InstallResult> {
        self.install_with_download_dir(sdk, version, install_dir, &self.download_dir)
            .await
    }

    pub async fn install_with_download_dir<ID: AsRef<Path>, DD: AsRef<Path>>(
        &self,
        sdk: &str,
        version: &str,
        install_dir: ID,
        download_dir: DD,
    ) -> Result<InstallResult> {
        self.install_with_download_dir_and_options(
            sdk,
            version,
            install_dir,
            download_dir,
            Default::default(),
        )
        .await
    }

    pub async fn install_with_download_dir_and_options<ID: AsRef<Path>, DD: AsRef<Path>>(
        &self,
        sdk: &str,
        version: &str,
        install_dir: ID,
        download_dir: DD,
        options: IndexMap<String, toml::Value>,
    ) -> Result<InstallResult> {
        self.install_plugin(sdk)?;
        let sdk = self.get_sdk_detached(sdk)?;
        let mut pre_install = sdk
            .pre_install_with_options(version, options.clone())
            .await?;
        let install_dir = install_dir.as_ref();
        let download_dir = download_dir.as_ref();
        trace!("{pre_install:?}");
        let mut verified_attestation = None;
        let mut checksum_verified = false;
        // The lockfile checksum pins a download; with no download it pins nothing.
        if pre_install.url.is_none()
            && let Some(locked) = &self.locked_checksum
        {
            return Err(crate::VfoxError::Error(format!(
                "the lockfile records checksum {locked} for {sdk}@{version}, but the plugin's PreInstall returned no URL, so there is nothing to check it against; if the plugin no longer downloads this version, remove the checksum from its entry in mise.lock"
            )));
        }
        if let Some(url) = &pre_install.url
            && self.locked_without_url
        {
            return Err(crate::VfoxError::Error(format!(
                "No lockfile URL found for {sdk}@{version}, but the plugin's PreInstall returns {url} (--locked mode)\nhint: Run `mise lock` to record the URL, or disable locked mode"
            )));
        }
        if pre_install.url.is_some() {
            let metadata = sdk.get_metadata()?;
            if !metadata.downloads {
                return Err(crate::VfoxError::Error(format!(
                    "plugin {} declares `downloads = false` in metadata.lua but PreInstall returned a url",
                    metadata.name
                )));
            }
        }
        if let Some(url) = pre_install.url.as_ref().map(|s| Url::from_str(s)) {
            let url = url?;
            let locked_file = self
                .download_locked(&pre_install, &url, &sdk, version, download_dir)
                .await?;
            let from_lockfile = locked_file.is_some();
            let file = match locked_file {
                Some(file) => {
                    // The plugin's checksums are of the artifact it names now.
                    // This one is checked against the lockfile's.
                    pre_install.sha256 = Some(xx::hash::file_hash_sha256(&file)?);
                    pre_install.sha512 = None;
                    pre_install.sha1 = None;
                    pre_install.md5 = None;
                    file
                }
                None => {
                    self.download(
                        &url,
                        &sdk,
                        version,
                        download_dir,
                        pre_install.headers.as_ref(),
                    )
                    .await?
                }
            };
            self.verify_checksums(&pre_install, &file)?;
            verified_attestation = self
                .verify_attestation(&pre_install, &file)
                .await
                .map_err(|err| match from_lockfile {
                    // Not skipped: the lockfile alone would then vouch for a
                    // file the plugin wants attested.
                    true => crate::VfoxError::Error(format!(
                        "cannot verify the attestation of the {sdk}@{version} build that the lockfile pins: {err}\nhint: the plugin now names another build, and its attestation may be for that one only. Run `mise lock --bump` to lock the current build"
                    )),
                    false => err,
                })?;
            self.extract(&file, install_dir)?;
            // Note: sha1/md5 are verified in `verify_checksums`, but intentionally excluded here.
            // mise stands this flag in for attestation when restoring lockfile provenance,
            // so it guards against downgrades; a collision-broken hash must not satisfy it.
            checksum_verified = pre_install.sha256.is_some() || pre_install.sha512.is_some();
        }

        Self::run_post_install(&sdk, version, install_dir, options).await?;
        Ok(InstallResult {
            sha256: pre_install.sha256,
            verified_attestation,
            checksum_verified,
        })
    }

    pub async fn pre_uninstall<ID: AsRef<Path>>(
        &self,
        sdk: &str,
        version: &str,
        install_dir: ID,
    ) -> Result<()> {
        let sdk = self.get_sdk_detached(sdk)?;
        if sdk.get_metadata()?.hooks.contains("pre_uninstall") {
            // The hook's commands do not run in mise's working directory.
            let install_dir = std::path::absolute(install_dir)?;
            let sdk_info = sdk.sdk_info(version.to_string(), install_dir)?;
            sdk.pre_uninstall(PreUninstallContext {
                main: sdk_info.clone(),
                sdk_info: BTreeMap::from([(sdk_info.name.clone(), sdk_info)]),
            })
            .await?;
        }
        Ok(())
    }

    async fn run_post_install(
        sdk: &Plugin,
        version: &str,
        install_dir: &Path,
        options: IndexMap<String, toml::Value>,
    ) -> Result<()> {
        if sdk.get_metadata()?.hooks.contains("post_install") {
            // The hook's commands do not run in mise's working directory.
            let install_dir = std::path::absolute(install_dir)?;
            let sdk_info = sdk.sdk_info(version.to_string(), install_dir.clone())?;
            sdk.post_install(PostInstallContext {
                root_path: install_dir,
                runtime_version: version.to_string(),
                sdk_info: BTreeMap::from([(sdk_info.name.clone(), sdk_info)]),
                options,
            })
            .await?;
        }
        Ok(())
    }

    /// Run `PostInstall` again on an existing install, without downloading or
    /// extracting, to bring it back in line with the current tool options.
    pub async fn repair_install<ID: AsRef<Path>>(
        &self,
        sdk: &str,
        version: &str,
        install_dir: ID,
        options: IndexMap<String, toml::Value>,
    ) -> Result<()> {
        let sdk = self.get_sdk_detached(sdk)?;
        Self::run_post_install(&sdk, version, install_dir.as_ref(), options).await
    }

    /// Ask the plugin whether an installed version still satisfies the request.
    /// Returns `None` when the plugin has no `MiseInstallSatisfied` hook.
    pub async fn mise_install_satisfied<ID: AsRef<Path>, T: serde::Serialize>(
        &self,
        sdk: &str,
        version: &str,
        install_dir: ID,
        options: T,
    ) -> Result<Option<MiseInstallSatisfiedResult>> {
        let sdk = self.get_sdk_detached(sdk)?;
        if !sdk.get_metadata()?.hooks.contains("mise_install_satisfied") {
            return Ok(None);
        }
        // The hook's commands do not run in mise's working directory.
        let ctx = MiseInstallSatisfiedContext {
            version: version.to_string(),
            path: std::path::absolute(install_dir)?,
            options,
        };
        Ok(Some(sdk.mise_install_satisfied(ctx).await?))
    }

    pub fn uninstall(&self, sdk: &str, version: &str) -> Result<()> {
        let path = self.install_dir.join(sdk).join(version);
        file::remove_dir_all(&path)?;
        Ok(())
    }

    /// Download the artifact the lockfile pins when the plugin names another
    /// one at `url`. `None` when the plugin's own URL is the one to download:
    /// it names the pinned artifact, the lockfile pins none, or the recorded
    /// URL does not work. The locked checksum applies to that download too,
    /// so falling back never installs other bytes than the pinned ones.
    async fn download_locked(
        &self,
        pre_install: &PreInstall,
        url: &Url,
        sdk: &Plugin,
        version: &str,
        download_dir: &Path,
    ) -> Result<Option<PathBuf>> {
        let (Some(locked), Some(checksum)) = (&self.locked_url, &self.locked_checksum) else {
            return Ok(None);
        };
        let plugin_names_pinned_bytes = match checksum.split_once(':') {
            Some(("sha256", hex)) => Some((hex, pre_install.sha256.as_deref())),
            Some(("sha512", hex)) => Some((hex, pre_install.sha512.as_deref())),
            _ => None,
        }
        .is_some_and(|(pinned, plugin)| plugin.is_some_and(|p| p.eq_ignore_ascii_case(pinned)));
        if plugin_names_pinned_bytes || (locked.same_artifact)(&locked.url, url.as_str()) {
            return Ok(None);
        }
        let Ok(mut locked_url) = Url::from_str(&locked.url) else {
            self.log_emit(format!(
                "cannot read {:?}, the URL the lockfile records; trying the plugin's URL",
                locked.url
            ));
            return Ok(None);
        };
        // The lockfile records no login, so take the plugin's for its own server.
        carry_login_to_same_origin(url, &mut locked_url);
        // The plugin made its headers for its own URL's server.
        let headers = pre_install
            .headers
            .as_ref()
            .filter(|_| locked_url.origin() == url.origin());
        match self
            .download(&locked_url, sdk, version, download_dir, headers)
            .await
        {
            Ok(file) => Ok(Some(file)),
            Err(err) => {
                self.log_emit(format!(
                    "cannot download {}, the URL the lockfile records ({err}); trying the plugin's URL",
                    locked.url
                ));
                Ok(None)
            }
        }
    }

    pub(super) async fn download(
        &self,
        url: &Url,
        sdk: &Plugin,
        version: &str,
        download_dir: &Path,
        plugin_headers: Option<&HeaderMap>,
    ) -> Result<PathBuf> {
        let path = Self::download_path_for(download_dir, &sdk.name, version, url)?;
        self.download_to(url, &path, plugin_headers).await?;
        Ok(path)
    }

    /// Download `url` to `path` the way an install does: the plugin's headers
    /// go only to the origin of `url`, never to a rewritten mirror or a
    /// redirect to another origin.
    pub async fn download_to(
        &self,
        url: &Url,
        path: &Path,
        plugin_headers: Option<&HeaderMap>,
    ) -> Result<()> {
        let mut request_url = url.clone();
        self.rewrite_url(&mut request_url);
        self.log_emit(format!("Downloading {request_url}"));
        let url_str = request_url.to_string();
        let client = client()?;
        let no_redirect_client = no_redirect_client()?;
        file::mkdirp(path.parent().unwrap())?;
        // Streamed to the file, so an archive is never held in memory whole.
        download_to_file(
            &url_str,
            path,
            self.download_progress.as_deref(),
            || async {
                let resp = match plugin_headers.filter(|h| !h.is_empty()) {
                    Some(plugin_headers) => {
                        // The headers belong to the plugin's own `url`; a rewritten
                        // mirror is not trusted with them.
                        match self
                            .get_following_redirects(
                                no_redirect_client,
                                &request_url,
                                url,
                                plugin_headers,
                            )
                            .await?
                        {
                            Some(resp) => resp,
                            None => return Ok(None),
                        }
                    }
                    None => {
                        let mut request = client.get(request_url.clone());
                        if let Some(resolver) = &self.http_headers_resolver {
                            request = request.headers(resolver(&request_url, url));
                        }
                        request.send().await?
                    }
                };
                Ok(Some(resp))
            },
        )
        .await??
        .ok_or_else(|| format!("too many redirects downloading {request_url}"))?;
        Ok(())
    }

    /// GET `url` with the plugin's headers, following redirects by hand so the
    /// headers are only sent to the origin of `trusted` (the plugin's own
    /// `url`). A rewritten mirror or a redirect to another host, port or scheme
    /// (e.g. a signed storage URL) does not receive them. Returns `None` when
    /// the redirect limit is exceeded.
    async fn get_following_redirects(
        &self,
        client: &reqwest::Client,
        url: &Url,
        trusted: &Url,
        plugin_headers: &HeaderMap,
    ) -> reqwest::Result<Option<reqwest::Response>> {
        const MAX_REDIRECTS: usize = 10;
        let mut current = url.clone();
        for _ in 0..=MAX_REDIRECTS {
            let mut headers = self
                .http_headers_resolver
                .as_ref()
                .map(|resolver| resolver(&current, trusted))
                .unwrap_or_default();
            if current.origin() == trusted.origin() {
                headers.extend(plugin_headers.clone());
            }
            let resp = client.get(current.clone()).headers(headers).send().await?;
            if !resp.status().is_redirection() {
                return Ok(Some(resp));
            }
            let Some(mut next) = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|l| l.to_str().ok())
                .and_then(|l| current.join(l).ok())
            else {
                return Ok(Some(resp));
            };
            carry_login_to_same_origin(&current, &mut next);
            current = next;
        }
        Ok(None)
    }

    pub(super) fn download_path_for(
        download_dir: &Path,
        sdk: &str,
        version: &str,
        url: &Url,
    ) -> Result<PathBuf> {
        let filename = url
            .path_segments()
            .and_then(|mut s| s.next_back())
            .ok_or("No filename in URL")?;
        Ok(download_dir.join(format!("{sdk}-{version}")).join(filename))
    }

    pub(super) fn verify_checksums(&self, pre_install: &PreInstall, file: &Path) -> Result<()> {
        self.log_emit(format!("Verifying {file:?} checksum"));
        if let Some(locked) = &self.locked_checksum {
            match locked.split_once(':') {
                Some(("sha256", hex)) => xx::hash::ensure_checksum_sha256(file, hex)?,
                Some(("sha512", hex)) => xx::hash::ensure_checksum_sha512(file, hex)?,
                _ => {
                    return Err(crate::VfoxError::Error(format!(
                        "cannot verify {file:?} against the locked checksum {locked}: only sha256 and sha512 are supported"
                    )));
                }
            }
        }
        if let Some(sha256) = &pre_install.sha256 {
            xx::hash::ensure_checksum_sha256(file, sha256)?;
        }
        if let Some(sha512) = &pre_install.sha512 {
            xx::hash::ensure_checksum_sha512(file, sha512)?;
        }
        if let Some(sha1) = &pre_install.sha1 {
            ensure_checksum(file, "sha1", sha1, &xx::hash::file_hash_sha1(file)?)?;
        }
        if let Some(md5) = &pre_install.md5 {
            ensure_checksum(file, "md5", md5, &xx::hash::file_hash_md5(file)?)?;
        }
        Ok(())
    }

    async fn verify_attestation(
        &self,
        pre_install: &PreInstall,
        file: &Path,
    ) -> Result<Option<VerifiedAttestation>> {
        let mut verified: Option<VerifiedAttestation> = None;
        // Only skip attestation verification when the plugin provides a strong checksum
        // (sha256/sha512) — otherwise there would be no meaningful integrity check left.
        // sha1/md5 are verified in `verify_checksums` but do not qualify: both are collision-broken.
        let has_checksum = pre_install.sha256.is_some() || pre_install.sha512.is_some();
        if let Some(attestation) = &pre_install.attestation
            && !(self.skip_verification && has_checksum)
        {
            self.log_emit(format!("Verify {file:?} attestation"));
            if let Some(owner) = &attestation.github_owner
                && let Some(repo) = &attestation.github_repo
            {
                // Through the application's resolver when it set one, as for
                // the Lua http module: see `choose_github_token`. Attestations
                // are read from github.com's API.
                let resolve = self
                    .github_token_resolver
                    .as_deref()
                    .map(|resolve| move || resolve("api.github.com"));
                let token = crate::http::choose_github_token(
                    resolve
                        .as_ref()
                        .map(|resolve| resolve as &dyn Fn() -> Option<String>),
                    self.github_token.as_deref(),
                    &|key| std::env::var(key).ok(),
                )
                .ok_or("GitHub artifact attestation verification requires a GitHub token: set the MISE_GITHUB_TOKEN or GITHUB_TOKEN environment variable")?;
                mise_sigstore::verify_github_attestation(
                    file,
                    owner.as_str(),
                    repo.as_str(),
                    Some(token.as_str()),
                    attestation.github_signer_workflow.as_deref(),
                    crate::http::sigstore_retry_config(),
                )
                .await?;
                // All configured verifications always execute (no short-circuit).
                // Priority only affects which variant is *recorded* in `verified`.
                // GitHub attestations have the highest recording priority.
                verified = Some(VerifiedAttestation::GithubAttestations {
                    owner: owner.clone(),
                    repo: repo.clone(),
                    signer_workflow: attestation.github_signer_workflow.clone(),
                });
            }

            if let Some(sig_or_bundle_path) = &attestation.cosign_sig_or_bundle_path {
                if let Some(public_key_path) = &attestation.cosign_public_key_path {
                    mise_sigstore::verify_cosign_signature_with_key(
                        file,
                        sig_or_bundle_path,
                        public_key_path,
                    )
                    .await?;
                } else {
                    let identity = mise_sigstore::CosignIdentity {
                        identity: attestation.cosign_certificate_identity.clone(),
                        identity_regexp: attestation.cosign_certificate_identity_regexp.clone(),
                        oidc_issuer: attestation.cosign_certificate_oidc_issuer.clone(),
                        ..Default::default()
                    };
                    mise_sigstore::verify_cosign_signature(file, sig_or_bundle_path, &identity)
                        .await?;
                }
                // Cosign has the lowest recording priority: only record it if no
                // higher-priority verification was already recorded.
                if verified.is_none() {
                    verified = Some(VerifiedAttestation::Cosign {
                        sig_or_bundle_path: sig_or_bundle_path.clone(),
                        public_key_path: attestation.cosign_public_key_path.clone(),
                    });
                }
            }

            if let Some(provenance_path) = &attestation.slsa_provenance_path {
                if let (Some(identity), Some(issuer)) = (
                    attestation.slsa_signer_identity.as_deref(),
                    attestation.slsa_signer_issuer.as_deref(),
                ) {
                    let min_level = attestation.slsa_min_level.unwrap_or(1u8);
                    if attestation.slsa_source_tag.is_none() {
                        debug!(
                            "the plugin sets no slsa_source_tag; not checking the SLSA provenance's tag"
                        );
                    }
                    let signer = mise_sigstore::SlsaSignerIdentity {
                        identity,
                        issuer,
                        source_repository: attestation.slsa_source_repository.as_deref(),
                        source_tag: attestation.slsa_source_tag.as_deref(),
                    };
                    mise_sigstore::verify_slsa_provenance(file, provenance_path, min_level, signer)
                        .await?;
                    // SLSA has mid-tier recording priority: record it unless GitHub
                    // attestation (higher priority) was already recorded.
                    // Note: if Cosign also passed, SLSA supersedes it (SLSA > Cosign).
                    if !matches!(
                        verified,
                        Some(VerifiedAttestation::GithubAttestations { .. })
                    ) {
                        verified = Some(VerifiedAttestation::Slsa {
                            provenance_path: provenance_path.clone(),
                        });
                    }
                } else {
                    debug!("skipping SLSA provenance without expected signer identity and issuer");
                }
            }
        }
        Ok(verified)
    }

    fn extract(&self, file: &Path, install_dir: &Path) -> Result<()> {
        self.log_emit(format!("Extracting {file:?} to {install_dir:?}"));
        let filename = file.file_name().unwrap().to_string_lossy().to_string();
        let parent = install_dir.parent().unwrap();
        file::mkdirp(parent)?;
        // Next to the install directory so the final move stays a rename. Hidden, because
        // the install directory's parent can be the installs root itself (identity layout),
        // where every visible entry is read as a tool.
        let tmp = TempDir::with_prefix_in(extraction_dir_prefix(&filename), parent)?;
        file::remove_dir_all(install_dir)?;
        let move_to_install = || {
            let subdirs = file::ls(tmp.path())?;
            if subdirs.len() == 1 && subdirs.first().unwrap().is_dir() {
                let subdir = subdirs.first().unwrap();
                file::mv(subdir, install_dir)?;
            } else {
                file::mv(tmp.path(), install_dir)?;
            }
            // PostInstall hooks copy, write and chmod fixed names below the install
            // directory, which follows any link the archive shipped. `untar` keeps links
            // whatever their target, and `ZipArchive::extract` only checks them against
            // the temporary directory, which stripping a top-level directory moves them
            // out of, so check them against the install directory. This also refuses a
            // lone top-level link promoted to be the install directory itself.
            if let Err(err) = ensure_symlinks_stay_within(install_dir) {
                let _ = file::remove_dir_all(install_dir);
                return Err(err);
            }
            Result::Ok(())
        };
        // Every archive is unpacked within the `extract_max_ratio` limit. One that is
        // over it fails here, and the temporary directory goes with what was written.
        if filename.ends_with(".tar.gz") || filename.ends_with(".tgz") {
            untar(file, tmp.path(), TarCompression::Gz)?;
            move_to_install()?;
        } else if filename.ends_with(".tar.xz") || filename.ends_with(".txz") {
            untar(file, tmp.path(), TarCompression::Xz)?;
            move_to_install()?;
        } else if filename.ends_with(".tar.bz2")
            || filename.ends_with(".tbz2")
            || filename.ends_with(".tbz")
        {
            untar(file, tmp.path(), TarCompression::Bz2)?;
            move_to_install()?;
        } else if filename.ends_with(".zip") {
            let limit = extract_limit(file)?;
            // `extract_zip` creates symlink entries (leaving out ones to absolute paths and
            // rejecting others that escape the destination); `xx::archive::unzip` would write them as regular files.
            zip::ZipArchive::new(std::fs::File::open(file)?)
                .and_then(|mut archive| extract_zip(&mut archive, tmp.path(), limit))
                .map_err(|err| format!("failed to extract {file:?}: {err}"))?;
            move_to_install()?;
        } else {
            file::mv(file, install_dir.join(&filename))?;
            #[cfg(unix)]
            file::make_executable(install_dir.join(&filename))?;
        }
        Ok(())
    }
}

/// Give `next`, a redirect from `current` or another file of its server, the
/// login written in `current` when both are on one origin and `next` names none, as a relative
/// `Location` already does. Without it, an absolute same-origin `Location`
/// would drop a mirror URL's explicit password, and the header resolver
/// would put a netrc login in its place. A redirect to another origin
/// keeps no login, so the login never leaves the origin it was written for.
fn carry_login_to_same_origin(current: &Url, next: &mut Url) {
    if next.origin() != current.origin() || !next.username().is_empty() || next.password().is_some()
    {
        return;
    }
    // Both setters only fail for a URL that cannot have a login, which
    // `next` cannot be when it shares an http(s) origin with `current`.
    let _ = next.set_username(current.username());
    let _ = next.set_password(current.password());
}

/// Fails if a symlink under `root` points outside of it. Each target is resolved component
/// by component, following every link on the way, so chains and links through linked
/// directories are checked; components that do not exist are taken as written.
///
/// A link that needs more than 40 links to resolve is refused, like the kernel refuses to
/// open it. The work for the whole tree is bounded by [`LINK_CHECK_STEPS`]; a tree that
/// needs more is refused.
pub(crate) fn ensure_symlinks_stay_within(root: &Path) -> Result<()> {
    ensure_symlinks_stay_within_steps(root, LINK_CHECK_STEPS)
}

/// The work one [`ensure_symlinks_stay_within`] call may do, counted in path components
/// walked, queued or looked up and directory entries visited. An ordinary link costs a
/// few dozen, so a tree with hundreds of thousands of links fits; a crafted one whose
/// links make every check walk thousands of components does not.
const LINK_CHECK_STEPS: u64 = 20_000_000;

fn ensure_symlinks_stay_within_steps(root: &Path, mut steps: u64) -> Result<()> {
    if std::fs::symlink_metadata(root)?.file_type().is_symlink() {
        return Err(format!("the archive's top-level entry is a symlink: {root:?}").into());
    }
    let over_budget = || -> crate::error::VfoxError {
        format!(
            "the symlinks in {root:?} take too long to check (more than {LINK_CHECK_STEPS} steps), so the archive is refused"
        )
        .into()
    };
    let real_root = root.canonicalize()?;
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let path = entry?.path();
            if !spend_link_check_steps(&mut steps, 1) {
                return Err(over_budget());
            }
            let kind = std::fs::symlink_metadata(&path)?.file_type();
            if kind.is_dir() {
                dirs.push(path);
            } else if kind.is_symlink() {
                let target = std::fs::read_link(&path)?;
                let parent = path.parent().unwrap_or(root);
                if !spend_link_check_steps(&mut steps, parent.components().count()) {
                    return Err(over_budget());
                }
                let base = parent.canonicalize()?;
                match link_target_stays_within(&real_root, root, &base, &target, &mut steps) {
                    LinkCheck::Inside => {}
                    LinkCheck::Outside => {
                        return Err(format!(
                            "symlink {path:?} points outside of the install directory: {target:?}"
                        )
                        .into());
                    }
                    LinkCheck::TooManyLinks => {
                        return Err(format!(
                            "symlink {path:?} in the install directory resolves through more than 40 links: {target:?}"
                        )
                        .into());
                    }
                    LinkCheck::OverBudget => return Err(over_budget()),
                }
            }
        }
    }
    Ok(())
}

/// Takes `n` steps from the budget of [`ensure_symlinks_stay_within`], and reports
/// whether there were enough.
fn spend_link_check_steps(steps: &mut u64, n: usize) -> bool {
    match steps.checked_sub(n as u64) {
        Some(left) => {
            *steps = left;
            true
        }
        None => {
            *steps = 0;
            false
        }
    }
}

/// The outcome of [`link_target_stays_within`].
enum LinkCheck {
    Inside,
    Outside,
    /// Resolving the target follows more than 40 different links.
    TooManyLinks,
    /// The step budget of [`ensure_symlinks_stay_within`] ran out.
    OverBudget,
}

/// Resolves `target` as seen from the directory `base` (already real), following every
/// link on the way, and reports whether each step stays under `root` (the real path of
/// the tree, which is `given_root` as the caller spelled it). Components that do not
/// exist are taken as written.
///
/// A link met again with the same rest of the path still to walk is a loop: the walk
/// would repeat forever, and the kernel refuses such a path. Its name is then taken as
/// written and the rest of the path is still checked, because resolvers that look up one
/// component at a time end up there. `target` is the target of a link, which counts as
/// the first link followed: more than 40 different links in all is
/// [`LinkCheck::TooManyLinks`], as the kernel refuses to open a path that follows more
/// than 40. The work is charged to `steps`.
fn link_target_stays_within(
    root: &Path,
    given_root: &Path,
    base: &Path,
    target: &Path,
    steps: &mut u64,
) -> LinkCheck {
    use std::collections::VecDeque;
    use std::path::Component;
    const MAX_LINKS: usize = 40;
    let parts = |path: &Path| -> VecDeque<PathBuf> {
        path.components()
            .map(|part| PathBuf::from(part.as_os_str()))
            .collect()
    };
    let mut current = base.to_path_buf();
    let mut pending = parts(target);
    if !spend_link_check_steps(steps, pending.len()) {
        return LinkCheck::OverBudget;
    }
    // Each link followed, with what was left to walk after it.
    let mut followed: Vec<(PathBuf, VecDeque<PathBuf>)> = vec![];
    while let Some(part) = pending.pop_front() {
        if !spend_link_check_steps(steps, 1) {
            return LinkCheck::OverBudget;
        }
        let Some(component) = part.components().next() else {
            continue;
        };
        match component {
            Component::Prefix(_) | Component::RootDir => {
                // An absolute path stays inside only if it names the tree's root, by
                // either spelling; walk the rest from the root rather than through the
                // root's ancestors.
                let absolute: PathBuf = std::iter::once(part).chain(pending.drain(..)).collect();
                let Some(rest) = [root, given_root]
                    .into_iter()
                    .find_map(|root| absolute.strip_prefix(root).ok())
                else {
                    return LinkCheck::Outside;
                };
                pending = parts(rest);
                if !spend_link_check_steps(steps, pending.len()) {
                    return LinkCheck::OverBudget;
                }
                current = root.to_path_buf();
            }
            Component::CurDir => {}
            Component::ParentDir => {
                current.pop();
            }
            Component::Normal(name) => {
                let candidate = current.join(name);
                // The lookup walks every component of the path.
                if !spend_link_check_steps(steps, candidate.components().count()) {
                    return LinkCheck::OverBudget;
                }
                match std::fs::read_link(&candidate) {
                    Ok(link) => {
                        // Comparing against the links followed so far.
                        if !spend_link_check_steps(steps, (followed.len() + 1) * pending.len()) {
                            return LinkCheck::OverBudget;
                        }
                        if followed
                            .iter()
                            .any(|(seen, rest)| *seen == candidate && *rest == pending)
                        {
                            current = candidate;
                        } else if followed.len() + 1 == MAX_LINKS {
                            return LinkCheck::TooManyLinks;
                        } else {
                            let link_parts = link.components().count();
                            if !spend_link_check_steps(steps, pending.len() + link_parts) {
                                return LinkCheck::OverBudget;
                            }
                            followed.push((candidate, pending.clone()));
                            for part in link.components().rev() {
                                pending.push_front(PathBuf::from(part.as_os_str()));
                            }
                        }
                    }
                    Err(_) => current = candidate,
                }
            }
        }
        if !current.starts_with(root) {
            return LinkCheck::Outside;
        }
    }
    LinkCheck::Inside
}

/// The name prefix of the directory an archive is extracted into before it is moved to
/// the install directory. A leading dot keeps it out of directory listings of the installs
/// tree while it exists.
fn extraction_dir_prefix(archive_name: &str) -> String {
    format!(".{archive_name}.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extraction_directories_are_hidden() {
        for name in ["node-20.tar.gz", "tool.zip", "bin"] {
            let prefix = extraction_dir_prefix(name);
            assert!(prefix.starts_with('.'), "{prefix}");
            assert!(prefix.contains(name), "{prefix}");
        }
    }

    #[test]
    fn extraction_leaves_only_the_install_directory_beside_it() {
        let temp = tempfile::tempdir().unwrap();
        let archive = temp.path().join("tool-1.0.tar.gz");
        {
            let source = temp.path().join("tool-1.0");
            std::fs::create_dir_all(source.join("bin")).unwrap();
            std::fs::write(source.join("bin/tool"), "#!/bin/sh\n").unwrap();
            let status = std::process::Command::new("tar")
                .arg("-czf")
                .arg(&archive)
                .arg("-C")
                .arg(temp.path())
                .arg("tool-1.0")
                .status();
            if !status.is_ok_and(|status| status.success()) {
                return; // no tar to build the fixture with
            }
        }
        let installs = temp.path().join("installs");
        let install_dir = installs.join("tool-abcd1234");
        let vfox = Vfox::test();
        vfox.extract(&archive, &install_dir).unwrap();

        assert!(install_dir.join("bin/tool").is_file());
        let entries: Vec<_> = std::fs::read_dir(&installs)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(entries, vec!["tool-abcd1234".to_string()]);
    }

    /// The names in `dir`, which holds the install directories.
    fn entries(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
            .collect()
    }

    #[test]
    fn extracting_a_tarball_stops_at_the_extract_limit() {
        use crate::extract::tests::{tar_of_zeroes, write_compressed};
        let temp = tempfile::tempdir().unwrap();
        let bomb = tar_of_zeroes("tool-1.0/padding", 1024 * 1024);
        for extension in ["tar.gz", "tgz", "tar.xz", "txz", "tar.bz2", "tbz2", "tbz"] {
            let archive = temp.path().join(format!("tool-1.0.{extension}"));
            write_compressed(&archive, &bomb);
            // Under 100 times the archive's size, the limit is the minimum: 256 KiB in tests.
            assert!(archive.metadata().unwrap().len() < 2 * 1024, "{extension}");
            let installs = temp.path().join(format!("installs-{extension}"));
            let install_dir = installs.join("tool-abcd1234");
            let err = Vfox::test().extract(&archive, &install_dir).unwrap_err();
            assert!(
                err.to_string().contains(
                    "unpacked size exceeds 262144 bytes, the limit set by the extract_max_ratio setting"
                ),
                "{extension}: {err}"
            );
            // Neither the install directory nor what was unpacked before the limit.
            assert_eq!(entries(&installs), Vec::<String>::new(), "{extension}");
        }
    }

    #[test]
    fn extracting_a_zip_stops_at_the_extract_limit() {
        use std::io::Write;
        let temp = tempfile::tempdir().unwrap();
        let archive = temp.path().join("tool-1.0.zip");
        {
            let mut zip = zip::ZipWriter::new(std::fs::File::create(&archive).unwrap());
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            // Each member is under the limit of 256 KiB; together they are over it.
            for i in 0..4 {
                zip.start_file(format!("tool-1.0/padding-{i}"), options)
                    .unwrap();
                zip.write_all(&vec![0; 128 * 1024]).unwrap();
            }
            zip.finish().unwrap();
        }
        assert!(archive.metadata().unwrap().len() < 2 * 1024);
        let installs = temp.path().join("installs");
        let install_dir = installs.join("tool-abcd1234");
        let err = Vfox::test().extract(&archive, &install_dir).unwrap_err();
        assert!(
            err.to_string().contains(
                "unpacked size exceeds 262144 bytes, the limit set by the extract_max_ratio setting"
            ),
            "{err}"
        );
        assert_eq!(entries(&installs), Vec::<String>::new());
    }

    /// Packs `tree` (a directory under `temp`) into `archive` with the system `tar`.
    /// Returns false when there is no `tar` to build the fixture with.
    #[cfg(unix)]
    fn tar_gz(temp: &Path, archive: &Path, tree: &str) -> bool {
        std::process::Command::new("tar")
            .arg("-czf")
            .arg(archive)
            .arg("-C")
            .arg(temp)
            .arg(tree)
            .status()
            .is_ok_and(|status| status.success())
    }

    #[cfg(unix)]
    #[test]
    fn extracting_a_tarball_rejects_symlinks_that_leave_the_install_directory() {
        let temp = tempfile::tempdir().unwrap();
        let victim = temp.path().join("victim");
        std::fs::write(&victim, "keep").unwrap();
        for (name, target) in [
            ("relative", PathBuf::from("../../../victim")),
            ("absolute", victim.clone()),
        ] {
            let tree = format!("tool-{name}");
            let source = temp.path().join(&tree);
            std::fs::create_dir_all(source.join("bin")).unwrap();
            std::fs::write(source.join("README"), "readme").unwrap();
            std::os::unix::fs::symlink(&target, source.join("bin/tool")).unwrap();
            let archive = temp.path().join(format!("{tree}.tar.gz"));
            if !tar_gz(temp.path(), &archive, &tree) {
                return;
            }
            let installs = temp.path().join(format!("installs-{name}"));
            let install_dir = installs.join("tool-abcd1234");
            let err = Vfox::test().extract(&archive, &install_dir).unwrap_err();
            assert!(
                err.to_string()
                    .contains("points outside of the install directory"),
                "{name}: {err}"
            );
            assert!(!install_dir.exists(), "{name}");
        }
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
    }

    #[cfg(unix)]
    #[test]
    fn extracting_a_tarball_keeps_symlinks_inside_the_install_directory() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("tool-1.0");
        std::fs::create_dir_all(source.join("libexec")).unwrap();
        std::fs::write(source.join("libexec/tool"), "#!/bin/sh\n").unwrap();
        std::os::unix::fs::symlink("libexec", source.join("bin")).unwrap();
        let archive = temp.path().join("tool-1.0.tar.gz");
        if !tar_gz(temp.path(), &archive, "tool-1.0") {
            return;
        }
        let install_dir = temp.path().join("installs/tool-abcd1234");
        Vfox::test().extract(&archive, &install_dir).unwrap();
        assert!(install_dir.join("bin").is_symlink());
        assert!(install_dir.join("bin/tool").is_file());
    }

    #[cfg(unix)]
    #[test]
    fn extracting_a_tarball_does_not_promote_a_lone_top_level_link() {
        let temp = tempfile::tempdir().unwrap();
        let outside = temp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let source = temp.path().join("tree");
        std::fs::create_dir_all(&source).unwrap();
        std::os::unix::fs::symlink(&outside, source.join("tool")).unwrap();
        let archive = temp.path().join("tool-1.0.tar.gz");
        if !tar_gz(&source, &archive, "tool") {
            return;
        }
        let install_dir = temp.path().join("installs/tool-abcd1234");
        assert!(Vfox::test().extract(&archive, &install_dir).is_err());
        assert!(!install_dir.exists());
    }

    #[cfg(unix)]
    #[test]
    fn extracting_a_zip_keeps_symlinks() {
        use std::io::Write;
        let temp = tempfile::tempdir().unwrap();
        let archive = temp.path().join("tool-1.0.zip");
        {
            let mut zip = zip::ZipWriter::new(std::fs::File::create(&archive).unwrap());
            let options = zip::write::SimpleFileOptions::default().unix_permissions(0o755);
            zip.start_file("tool-1.0/bin/tool", options).unwrap();
            zip.write_all(b"#!/bin/sh\n").unwrap();
            zip.add_symlink("tool-1.0/bin/tool-link", "tool", options)
                .unwrap();
            zip.start_file("tool-1.0/lib/node_modules/npm/bin/npm-cli.js", options)
                .unwrap();
            zip.write_all(b"// npm\n").unwrap();
            zip.add_symlink(
                "tool-1.0/bin/npm",
                "../lib/node_modules/npm/bin/npm-cli.js",
                options,
            )
            .unwrap();
            zip.finish().unwrap();
        }
        let install_dir = temp.path().join("installs/tool-abcd1234");
        Vfox::test().extract(&archive, &install_dir).unwrap();

        let link = install_dir.join("bin/tool-link");
        assert!(link.is_symlink());
        assert_eq!(std::fs::read_link(&link).unwrap(), Path::new("tool"));
        // a link into a sibling directory, checked after the top-level directory is stripped
        let npm = install_dir.join("bin/npm");
        assert!(npm.is_symlink());
        assert_eq!(std::fs::read_to_string(&npm).unwrap(), "// npm\n");
    }

    /// V's macOS archives link to a system library, next to links of their own.
    #[cfg(unix)]
    #[test]
    fn extracting_a_zip_leaves_out_symlinks_to_absolute_paths() {
        use std::io::Write;
        let temp = tempfile::tempdir().unwrap();
        let archive = temp.path().join("v_macos_arm64.zip");
        {
            let mut zip = zip::ZipWriter::new(std::fs::File::create(&archive).unwrap());
            let options = zip::write::SimpleFileOptions::default().unix_permissions(0o755);
            zip.add_symlink(
                "v/thirdparty/tcc/lib/libc.dylib",
                "/System/DriverKit/usr/lib/libSystem.dylib",
                options,
            )
            .unwrap();
            zip.add_symlink("v/thirdparty/tcc/lib/libgc.dylib", "libgc.1.dylib", options)
                .unwrap();
            for file in ["v/thirdparty/tcc/lib/libgc.1.dylib", "v/v"] {
                zip.start_file(file, options).unwrap();
                zip.write_all(file.as_bytes()).unwrap();
            }
            zip.finish().unwrap();
        }
        let install_dir = temp.path().join("installs/vlang-abcd1234");
        Vfox::test().extract(&archive, &install_dir).unwrap();

        assert_eq!(
            std::fs::read_to_string(install_dir.join("v")).unwrap(),
            "v/v"
        );
        let lib = install_dir.join("thirdparty/tcc/lib");
        assert!(lib.join("libc.dylib").symlink_metadata().is_err());
        assert_eq!(
            std::fs::read_link(lib.join("libgc.dylib")).unwrap(),
            Path::new("libgc.1.dylib")
        );
        assert!(lib.join("libgc.dylib").is_file());
    }

    #[cfg(unix)]
    #[test]
    fn extracting_a_zip_rejects_symlinks_that_escape_once_the_top_level_directory_is_stripped() {
        let temp = tempfile::tempdir().unwrap();
        let archive = temp.path().join("tool-1.0.zip");
        {
            let mut zip = zip::ZipWriter::new(std::fs::File::create(&archive).unwrap());
            let options = zip::write::SimpleFileOptions::default();
            // inside the extraction directory, but a sibling of the install directory
            zip.add_symlink("tool-1.0/bin/link", "../../other-tool", options)
                .unwrap();
            zip.finish().unwrap();
        }
        let install_dir = temp.path().join("installs/tool-abcd1234");
        assert!(Vfox::test().extract(&archive, &install_dir).is_err());
        assert!(!install_dir.exists());
    }

    #[cfg(unix)]
    #[test]
    fn extracting_a_zip_rejects_chained_symlinks_that_escape_once_stripped() {
        let temp = tempfile::tempdir().unwrap();
        let archive = temp.path().join("tool-1.0.zip");
        {
            let mut zip = zip::ZipWriter::new(std::fs::File::create(&archive).unwrap());
            let options = zip::write::SimpleFileOptions::default();
            // each link stays inside the extraction directory; together they leave the
            // install directory once the top-level directory is stripped
            zip.add_symlink("tool-1.0/x/up", "..", options).unwrap();
            zip.add_symlink("tool-1.0/y", "x/up/..", options).unwrap();
            zip.finish().unwrap();
        }
        let install_dir = temp.path().join("installs/tool-abcd1234");
        assert!(Vfox::test().extract(&archive, &install_dir).is_err());
        assert!(!install_dir.exists());
    }

    #[cfg(unix)]
    #[test]
    fn extracting_a_zip_rejects_dangling_links_through_a_linked_directory() {
        let temp = tempfile::tempdir().unwrap();
        let archive = temp.path().join("tool-1.0.zip");
        {
            let mut zip = zip::ZipWriter::new(std::fs::File::create(&archive).unwrap());
            let options = zip::write::SimpleFileOptions::default();
            zip.add_symlink("tool-1.0/alias", "..", options).unwrap();
            zip.add_symlink("tool-1.0/link", "alias/../missing/outside", options)
                .unwrap();
            zip.finish().unwrap();
        }
        let install_dir = temp.path().join("installs/tool-abcd1234");
        assert!(Vfox::test().extract(&archive, &install_dir).is_err());
        assert!(!install_dir.exists());
    }

    #[cfg(unix)]
    #[test]
    fn extracting_a_zip_rejects_a_symlink_as_the_top_level_entry() {
        let temp = tempfile::tempdir().unwrap();
        let archive = temp.path().join("tool-1.0.zip");
        {
            let mut zip = zip::ZipWriter::new(std::fs::File::create(&archive).unwrap());
            zip.add_symlink("a", ".", zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.finish().unwrap();
        }
        let install_dir = temp.path().join("installs/tool-abcd1234");
        assert!(Vfox::test().extract(&archive, &install_dir).is_err());
        assert!(!install_dir.exists());
    }

    #[cfg(unix)]
    #[test]
    fn extracting_a_zip_accepts_symlink_loops_that_stay_inside() {
        let temp = tempfile::tempdir().unwrap();
        let archive = temp.path().join("tool-1.0.zip");
        {
            let mut zip = zip::ZipWriter::new(std::fs::File::create(&archive).unwrap());
            let options = zip::write::SimpleFileOptions::default();
            zip.add_symlink("tool-1.0/a", "b", options).unwrap();
            zip.add_symlink("tool-1.0/b", "a", options).unwrap();
            zip.finish().unwrap();
        }
        let install_dir = temp.path().join("installs/tool-abcd1234");
        Vfox::test().extract(&archive, &install_dir).unwrap();
        assert!(install_dir.join("a").is_symlink());
    }

    #[cfg(unix)]
    #[test]
    fn extracting_a_zip_rejects_symlinks_that_escape_the_install_directory() {
        let temp = tempfile::tempdir().unwrap();
        let archive = temp.path().join("tool-1.0.zip");
        {
            let mut zip = zip::ZipWriter::new(std::fs::File::create(&archive).unwrap());
            let options = zip::write::SimpleFileOptions::default();
            zip.add_symlink("tool-1.0/escape", "../../../outside", options)
                .unwrap();
            zip.finish().unwrap();
        }
        let install_dir = temp.path().join("installs/tool-abcd1234");
        assert!(Vfox::test().extract(&archive, &install_dir).is_err());
        assert!(!install_dir.exists());
    }

    /// An extracted tree with `bin/tool` and the given links, as `untar` leaves it.
    #[cfg(unix)]
    fn tree_with_links(temp: &Path, links: &[(&str, &str)]) -> PathBuf {
        let root = temp.join("installs/tool-abcd1234");
        std::fs::create_dir_all(root.join("bin")).unwrap();
        std::fs::write(root.join("bin/tool"), "tool").unwrap();
        for (path, target) in links {
            std::os::unix::fs::symlink(target, root.join(path)).unwrap();
        }
        root
    }

    #[cfg(unix)]
    #[test]
    fn checking_symlinks_refuses_a_chain_of_more_than_40_links() {
        // The kernel gives up after 40 links, so a resolver that keeps going can be led
        // to a path the check never saw.
        // The link itself is the first of the links followed.
        for (hops, refused_as) in [
            (39, "points outside of"),
            (40, "more than 40 links"),
            (100, "more than 40 links"),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let escape = format!("{}../../outside", "d/".repeat(hops));
            let root = tree_with_links(temp.path(), &[("d", "."), ("escape", &escape)]);
            let err = ensure_symlinks_stay_within(&root).unwrap_err().to_string();
            assert!(err.contains(refused_as), "{hops}: {err}");
        }

        let temp = tempfile::tempdir().unwrap();
        let through = format!("{}bin/tool", "d/".repeat(39));
        let root = tree_with_links(temp.path(), &[("d", "."), ("tool", &through)]);
        ensure_symlinks_stay_within(&root).unwrap();

        let temp = tempfile::tempdir().unwrap();
        let through = format!("{}bin/tool", "d/".repeat(40));
        let root = tree_with_links(temp.path(), &[("d", "."), ("tool", &through)]);
        let err = ensure_symlinks_stay_within(&root).unwrap_err().to_string();
        assert!(err.contains("more than 40 links"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn checking_symlinks_checks_the_path_after_a_loop() {
        let temp = tempfile::tempdir().unwrap();
        let root = tree_with_links(
            temp.path(),
            &[("a", "b"), ("b", "a"), ("escape", "a/../../outside")],
        );
        let err = ensure_symlinks_stay_within(&root).unwrap_err().to_string();
        assert!(err.contains("points outside of"), "{err}");

        let temp = tempfile::tempdir().unwrap();
        let root = tree_with_links(temp.path(), &[("a", "b"), ("b", "a"), ("through", "a/x")]);
        ensure_symlinks_stay_within(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn checking_symlinks_bounds_the_work_for_one_tree() {
        // Ten links that each walk 200 components to the next, reached from twenty places.
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("tool");
        std::fs::create_dir_all(root.join("bin")).unwrap();
        std::fs::create_dir_all(root.join("x")).unwrap();
        std::fs::create_dir_all(root.join("s")).unwrap();
        std::fs::write(root.join("bin/tool"), "tool").unwrap();
        let detour = "x/../".repeat(200);
        for i in 0..10 {
            let next = if i == 9 {
                "bin/tool".to_string()
            } else {
                format!("L{}", i + 1)
            };
            std::os::unix::fs::symlink(format!("{detour}{next}"), root.join(format!("L{i}")))
                .unwrap();
        }
        for i in 0..20 {
            std::os::unix::fs::symlink("../L0", root.join(format!("s/{i}"))).unwrap();
        }
        ensure_symlinks_stay_within(&root).unwrap();
        let err = ensure_symlinks_stay_within_steps(&root, 100_000)
            .unwrap_err()
            .to_string();
        assert!(err.contains("take too long to check"), "{err}");
    }
}
