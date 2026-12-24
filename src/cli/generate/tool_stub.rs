use crate::Result;
use crate::backend::asset_matcher::detect_platform_from_url;
use crate::backend::platform_target::PlatformTarget;
use crate::backend::static_helpers::get_filename_from_url;
use crate::cli::tool_stub::ToolStubFile;
use crate::config::config_file::{is_path_trusted_for_content, renew_content_trust, trust_check};
use crate::config::{Config, Settings, SettingsExt};
use crate::file::display_path;
use crate::file::{self, ExtractionFormat};
use crate::http::HTTP;
use crate::lockfile::{self, PlatformInfo, transaction::GuardedLockfile};
use crate::minisign;
use crate::platform::Platform;
use crate::toolset::{ResolveOptions, ToolVersion};
use crate::ui::info;
use crate::ui::multi_progress_report::MultiProgressReport;
use crate::ui::progress_report::SingleReport;
use bytesize::ByteSize;
use color_eyre::eyre::bail;
use indexmap::IndexMap;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use toml_edit::DocumentMut;

/// Generate or update a tool stub
///
/// A tool stub is an executable file that names a tool and where to get it;
/// running it installs the tool if needed and runs it. See
/// https://mise.jdx.dev/dev-tools/tool-stubs.html.
///
/// Pass --url or --platform-url to create or extend a stub. mise downloads each
/// artifact to record its checksum, size, and binary path unless you pass
/// --skip-download. On an existing stub, new platforms are added and URLs you pass
/// again are replaced. --fetch fills in missing checksums and sizes, and --lock
/// records lock data for an existing stub, including one that uses a registry tool.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example(
        r###"mise generate tool-stub ./bin/node --platform-url https://nodejs.org/dist/v24.11.0/node-v24.11.0-darwin-arm64.tar.gz"###,
        help = r###"Download and inspect a real archive to detect its binary and checksum"###
    ),
    example(
        r###"mise generate tool-stub ./bin/node --platform-url linux-x64:https://nodejs.org/dist/v24.11.0/node-v24.11.0-linux-x64.tar.gz"###,
        help = r###"Add a Linux artifact to the same stub"###
    ),
    example(
        r###"mise generate tool-stub ./bin/my-tool --url https://example.com/my-tool.tar.gz --skip-download"###,
        help = r###"Draft a stub without downloading; replace the placeholder URL before running it"###
    ),
    example(
        r###"mise generate tool-stub ./bin/node --fetch"###,
        help = r###"Fill missing checksums and sizes in an existing stub"###
    ),
    example(
        r###"mise generate tool-stub ./bin/registry-node --lock --version 24"###,
        help = r###"Resolve and record the version and platform lock data of an existing registry-backed stub"###
    )
)]
pub(super) struct ToolStub {
    /// Output file path for the tool stub
    #[usage(value_hint = ValueHint::FilePath)]
    pub output: PathBuf,

    /// Binary path within the extracted archive
    ///
    /// If not specified and the archive is downloaded, mise detects the most likely binary.
    #[usage(long, short)]
    pub bin: Option<String>,

    /// Make the stub install mise when it is missing
    ///
    /// The stub becomes a bash script that:
    /// 1. Uses mise from PATH, or ~/.local/bin/mise
    /// 2. Otherwise installs mise to ~/.local/bin with the embedded installer
    /// 3. Runs the tool stub with mise
    #[usage(long, verbatim_doc_comment)]
    pub bootstrap: bool,

    /// mise version the --bootstrap script installs; defaults to the latest release
    ///
    /// Pin a version such as `2026.10.0` to keep the installer reproducible.
    #[usage(long, verbatim_doc_comment, requires = "bootstrap")]
    pub bootstrap_version: Option<String>,

    /// Checksum algorithm for downloaded artifacts
    ///
    /// Not available with --lock or --skip-download, which do not compute checksums.
    #[usage(
        long,
        value_enum,
        value_name = "ALGORITHM",
        default = "blake3",
        conflicts = &["lock", "skip_download"]
    )]
    pub checksum_algorithm: ChecksumAlgorithm,

    /// Fetch checksums and sizes for an existing tool stub file
    ///
    /// Reads an existing stub file and fills in missing checksum and size fields by
    /// downloading the files. URLs must already be present in the stub.
    #[usage(long, conflicts = &["url", "platform_url", "version", "bin", "platform_bin", "skip_download", "lock"])]
    pub fetch: bool,

    /// Has no effect; kept so existing scripts that pass it keep working
    #[usage(long, hide = true, default = "http")]
    pub http: String,

    /// Resolve and record lock data (exact version, platform URLs and checksums) for an existing stub
    ///
    /// The data goes into the `mise.lock` of the nearest project config above the
    /// stub, and the stub keeps its version request. It is an error when no project
    /// config is found.
    #[usage(long, conflicts = &["url", "platform_url", "bin", "platform_bin", "fetch", "skip_download"], verbatim_doc_comment)]
    pub lock: bool,

    /// Binary path inside the archive for one platform, such as `linux-x64:bin/tool`; repeatable
    #[usage(long)]
    pub platform_bin: Vec<String>,

    /// Download URL for one platform, as `PLATFORM:URL` or a bare URL; repeatable
    ///
    /// With a bare URL, mise detects the platform from the file name, such as
    /// `--platform-url https://nodejs.org/dist/v24.11.0/node-v24.11.0-darwin-arm64.tar.gz`.
    /// When the output file already exists, new platforms are added to its platforms
    /// table, and a platform you pass again gets the new URL.
    #[usage(long)]
    pub platform_url: Vec<String>,

    /// Do not download artifacts, so checksums, sizes, and the detected binary path are left out
    #[usage(long)]
    pub skip_download: bool,

    /// URL to download the tool from
    #[usage(long, short)]
    pub url: Option<String>,

    /// Version of the tool
    #[usage(long, default = "latest")]
    pub version: String,
}

#[derive(Debug, Default, Clone, Copy, usage_rs::ValueEnum)]
pub(super) enum ChecksumAlgorithm {
    #[default]
    Blake3,
    Sha256,
}

impl ChecksumAlgorithm {
    fn checksum(self, bytes: &[u8]) -> String {
        match self {
            Self::Blake3 => format!("blake3:{}", blake3::hash(bytes).to_hex()),
            Self::Sha256 => {
                let hash = Sha256::digest(bytes);
                format!("sha256:{}", hex::encode(hash))
            }
        }
    }
}

