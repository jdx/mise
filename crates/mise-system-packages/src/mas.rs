use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use async_trait::async_trait;
use jdx_err::{Result as EyreResult, bail, err};
use serde_json::Value;
use tokio::sync::OnceCell;

use super::host;
use super::{InstallOpts, PackageRequest, PackageState, PackageStatus, SystemPackageManager};
use jdx_err::Result;

/// Mac App Store apps via the `mas` CLI.
pub(crate) struct MasManager {
    bin: OnceCell<PathBuf>,
}

impl MasManager {
    pub(crate) fn new() -> Self {
        Self {
            bin: OnceCell::new(),
        }
    }

    async fn bin(&self) -> Result<&PathBuf> {
        if !cfg!(target_os = "macos") {
            bail!("only available on macos");
        }
        self.bin
            .get_or_try_init(|| async {
                host::tool_bin("mas")
                    .await?
                    .ok_or_else(|| err!("mas not found"))
            })
            .await
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct InstalledApp {
    adam_id: Option<String>,
    bundle_id: Option<String>,
    name: Option<String>,
    version: String,
}

fn value_string(value: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        let value = value.get(*key)?;
        match value {
            Value::String(s) if !s.is_empty() => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        }
    })
}

fn parse_mas_json_value(value: &Value) -> Option<InstalledApp> {
    let adam_id = value_string(
        value,
        &[
            "adamID", "adamId", "adam_id", "appID", "appId", "app_id", "id", "trackID", "trackId",
        ],
    );
    let bundle_id = value_string(
        value,
        &[
            "bundleID",
            "bundleId",
            "bundle_id",
            "bundleIdentifier",
            "bundle_identifier",
        ],
    );
    let name = value_string(value, &["name", "displayName"]);
    let version = value_string(
        value,
        &[
            "version",
            "currentVersion",
            "current_version",
            "versionString",
        ],
    )?;
    Some(InstalledApp {
        adam_id,
        bundle_id,
        name,
        version,
    })
}

fn parse_mas_json(output: &str) -> EyreResult<Vec<InstalledApp>> {
    let output = output.trim();
    if output.is_empty() {
        return Ok(vec![]);
    }
    if let Ok(Value::Array(values)) = serde_json::from_str::<Value>(output) {
        let apps: Vec<_> = values.iter().filter_map(parse_mas_json_value).collect();
        if apps.is_empty() && !values.is_empty() {
            bail!("mas list --json returned no parseable app objects");
        }
        return Ok(apps);
    }
    let mut apps = vec![];
    for line in output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
    {
        let value = serde_json::from_str::<Value>(line)
            .map_err(|err| err!("mas list --json returned invalid JSON: {err}"))?;
        match parse_mas_json_value(&value) {
            Some(app) => apps.push(app),
            None => bail!("mas list --json returned an app object without an ID and version"),
        }
    }
    Ok(apps)
}

fn parse_mas_text(output: &str) -> Vec<InstalledApp> {
    output
        .lines()
        .filter_map(|line| {
            let (adam_id, rest) = line.trim().split_once(char::is_whitespace)?;
            if !adam_id.chars().all(|c| c.is_ascii_digit()) {
                return None;
            }
            let (name, version) = rest.trim_end().rsplit_once('(')?;
            let (name, version) = (name.trim(), version.strip_suffix(')')?.trim());
            if version.is_empty() {
                return None;
            }
            Some(InstalledApp {
                adam_id: Some(adam_id.to_string()),
                bundle_id: None,
                name: (!name.is_empty()).then(|| name.to_string()),
                version: version.to_string(),
            })
        })
        .collect()
}

/// `mas list` reads Spotlight, so it comes back empty while the index is being
/// rebuilt. An App Store receipt on disk means that empty list is wrong, and
/// treating it as "nothing installed" would reinstall every app. Apps moved into
/// a folder (/Applications/Development/Xcode.app) are found one level down.
fn app_store_receipts_present(dir: &Path) -> bool {
    receipts_present(dir, 1)
}

fn receipts_present(dir: &Path, folders_left: u8) -> bool {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .any(|entry| {
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "app") {
                path.join("Contents/_MASReceipt/receipt").is_file()
            } else {
                // is_dir follows symlinks, so a linked folder is searched too;
                // the depth limit keeps a link loop from recursing.
                folders_left > 0 && path.is_dir() && receipts_present(&path, folders_left - 1)
            }
        })
}