impl ToolStub {
    pub(super) async fn run(self) -> Result<()> {
        let (stub_content, sidecar) = if self.fetch {
            (self.fetch_checksums().await?, None)
        } else if self.lock {
            self.lock_stub().await?
        } else {
            (self.generate_stub().await?, None)
        };

        // A locked stub is rewritten where its link led when it was checked and read, and its
        // launcher sits beside that file, not beside the link.
        let stub_path = sidecar
            .as_ref()
            .map_or(self.output.as_path(), |s| s.stub_path.as_path());

        // Before the stub is written, so a launcher that is not ours stops the run rather than
        // leaving a regenerated stub whose launcher was silently skipped. Same ordering, and the
        // same reason, as `task-stubs`.
        Self::validate_windows_launcher(stub_path, &stub_content)?;

        // `checked` is the text `--lock` checked, when it did.
        let write_stub = |checked: Option<&str>| -> Result<Option<PathBuf>> {
            if let Some(parent) = stub_path.parent() {
                file::create_dir_all(parent)?;
            }
            file::write(stub_path, &stub_content)?;
            // In paranoid mode the approval of a stub is bound to its bytes, and the text
            // checked was approved: carry that over to the text written from it, or the next
            // run would refuse the stub this command produced. Right after the stub is
            // replaced, so a later step that fails, such as the launcher, cannot skip it.
            if let Some(checked) = checked {
                renew_content_trust(stub_path, checked, &stub_content)?;
            }
            file::make_executable(stub_path)?;
            Self::write_windows_launcher(stub_path, &stub_content)
        };
        let launcher = match &sidecar {
            // The lockfile is written first, so a failed lockfile write leaves the stub
            // unchanged.
            Some(sidecar) => with_unchanged_stub(
                &sidecar.lockfile_path,
                stub_path,
                &sidecar.checked_content,
                |guard| {
                    sidecar.write(guard)?;
                    write_stub(Some(&sidecar.checked_content))
                },
            )?,
            None => write_stub(None)?,
        };

        // Both lines printed here rather than where each file is written, so the launcher cannot
        // end up announced with a different verb than the stub it belongs to.
        let verb = if self.fetch || self.lock {
            "Updated"
        } else {
            "Generated"
        };
        miseprintln!("{verb} tool stub: {}", display_path(&self.output));
        if let Some(launcher) = launcher {
            miseprintln!("{verb} Windows launcher: {}", display_path(&launcher));
        }
        if let Some(sidecar) = sidecar {
            miseprintln!("Updated lockfile: {}", display_path(&sidecar.lockfile_path));
        }
        Ok(())
    }

    /// Write the `.cmd` next to a stub that could run on Windows.
    ///
    /// Windows cannot execute the stub itself: it is a shebang script, and `CreateProcess` will not
    /// run one. The stub's own machinery works there — `mise tool-stub <file>` does the right thing
    /// — so all that is missing is something Windows will launch.
    ///
    /// Written on every host, not just Windows, because the case worth fixing is a stub authored on
    /// Linux and committed: the Windows user who runs it is not its author and has no way to
    /// regenerate it (they do not have the original `--url`/`--version`). A host-OS check would
    /// never fire for them.
    ///
    /// Returns the launcher when one was written, so the caller can name it. Removing a stale one
    /// stays silent: this is the path that reports what the command produced, and a deletion is a
    /// different kind of message.
    fn write_windows_launcher(stub: &Path, stub_content: &str) -> Result<Option<PathBuf>> {
        let Some(launcher) = super::windows_launcher_path(stub) else {
            return Ok(None);
        };
        if wants_windows_launcher(stub_content) {
            file::write(&launcher, &*WINDOWS_LAUNCHER)?;
            return Ok(Some(launcher));
        } else if file::read_config_to_string(&launcher)
            .is_ok_and(|c| super::is_generated_launcher(&c))
        {
            // Read as a bounded regular file: under `--lock` this runs while the lockfile is
            // locked, and a pipe in place of the launcher must not hold that lock forever.
            // A stub that used to ship for Windows and no longer does would otherwise keep a
            // launcher that still runs, contradicting the platforms it now declares. Recognised by
            // the marker rather than by comparing text, so a launcher written by an older mise --
            // whose body differed -- is still cleaned up; a launcher the user wrote is left alone.
            file::remove_file(&launcher)?;
        }
        Ok(None)
    }

    /// Refuse to replace a `.cmd` beside the stub that mise did not write.
    ///
    /// `--output` is the user's choice, so `<stub>.cmd` is a name a project may already be using
    /// for a script of its own, and nothing about that name says mise owns it. The stub itself is
    /// different: the user named it, so overwriting it is what they asked for.
    fn validate_windows_launcher(stub: &Path, stub_content: &str) -> Result<()> {
        if !wants_windows_launcher(stub_content) {
            return Ok(());
        }
        let Some(launcher) = super::windows_launcher_path(stub) else {
            return Ok(());
        };
        match fs::symlink_metadata(&launcher) {
            Ok(metadata) if metadata.file_type().is_file() => {
                if !super::is_generated_launcher(&file::read_to_string(&launcher)?) {
                    bail!(
                        "cannot write Windows launcher because {} is not a generated launcher",
                        display_path(&launcher)
                    );
                }
            }
            Ok(_) => bail!(
                "cannot write Windows launcher because {} is not a regular file",
                display_path(&launcher)
            ),
            Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {}
            Err(err) => return Err(err.into()),
        }
        Ok(())
    }

    fn get_tool_name(&self) -> String {
        self.output
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("tool")
            .to_string()
    }

    async fn generate_stub(&self) -> Result<String> {
        // Validate that either URL or platform URLs are provided
        if self.url.is_none() && self.platform_url.is_empty() {
            bail!("Either --url or --platform-url must be specified");
        }

        // Read existing file if it exists
        let (existing_content, mut doc) = if self.output.exists() {
            let content = file::read_to_string(&self.output)?;
            let toml_content = extract_toml_from_stub(&content);

            let document = toml_content.parse::<DocumentMut>()?;
            (Some(content), document)
        } else {
            (None, DocumentMut::new())
        };

        // If file exists but we're trying to set a different version, bail
        if existing_content.is_some() && doc.get("version").is_some() {
            let existing_version = doc.get("version").and_then(|v| v.as_str()).unwrap_or("");
            if existing_version != self.version {
                bail!(
                    "Cannot change version of existing tool stub from {} to {}",
                    existing_version,
                    self.version
                );
            }
        }

        // Set or update version only if it's not "latest" (which should be the default)
        if self.version != "latest" {
            doc["version"] = toml_edit::value(&self.version);
        }

        // Get the stub filename (without path)
        let stub_filename = self
            .output
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("");

        // Update bin if provided and different from stub filename
        if let Some(bin) = &self.bin
            && bin != stub_filename
        {
            doc["bin"] = toml_edit::value(bin);
        }

        // We use toml_edit directly to preserve existing content

        // Handle URL or platform-specific URLs
        if let Some(url) = &self.url {
            doc["url"] = toml_edit::value(url);

            // Auto-detect checksum and size if not skipped
            if !self.skip_download {
                let mpr = MultiProgressReport::get();
                let (checksum, size, bin_path) = self.analyze_url(url, &mpr).await?;
                doc["checksum"] = toml_edit::value(&checksum);

                // Create size entry with human-readable comment
                let mut size_item = toml_edit::value(size as i64);
                if let Some(value) = size_item.as_value_mut() {
                    let formatted_comment = format_size_comment(size);
                    value.decor_mut().set_suffix(formatted_comment);
                }
                doc["size"] = size_item;

                if self.bin.is_none()
                    && let Some(detected_bin) = bin_path.as_ref()
                {
                    // Only set bin if it's different from the stub filename
                    if detected_bin != stub_filename {
                        doc["bin"] = toml_edit::value(detected_bin);
                    }
                }
            }
        }

        if !self.platform_url.is_empty() {
            let mpr = MultiProgressReport::get();

            // Ensure platforms table exists
            if doc.get("platforms").is_none() {
                let mut platforms_table = toml_edit::Table::new();
                platforms_table.set_implicit(true);
                doc["platforms"] = toml_edit::Item::Table(platforms_table);
            }
            let platforms = doc["platforms"].as_table_mut().unwrap();

            // Parse platform-specific bin paths
            let mut explicit_platform_bins = IndexMap::new();
            for platform_bin_spec in &self.platform_bin {
                let (platform, bin_path) = self.parse_platform_bin_spec(platform_bin_spec)?;
                explicit_platform_bins.insert(platform, bin_path);
            }

            // Track detected bin paths to see if they're all the same
            let mut detected_bin_paths = Vec::new();

            for platform_spec in &self.platform_url {
                let (platform, url) = self.parse_platform_spec(platform_spec)?;

                // Create or get platform table
                if platforms.get(&platform).is_none() {
                    platforms[&platform] = toml_edit::table();
                }
                let platform_table = platforms[&platform].as_table_mut().unwrap();

                // Set URL
                platform_table["url"] = toml_edit::value(&url);

                // Set platform-specific bin path if explicitly provided and different from stub filename
                if let Some(explicit_bin) = explicit_platform_bins.get(&platform)
                    && explicit_bin != stub_filename
                {
                    platform_table["bin"] = toml_edit::value(explicit_bin);
                }

                // Auto-detect checksum, size, and bin path if not skipped
                if !self.skip_download {
                    let (checksum, size, bin_path) = self.analyze_url(&url, &mpr).await?;
                    platform_table["checksum"] = toml_edit::value(&checksum);

                    // Create size entry with human-readable comment
                    let mut size_item = toml_edit::value(size as i64);
                    if let Some(value) = size_item.as_value_mut() {
                        let formatted_comment = format_size_comment(size);
                        value.decor_mut().set_suffix(formatted_comment);
                    }
                    platform_table["size"] = size_item;

                    // Track detected bin paths
                    if let Some(ref bp) = bin_path {
                        detected_bin_paths.push(bp.clone());
                    }

                    // Set bin path if not explicitly provided and we detected one different from stub filename
                    if !explicit_platform_bins.contains_key(&platform)
                        && self.bin.is_none()
                        && let Some(detected_bin) = bin_path.as_ref()
                        && detected_bin != stub_filename
                    {
                        platform_table["bin"] = toml_edit::value(detected_bin);
                    }
                }
            }

            // Check if we should set a global bin
            let should_set_global_bin = if self.bin.is_none() && !detected_bin_paths.is_empty() {
                let first_bin = &detected_bin_paths[0];
                detected_bin_paths.iter().all(|b| b == first_bin)
            } else {
                false
            };

            if should_set_global_bin {
                let global_bin = detected_bin_paths[0].clone();
                // Remove platform-specific bin entries since we'll have a global one
                for platform_spec in &self.platform_url {
                    let (platform, _) = self.parse_platform_spec(platform_spec)?;
                    if let Some(platform_table) = platforms.get_mut(&platform)
                        && let Some(table) = platform_table.as_table_mut()
                        && !explicit_platform_bins.contains_key(&platform)
                    {
                        table.remove("bin");
                    }
                }
                // Now set the global bin if different from stub filename
                if global_bin != stub_filename {
                    doc["bin"] = toml_edit::value(&global_bin);
                }
            }
        }

        let toml_content = doc.to_string();

        // Check if we should use bootstrap format:
        // 1. If --bootstrap flag is explicitly set
        // 2. If existing file was a bootstrap stub (preserve format when appending)
        let use_bootstrap = self.bootstrap
            || existing_content
                .as_ref()
                .map(|c| is_bootstrap_stub(c))
                .unwrap_or(false);

        if use_bootstrap {
            self.wrap_with_bootstrap(&toml_content).await
        } else {
            let mut content = vec![
                "#!/usr/bin/env -S mise tool-stub".to_string(),
                "".to_string(),
            ];

            content.push(toml_content);

            Ok(content.join("\n"))
        }
    }