fn statuses_from_apps(apps: &[InstalledApp], requests: &[PackageRequest]) -> Vec<PackageStatus> {
    let mut installed: HashMap<&str, &InstalledApp> = HashMap::new();
    for app in apps {
        if let Some(adam_id) = &app.adam_id {
            installed.insert(adam_id, app);
        }
        if let Some(bundle_id) = &app.bundle_id {
            installed.insert(bundle_id, app);
        }
    }
    requests
        .iter()
        .map(|req| {
            let app = installed.get(req.name.as_str());
            let state = match app.map(|app| &app.version) {
                Some(version) => match &req.version {
                    Some(requested) if version != requested => PackageState::VersionMismatch {
                        installed: version.clone(),
                    },
                    _ => PackageState::Installed {
                        version: version.clone(),
                    },
                },
                None => PackageState::Missing,
            };
            PackageStatus {
                request: req.clone(),
                state,
                display_name: app.and_then(|app| app.name.clone()),
            }
        })
        .collect()
}

async fn mas_list(mas: &Path) -> Result<Vec<InstalledApp>> {
    debug!("$ mas list --json");
    let json_output = tokio::process::Command::new(mas)
        .args(["list", "--json"])
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await?;
    let json_err = if json_output.status.success() {
        let stdout = String::from_utf8_lossy(&json_output.stdout);
        match parse_mas_json(&stdout) {
            Ok(apps) => return Ok(apps),
            Err(err) => {
                debug!("mas list --json parse failed: {err}");
                Some(err.to_string())
            }
        }
    } else {
        None
    };

    debug!("$ mas list");
    let text_output = tokio::process::Command::new(mas)
        .arg("list")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await?;
    if !text_output.status.success() {
        let json_stderr = String::from_utf8_lossy(&json_output.stderr);
        let text_stderr = String::from_utf8_lossy(&text_output.stderr);
        bail!(
            "mas list failed: {}",
            if text_stderr.trim().is_empty() {
                json_err.as_deref().unwrap_or_else(|| json_stderr.trim())
            } else {
                text_stderr.trim()
            }
        );
    }
    let stdout = String::from_utf8_lossy(&text_output.stdout);
    Ok(parse_mas_text(&stdout))
}

#[async_trait(?Send)]
impl SystemPackageManager for MasManager {
    fn name(&self) -> &str {
        "mas"
    }

    fn is_available(&self) -> bool {
        cfg!(target_os = "macos") && mise_util::file::which_non_pristine("mas").is_some()
    }

    fn unavailable_reason(&self) -> String {
        if cfg!(target_os = "macos") {
            "mas not found".to_string()
        } else {
            "only available on macos".to_string()
        }
    }

    async fn unavailable_reason_async(&self) -> Option<String> {
        self.bin().await.err().map(|err| format!("{err:#}"))
    }

    fn supports_version_pins(&self) -> bool {
        false
    }

    async fn installed(&self, pkgs: &[PackageRequest]) -> Result<Vec<PackageStatus>> {
        let apps = mas_list(self.bin().await?).await?;
        if apps.is_empty()
            && !pkgs.is_empty()
            && app_store_receipts_present(Path::new("/Applications"))
        {
            bail!(
                "mas list found no apps, but /Applications has App Store apps; \
                 Spotlight is probably still indexing (after a macOS update, say). \
                 Try again once `mas list` shows the installed apps"
            );
        }
        Ok(statuses_from_apps(&apps, pkgs))
    }

    async fn install(&self, pkgs: &[PackageRequest], opts: &InstallOpts) -> Result<()> {
        if let Some(p) = pkgs.iter().find(|p| p.version.is_some()) {
            bail!("mas cannot install a pinned version ('{p}')");
        }
        if let Some(p) = pkgs.iter().find(|p| !is_adam_id(&p.name)) {
            bail!("mas install requires a numeric ADAM ID ('{p}'); use `mas search` to find it");
        }
        let mut args = vec!["install".to_string()];
        args.extend(pkgs.iter().map(|p| p.name.clone()));
        if opts.dry_run {
            miseprintln!("mas {}", args.join(" "));
            return Ok(());
        }
        debug!("$ mas {}", args.join(" "));
        let output = tokio::process::Command::new(self.bin().await?)
            .args(&args)
            .stdin(Stdio::null())
            .output()
            .await?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!("mas install failed: {}", stderr.trim());
        }
        Ok(())
    }

    async fn upgrade(&self, pkgs: &[PackageRequest], opts: &InstallOpts) -> Result<()> {
        if let Some(p) = pkgs.iter().find(|p| !is_adam_id(&p.name)) {
            bail!("mas upgrade requires a numeric ADAM ID ('{p}'); use `mas search` to find it");
        }
        let mut args = vec!["upgrade".to_string()];
        args.extend(pkgs.iter().map(|p| p.name.clone()));
        if opts.dry_run {
            miseprintln!("mas {}", args.join(" "));
            return Ok(());
        }
        debug!("$ mas {}", args.join(" "));
        let output = tokio::process::Command::new(self.bin().await?)
            .args(&args)
            .stdin(Stdio::null())
            .output()
            .await?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!("mas upgrade failed: {}", stderr.trim());
        }
        Ok(())
    }
}