    async fn wrap_with_bootstrap(&self, toml_content: &str) -> Result<String> {
        // Fetch and verify install.sh (same approach as bootstrap.rs)
        // Use versioned URL if a specific version is requested
        let url = if let Some(v) = &self.bootstrap_version {
            format!("https://mise.jdx.dev/v{v}/install.sh")
        } else {
            "https://mise.jdx.dev/install.sh".to_string()
        };
        let install = HTTP.get_text(&url).await?;
        let install_sig = HTTP.get_text(format!("{url}.minisig")).await?;
        minisign::verify(&minisign::MISE_PUB_KEY, install.as_bytes(), &install_sig)?;
        let install = info::indent_by(install, "        ");

        // Store TOML in a comment block - mise tool-stub will parse this from the script
        let commented_toml = toml_content
            .lines()
            .map(|line| format!("# {line}"))
            .collect::<Vec<_>>()
            .join("\n");

        Ok(format!(
            r##"#!/usr/bin/env bash
set -eu

# MISE_TOOL_STUB:
{commented_toml}
# :MISE_TOOL_STUB

__mise_tool_stub_bootstrap() {{
    # Check if mise is on PATH first
    if command -v mise &>/dev/null; then
        MISE_BIN="$(command -v mise)"
        return
    fi

    # Fall back to ~/.local/bin/mise
    MISE_BIN="$HOME/.local/bin/mise"
    if [ -f "$MISE_BIN" ]; then
        return
    fi

    # Install mise to ~/.local/bin
    install() {{
        local initial_working_dir="$PWD"
{install}
        cd -- "$initial_working_dir"
    }}
    local MISE_INSTALL_HELP=0
    install
}}
__mise_tool_stub_bootstrap

exec "$MISE_BIN" tool-stub "$0" "$@"
"##
        ))
    }

    fn parse_platform_spec(&self, spec: &str) -> Result<(String, String)> {
        // Check if this is a URL first (auto-detect case)
        if spec.starts_with("http://") || spec.starts_with("https://") {
            // Format: url (auto-detect platform)
            let url = spec.to_string();

            if let Some(detected_platform) = detect_platform_from_url(&url) {
                let platform = detected_platform.to_platform_string();
                debug!("Auto-detected platform '{}' from URL: {}", platform, url);
                Ok((platform, url))
            } else {
                bail!(
                    "Could not auto-detect platform from URL: {}. Please specify explicitly using 'platform:url' format.",
                    url
                );
            }
        } else {
            // Format: platform:url
            let parts: Vec<&str> = spec.splitn(2, ':').collect();
            if parts.len() != 2 {
                bail!(
                    "Platform spec must be in format 'platform:url' or just 'url' (for auto-detection). Got: {}",
                    spec
                );
            }

            let platform = parts[0].to_string();
            let url = parts[1].to_string();
            Ok((platform, url))
        }
    }

    fn parse_platform_bin_spec(&self, spec: &str) -> Result<(String, String)> {
        let parts: Vec<&str> = spec.splitn(2, ':').collect();
        if parts.len() != 2 {
            bail!(
                "Platform bin spec must be in format 'platform:path', got: {}",
                spec
            );
        }

        let platform = parts[0].to_string();
        let bin_path = parts[1].to_string();

        Ok((platform, bin_path))
    }

    async fn analyze_url(
        &self,
        url: &str,
        mpr: &std::sync::Arc<crate::ui::multi_progress_report::MultiProgressReport>,
    ) -> Result<(String, u64, Option<String>)> {
        // Create a temporary directory for download and extraction
        let temp_dir = tempfile::tempdir()?;
        let filename = get_filename_from_url(url);
        let archive_path = temp_dir.path().join(&filename);

        // Create one progress reporter for the entire operation
        let pr = mpr.add(&format!("download {filename}"));

        // Download using mise's HTTP client
        HTTP.download_file(url, &archive_path, Some(pr.as_ref()))
            .await?;

        // Read the file to calculate checksum and size
        let bytes = file::read(&archive_path)?;
        let size = bytes.len() as u64;
        let checksum = self.checksum_algorithm.checksum(&bytes);

        // Detect binary path if this is an archive
        let format = ExtractionFormat::from_file_name(&filename);
        // Stubs for macOS downloads can be generated anywhere, but only macOS
        // can look inside a `.dmg` or `.pkg`.
        let can_unpack = cfg!(target_os = "macos") || !format.is_macos_package();
        let bin_path = if format.is_archive() && can_unpack {
            // Update progress message for extraction and reuse the same progress reporter
            pr.set_message(format!("extract {filename}"));
            match self
                .extract_and_find_binary(&archive_path, &temp_dir, &filename, pr.as_ref())
                .await
            {
                Ok(path) => {
                    pr.finish();
                    Some(path)
                }
                Err(_) => {
                    pr.finish();
                    None
                }
            }
        } else {
            // For single binary files, just use the tool name
            pr.finish();
            Some(self.get_tool_name())
        };

        Ok((checksum, size, bin_path))
    }

    async fn extract_and_find_binary(
        &self,
        archive_path: &std::path::Path,
        temp_dir: &tempfile::TempDir,
        _filename: &str,
        pr: &dyn SingleReport,
    ) -> Result<String> {
        // Try to extract and find executables
        let extracted_dir = temp_dir.path().join("extracted");
        std::fs::create_dir_all(&extracted_dir)?;

        // Try extraction using mise's built-in extraction logic (reuse the passed progress reporter)
        let format = ExtractionFormat::from_file_name(
            &archive_path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy(),
        );
        file::extract_archive(
            archive_path,
            &extracted_dir,
            format,
            &file::ExtractOptions {
                pr: Some(pr),
                ..Default::default()
            },
        )?;

        // Check if strip_components would be applied during actual installation
        let format =
            ExtractionFormat::from_file_name(&archive_path.file_name().unwrap().to_string_lossy());
        let will_strip = file::should_strip_components(archive_path, format)?;

        // Find executable files
        let executables = self.find_executables(&extracted_dir)?;
        if executables.is_empty() {
            bail!("No executable files found in archive");
        }

        // Look for exact filename match only
        let tool_name = self.get_tool_name();
        let selected_exe = self.find_exact_binary_match(&executables, &tool_name)?;

        // If strip_components will be applied, remove the first path component
        if will_strip {
            let path = std::path::Path::new(&selected_exe);
            if let Ok(stripped) = path.strip_prefix(path.components().next().unwrap()) {
                let stripped_str = stripped.to_string_lossy().to_string();
                // Don't return empty string if stripping removed everything
                if !stripped_str.is_empty() {
                    return Ok(stripped_str);
                }
            }
        }

        Ok(selected_exe)
    }

    fn find_executables(&self, dir: &std::path::Path) -> Result<Vec<String>> {
        let mut executables = Vec::new();

        for entry in walkdir::WalkDir::new(dir) {
            let entry = entry?;
            if entry.file_type().is_file() {
                let path = entry.path();
                if file::is_executable(path)
                    && let Ok(relative_path) = path.strip_prefix(dir)
                {
                    executables.push(relative_path.to_string_lossy().to_string());
                }
            }
        }

        Ok(executables)
    }

    fn find_exact_binary_match(&self, executables: &[String], tool_name: &str) -> Result<String> {
        if executables.is_empty() {
            bail!("No executable files found in archive");
        }

        // Look for exact filename matches (with or without extensions)
        for exe in executables {
            let path = std::path::Path::new(exe);
            if let Some(filename) = path.file_name().and_then(|f| f.to_str()) {
                // Check exact filename match
                if filename == tool_name {
                    return Ok(exe.clone());
                }
                // Check filename without extension
                if let Some(stem) = path.file_stem().and_then(|f| f.to_str())
                    && stem == tool_name
                {
                    return Ok(exe.clone());
                }
            }
        }

        // No exact match found, try to find the most likely binary
        let selected_exe = self.find_best_binary_match(executables, tool_name)?;
        Ok(selected_exe)
    }

    fn find_best_binary_match(&self, executables: &[String], tool_name: &str) -> Result<String> {
        // Strategy 1: Look for executables in common bin directories
        let bin_executables: Vec<_> = executables
            .iter()
            .filter(|exe| {
                let path = std::path::Path::new(exe);
                path.parent()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    .map(|n| n == "bin" || n == "sbin")
                    .unwrap_or(false)
            })
            .collect();

        // If there's exactly one executable in a bin directory, use it
        if bin_executables.len() == 1 {
            return Ok(bin_executables[0].clone());
        }

        // Strategy 2: Look for executables that contain the tool name
        let name_matches: Vec<_> = executables
            .iter()
            .filter(|exe| {
                let path = std::path::Path::new(exe);
                path.file_name()
                    .and_then(|f| f.to_str())
                    .map(|f| f.to_lowercase().contains(&tool_name.to_lowercase()))
                    .unwrap_or(false)
            })
            .collect();

        // If there's exactly one match containing the tool name, use it
        if name_matches.len() == 1 {
            return Ok(name_matches[0].clone());
        }

        // Strategy 3: If there's only one executable total, use it
        if executables.len() == 1 {
            return Ok(executables[0].clone());
        }

        // No good match found, provide helpful error message
        let mut exe_list = executables.to_vec();
        exe_list.sort();

        bail!(
            "Could not determine which executable to use for '{}'. Available executables:\n  {}\n\nUse --bin to specify the correct binary path.",
            tool_name,
            exe_list.join("\n  ")
        );
    }

    async fn lock_stub(&self) -> Result<(String, Option<SidecarLock>)> {
        if !self.output.exists() {
            bail!(
                "Tool stub file does not exist: {}",
                display_path(&self.output)
            );
        }
        if !Settings::get().lockfile_enabled() {
            bail!(
                "--lock records lock data in mise.lock, but lockfiles are disabled (`lockfile = false`)"
            );
        }
        // The stub a link leads to is resolved once, and that file is the one whose owners
        // are trust-checked, that is read and that is rewritten: a link to a project's stub
        // (say on PATH) is not a file of the directory the link sits in, and a link that
        // changes during the run must not swap in another project's file. The name the stub
        // was given still names its tool, as in a run.
        let real_stub = dunce::canonicalize(&self.output)?;
        let Some((config_path, monorepo_root)) = lockfile::tool_stub_config(&real_stub) else {
            bail!(
                "no project config found above {}\n\
                hint: a stub's lock data lives in its project's mise.lock; add a mise.toml in the stub's project",
                display_path(&self.output)
            );
        };
        let (lockfile_path, _) =
            lockfile::lockfile_path_for_config(&config_path, monorepo_root.as_deref());

        // A stub sets tool options, which a config file may only do once it is trusted.
        // Running a stub stands in for that, but locking one does not run it, so the rules
        // for the stubs `mise lock` reads apply: the config whose lockfile is written is
        // trusted before the stub is read, with every other config that writes that lockfile
        // (such as a shared monorepo root's), in paranoid mode the stub is too, and safe mode
        // applies no stub's options.
        for owner in lockfile::tool_stub_lockfile_owners(&config_path, monorepo_root.as_deref()) {
            trust_check(&owner)?;
        }
        let paranoid = Settings::get().paranoid.config();
        if paranoid {
            trust_check(&real_stub)?;
        }
        let content = file::read_config_to_string(&real_stub)?;
        // The check above hashed the stub as it was then. The text used is this read, so that
        // is the text whose trust counts.
        if paranoid && !Settings::safe_mode() && !is_path_trusted_for_content(&real_stub, &content)
        {
            bail!(
                "tool stub {} changed after its trust was checked; nothing was written\n\
                hint: review the stub, then run `mise trust {}` and the command again",
                display_path(&real_stub),
                display_path(&real_stub)
            );
        }
        let mut stub = ToolStubFile::from_content(&self.output, content.clone())?;
        // A stub without `tool` or `bin` takes them from its file name. A run through the link
        // names them after the link, but the lock data is recorded for the target, which its
        // Windows launcher, a run of the target and `mise lock` all name after the target, so
        // no one lock fits both. A top-level `bin` taken from the file name does not matter
        // when every platform the stub downloads for names its own.
        let as_target = ToolStubFile::from_content(&real_stub, content.clone())?;
        if stub.tool_name != as_target.tool_name
            || (stub.bin != as_target.bin && !as_target.sets_bin_for_every_platform())
        {
            bail!(
                "cannot lock tool stub {} through a link: the stub takes its tool or bin from its file name, and {} is named differently\n\
                hint: lock {} itself, or set `tool` and `bin` in the stub",
                display_path(&self.output),
                display_path(&real_stub),
                display_path(&real_stub)
            );
        }
        if Settings::safe_mode() && stub.has_tool_options() {
            bail!(
                "cannot lock tool stub {} in safe mode: its tool options apply only outside safe mode\n\
                hint: run the command without MISE_SAFE",
                display_path(&self.output)
            );
        }
        let config = Config::get().await?;

        // Allow --version to override the version in the stub for bumping
        if self.version != "latest" {
            stub.version = self.version.clone();
        }

        // Create tool request and resolve version
        let request = stub.to_tool_request(&self.output)?;
        let backend = request.ba().backend()?;
        let resolve_opts = ResolveOptions {
            use_locked_version: false,
            ..Default::default()
        };
        let tv = ToolVersion::resolve(&config, request, &resolve_opts).await?;

        // Resolve lock info for each target platform (including variants)
        let mut lock_platforms: BTreeMap<String, PlatformInfo> = BTreeMap::new();
        let mut lock_targets = vec![PlatformTarget::from_current()];
        for p in lockfile::determine_existing_platforms(&lockfile_path)? {
            for platform in backend.platform_variants_for(&tv, &p) {
                let target = PlatformTarget::new(platform);
                lock_targets.push(target.clone());
                match backend.resolve_lock_info(&tv, &target).await {
                    Ok(info) if info.url.is_some() => {
                        lock_platforms.insert(target.to_key(), info);
                    }
                    _ => {} // Skip platforms without lock info
                }
            }
        }

        // Like a mise.toml request, the stub keeps its version request and
        // mise.lock records the resolution. The text rewritten is the text checked above.
        let toml_content = extract_toml_from_stub(&content);
        let mut doc = toml_content.parse::<DocumentMut>()?;
        if self.version != "latest" {
            doc["version"] = toml_edit::value(&self.version);
        }
        // Lock data only lives in mise.lock.
        doc.remove("lock");
        let toml_content = doc.to_string();
        let checked_content = content;
        let content = format!("#!/usr/bin/env -S mise tool-stub\n\n{toml_content}");
        let sidecar = SidecarLock {
            stub_path: real_stub,
            checked_content,
            lockfile_path,
            tv,
            targets: lock_targets,
            platforms: lock_platforms,
        };
        Ok((content, Some(sidecar)))
    }