pub fn is_adam_id(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_digit())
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
    fn app_store_receipts_present_needs_a_receipt_file() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!app_store_receipts_present(dir.path()));
        assert!(!app_store_receipts_present(&dir.path().join("missing")));
        std::fs::create_dir_all(dir.path().join("Plain.app/Contents")).unwrap();
        assert!(!app_store_receipts_present(dir.path()));
        let receipt = dir.path().join("Store.app/Contents/_MASReceipt");
        std::fs::create_dir_all(&receipt).unwrap();
        std::fs::write(receipt.join("receipt"), b"").unwrap();
        assert!(app_store_receipts_present(dir.path()));

        // An app moved into a folder still counts; two folders down does not.
        let nested = tempfile::tempdir().unwrap();
        let receipt = nested
            .path()
            .join("Development/Xcode.app/Contents/_MASReceipt");
        std::fs::create_dir_all(&receipt).unwrap();
        std::fs::write(receipt.join("receipt"), b"").unwrap();
        assert!(app_store_receipts_present(nested.path()));
        let deep = tempfile::tempdir().unwrap();
        let receipt = deep.path().join("A/B/Xcode.app/Contents/_MASReceipt");
        std::fs::create_dir_all(&receipt).unwrap();
        std::fs::write(receipt.join("receipt"), b"").unwrap();
        assert!(!app_store_receipts_present(deep.path()));

        // A folder linked into place is searched like a real one.
        #[cfg(unix)]
        {
            let linked = tempfile::tempdir().unwrap();
            std::os::unix::fs::symlink(
                nested.path().join("Development"),
                linked.path().join("Dev"),
            )
            .unwrap();
            assert!(app_store_receipts_present(linked.path()));
        }
    }

    #[test]
    fn test_parse_mas_json_lines() {
        let apps = parse_mas_json(
            r#"{"adamID":497799835,"bundleID":"com.apple.dt.Xcode","name":"Xcode","version":"16.2"}
{"adamID":"409203825","bundleID":"com.apple.Numbers","version":"14.4"}"#,
        )
        .unwrap();
        assert_eq!(apps.len(), 2);
        let statuses = statuses_from_apps(
            &apps,
            &[
                req("497799835", None),
                req("com.apple.Numbers", None),
                req("missing", None),
                req("com.apple.dt.Xcode", Some("15.0")),
            ],
        );
        assert_eq!(
            statuses[0].state,
            PackageState::Installed {
                version: "16.2".to_string()
            }
        );
        assert_eq!(
            statuses[1].state,
            PackageState::Installed {
                version: "14.4".to_string()
            }
        );
        assert_eq!(statuses[0].display_name.as_deref(), Some("Xcode"));
        assert_eq!(statuses[1].display_name, None);
        assert_eq!(statuses[2].state, PackageState::Missing);
        assert_eq!(statuses[2].display_name, None);
        assert_eq!(
            statuses[3].state,
            PackageState::VersionMismatch {
                installed: "16.2".to_string()
            }
        );
    }

    #[test]
    fn test_parse_mas_json_array() {
        let apps = parse_mas_json(
            r#"[{"id":497799835,"bundleIdentifier":"com.apple.dt.Xcode","displayName":"Xcode","version":"16.2"}]"#,
        )
        .unwrap();
        assert_eq!(
            apps,
            vec![InstalledApp {
                adam_id: Some("497799835".to_string()),
                bundle_id: Some("com.apple.dt.Xcode".to_string()),
                name: Some("Xcode".to_string()),
                version: "16.2".to_string()
            }]
        );
    }

    #[test]
    fn test_parse_mas_text() {
        let apps = parse_mas_text(
            "1056643111  Clocker     (26.17)\n 775737590  iA Writer   (8.0.8)\n409203825 (14.4)\n",
        );
        assert_eq!(
            apps,
            vec![
                InstalledApp {
                    adam_id: Some("1056643111".to_string()),
                    bundle_id: None,
                    name: Some("Clocker".to_string()),
                    version: "26.17".to_string()
                },
                InstalledApp {
                    adam_id: Some("775737590".to_string()),
                    bundle_id: None,
                    name: Some("iA Writer".to_string()),
                    version: "8.0.8".to_string()
                },
                InstalledApp {
                    adam_id: Some("409203825".to_string()),
                    bundle_id: None,
                    name: None,
                    version: "14.4".to_string()
                },
            ]
        );
    }

    #[test]
    fn test_parse_mas_json_rejects_invalid_json() {
        assert!(parse_mas_json("not json").is_err());
        assert!(parse_mas_json(r#"[{"adamID":497799835}]"#).is_err());
    }

    #[test]
    fn test_is_adam_id() {
        assert!(is_adam_id("497799835"));
        assert!(!is_adam_id(""));
        assert!(!is_adam_id("com.apple.dt.Xcode"));
    }
}