    async fn fetch_checksums(&self) -> Result<String> {
        // Read the existing stub file
        if !self.output.exists() {
            bail!(
                "Tool stub file does not exist: {}",
                display_path(&self.output)
            );
        }

        let content = file::read_to_string(&self.output)?;
        let toml_content = extract_toml_from_stub(&content);
        let mut doc = toml_content.parse::<DocumentMut>()?;
        let mpr = MultiProgressReport::get();

        // Process top-level URL if present
        if let Some(url) = doc.get("url").and_then(|v| v.as_str()) {
            // Only fetch if checksum is missing
            if doc.get("checksum").is_none() {
                let (checksum, size, _) = self.analyze_url(url, &mpr).await?;
                doc["checksum"] = toml_edit::value(&checksum);

                // Create size entry with human-readable comment
                let mut size_item = toml_edit::value(size as i64);
                if let Some(value) = size_item.as_value_mut() {
                    let formatted_comment = format_size_comment(size);
                    value.decor_mut().set_suffix(formatted_comment);
                }
                doc["size"] = size_item;
            }
        }

        // Process platform-specific URLs
        if let Some(platforms) = doc.get_mut("platforms").and_then(|p| p.as_table_mut()) {
            for (platform_name, platform_value) in platforms.iter_mut() {
                if let Some(platform_table) = platform_value.as_table_mut()
                    && let Some(url) = platform_table.get("url").and_then(|v| v.as_str())
                {
                    // Only fetch if checksum is missing for this platform
                    if platform_table.get("checksum").is_none() {
                        match self.analyze_url(url, &mpr).await {
                            Ok((checksum, size, _)) => {
                                platform_table["checksum"] = toml_edit::value(&checksum);

                                // Create size entry with human-readable comment
                                let mut size_item = toml_edit::value(size as i64);
                                if let Some(value) = size_item.as_value_mut() {
                                    let formatted_comment = format_size_comment(size);
                                    value.decor_mut().set_suffix(formatted_comment);
                                }
                                platform_table["size"] = size_item;
                            }
                            Err(e) => {
                                // Log error but continue with other platforms
                                eprintln!(
                                    "Warning: Failed to fetch checksum for platform '{platform_name}': {e}"
                                );
                            }
                        }
                    }
                }
            }
        }

        let toml_content = doc.to_string();

        // Check if original was a bootstrap stub and preserve that format
        if is_bootstrap_stub(&content) {
            self.wrap_with_bootstrap(&toml_content).await
        } else {
            let mut output = vec![
                "#!/usr/bin/env -S mise tool-stub".to_string(),
                "".to_string(),
            ];

            output.push(toml_content);

            Ok(output.join("\n"))
        }
    }
}

/// A stub's resolved lock data bound for its project's mise.lock.
struct SidecarLock {
    /// The stub file that was trust-checked and read, its links resolved once. It is the
    /// one rewritten and recorded, so a link that changes during the run cannot swap in
    /// another project's file.
    stub_path: PathBuf,
    /// The text of `stub_path` that was trust-checked and read, and that the rewrite is
    /// made from.
    checked_content: String,
    lockfile_path: PathBuf,
    tv: ToolVersion,
    /// Every platform variant locked, including the current host and those
    /// the backend returned no URL for.
    targets: Vec<PlatformTarget>,
    platforms: BTreeMap<String, PlatformInfo>,
}

/// Fails when the stub at `path` no longer holds `checked`, the text `--lock` read before it
/// resolved the version and platforms. Writing then would silently drop an edit saved during
/// that wait, and would record lock data for text that was never checked.
fn ensure_unchanged(path: &Path, checked: &str) -> Result<()> {
    if file::read_config_to_string(path)? != checked {
        bail!(
            "tool stub {} changed while it was being locked; nothing was written\n\
            hint: run the command again",
            display_path(path)
        );
    }
    Ok(())
}

/// Runs `write` with the lock every writer of `lockfile` takes held, once the stub at `stub`
/// still holds `checked`.
///
/// The lock is taken before the check and held until `write` has rewritten the stub: another
/// `--lock` of this project rewrites its stub under the same lock, and a stub it rewrites while
/// this run waits has to fail the check, not be overwritten with the text read before. `write`
/// must not take the lock itself, as a second lock of the file in this process would wait on
/// the first.
fn with_unchanged_stub<T>(
    lockfile: &Path,
    stub: &Path,
    checked: &str,
    write: impl FnOnce(&GuardedLockfile<'_>) -> Result<T>,
) -> Result<T> {
    let guard = GuardedLockfile::lock(lockfile, None)?;
    ensure_unchanged(stub, checked)?;
    write(&guard)
}

impl SidecarLock {
    /// Records the lock data, called through [`with_unchanged_stub`], which holds the lock.
    fn write(&self, guard: &GuardedLockfile<'_>) -> Result<()> {
        let stub = &self.stub_path;
        let mut lockfile = guard.read()?;
        let tv = &self.tv;
        let short = &tv.ba().short;
        let backend_full = tv.ba().stored_full();
        let backend = tv.backend()?;
        // Options can differ per platform, and `mise lock` files each
        // platform's data under its own options, so do the same here.
        for target in &self.targets {
            let options = backend.lockfile_options(&tv.request, target)?;
            let info = self.platforms.get(&target.to_key()).cloned();
            // An empty info still creates the entry, so a backend without
            // URL locking pins the version.
            lockfile.set_platform_info(
                short,
                &tv.version,
                Some(&backend_full),
                &options,
                &target.to_key(),
                info.unwrap_or_default(),
            );
            lockfile.bind_request(short, &tv.request.version(), &tv.version, &options);
        }
        lockfile.add_tool_stub(&self.lockfile_path, stub)?;
        guard.write(&lockfile)
    }
}

/// Check if content is a bootstrap stub
fn is_bootstrap_stub(content: &str) -> bool {
    content.contains("# MISE_TOOL_STUB:") && content.contains("# :MISE_TOOL_STUB")
}

fn format_size_comment(bytes: u64) -> String {
    format!(" # {}", ByteSize::b(bytes).display().iec())
}

/// Extract TOML content from a stub file (handles both regular and bootstrap stubs)
fn extract_toml_from_stub(content: &str) -> String {
    // Check if this is a bootstrap stub by looking for comment markers
    if is_bootstrap_stub(content) {
        // Bootstrap stub: extract TOML between comment markers
        let start_marker = "# MISE_TOOL_STUB:";
        let end_marker = "# :MISE_TOOL_STUB";

        if let (Some(start_pos), Some(end_pos)) =
            (content.find(start_marker), content.find(end_marker))
            && start_pos < end_pos
        {
            let between = &content[start_pos + start_marker.len()..end_pos];
            return between
                .lines()
                .map(|line| line.strip_prefix("# ").unwrap_or(line))
                .collect::<Vec<_>>()
                .join("\n")
                .trim()
                .to_string();
        }
        String::new()
    } else {
        // Regular stub: skip shebang and comments at the start
        content
            .lines()
            .skip_while(|line| line.starts_with('#') || line.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// The Windows launcher written beside an eligible stub.
///
/// `%~dpn0` is the launcher's own drive+path+name with the extension dropped, which is exactly the
/// stub sitting next to it — so the stub's name never has to be interpolated in. That matters
/// beyond tidiness: a name containing `%` would otherwise be expanded by `cmd.exe` as an
/// environment variable and hand `mise tool-stub` the wrong path.
///
/// `mise` comes off PATH, the same assumption the shebang already makes. Argument handling and the
/// exit code are [`super::windows_launcher_body`]'s job — `%*` alone does not carry an argument
/// containing `& ^ | " < >`, because cmd parses its command line before the batch file runs.
///
/// Cleanup does not compare against this string: [`super::is_generated_launcher`] recognises a
/// launcher by its marker and shape, so one written by an older mise is still removed, and a
/// hand-written `.cmd` still never is.
static WINDOWS_LAUNCHER: LazyLock<String> =
    LazyLock::new(|| super::windows_launcher_body("mise tool-stub \"%~dpn0\""));

/// Whether a stub warrants a Windows `.cmd` launcher.
///
/// Judged from the stub itself rather than the host OS — see [`ToolStub::write_windows_launcher`]
/// for why. A stub earns one unless its author ruled Windows out:
///
/// - lists a `[platforms.*]` table with a windows entry → yes
/// - lists `[platforms.*]` tables but none for windows → no, this tool does not ship for Windows
/// - lists an `os` selector that excludes Windows → no, regardless of backend support
/// - lists no platforms at all (`tool = "python"`, or a bare `url`) → yes, nothing was ruled out
///
/// The stub's *name* is judged separately, by [`super::windows_launcher_path`].
fn wants_windows_launcher(stub_content: &str) -> bool {
    // Via the same extractor the rest of this file uses, so a --bootstrap stub (TOML embedded in a
    // bash wrapper) is read correctly rather than failing to parse and falling through.
    let Ok(doc) = extract_toml_from_stub(stub_content).parse::<DocumentMut>() else {
        // Unparseable stubs are the generator's problem, not this function's; err towards the
        // launcher so a Windows user is not silently left without one.
        return true;
    };
    if let Some(os) = doc.get("os").and_then(|os| os.as_array())
        && !os.iter().filter_map(|entry| entry.as_str()).any(|entry| {
            let os = entry.split_once('/').map_or(entry, |(os, _)| os);
            crate::platform::normalize_os(os) == "windows"
        })
    {
        return false;
    }
    let Some(platforms) = doc.get("platforms").and_then(|p| p.as_table_like()) else {
        return true;
    };
    if platforms.is_empty() {
        return true;
    }
    // Parsed rather than prefix-matched: `windows-arm64` counts, and a future qualifier such as
    // `windows-x64-msvc` keeps counting.
    platforms
        .iter()
        .filter_map(|(key, _)| Platform::parse(key).ok())
        .any(|p| p.os == "windows")
}

#[cfg(test)]
mod tests {
    use super::{ChecksumAlgorithm, ensure_unchanged, with_unchanged_stub};

    /// A run that waits for the lockfile lock checks the stub after it has the lock, so a
    /// stub another `--lock` rewrote while it waited is not overwritten with older text.
    #[test]
    fn a_stub_rewritten_while_the_lock_is_awaited_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let lockfile = dir.path().join("mise.lock");
        let stub = dir.path().join("t");
        std::fs::write(&stub, "version = \"1\"\n").unwrap();

        let target = crate::lockfile::transaction::write_target(&lockfile).unwrap();
        let held = crate::lock_file::LockFile::new(&target).lock().unwrap();
        let (started, waiting) = std::sync::mpsc::channel();
        let run = {
            let (lockfile, stub) = (lockfile.clone(), stub.clone());
            std::thread::spawn(move || {
                started.send(()).unwrap();
                with_unchanged_stub(&lockfile, &stub, "version = \"1\"\n", |_| {
                    std::fs::write(&stub, "version = \"1\"\n# rewritten from the old text\n")?;
                    Ok(())
                })
            })
        };
        waiting.recv().unwrap();
        // Give the run time to reach the lock, where a check made before it would pass.
        std::thread::sleep(std::time::Duration::from_millis(200));
        std::fs::write(&stub, "version = \"2\"\n").unwrap();
        drop(held);

        let err = run.join().unwrap().unwrap_err();
        assert!(
            err.to_string()
                .contains("changed while it was being locked")
        );
        assert_eq!(std::fs::read_to_string(&stub).unwrap(), "version = \"2\"\n");
    }

    #[test]
    fn a_stub_edited_while_it_is_locked_is_not_rewritten() {
        let dir = tempfile::tempdir().unwrap();
        let stub = dir.path().join("t");
        std::fs::write(&stub, "version = \"1\"\n").unwrap();
        ensure_unchanged(&stub, "version = \"1\"\n").unwrap();

        std::fs::write(&stub, "version = \"2\"\n").unwrap();
        let err = ensure_unchanged(&stub, "version = \"1\"\n").unwrap_err();
        assert!(
            err.to_string()
                .contains("changed while it was being locked")
        );
    }

    /// The recheck runs with the lockfile lock held, so a pipe put at the stub's path must
    /// fail it at once instead of holding the lock while it waits for a writer.
    #[cfg(unix)]
    #[test]
    fn a_pipe_in_place_of_the_stub_fails_the_check_without_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let stub = dir.path().join("t");
        nix::unistd::mkfifo(
            &stub,
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )
        .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(ensure_unchanged(&stub, "version = \"1\"\n").is_err());
        });
        let failed = rx
            .recv_timeout(std::time::Duration::from_millis(500))
            .expect("checking the stub blocked on a pipe");
        assert!(failed);
    }

    /// Clearing a stale launcher runs with the lockfile lock held under `--lock`, so a pipe at
    /// the launcher's path must be skipped at once, and left alone, rather than waited on.
    #[cfg(unix)]
    #[test]
    fn a_pipe_in_place_of_an_old_launcher_is_skipped_without_waiting() {
        use std::os::unix::fs::FileTypeExt;
        let dir = tempfile::tempdir().unwrap();
        let stub = dir.path().join("t");
        let launcher = dir.path().join("t.cmd");
        nix::unistd::mkfifo(
            &launcher,
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )
        .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let written = super::ToolStub::write_windows_launcher(
                &stub,
                "os = [\"linux\"]\ntool = \"python\"\n",
            );
            let _ = tx.send(written.map_err(|e| e.to_string()));
        });
        let written = rx
            .recv_timeout(std::time::Duration::from_millis(500))
            .expect("clearing the old launcher blocked on a pipe");
        assert_eq!(written.unwrap(), None);
        assert!(
            std::fs::symlink_metadata(&launcher)
                .unwrap()
                .file_type()
                .is_fifo()
        );
    }

    #[test]
    fn checksum_algorithm_formats_blake3() {
        assert_eq!(
            ChecksumAlgorithm::Blake3.checksum(b""),
            "blake3:af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262"
        );
    }

    #[test]
    fn checksum_algorithm_formats_sha256() {
        assert_eq!(
            ChecksumAlgorithm::Sha256.checksum(b""),
            "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }
}

#[cfg(test)]
mod windows_launcher_tests {
    use super::*;

    #[test]
    fn a_stub_that_ships_for_windows_gets_a_launcher() {
        let stub = r#"
[platforms.linux-x64]
url = "https://example.com/tool-linux.tar.gz"

[platforms.windows-x64]
url = "https://example.com/tool-windows.zip"
bin = "tool.exe"
"#;
        assert!(wants_windows_launcher(stub));

        // arm64-only windows counts too — this is why the check parses the platform instead of
        // looking for the string "windows-x64"
        let arm_only = r#"
[platforms.windows-arm64]
url = "https://example.com/tool-windows-arm64.zip"
"#;
        assert!(wants_windows_launcher(arm_only));
    }

    #[test]
    fn a_stub_with_no_windows_platform_does_not() {
        let stub = r#"
[platforms.linux-x64]
url = "https://example.com/tool-linux.tar.gz"

[platforms.macos-arm64]
url = "https://example.com/tool-macos.tar.gz"
"#;
        assert!(!wants_windows_launcher(stub));
    }

    #[test]
    fn a_stub_with_an_os_selector_that_excludes_windows_does_not() {
        assert!(!wants_windows_launcher(
            "tool = \"github:jdx/tiny\"\nos = [\"linux\", \"macos/arm64\"]\n"
        ));
    }

    #[test]
    fn a_stub_with_a_windows_os_selector_gets_a_launcher() {
        for os in ["windows", "win/amd64"] {
            let stub = format!("tool = \"github:example/tool\"\nos = [\"{os}\"]\n");
            assert!(wants_windows_launcher(&stub), "{os}");
        }
    }

    #[test]
    fn a_windows_os_selector_does_not_bypass_platform_tables() {
        let stub = r#"
os = ["windows"]

[platforms.linux-x64]
url = "https://example.com/tool-linux.tar.gz"
"#;
        assert!(!wants_windows_launcher(stub));
    }

    #[test]
    fn a_stub_that_names_no_platforms_gets_one() {
        // nothing was ruled out, and these run anywhere mise does
        assert!(wants_windows_launcher(
            "version = \"1.0.0\"\ntool = \"python\"\n"
        ));
        assert!(wants_windows_launcher(
            "url = \"https://example.com/thing.tar.gz\"\n"
        ));
    }

    // The executable-extension guard lives in `super::windows_launcher_path` now, and is tested
    // there — both stub kinds share it.
}
