use super::*;
use mise_brew_metadata::cask::{CaskConflicts, CaskDependencies, CaskUrlSpecs};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::sync::Mutex;

use mise_util::testing::EnvVarGuard;

static ENV_LOCK: Mutex<()> = Mutex::new(());

struct BrewPrefixGuard {
    previous: Option<String>,
}

impl BrewPrefixGuard {
    fn set(prefix: &Path) -> Self {
        let previous = mise_util::env::var("MISE_SYSTEM_BREW_PREFIX").ok();
        mise_util::env::set_var("MISE_SYSTEM_BREW_PREFIX", prefix);
        Self { previous }
    }
}

impl Drop for BrewPrefixGuard {
    fn drop(&mut self) {
        match &self.previous {
            Some(previous) => mise_util::env::set_var("MISE_SYSTEM_BREW_PREFIX", previous),
            None => mise_util::env::remove_var("MISE_SYSTEM_BREW_PREFIX"),
        }
    }
}

/// A temporary directory whose ancestors pass `ensure_trusted_appdir`'s
/// trust checks.
///
/// The system temp directory is unusable for these tests on Linux because
/// `/tmp` is world-writable (mode 1777) and the trusted walk correctly
/// refuses to operate through it. Real application directories
/// (`/Applications`, `~/Applications`) are never world-writable, so anchor
/// the fixture under the test home instead.
fn trusted_tempdir() -> Result<tempfile::TempDir> {
    let base = &*mise_util::env::HOME;
    file::create_dir_all(base)?;
    Ok(tempfile::Builder::new()
        .prefix(".mise-cask-appdir-")
        .tempdir_in(base)?)
}

/// A Ruby that runs, as `cask_ruby_bin` picks one, without provisioning:
/// `ruby` on PATH can be a version manager's shim with no version set, or
/// one that fails in this environment, and a test given it would fail
/// instead of skipping.
fn working_ruby() -> Option<PathBuf> {
    let ruby = file::which("ruby").filter(|ruby| {
        std::process::Command::new(ruby)
            .args(["-e", "exit 0"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    });
    assert!(
        ruby.is_some() || std::env::var_os("MISE_TEST_REQUIRE_RUBY").is_none(),
        "MISE_TEST_REQUIRE_RUBY is set, but there is no working Ruby"
    );
    ruby
}

fn run_cask_shim(
    ruby: &Path,
    shim: &Path,
    cask: &Path,
    staged_path: &Path,
    version: &str,
) -> std::io::Result<std::process::Output> {
    run_cask_shim_hook(ruby, shim, cask, staged_path, version, "preflight")
}

fn run_cask_shim_hook(
    ruby: &Path,
    shim: &Path,
    cask: &Path,
    staged_path: &Path,
    version: &str,
    hook: &str,
) -> std::io::Result<std::process::Output> {
    std::process::Command::new(ruby)
        .arg(shim)
        .env("LANG", "zz_ZZ.UTF-8")
        .env("MISE_BREW_CASK_FILE", cask)
        .env("MISE_BREW_CASK_TOKEN", "example")
        .env("MISE_BREW_CASK_VERSION", version)
        .env("MISE_BREW_CASK_STAGED_PATH", staged_path)
        .env("MISE_BREW_CASK_APPDIR", staged_path)
        .env("MISE_BREW_PREFIX", staged_path)
        .env("MISE_BREW_CASK_HOOK", hook)
        .output()
}

fn test_cask(token: &str, version: &str) -> Cask {
    Cask {
        token: token.to_string(),
        aliases: Vec::new(),
        old_tokens: Vec::new(),
        version: version.to_string(),
        auto_updates: false,
        url: "https://example.com/example.zip".to_string(),
        url_specs: CaskUrlSpecs::default(),
        sha256: Some("no_check".to_string()),
        artifacts: Vec::new(),
        depends_on: CaskDependencies::default(),
        container: Default::default(),
        conflicts_with: CaskConflicts::default(),
        ruby_source_path: None,
        ruby_source_checksum: None,
        tap_git_head: None,
        caveats: None,
        raw_base: None,
        tap_name: None,
        manager: CaskManager::BrewCask,
        appdir: None,
    }
}

#[test]
fn cask_dependency_closure_collects_formulae_and_transitive_casks() {
    let mut root = test_cask("root", "1.0.0");
    root.depends_on.formula = vec!["python@3.14".to_string()];
    root.depends_on.cask = vec!["child".to_string()];
    let mut child = test_cask("child", "1.0.0");
    child.depends_on.formula = vec!["openssl@3".to_string(), "python@3.14".to_string()];
    child.depends_on.cask = vec!["root".to_string()];

    let mut closure = CaskDependencyClosure::default();
    let mut pending = Vec::new();
    let root_request = PackageRequest {
        name: "acme/tools/root".to_string(),
        version: None,
        tap_url: Some("https://github.com/acme/custom-tools.git".to_string()),
        desired: crate::PackageDesiredState::Present,
    };
    extend_cask_dependency_closure(&mut closure, &mut pending, &root_request, root.clone());
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].tap_url, root_request.tap_url);
    let child_request = pending.pop().unwrap();
    extend_cask_dependency_closure(&mut closure, &mut pending, &child_request, child);
    extend_cask_dependency_closure(&mut closure, &mut pending, &root_request, root);

    assert_eq!(
        closure.casks.values().cloned().collect::<BTreeSet<_>>(),
        BTreeSet::from(["child".to_string(), "root".to_string()])
    );
    assert!(
        closure
            .formulae
            .values()
            .all(|request| request.tap_url == root_request.tap_url)
    );
    assert_eq!(
        closure
            .formulae
            .values()
            .map(|request| request.name.clone())
            .collect::<Vec<_>>(),
        vec!["openssl@3".to_string(), "python@3.14".to_string()]
    );
    let standard_tap_request = PackageRequest {
        tap_url: None,
        desired: crate::PackageDesiredState::Present,
        ..root_request
    };
    assert_eq!(
        dependency_tap_url(&standard_tap_request, "child"),
        Some("https://github.com/acme/homebrew-tools.git".to_string())
    );
    assert_eq!(
        normalize_cask_raw_base(
            "https://raw.githubusercontent.com/acme/homebrew-tools/HEAD".to_string()
        ),
        "https://raw.githubusercontent.com/acme/homebrew-tools"
    );
    assert_eq!(
        normalize_cask_raw_base("https://example.com/custom".to_string()),
        "https://example.com/custom"
    );
}

#[test]
fn prune_skips_what_a_held_cask_may_depend_on() {
    let plan = || CaskPrunePlan {
        remove: vec![CaskPruneCandidate {
            token: "helper".to_string(),
            version: "1.0.0".to_string(),
            forced: None,
            zap: None,
            version_dir: PathBuf::from("helper/1.0.0"),
            receipt: toml::from_str("version = \"1.0.0\"").unwrap(),
        }],
        skipped: vec![],
    };
    let mut kept = plan();
    skip_possible_dependencies(&mut kept, &BTreeSet::from(["app".to_string()]));
    assert!(kept.is_empty());
    assert_eq!(kept.skipped[0].token, "helper");
    assert!(kept.skipped[0].forceable);
    assert_eq!(
        kept.skipped[0].reason,
        "the installed version of app may depend on it"
    );

    let mut unchanged = plan();
    skip_possible_dependencies(&mut unchanged, &BTreeSet::new());
    assert_eq!(unchanged.remove.len(), 1);
}

#[test]
fn only_linux_refuses_an_app_and_every_platform_takes_a_font() {
    let mut app = test_cask("app", "1.0.0");
    app.artifacts = vec![serde_json::json!({"app": ["App.app"]})];
    assert_eq!(platform_installs(&app), !cfg!(target_os = "linux"));
    let mut font = test_cask("font", "1.0.0");
    font.artifacts = vec![serde_json::json!({"font": ["Font.ttf"]})];
    assert!(platform_installs(&font));
}

#[test]
fn declining_ruby_also_holds_during_the_install() {
    let manager = BrewCaskManager::new();
    let opts = InstallOpts::default();
    assert!(manager.may_provision_ruby(&opts));
    manager.ruby_declined.store(true, Ordering::Relaxed);
    assert!(!manager.may_provision_ruby(&opts));
}

#[test]
fn cask_dependency_closure_keeps_duplicate_names_from_each_tap() {
    let tap_urls = [
        "https://github.com/acme/homebrew-tools.git",
        "https://github.com/other/homebrew-tools.git",
    ];
    let mut closure = CaskDependencyClosure::default();
    let mut pending = Vec::new();
    for (owner, tap_url) in ["acme", "other"].into_iter().zip(tap_urls) {
        let mut root = test_cask("shared", "1.0.0");
        root.depends_on.formula = vec!["shared-formula".to_string()];
        root.depends_on.cask = vec!["shared-child".to_string()];
        let request = PackageRequest {
            name: format!("{owner}/tools/shared"),
            version: None,
            tap_url: Some(tap_url.to_string()),
            desired: crate::PackageDesiredState::Present,
        };
        extend_cask_dependency_closure(&mut closure, &mut pending, &request, root);
    }
    for request in std::mem::take(&mut pending) {
        extend_cask_dependency_closure(
            &mut closure,
            &mut pending,
            &request,
            test_cask("shared-child", "1.0.0"),
        );
    }

    assert_eq!(closure.casks.len(), 4);
    assert_eq!(closure.formulae.len(), 2);
    assert_eq!(
        closure.casks.into_values().collect::<BTreeSet<_>>(),
        BTreeSet::from(["shared".to_string(), "shared-child".to_string()])
    );
    assert_eq!(
        closure
            .formulae
            .into_values()
            .filter_map(|request| request.tap_url)
            .collect::<BTreeSet<_>>(),
        tap_urls.into_iter().map(str::to_string).collect()
    );
}

fn write_test_app_receipt(cask: &Cask, app_name: &str) -> Result<PathBuf> {
    let app = AppArtifact {
        source: app_name.to_string(),
        target: Some(format!("$HOMEBREW_PREFIX/Applications/{app_name}")),
    };
    let target = app_target_path(app.target_name()?)?;
    file::create_dir_all(&target)?;
    file::write(target.join("version"), "1.0.0")?;
    let version_dir = caskroom_version_dir(CaskManager::BrewCask, &cask.token, &cask.version);
    file::create_dir_all(version_dir.join(app_name))?;
    file::write(version_dir.join(app_name).join("version"), "1.0.0")?;
    write_receipt_with_flight_targets(
        &version_dir,
        cask,
        &CaskArtifacts {
            apps: vec![app],
            ..Default::default()
        },
        &[],
        &BTreeMap::new(),
        &[],
        &[],
    )?;
    Ok(target)
}

#[test]
fn validates_requested_cask_identity_and_trusted_aliases() -> Result<()> {
    let cask = test_cask("current", "1.0.0");
    validate_cask_identity(&cask, "current", true)?;
    assert!(validate_cask_identity(&cask, "different", true).is_err());

    let mut aliased = cask.clone();
    aliased.old_tokens = vec!["old-name".to_string()];
    validate_cask_identity(&aliased, "old-name", true)?;
    assert!(validate_cask_identity(&aliased, "old-name", false).is_err());
    Ok(())
}

/// Trimmed from the Raycast cask, whose top level only runs on Tahoe
fn raycast_api_json() -> Value {
    serde_json::json!({
        "token": "raycast",
        "version": "2.4.1.0",
        "url": "https://x.raycast-releases.com/download?version=2.4.1.0",
        "sha256": "5bb09adafcf8070605264bb29fcf496e4d615da3a6a0ce88eab70653d186a795",
        "variations": {
            "arm64_sequoia": {
                "url": "https://releases.raycast.com/releases/1.104.29/download?build=arm",
                "version": "1.104.29",
                "sha256": "1f098dce15ca1f678dd31fd3782dc8072d9104fb344af3ae753f84a66d97d15c",
            },
            "arm64_linux": {
                "url": null,
                "url_specs": null,
                "version": null,
                "sha256": null,
            },
        },
    })
}

#[test]
fn cask_api_json_applies_the_host_variation() -> Result<()> {
    let cask = cask_from_api_json(raycast_api_json(), Some("arm64_sequoia"))?;
    assert_eq!(cask.version, "1.104.29");
    assert_eq!(
        cask.url,
        "https://releases.raycast.com/releases/1.104.29/download?build=arm"
    );
    assert_eq!(
        cask.sha256.as_deref(),
        Some("1f098dce15ca1f678dd31fd3782dc8072d9104fb344af3ae753f84a66d97d15c")
    );
    assert_eq!(cask.token, "raycast");
    Ok(())
}

#[test]
fn cask_api_json_keeps_the_top_level_without_a_host_variation() -> Result<()> {
    // no fallback to an older tag: Tahoe has no entry, so the top level applies
    let cask = cask_from_api_json(raycast_api_json(), Some("arm64_tahoe"))?;
    assert_eq!(cask.version, "2.4.1.0");
    // nor on a macOS release newer than mise knows, which has no tag
    let cask = cask_from_api_json(raycast_api_json(), None)?;
    assert_eq!(cask.version, "2.4.1.0");
    assert_eq!(
        cask.url,
        "https://x.raycast-releases.com/download?version=2.4.1.0"
    );
    Ok(())
}

#[test]
fn cask_api_json_variation_inherits_fields_it_omits() -> Result<()> {
    // shaped like claude-code: Linux variations swap only the binary
    let json = serde_json::json!({
        "token": "claude-code",
        "version": "2.1.267",
        "url": "https://example.com/2.1.267/darwin-arm64/claude",
        "sha256": "darwin",
        "variations": {
            "x86_64_linux": {
                "url": "https://example.com/2.1.267/linux-x64/claude",
                "sha256": "linux",
            },
        },
    });
    let cask = cask_from_api_json(json, Some("x86_64_linux"))?;
    assert_eq!(cask.version, "2.1.267");
    assert_eq!(cask.url, "https://example.com/2.1.267/linux-x64/claude");
    assert_eq!(cask.sha256.as_deref(), Some("linux"));
    Ok(())
}

#[test]
fn cask_api_json_accepts_a_variation_that_nulls_list_fields() -> Result<()> {
    let mut json = raycast_api_json();
    json["variations"]["arm64_sequoia"]["url_specs"] = Value::Null;
    json["variations"]["arm64_sequoia"]["artifacts"] = Value::Null;
    json["variations"]["arm64_sequoia"]["aliases"] = Value::Null;
    json["variations"]["arm64_sequoia"]["old_tokens"] = Value::Null;
    let cask = cask_from_api_json(json, Some("arm64_sequoia"))?;
    assert_eq!(cask.version, "1.104.29");
    assert!(cask.artifacts.is_empty());
    assert!(cask.url_specs.branch.is_none());
    Ok(())
}

#[test]
fn cask_api_json_rejects_a_platform_the_cask_does_not_support() {
    let err = cask_from_api_json(raycast_api_json(), Some("arm64_linux")).unwrap_err();
    assert!(
        err.to_string()
            .contains("not available for this platform (arm64_linux)"),
        "{err}"
    );

    // shaped like visual-studio-code: a url survives, but the version does not
    let mut json = raycast_api_json();
    json["variations"]["arm64_linux"]["url"] = "https://example.com/darwin/stable".into();
    let err = cask_from_api_json(json, Some("arm64_linux")).unwrap_err();
    assert!(
        err.to_string()
            .contains("not available for this platform (arm64_linux)"),
        "{err}"
    );
}

#[test]
fn rejects_unsafe_cask_identity_components() {
    for value in [
        "",
        ".",
        "..",
        ".metadata",
        ".mise-tmp-x",
        "a/b",
        "a\\b",
        "a\\..\\b",
        "a\0b",
    ] {
        assert!(validate_cask_path_component("token", value).is_err());
    }
    assert!(validate_cask_path_component("token", "zed@preview").is_ok());
    assert!(validate_cask_path_component("version", "1.2.3,456").is_ok());
}

#[test]
fn detects_any_foreign_homebrew_metadata_object() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let metadata = tmp.path().join("Caskroom/example/.metadata");
    assert!(!homebrew_metadata_present("example")?);
    file::create_dir_all(&metadata)?;
    assert!(homebrew_metadata_present("example")?);
    file::remove_all(&metadata)?;
    mise_util::file::write(&metadata, "foreign")?;
    assert!(homebrew_metadata_present("example")?);
    Ok(())
}

#[test]
fn only_official_tap_casks_get_homebrew_metadata() {
    assert!(is_official_cask_request("foo"));
    assert!(is_official_cask_request("homebrew/cask/foo"));
    assert!(!is_official_cask_request("vendor/tools/foo"));
    assert!(!is_official_cask_request("homebrew/cask/"));
}

#[test]
fn written_homebrew_metadata_hands_the_cask_to_homebrew() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let token_dir = tmp.path().join("Caskroom/example");
    file::create_dir_all(token_dir.join("2.40.0"))?;
    assert_eq!(homebrew_installed_version("example")?, None);

    let appdir = Path::new("/Users/me/Applications");
    write_homebrew_metadata(&token_dir, "example", "2.40.0", true, appdir)?;

    let versions = token_dir.join(".metadata/2.40.0");
    let stamps = std::fs::read_dir(&versions)?.collect::<Result<Vec<_>, _>>()?;
    assert_eq!(stamps.len(), 1);
    let stamp = stamps[0].file_name().into_string().unwrap();
    // Homebrew's own format: YYYYMMDDHHMMSS.mmm
    assert_eq!(stamp.len(), 18);
    assert_eq!(stamp.as_bytes()[14], b'.');
    let record = versions.join(&stamp).join("Casks/example.json");
    assert_eq!(mise_util::file::read_to_string(record)?, "{}");
    let receipt: serde_json::Value = serde_json::from_str(&mise_util::file::read_to_string(
        token_dir.join(".metadata/INSTALL_RECEIPT.json"),
    )?)?;
    assert_eq!(receipt["installed_on_request"], true);
    assert_eq!(receipt["installed_as_dependency"], false);
    assert_eq!(receipt["loaded_from_api"], true);
    assert_eq!(receipt["arch"], "arm64");
    assert_eq!(receipt["source"]["tap"], "homebrew/cask");
    assert_eq!(receipt["source"]["version"], "2.40.0");
    let config = mise_util::file::read_to_string(token_dir.join(".metadata/config.json"))?;
    assert_eq!(
        config,
        r#"{"explicit":{"appdir":"/Users/me/Applications"}}"#
    );
    // The install time is the version directory's, not the handoff time.
    let meta = token_dir.join("2.40.0").metadata()?;
    let created = meta.created().or_else(|_| meta.modified())?;
    let created = created.duration_since(std::time::UNIX_EPOCH)?.as_secs() as i64;
    assert_eq!(receipt["time"].as_i64(), Some(created));
    assert!(receipt.get("uninstall_artifacts").is_none());
    assert_eq!(
        homebrew_installed_version("example")?.as_deref(),
        Some("2.40.0")
    );
    Ok(())
}

#[test]
fn homebrew_keeps_custom_appdir_unless_the_cask_hardcodes_applications() {
    let default = Path::new("/Applications");
    let custom = Path::new("/Users/me/Applications");
    let keeps = |artifacts: serde_json::Value| {
        let mut cask = test_cask("example", "1.0.0");
        cask.artifacts = artifacts.as_array().unwrap().clone();
        assert!(homebrew_keeps_app_dir(&cask, default));
        homebrew_keeps_app_dir(&cask, custom)
    };
    // The API adds the default location beside every app stanza.
    assert!(keeps(serde_json::json!([
        {"app": ["Foo.app"], "target": "/Applications/Foo.app"},
        {"binary": ["$APPDIR/Foo.app/Contents/MacOS/foo"]},
        {"uninstall": [{"delete": "/Applications/Foo.app"}]},
    ])));
    assert!(!keeps(serde_json::json!([
        {"app": ["Foo.app", {"target": "/Applications/Foo.app"}]},
    ])));
    assert!(!keeps(serde_json::json!([
        {"app": ["Foo.app"]},
        {"binary": ["/Applications/Foo.app/Contents/MacOS/foo"]},
    ])));
    // The pkg puts the app there itself, so the appdir does not matter.
    assert!(keeps(serde_json::json!([
        {"pkg": ["Foo.pkg"]},
        {"binary": ["/Applications/Foo.app/Contents/MacOS/foo"]},
    ])));
}

#[test]
fn existing_install_is_handed_over_with_the_appdir_in_its_receipt() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let mut cask = test_cask("example", "2.0.0");
    // The setting moved since the install; the receipt still decides.
    cask.appdir = Some(PathBuf::from("/Users/me/Elsewhere"));
    cask.artifacts = vec![serde_json::json!({"app": ["Foo.app"]})];
    let dir = |cask: &Cask, apps: &[&str]| -> Result<Option<PathBuf>> {
        let receipt: CaskReceipt =
            toml::from_str(&format!("version = \"1.0.0\"\napps = {apps:?}"))?;
        Ok(installed_app_dir(cask, &receipt))
    };
    let some = |path: &str| Some(PathBuf::from(path));

    let custom = "/Users/me/Applications";
    let custom_app = "/Users/me/Applications/Foo.app";
    assert_eq!(dir(&cask, &[custom_app])?, some(custom));
    assert_eq!(
        dir(&cask, &["/Applications/Foo.app"])?,
        some("/Applications")
    );
    assert_eq!(dir(&cask, &["/Applications/Foo.app", custom_app])?, None);
    assert_eq!(dir(&cask, &[])?, None);

    // The API's shape for the same cask, with the default location beside it.
    cask.artifacts = vec![serde_json::json!({
        "app": ["Foo.app"], "target": "/Applications/Foo.app"
    })];
    assert_eq!(dir(&cask, &[custom_app])?, some(custom));
    assert_eq!(
        dir(&cask, &["/Applications/Foo.app"])?,
        some("/Applications")
    );
    assert_eq!(
        dir(&cask, &["/Applications/Mine/Foo.app"])?,
        some("/Applications/Mine")
    );
    assert_eq!(dir(&cask, &["/Users/me/Applications/Old.app"])?, None);

    // An appdir may be the prefix's own Applications directory.
    let prefix_apps = tmp.path().canonicalize()?.join("Applications");
    let prefix_app = prefix_apps.join("Foo.app");
    assert_eq!(
        dir(&cask, &[prefix_app.to_str().unwrap()])?,
        Some(prefix_apps)
    );
    // An absolute target in a subdirectory is not taken for the appdir.
    cask.artifacts = vec![
        serde_json::json!({"app": ["Bar.app", {"target": "/Users/me/Applications/Sub/Bar.app"}]}),
        serde_json::json!({"app": ["Foo.app"]}),
    ];
    let sub_app = "/Users/me/Applications/Sub/Bar.app";
    assert_eq!(dir(&cask, &[sub_app, custom_app])?, some(custom));
    assert_eq!(dir(&cask, &[custom_app, sub_app])?, some(custom));
    assert_eq!(dir(&cask, &[sub_app])?, None);

    cask.artifacts = vec![serde_json::json!({
        "app": ["Foo.app", {"target": "/Applications/Sub/Foo.app"}]
    })];
    let default_app = "/Applications/Sub/Foo.app";
    assert_eq!(dir(&cask, &[default_app])?, some("/Applications"));
    assert_eq!(dir(&cask, &["/Users/me/Applications/Sub/Foo.app"])?, None);

    // Any parent of this target reproduces it, so the appdir stays unknown.
    cask.artifacts = vec![serde_json::json!({
        "app": ["Foo.app", {"target": "/Users/me/Elsewhere/Sub/Foo.app"}]
    })];
    assert_eq!(dir(&cask, &["/Users/me/Elsewhere/Sub/Foo.app"])?, None);

    // Nothing was placed in an appdir, so the current one is recorded.
    cask.artifacts = vec![serde_json::json!({"font": ["Foo.ttf"]})];
    assert_eq!(dir(&cask, &[])?, some("/Users/me/Elsewhere"));
    Ok(())
}

#[test]
fn receipt_records_whether_the_cask_is_official() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let recorded = |cask: &Cask| -> Result<Option<bool>> {
        let artifacts = CaskArtifacts::default();
        write_receipt_with_flight_targets(
            tmp.path(),
            cask,
            &artifacts,
            &[],
            &BTreeMap::new(),
            &[],
            &[],
        )?;
        Ok(read_receipt(tmp.path())?.unwrap().official_tap)
    };
    let mut cask = test_cask("example", "1.0.0");
    cask.raw_base = Some(HOMEBREW_CASK_RAW.to_string());
    assert_eq!(recorded(&cask)?, Some(true));
    cask.raw_base = Some(HOMEBREW_CASK_RAW.replace("Homebrew/", "homebrew/"));
    assert_ne!(cask.raw_base.as_deref(), Some(HOMEBREW_CASK_RAW));
    assert_eq!(recorded(&cask)?, Some(true));
    cask.tap_name = Some(("vendor".to_string(), "tools".to_string()));
    assert_eq!(recorded(&cask)?, Some(false));
    // A dependency resolved from its parent's tap has no tap name of its own.
    cask.tap_name = None;
    cask.raw_base = Some("https://raw.githubusercontent.com/vendor/homebrew-tools/HEAD".into());
    assert_eq!(recorded(&cask)?, Some(false));

    let old: CaskReceipt = toml::from_str("version = \"1.0.0\"")?;
    assert_eq!(old.official_tap, None);
    Ok(())
}

#[test]
fn dependency_receipt_is_not_marked_as_requested() {
    let receipt = install_receipt("1.0.0", false, 1_700_000_000);
    assert_eq!(receipt["installed_on_request"], false);
    assert_eq!(receipt["installed_as_dependency"], true);
}

#[test]
fn homebrew_version_ignores_mise_working_directories() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let token_dir = caskroom_token_dir(CaskManager::BrewCask, "example");
    file::create_dir_all(token_dir.join(".metadata/1.0.0"))?;
    file::create_dir_all(token_dir.join("1.0.0"))?;
    file::create_dir_all(token_dir.join(".mise-tmp-interrupted"))?;
    file::create_dir_all(token_dir.join(".mise-backup-interrupted"))?;

    assert_eq!(
        homebrew_installed_version("example")?,
        Some("1.0.0".to_string())
    );
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn rejects_non_utf8_homebrew_version_name() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let token_dir = caskroom_token_dir(CaskManager::BrewCask, "example");
    file::create_dir_all(token_dir.join(".metadata/1.0.0"))?;
    file::create_dir_all(token_dir.join("1.0.0"))?;
    file::create_dir_all(token_dir.join(Path::new(std::ffi::OsStr::from_bytes(b"\xff"))))?;

    let error = homebrew_installed_version("example").unwrap_err();
    assert!(error.to_string().contains("name is not valid UTF-8"));
    assert!(error.to_string().contains("brew-cask:example"));
    Ok(())
}

#[test]
fn homebrew_version_enumeration_error_includes_directory() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let token_dir = caskroom_token_dir(CaskManager::BrewCask, "example");
    file::create_dir_all(token_dir.parent().unwrap())?;
    file::write(&token_dir, "not a directory")?;

    let error = homebrew_installed_versions("example").unwrap_err();
    let message = error.to_string();
    assert!(message.contains("failed to read Homebrew Caskroom directory"));
    assert!(message.contains(&token_dir.display().to_string()));
    Ok(())
}

#[cfg(unix)]
#[test]
fn homebrew_metadata_probe_error_is_not_absence() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let token_dir = caskroom_token_dir(CaskManager::BrewCask, "example");
    file::create_dir_all(token_dir.parent().unwrap())?;
    file::write(&token_dir, "not a directory")?;

    let error = homebrew_metadata_present("example").unwrap_err();
    let message = error.to_string();
    assert!(message.contains("failed to inspect Homebrew metadata"));
    assert!(message.contains(".metadata"));
    Ok(())
}

#[test]
fn ignores_version_without_homebrew_metadata() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    file::create_dir_all(caskroom_version_dir(
        CaskManager::BrewCask,
        "example",
        "1.0.0",
    ))?;

    assert_eq!(homebrew_installed_version("example")?, None);
    Ok(())
}

#[test]
fn rejects_homebrew_metadata_without_installed_version() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    file::create_dir_all(caskroom_token_dir(CaskManager::BrewCask, "example").join(".metadata"))?;

    let error = homebrew_installed_version("example").unwrap_err();
    assert!(
        error
            .to_string()
            .contains("repair it with `brew reinstall --cask example`")
    );
    Ok(())
}

#[test]
fn rejects_homebrew_metadata_with_multiple_versions() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let token_dir = caskroom_token_dir(CaskManager::BrewCask, "example");
    file::create_dir_all(token_dir.join(".metadata/2.0.0"))?;
    file::create_dir_all(token_dir.join(".metadata/1.0.0"))?;
    file::create_dir_all(token_dir.join("2.0.0"))?;
    file::create_dir_all(token_dir.join("1.0.0"))?;

    let error = homebrew_installed_version("example").unwrap_err();
    assert!(
        error
            .to_string()
            .contains("multiple Caskroom versions (1.0.0, 2.0.0)")
    );
    Ok(())
}

#[test]
fn homebrew_version_ignores_directories_without_a_metadata_record() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    // miniconda installs its conda root to `Caskroom/miniconda/base`.
    let token_dir = caskroom_token_dir(CaskManager::BrewCask, "miniconda");
    file::create_dir_all(token_dir.join(".metadata/py312_25.1.1-2"))?;
    file::create_dir_all(token_dir.join("py312_25.1.1-2"))?;
    file::create_dir_all(token_dir.join("base"))?;

    assert_eq!(
        homebrew_installed_version("miniconda")?,
        Some("py312_25.1.1-2".to_string())
    );
    Ok(())
}

#[test]
fn externally_managed_version_precedes_artifact_parsing() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let token_dir = caskroom_token_dir(CaskManager::BrewCask, "example");
    file::create_dir_all(token_dir.join(".metadata/1.0.0"))?;
    file::create_dir_all(token_dir.join("1.0.0"))?;
    let mut cask = test_cask("example", "1.0.0");
    cask.artifacts = vec![serde_json::json!({
        "future_artifact": ["unsupported"]
    })];
    let request = PackageRequest {
        name: cask.token.clone(),
        version: None,
        tap_url: None,
        desired: crate::PackageDesiredState::Present,
    };

    assert_eq!(
        package_state(&request, &cask, None)?,
        PackageState::Installed {
            version: "1.0.0".to_string()
        }
    );
    assert!(cask_artifacts(&cask).is_err());
    Ok(())
}

#[test]
fn both_receipt_types_satisfy_installed_state_without_mutation() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let cask = test_cask("example", "1.0.0");
    write_test_app_receipt(&cask, "Example.app")?;
    let metadata =
        caskroom_token_dir(CaskManager::BrewCask, &cask.token).join(".metadata/receipt.json");
    file::create_dir_all(metadata.parent().unwrap())?;
    file::write(&metadata, "homebrew")?;
    file::create_dir_all(metadata.parent().unwrap().join(&cask.version))?;
    let mise_receipt = caskroom_version_dir(CaskManager::BrewCask, &cask.token, &cask.version)
        .join(".mise-cask.toml");
    let receipt_before = file::read_to_string(&mise_receipt)?;
    let request = PackageRequest {
        name: cask.token.clone(),
        version: None,
        tap_url: None,
        desired: crate::PackageDesiredState::Present,
    };

    assert_eq!(
        package_state(&request, &cask, None)?,
        PackageState::Installed {
            version: "1.0.0".to_string()
        }
    );
    assert_eq!(file::read_to_string(&mise_receipt)?, receipt_before);
    assert_eq!(file::read_to_string(&metadata)?, "homebrew");

    file::create_dir_all(caskroom_version_dir(
        CaskManager::BrewCask,
        &cask.token,
        "2.0.0",
    ))?;
    file::create_dir_all(metadata.parent().unwrap().join("2.0.0"))?;
    let error = package_state(&request, &cask, None).unwrap_err();
    assert!(error.to_string().contains("multiple Caskroom versions"));
    assert_eq!(file::read_to_string(&mise_receipt)?, receipt_before);
    assert_eq!(file::read_to_string(&metadata)?, "homebrew");
    Ok(())
}

#[test]
fn mise_owned_state_validates_artifacts_before_receipt() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let mut cask = test_cask("example", "1.0.0");
    write_test_app_receipt(&cask, "Example.app")?;
    cask.artifacts = vec![serde_json::json!({
        "future_artifact": ["unsupported"]
    })];
    let request = PackageRequest {
        name: cask.token.clone(),
        version: None,
        tap_url: None,
        desired: crate::PackageDesiredState::Present,
    };

    // Linux reports the cask as unavailable rather than failing the query.
    #[cfg(target_os = "linux")]
    match package_state(&request, &cask, None)? {
        PackageState::Unavailable { reason, .. } => {
            assert!(reason.contains("unsupported artifact type"));
        }
        state => panic!("expected unavailable, got {state:?}"),
    }
    #[cfg(not(target_os = "linux"))]
    {
        let error = package_state(&request, &cask, None).unwrap_err();
        assert!(error.to_string().contains("unsupported artifact type"));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn mise_owned_state_validates_platform_before_receipt() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let mut cask = test_cask("example", "1.0.0");
    write_test_app_receipt(&cask, "Example.app")?;
    cask.artifacts = vec![serde_json::json!({
        "app": ["Example.app"]
    })];
    let request = PackageRequest {
        name: cask.token.clone(),
        version: None,
        tap_url: None,
        desired: crate::PackageDesiredState::Present,
    };

    assert!(matches!(
        package_state(&request, &cask, None)?,
        PackageState::Unavailable { .. }
    ));
    Ok(())
}

#[test]
fn ownership_race_guard_removes_only_mise_stage() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let stage = tmp.path().join("stage");
    file::create_dir_all(&stage)?;
    file::write(stage.join("download"), "mise")?;
    let metadata =
        caskroom_token_dir(CaskManager::BrewCask, "example").join(".metadata/receipt.json");
    file::create_dir_all(metadata.parent().unwrap())?;
    file::write(&metadata, "homebrew")?;

    let error = ensure_homebrew_did_not_take_ownership("example", &stage).unwrap_err();

    assert!(error.to_string().contains("Homebrew took ownership"));
    assert!(!stage.exists());
    assert_eq!(file::read_to_string(metadata)?, "homebrew");
    Ok(())
}

#[cfg(unix)]
#[test]
fn ownership_race_probe_error_removes_mise_stage() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let stage = tmp.path().join("stage");
    file::create_dir_all(&stage)?;
    file::write(stage.join("download"), "mise")?;
    let token_dir = caskroom_token_dir(CaskManager::BrewCask, "example");
    file::create_dir_all(token_dir.parent().unwrap())?;
    file::write(&token_dir, "not a directory")?;

    let error = ensure_homebrew_did_not_take_ownership("example", &stage).unwrap_err();

    assert!(
        error
            .to_string()
            .contains("failed to inspect Homebrew metadata")
    );
    assert!(!stage.exists());
    Ok(())
}

#[test]
#[cfg(unix)]
fn directory_fingerprint_tracks_tree_content_and_links() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("Example.app");
    file::create_dir_all(root.join("Contents/Resources"))?;
    mise_util::file::write(root.join("Contents/app"), "one")?;
    mise_util::file::write(root.join("Contents/Resources/config"), "config")?;
    std::os::unix::fs::symlink("app", root.join("Contents/current"))?;
    let original = cask_target_fingerprint(&root)?;
    assert_eq!(original, cask_target_fingerprint(&root)?);

    mise_util::file::write(root.join("Contents/app"), "two")?;
    assert_ne!(original, cask_target_fingerprint(&root)?);
    mise_util::file::write(root.join("Contents/app"), "one")?;
    assert_eq!(original, cask_target_fingerprint(&root)?);

    mise_util::file::write(root.join("Contents/added"), "added")?;
    assert_ne!(original, cask_target_fingerprint(&root)?);
    file::remove_file(root.join("Contents/added"))?;
    assert_eq!(original, cask_target_fingerprint(&root)?);

    file::remove_file(root.join("Contents/current"))?;
    std::os::unix::fs::symlink("Resources/config", root.join("Contents/current"))?;
    assert_ne!(original, cask_target_fingerprint(&root)?);

    file::remove_all(&root)?;
    file::create_dir_all(root.join("Contents/Resources"))?;
    mise_util::file::write(root.join("Contents/app"), "replacement")?;
    assert_ne!(original, cask_target_fingerprint(&root)?);
    Ok(())
}

#[test]
#[cfg(unix)]
fn staged_app_accepts_target_symlink_and_legacy_copy() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let target = tmp.path().join("Applications/Example.app");
    file::create_dir_all(target.join("Contents"))?;
    file::write(target.join("Contents/app"), "content")?;
    let record = CaskTargetRecord {
        path: target.clone(),
        fingerprint: cask_target_fingerprint(&target)?,
        uninstall: None,
    };

    let staged_link = tmp.path().join("Caskroom/example/1.0.0/Example.app");
    file::create_dir_all(staged_link.parent().unwrap())?;
    file::make_symlink(&target, &staged_link)?;
    assert!(staged_app_matches_target(&record, &staged_link));

    file::remove_file(&staged_link)?;
    file::copy_dir_all_preserve_symlinks(&target, &staged_link)?;
    assert!(staged_app_matches_target(&record, &staged_link));

    file::remove_all(&staged_link)?;
    file::make_symlink(&tmp.path().join("Applications/Other.app"), &staged_link)?;
    assert!(!staged_app_matches_target(&record, &staged_link));
    Ok(())
}

#[test]
fn completed_receipt_ignores_app_bundle_content_drift() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let cask = test_cask("example", "1.0.0");
    let app = AppArtifact {
        source: "Example.app".to_string(),
        target: Some("$HOMEBREW_PREFIX/Applications/Example.app".to_string()),
    };
    let artifacts = CaskArtifacts {
        apps: vec![app.clone()],
        ..Default::default()
    };
    let app_target = app_target_path(app.target_name()?)?;
    file::create_dir_all(app_target.join("Contents"))?;
    mise_util::file::write(app_target.join("Contents/app"), "original")?;
    let caskroom = caskroom_version_dir(CaskManager::BrewCask, &cask.token, &cask.version);
    file::create_dir_all(&caskroom)?;
    write_receipt_with_flight_targets(
        &caskroom,
        &cask,
        &artifacts,
        &[],
        &BTreeMap::new(),
        &[],
        &[],
    )?;
    assert_eq!(
        mise_installed_cask_version(&cask)?,
        Some(cask.version.clone())
    );
    mise_util::file::write(app_target.join("Contents/app"), "changed")?;
    // Content drift must not look like "missing" — that would reinstall the
    // app on the next apply and revoke macOS TCC grants.
    assert_eq!(
        mise_installed_cask_version(&cask)?,
        Some(cask.version.clone())
    );
    assert!(!cask_target_record_matches(
        read_receipt(&caskroom)?
            .expect("receipt")
            .targets
            .first()
            .expect("app target")
    )?);
    Ok(())
}

#[test]
fn completed_receipt_missing_app_is_not_installed() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let cask = test_cask("example", "1.0.0");
    let app = AppArtifact {
        source: "Example.app".to_string(),
        target: Some("$HOMEBREW_PREFIX/Applications/Example.app".to_string()),
    };
    let artifacts = CaskArtifacts {
        apps: vec![app.clone()],
        ..Default::default()
    };
    let app_target = app_target_path(app.target_name()?)?;
    file::create_dir_all(app_target.join("Contents"))?;
    mise_util::file::write(app_target.join("Contents/app"), "original")?;
    let caskroom = caskroom_version_dir(CaskManager::BrewCask, &cask.token, &cask.version);
    file::create_dir_all(&caskroom)?;
    write_receipt_with_flight_targets(
        &caskroom,
        &cask,
        &artifacts,
        &[],
        &BTreeMap::new(),
        &[],
        &[],
    )?;
    file::remove_all(&app_target)?;
    assert_eq!(mise_installed_cask_version(&cask)?, None);
    Ok(())
}

#[test]
fn cask_target_present_checks_symlink_destination_and_kinds() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let dest = tmp.path().join("bin/tool");
    file::create_dir_all(dest.parent().unwrap())?;
    mise_util::file::write(&dest, "tool")?;
    let link = tmp.path().join("prefix/bin/tool");
    file::create_dir_all(link.parent().unwrap())?;
    file::make_symlink(&dest, &link)?;
    let record = CaskTargetRecord {
        path: link.clone(),
        fingerprint: cask_target_fingerprint(&link)?,
        uninstall: None,
    };
    assert!(cask_target_present(&record));

    file::remove_file(&dest)?;
    assert!(
        !cask_target_present(&record),
        "dangling symlink must not count as present"
    );

    mise_util::file::write(&dest, "tool")?;
    let other = tmp.path().join("bin/other");
    mise_util::file::write(&other, "other")?;
    file::remove_file(&link)?;
    file::make_symlink(&other, &link)?;
    assert!(
        !cask_target_present(&record),
        "retargeted symlink must not count as present"
    );

    file::remove_file(&link)?;
    mise_util::file::write(&link, "not a symlink")?;
    assert!(
        !cask_target_present(&record),
        "file replacing a symlink must not count as present"
    );

    let font = tmp.path().join("fonts/Example.ttf");
    file::create_dir_all(font.parent().unwrap())?;
    mise_util::file::write(&font, "font")?;
    let file_record = CaskTargetRecord {
        path: font.clone(),
        fingerprint: cask_target_fingerprint(&font)?,
        uninstall: None,
    };
    assert!(cask_target_present(&file_record));
    mise_util::file::write(&font, "changed font bytes")?;
    assert!(
        cask_target_present(&file_record),
        "file content drift is ignored for install health"
    );
    file::remove_file(&font)?;
    file::create_dir_all(&font)?;
    assert!(
        !cask_target_present(&file_record),
        "directory replacing a file must not count as present"
    );
    Ok(())
}

#[test]
fn self_updating_receipt_accepts_app_bundle_drift() -> Result<()> {
    let _lock = ENV_LOCK.lock().unwrap();
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let mut cask = test_cask("self-updating", "1.0.0");
    cask.auto_updates = true;
    let app = AppArtifact {
        source: "Example.app".to_string(),
        target: Some("$HOMEBREW_PREFIX/Applications/Example.app".to_string()),
    };
    let artifacts = CaskArtifacts {
        apps: vec![app.clone()],
        ..Default::default()
    };
    let app_target = app_target_path(app.target_name()?)?;
    file::create_dir_all(app_target.join("Contents"))?;
    mise_util::file::write(app_target.join("Contents/app"), "downloaded")?;
    let caskroom = caskroom_version_dir(CaskManager::BrewCask, &cask.token, &cask.version);
    file::create_dir_all(&caskroom)?;
    write_receipt_with_flight_targets(
        &caskroom,
        &cask,
        &artifacts,
        &[],
        &BTreeMap::new(),
        &[],
        &[],
    )?;

    mise_util::file::write(app_target.join("Contents/app"), "updated by app")?;
    cask.version = "2.0.0".to_string();
    assert_eq!(
        mise_installed_cask_version(&cask)?,
        Some("1.0.0".to_string())
    );
    let receipt = read_receipt(&caskroom)?.unwrap();
    assert!(receipt.auto_updates);
    assert!(!receipt.prune_safe);
    assert!(
        receipt
            .prune_blocker
            .as_deref()
            .is_some_and(|reason| reason.contains("metadata-only app ownership"))
    );
    assert!(!caskroom.join("Example.app").exists());

    // Fail closed for schema-3 receipts written before metadata-only apps
    // were marked non-prunable. A replacement bundle at the same path
    // must never become removable merely because it is a directory.
    let mut legacy_receipt = receipt;
    legacy_receipt.prune_safe = true;
    legacy_receipt.prune_blocker = None;
    file::write(
        caskroom.join(".mise-cask.toml"),
        toml::to_string_pretty(&legacy_receipt)?,
    )?;
    let plan = cask_prune_plan_from_tokens(
        &BTreeSet::new(),
        &prefix::prefix().join(".mise-test-state"),
        false,
    )?;
    assert!(plan.remove.is_empty());
    assert!(plan.skipped.iter().any(|skip| {
        skip.token == "self-updating" && skip.reason.contains("metadata-only app ownership")
    }));
    Ok(())
}

#[test]
fn adopts_only_an_identical_existing_app() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = trusted_tempdir()?;
    let root = tmp.path().canonicalize()?;
    let _guard = BrewPrefixGuard::set(&root);
    let stage = root.join("stage");
    let caskroom = root.join("Caskroom/example/1.0.0");
    let source = stage.join("Example.app/Contents");
    let target = root.join("Applications/Example.app/Contents");
    file::create_dir_all(&source)?;
    file::create_dir_all(&target)?;
    mise_util::file::write(source.join("app"), "identical")?;
    mise_util::file::write(target.join("app"), "identical")?;
    let app = AppArtifact {
        source: "Example.app".to_string(),
        target: Some("$HOMEBREW_PREFIX/Applications/Example.app".to_string()),
    };

    assert_eq!(
        install_app(
            &stage,
            &caskroom,
            &app,
            AppInstallOptions {
                suggest_adopt: false,
                manager: CaskManager::BrewCask,
                require_unowned: false,
                keep_caskroom_copy: true,
                adopt: true,
                verify_adopt: true,
                defer_if_running: false
            }
        )?,
        AppInstall::Installed {
            metadata_only: true
        }
    );
    assert!(!caskroom.join("Example.app").exists());

    mise_util::file::write(target.join("app"), "different")?;
    let error = install_app(
        &stage,
        &caskroom,
        &app,
        AppInstallOptions {
            suggest_adopt: false,
            manager: CaskManager::BrewCask,
            require_unowned: false,
            keep_caskroom_copy: true,
            adopt: true,
            verify_adopt: true,
            defer_if_running: false,
        },
    )
    .unwrap_err();
    assert!(error.to_string().contains("is not identical"));
    Ok(())
}

#[test]
fn self_updating_cask_adopts_a_different_existing_app() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = trusted_tempdir()?;
    let root = tmp.path().canonicalize()?;
    let _guard = BrewPrefixGuard::set(&root);
    let stage = root.join("stage");
    let caskroom = root.join("Caskroom/example/1.0.0");
    let source = stage.join("Example.app/Contents");
    let target = root.join("Applications/Example.app/Contents");
    file::create_dir_all(&source)?;
    file::create_dir_all(&target)?;
    mise_util::file::write(source.join("app"), "downloaded version")?;
    mise_util::file::write(target.join("app"), "self-updated version")?;
    let app = AppArtifact {
        source: "Example.app".to_string(),
        target: Some("$HOMEBREW_PREFIX/Applications/Example.app".to_string()),
    };

    assert_eq!(
        install_app(
            &stage,
            &caskroom,
            &app,
            AppInstallOptions {
                suggest_adopt: false,
                manager: CaskManager::BrewCask,
                require_unowned: false,
                keep_caskroom_copy: false,
                adopt: true,
                verify_adopt: false,
                defer_if_running: false
            }
        )?,
        AppInstall::Installed {
            metadata_only: true
        }
    );
    assert_eq!(
        std::fs::read_to_string(target.join("app"))?,
        "self-updated version"
    );
    assert!(!caskroom.join("Example.app").exists());
    Ok(())
}

#[test]
fn parses_firefox_command_wrapper_artifact() -> Result<()> {
    let mut cask = test_cask("firefox", "153.0.1");
    cask.artifacts = vec![
        serde_json::json!({
            "app": ["Firefox.app"],
            "target": "/Applications/Firefox.app"
        }),
        serde_json::json!({
            "command_wrapper": [
                "firefox",
                {"executable": "$APPDIR/Firefox.app/Contents/MacOS/firefox"}
            ],
            "target": "$HOMEBREW_PREFIX/bin/firefox"
        }),
    ];

    let artifacts = cask_artifacts(&cask)?;
    assert_eq!(
        artifacts.command_wrappers,
        vec![CommandWrapperArtifact {
            name: "firefox".to_string(),
            target: Some("$HOMEBREW_PREFIX/bin/firefox".to_string()),
            content: None,
            executable: Some("$APPDIR/Firefox.app/Contents/MacOS/firefox".to_string()),
            args: Vec::new(),
            env: BTreeMap::new(),
        }]
    );
    Ok(())
}

#[test]
fn rejects_command_wrapper_invalid_environment_name() {
    let value = serde_json::json!({
        "command_wrapper": [
            "example",
            {
                "executable": "/usr/bin/example",
                "env": {"INVALID-NAME": "value"}
            }
        ]
    });

    let err = parse_command_wrapper_artifact(&value)
        .unwrap_err()
        .to_string();
    assert!(err.contains("invalid command_wrapper environment name 'INVALID-NAME'"));
}

#[test]
#[cfg(target_os = "macos")]
fn missing_wrapper_executable_does_not_reinstall_self_updating_app() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let mut cask = test_cask("self-updating", "1.0.0");
    cask.auto_updates = true;
    cask.artifacts = vec![
        serde_json::json!({
            "app": ["Example.app"],
            "target": "$HOMEBREW_PREFIX/Applications/Example.app"
        }),
        serde_json::json!({
            "command_wrapper": ["example", {"executable": "{{staged_path}}/bin/example"}]
        }),
    ];
    let artifacts = cask_artifacts(&cask)?;
    let caskroom = caskroom_version_dir(cask.manager, &cask.token, &cask.version);
    let appdir = cask_appdir_for(&cask, &artifacts.apps)?;
    file::create_dir_all(appdir.join("Example.app"))?;
    let wrapper = &artifacts.command_wrappers[0];
    stage_command_wrapper(&caskroom, &appdir, &cask, wrapper)?;
    link_command_wrapper(&caskroom, wrapper)?;
    write_receipt_with_flight_targets(
        &caskroom,
        &cask,
        &artifacts,
        &[],
        &BTreeMap::new(),
        &[],
        &[],
    )?;

    let request = PackageRequest {
        name: cask.token.clone(),
        version: None,
        tap_url: None,
        desired: crate::PackageDesiredState::Present,
    };
    assert_eq!(
        package_state(&request, &cask, None)?,
        PackageState::InstalledAutoUpdates {
            version: cask.version.clone(),
        }
    );
    let receipt = read_receipt(&caskroom)?.unwrap();
    assert_eq!(
        installed_skip_reason(
            &cask,
            &artifacts,
            Some(&receipt),
            Some(&cask.version),
            InstallMode::Install
        )?,
        Some("already installed")
    );
    Ok(())
}

#[test]
#[cfg(unix)]
fn stages_command_wrapper_with_args_env_and_expanded_paths() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let prefix = tmp.path().join("homebrew");
    let _guard = BrewPrefixGuard::set(&prefix);
    let cask = test_cask("firefox", "153.0.1");
    let caskroom = prefix.join("Caskroom/firefox/.mise-tmp");
    let final_caskroom = caskroom_version_dir(CaskManager::BrewCask, &cask.token, &cask.version);
    let appdir = tmp.path().join("Applications");
    let wrapper = CommandWrapperArtifact {
        name: "firefox".to_string(),
        target: Some("$HOMEBREW_PREFIX/bin/firefox".to_string()),
        content: None,
        executable: Some("$APPDIR/Firefox.app/Contents/MacOS/firefox".to_string()),
        args: vec![
            "--profile".to_string(),
            "two words".to_string(),
            "{{version}}".to_string(),
        ],
        env: BTreeMap::from([
            ("FIREFOX_MODE".to_string(), "mise test".to_string()),
            ("FIREFOX_ROOT".to_string(), "{{staged_path}}".to_string()),
        ]),
    };

    stage_command_wrapper(&caskroom, &appdir, &cask, &wrapper)?;
    file::rename(&caskroom, &final_caskroom)?;
    link_command_wrapper(&final_caskroom, &wrapper)?;

    let staged = final_caskroom.join(".homebrew-command-wrappers/firefox");
    let contents = file::read_to_string(&staged)?;
    assert!(contents.starts_with("#!/bin/bash\n"));
    assert!(contents.contains("FIREFOX_MODE='mise test'"));
    assert!(contents.contains(&format!(
        "FIREFOX_ROOT={}",
        final_caskroom.to_string_lossy()
    )));
    let executable = appdir.join("Firefox.app/Contents/MacOS/firefox");
    assert!(contents.contains(executable.to_string_lossy().as_ref()));
    assert!(contents.contains("--profile 'two words' 153.0.1 \"$@\""));
    assert!(staged.metadata()?.permissions().mode() & 0o111 != 0);
    assert_eq!(std::fs::read_link(wrapper.target_path()?)?, staged);
    Ok(())
}

#[test]
#[cfg(unix)]
fn stages_command_wrapper_with_literal_content() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let prefix = tmp.path().join("homebrew");
    let _guard = BrewPrefixGuard::set(&prefix);
    let cask = test_cask("example", "1.0.0");
    let caskroom = prefix.join("Caskroom/example/1.0.0");
    let wrapper = CommandWrapperArtifact {
            name: "example".to_string(),
            target: None,
            content: Some(
                "#!/bin/sh\nHOME=$HOME\nSTAGE={{staged_path}}\nexec '$HOMEBREW_PREFIX/bin/example' \"$@\"\n"
                    .to_string(),
            ),
            executable: None,
            args: Vec::new(),
            env: BTreeMap::new(),
        };

    stage_command_wrapper(&caskroom, Path::new("/Applications"), &cask, &wrapper)?;

    assert_eq!(
        file::read_to_string(caskroom.join(".homebrew-command-wrappers/example"))?,
        format!(
            "#!/bin/sh\nHOME=$HOME\nSTAGE={{{{staged_path}}}}\nexec '{}/bin/example' \"$@\"\n",
            prefix.display()
        )
    );
    Ok(())
}

#[test]
fn parses_structured_flight_steps() -> Result<()> {
    let mut cask = test_cask("wezterm@nightly", "latest");
    cask.artifacts = vec![
        serde_json::json!({
            "preflight_steps": [{
                "steps": [
                    {
                        "type": "move",
                        "source_glob": true,
                        "source": {
                            "base": "staged_path",
                            "path": "{WezTerm-*,wezterm-*}/WezTerm.app"
                        },
                        "target": {
                            "base": "staged_path",
                            "path": "."
                        }
                    },
                    {
                        "type": "remove",
                        "recursive": true,
                        "paths": [
                            {"base": "staged_path", "path": "WezTerm-*"},
                            {"base": "staged_path", "path": "wezterm-*"}
                        ]
                    }
                ]
            }]
        }),
        serde_json::json!({"app": "WezTerm.app"}),
    ];

    assert_eq!(
        cask_artifacts(&cask)?,
        CaskArtifacts {
            apps: vec![AppArtifact {
                source: "WezTerm.app".to_string(),
                target: None,
            }],
            preflight_steps: vec![
                FlightStep::Move {
                    source: FlightPath {
                        base: FlightPathBase::StagedPath,
                        path: "{WezTerm-*,wezterm-*}/WezTerm.app".to_string(),
                    },
                    target: FlightPath {
                        base: FlightPathBase::StagedPath,
                        path: ".".to_string(),
                    },
                    source_glob: true,
                },
                FlightStep::Remove {
                    paths: vec![
                        FlightPath {
                            base: FlightPathBase::StagedPath,
                            path: "WezTerm-*".to_string(),
                        },
                        FlightPath {
                            base: FlightPathBase::StagedPath,
                            path: "wezterm-*".to_string(),
                        }
                    ],
                    recursive: true,
                }
            ],
            ..Default::default()
        }
    );
    Ok(())
}

#[test]
fn parses_orbstack_structured_run_step() -> Result<()> {
    let mut cask = test_cask("orbstack", "2.2.1,20628");
    cask.artifacts = vec![
        serde_json::json!({
            "app": ["OrbStack.app"],
            "target": "/Applications/OrbStack.app"
        }),
        serde_json::json!({
            "postflight_steps": [{
                "steps": [{
                    "command": {
                        "base": "appdir",
                        "path": "OrbStack.app/Contents/MacOS/bin/orbctl"
                    },
                    "type": "run",
                    "args": ["_internal", "brew-postflight"]
                }]
            }]
        }),
    ];

    let artifacts = cask_artifacts(&cask)?;
    assert_eq!(
        artifacts.postflight_steps,
        vec![FlightStep::Run {
            must_succeed: true,
            command: FlightPath {
                base: FlightPathBase::AppDir,
                path: "OrbStack.app/Contents/MacOS/bin/orbctl".to_string(),
            },
            args: vec!["_internal".to_string(), "brew-postflight".to_string()],
            env: BTreeMap::new(),
            sudo: false,
            guards: Vec::new(),
        }]
    );
    Ok(())
}

#[test]
fn parses_structured_symlink_steps() -> Result<()> {
    let mut cask = test_cask("docker-desktop", "4.86.0,236216");
    cask.artifacts = vec![
        serde_json::json!({"app": "Docker.app"}),
        serde_json::json!({
            "postflight_steps": [{
                "steps": [{
                    "type": "symlink",
                    "source": {"path": "{{appdir}}/Docker.app/Contents/Resources/bin/kubectl"},
                    "target": {"path": "/usr/local/bin/kubectl"},
                    "force": true,
                    "uninstall": true,
                    "sudo": "if_needed",
                    "guards": [{
                        "condition": "unless_exists",
                        "path": "/usr/local/bin/kubectl",
                        "id": "1"
                    }]
                }]
            }]
        }),
    ];

    let artifacts = cask_artifacts(&cask)?;
    assert!(matches!(
        artifacts.postflight_steps.as_slice(),
        [FlightStep::Symlink {
            force: true,
            uninstall: true,
            sudo: FlightSudo::IfNeeded,
            guards,
            ..
        }] if guards.len() == 1
    ));
    Ok(())
}

#[test]
fn parses_gcloud_copy_installer_and_run_metadata() -> Result<()> {
    let mut cask = test_cask("gcloud-cli", "580.0.0");
    cask.artifacts = vec![
        serde_json::json!({
            "preflight_steps": [{"steps": [{
                "type": "copy",
                "source": {"base": "staged_path", "path": "google-cloud-sdk/."},
                "target": {"base": "homebrew_prefix", "path": "share/google-cloud-sdk"},
                "recursive": true
            }]}]
        }),
        serde_json::json!({
            "installer": [{"script": {
                "executable": "google-cloud-sdk/install.sh",
                "args": ["--quiet", "--install-python", "false"]
            }}]
        }),
        serde_json::json!({"binary": "google-cloud-sdk/bin/gcloud"}),
        serde_json::json!({
            "postflight_steps": [{"steps": [{
                "type": "run",
                "command": {"base": "homebrew_prefix", "path": "share/google-cloud-sdk/bin/gcloud"},
                "args": ["version"],
                "network_access": true
            }]}]
        }),
    ];

    let artifacts = cask_artifacts(&cask)?;
    assert!(matches!(
        artifacts.preflight_steps.as_slice(),
        [FlightStep::Copy {
            recursive: true,
            overwrite: true,
            ..
        }]
    ));
    assert_eq!(
        artifacts.installers,
        [InstallerArtifact {
            executable: "google-cloud-sdk/install.sh".to_string(),
            sudo: false,
            args: vec![
                "--quiet".to_string(),
                "--install-python".to_string(),
                "false".to_string()
            ],
        }]
    );
    assert!(matches!(
        artifacts.postflight_steps.as_slice(),
        [FlightStep::Run { .. }]
    ));
    Ok(())
}

#[test]
#[cfg(unix)]
fn installer_script_is_made_executable_before_running() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let prefix = tmp.path().join("prefix");
    let _guard = BrewPrefixGuard::set(&prefix);
    file::create_dir_all(prefix.join("bin"))?;
    file::create_dir_all(prefix.join("sbin"))?;
    let stage = tmp.path().join("stage");
    file::create_dir_all(&stage)?;
    let script = stage.join("install.sh");
    let marker = tmp.path().join("installed");
    file::write(&script, "#!/bin/sh\nprintf '%s' \"$PATH\" > \"$1\"\n")?;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o644))?;
    let installer = InstallerArtifact {
        executable: "install.sh".to_string(),
        sudo: false,
        args: vec![marker.display().to_string()],
    };

    run_installer_artifact(&stage, &installer, &BTreeSet::new())?;

    let installed_path = file::read_to_string(marker)?;
    let installed_paths = std::env::split_paths(std::ffi::OsStr::new(&installed_path))
        .take(2)
        .collect::<Vec<_>>();
    assert_eq!(installed_paths, [prefix.join("bin"), prefix.join("sbin")]);
    assert_ne!(script.metadata()?.permissions().mode() & 0o111, 0);
    Ok(())
}

#[test]
#[cfg(unix)]
fn installer_script_rejects_paths_outside_stage() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir()?;
    let stage = tmp.path().join("stage");
    file::create_dir_all(&stage)?;
    let outside = tmp.path().join("outside.sh");
    file::write(&outside, "#!/bin/sh\nexit 0\n")?;
    std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o644))?;
    file::make_symlink(&outside, &stage.join("linked.sh"))?;

    for executable in [
        outside.display().to_string(),
        "../outside.sh".to_string(),
        "linked.sh".to_string(),
    ] {
        let err = run_installer_artifact(
            &stage,
            &InstallerArtifact {
                executable,
                sudo: false,
                args: Vec::new(),
            },
            &BTreeSet::new(),
        )
        .unwrap_err()
        .to_string();

        assert!(err.contains("outside trusted installer roots"));
        assert_eq!(outside.metadata()?.permissions().mode() & 0o111, 0);
    }
    Ok(())
}

#[test]
#[cfg(unix)]
fn installer_script_accepts_preflight_copied_root() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let prefix = tmp.path().join("prefix");
    let _guard = BrewPrefixGuard::set(&prefix);
    file::create_dir_all(prefix.join("bin"))?;
    file::create_dir_all(prefix.join("sbin"))?;
    let stage = tmp.path().join("stage");
    file::create_dir_all(&stage)?;
    let copied = prefix.join("share/example");
    file::create_dir_all(&copied)?;
    let marker = tmp.path().join("installed");
    file::write(
        copied.join("install.sh"),
        "#!/bin/sh\nprintf installed > \"$1\"\n",
    )?;
    file::make_symlink(&copied, &stage.join("payload"))?;

    let copied_files = BTreeSet::from([file::desymlink_path(&copied.join("install.sh"))]);
    run_installer_artifact(
        &stage,
        &InstallerArtifact {
            executable: "payload/install.sh".to_string(),
            sudo: false,
            args: vec![marker.display().to_string()],
        },
        &copied_files,
    )?;

    assert_eq!(file::read_to_string(marker)?, "installed");
    Ok(())
}

#[test]
#[cfg(unix)]
fn installer_script_rejects_unrecorded_file_beneath_copied_target() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir()?;
    let stage = tmp.path().join("stage");
    file::create_dir_all(&stage)?;
    let broad_target = tmp.path().join("prefix");
    file::create_dir_all(broad_target.join("bin"))?;
    let outside = broad_target.join("bin/existing.sh");
    file::write(&outside, "#!/bin/sh\nexit 0\n")?;
    std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o644))?;
    file::make_symlink(&broad_target, &stage.join("payload"))?;
    let copied_files = BTreeSet::from([broad_target.join("copied.txt")]);

    let err = run_installer_artifact(
        &stage,
        &InstallerArtifact {
            executable: "payload/bin/existing.sh".to_string(),
            sudo: false,
            args: Vec::new(),
        },
        &copied_files,
    )
    .unwrap_err()
    .to_string();

    assert!(err.contains("outside trusted installer roots"));
    assert_eq!(outside.metadata()?.permissions().mode() & 0o111, 0);
    Ok(())
}

#[test]
#[cfg(unix)]
fn installer_mutations_are_included_in_durable_symlink_sources() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let prefix = tmp.path().join("prefix");
    let _guard = BrewPrefixGuard::set(&prefix);
    file::create_dir_all(prefix.join("bin"))?;
    file::create_dir_all(prefix.join("sbin"))?;
    let stage = tmp.path().join("stage");
    let source = stage.join("payload");
    file::create_dir_all(&source)?;
    let script = stage.join("install.sh");
    file::write(&script, "#!/bin/sh\nprintf mutated > \"$1\"\n")?;
    let installer = InstallerArtifact {
        executable: "install.sh".to_string(),
        sudo: false,
        args: vec![source.join("generated").display().to_string()],
    };
    let target = tmp.path().join("share/example");
    file::create_dir_all(target.parent().unwrap())?;
    file::make_symlink(&source, &target)?;
    let mut targets = FlightTargetTransaction::default();
    targets.record_installed(target);
    let temporary_caskroom = tmp.path().join("Caskroom/example/.mise-tmp");

    run_installers_before_durabilizing(
        &stage,
        &temporary_caskroom,
        &[installer],
        &mut targets,
        |_| Ok(()),
    )?;

    assert_eq!(
        file::read_to_string(temporary_caskroom.join(".homebrew-staged/payload/generated"))?,
        "mutated"
    );
    Ok(())
}

#[test]
fn parses_installer_script_sudo_and_print_stderr() -> Result<()> {
    let mut cask = test_cask("logi-options+", "2.0.0");
    cask.artifacts = vec![serde_json::json!({
        "installer": [{"script": {
            "executable": "logioptionsplus_installer.app/Contents/MacOS/logioptionsplus_installer",
            "args": ["--quiet"],
            "sudo": true,
            "print_stderr": false
        }}]
    })];

    assert_eq!(
        cask_artifacts(&cask)?.installers,
        [InstallerArtifact {
            executable: "logioptionsplus_installer.app/Contents/MacOS/logioptionsplus_installer"
                .to_string(),
            args: vec!["--quiet".to_string()],
            sudo: true,
        }]
    );

    for (field, value) in [("sudo", "if_needed"), ("print_stderr", "false")] {
        cask.artifacts = vec![serde_json::json!({
            "installer": [{"script": {"executable": "install.sh", field: value}}]
        })];
        let err = cask_artifacts(&cask).unwrap_err().to_string();
        assert_eq!(
            err,
            format!("brew-cask:logi-options+: installer script {field} must be a boolean")
        );
    }
    Ok(())
}

#[test]
#[cfg(unix)]
fn installer_script_expands_homebrew_placeholders() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let prefix = tmp.path().join("prefix");
    let _guard = BrewPrefixGuard::set(&prefix);
    file::create_dir_all(prefix.join("bin"))?;
    file::create_dir_all(prefix.join("sbin"))?;
    let stage = tmp.path().join("stage");
    let script = stage.join("Example Installer.app/Contents/MacOS/install");
    file::create_dir_all(script.parent().unwrap())?;
    let marker = tmp.path().join("args");
    file::write(
        &script,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n",
            marker.display()
        ),
    )?;
    let appdir = tmp.path().join("Applications");
    let cask = test_cask("example", "1.0.0");
    let installer = InstallerArtifact {
        executable:
            "$HOMEBREW_PREFIX/Caskroom/example/1.0.0/Example Installer.app/Contents/MacOS/install"
                .to_string(),
        args: vec![
            "-dir".to_string(),
            "$APPDIR/Example".to_string(),
            "-p".to_string(),
            "$HOMEBREW_PREFIX/Caskroom/example/base".to_string(),
            "-VaddToDockAction$Boolean=false".to_string(),
        ],
        sudo: false,
    };

    let expanded = expand_installer_artifact(&cask, &installer, &stage, &appdir);
    assert_eq!(
        expanded.executable,
        "Example Installer.app/Contents/MacOS/install"
    );
    run_installer_artifact(&stage, &expanded, &BTreeSet::new())?;

    assert_eq!(
        file::read_to_string(marker)?,
        format!(
            "-dir\n{}\n-p\n{}\n-VaddToDockAction$Boolean=false\n",
            appdir.join("Example").display(),
            prefix.join("Caskroom/example/base").display(),
        )
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn installer_script_args_install_into_the_stage() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let prefix = tmp.path().join("prefix");
    let _guard = BrewPrefixGuard::set(&prefix);
    let stage = tmp.path().join("stage");
    let caskroom = tmp.path().join("caskroom");
    file::create_dir_all(&stage)?;
    file::create_dir_all(&caskroom)?;
    file::write(
        stage.join("install.sh"),
        "#!/bin/sh\nmkdir -p \"$2/bin\"\necho tool > \"$2/bin/tool\"\n",
    )?;
    let cask = test_cask("example", "1.0.0");
    let installer = InstallerArtifact {
        executable: "install.sh".to_string(),
        args: vec![
            "-i".to_string(),
            "$HOMEBREW_PREFIX/Caskroom/example/1.0.0/example".to_string(),
        ],
        sudo: false,
    };

    let expanded = expand_installer_artifact(&cask, &installer, &stage, tmp.path());
    run_installer_artifact(&stage, &expanded, &BTreeSet::new())?;

    let binary = BinaryArtifact {
        source: "example/bin/tool".to_string(),
        target: None,
    };
    assert_eq!(
        find_binary_source(&stage, &caskroom, &cask, &binary)?,
        stage.join("example/bin/tool")
    );
    assert!(!prefix.join("Caskroom").exists());
    Ok(())
}

#[test]
fn redirects_only_the_staged_path_in_installer_args() {
    let staged_path = Path::new("/brew/Caskroom/example/1.0.0");
    let stage = Path::new("/stage");
    for (arg, expected) in [
        ("/brew/Caskroom/example/1.0.0", "/stage"),
        ("/brew/Caskroom/example/1.0.0/dir", "/stage/dir"),
        (
            "--prefix=/brew/Caskroom/example/1.0.0/a",
            "--prefix=/stage/a",
        ),
        (
            "/brew/Caskroom/example/1.0.0-beta",
            "/brew/Caskroom/example/1.0.0-beta",
        ),
        (
            "/brew/Caskroom/example/1.0.0/../base",
            "/brew/Caskroom/example/1.0.0/../base",
        ),
        (
            "/backup/brew/Caskroom/example/1.0.0/tool",
            "/backup/brew/Caskroom/example/1.0.0/tool",
        ),
        ("/brew/Caskroom/example/base", "/brew/Caskroom/example/base"),
        ("-q", "-q"),
    ] {
        assert_eq!(redirect_staged_path(arg, staged_path, stage), expected);
    }
}

#[test]
fn structured_copy_restores_external_target_without_status_tracking() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let prefix = tmp.path().join("prefix");
    let _guard = BrewPrefixGuard::set(&prefix);
    let stage = tmp.path().join("stage");
    let source = stage.join("google-cloud-sdk");
    file::create_dir_all(&source)?;
    file::write(source.join("gcloud"), "sdk")?;
    let target = prefix.join("share/google-cloud-sdk");
    file::create_dir_all(&target)?;
    file::write(target.join("old"), "old")?;
    let step = FlightStep::Copy {
        source: FlightPath {
            base: FlightPathBase::StagedPath,
            path: "google-cloud-sdk/.".to_string(),
        },
        target: FlightPath {
            base: FlightPathBase::HomebrewPrefix,
            path: "share/google-cloud-sdk".to_string(),
        },
        recursive: true,
        overwrite: true,
        source_glob: false,
        guards: Vec::new(),
    };
    let mut targets = FlightTargetTransaction::default();
    execute_flight_steps_with_completion(
        &test_cask("gcloud-cli", "580.0.0"),
        &[step],
        &stage,
        Path::new("/Applications"),
        "preflight_steps",
        &mut targets,
        |_, _| Ok(()),
    )?;
    assert!(target.join("gcloud").is_file());
    assert!(!target.join("old").exists());
    assert!(targets.installed_targets().is_empty());
    assert_eq!(
        targets.copied_files(),
        &BTreeSet::from([file::desymlink_path(&target.join("gcloud"))])
    );
    targets.rollback()?;
    assert_eq!(file::read_to_string(target.join("old"))?, "old");
    Ok(())
}

#[test]
fn structured_copy_rollback_removes_target_with_created_parent() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let prefix = tmp.path().join("prefix");
    let _guard = BrewPrefixGuard::set(&prefix);
    let stage = tmp.path().join("stage");
    let source = stage.join("payload");
    file::create_dir_all(&source)?;
    file::write(source.join("installed"), "content")?;
    let target = prefix.join("share/new-parent/payload");
    let copy = FlightStep::Copy {
        source: FlightPath {
            base: FlightPathBase::StagedPath,
            path: "payload/.".to_string(),
        },
        target: FlightPath {
            base: FlightPathBase::HomebrewPrefix,
            path: "share/new-parent/payload".to_string(),
        },
        recursive: true,
        overwrite: true,
        source_glob: false,
        guards: Vec::new(),
    };
    let fail = FlightStep::Copy {
        source: FlightPath {
            base: FlightPathBase::StagedPath,
            path: "missing".to_string(),
        },
        target: FlightPath {
            base: FlightPathBase::HomebrewPrefix,
            path: "share/unused".to_string(),
        },
        recursive: false,
        overwrite: true,
        source_glob: false,
        guards: Vec::new(),
    };

    let err = execute_flight_steps(
        &test_cask("example", "1.0.0"),
        &[copy, fail],
        &stage,
        Path::new("/Applications"),
        "preflight_steps",
    )
    .unwrap_err();

    assert!(format!("{err:#}").contains("was not found"));
    assert!(target.symlink_metadata().is_err());
    Ok(())
}

#[test]
fn cask_metadata_accepts_null_dependencies_and_conflicts() -> Result<()> {
    let cask: Cask = serde_json::from_value(serde_json::json!({
        "token": "example",
        "version": "1.0.0",
        "url": "https://example.com/example.zip",
        "auto_updates": true,
        "depends_on": null,
        "conflicts_with": null
    }))?;
    assert!(cask.depends_on.formula.is_empty());
    assert!(cask.conflicts_with.cask.is_empty());
    assert!(cask.auto_updates);
    Ok(())
}

#[test]
fn cask_metadata_treats_null_auto_updates_as_false() -> Result<()> {
    let cask: Cask = serde_json::from_value(serde_json::json!({
        "token": "example",
        "version": "1.0.0",
        "url": "https://example.com/example.zip",
        "auto_updates": null
    }))?;
    assert!(!cask.auto_updates);
    Ok(())
}

#[test]
fn structured_symlink_preserves_relative_source() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let appdir = tmp.path().join("Applications");
    let target = appdir.join("MeshLab2025.07.app/Contents/MacOS/MeshLab");
    file::create_dir_all(
        target
            .parent()
            .ok_or_else(|| err!("missing target parent"))?,
    )?;
    let step = FlightStep::Symlink {
        source: FlightPath {
            base: FlightPathBase::Literal,
            path: "meshlab".to_string(),
        },
        target: FlightPath {
            base: FlightPathBase::AppDir,
            path: "MeshLab{{version}}.app/Contents/MacOS/MeshLab".to_string(),
        },
        force: false,
        uninstall: false,
        source_glob: false,
        sudo: FlightSudo::Never,
        guards: vec![FlightGuard::UnlessExists(FlightPath {
            base: FlightPathBase::Literal,
            path: target.to_string_lossy().to_string(),
        })],
    };

    execute_flight_steps(
        &test_cask("meshlab", "2025.07"),
        &[step],
        tmp.path(),
        &appdir,
        "postflight_steps",
    )?;

    assert_eq!(std::fs::read_link(target)?, PathBuf::from("meshlab"));
    Ok(())
}

#[test]
fn based_flight_paths_reject_root_escapes() {
    let cask = test_cask("example", "1.0.0");
    let staged = Path::new("/tmp/staged");
    let appdir = Path::new("/Applications");
    for base in [
        FlightPathBase::StagedPath,
        FlightPathBase::AppDir,
        FlightPathBase::HomebrewPrefix,
    ] {
        for path in ["../outside", "/absolute/outside"] {
            let err = resolve_flight_path_with_context(
                &cask,
                &FlightPath {
                    base,
                    path: path.to_string(),
                },
                staged,
                appdir,
            )
            .unwrap_err()
            .to_string();
            assert!(err.contains("invalid structured flight path"));
        }
    }
}

#[test]
#[cfg(unix)]
fn structured_symlink_expands_versioned_glob() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let source_dir = tmp.path().join("tool-2/bin");
    file::create_dir_all(&source_dir)?;
    file::write(source_dir.join("tool"), "binary")?;
    let target_dir = tmp.path().join("links");
    file::create_dir_all(&target_dir)?;
    let step = FlightStep::Symlink {
        source: FlightPath {
            base: FlightPathBase::StagedPath,
            path: "tool-{{version.major}}/bin/*".to_string(),
        },
        target: FlightPath {
            base: FlightPathBase::Literal,
            path: target_dir.to_string_lossy().to_string(),
        },
        force: false,
        uninstall: false,
        source_glob: true,
        sudo: FlightSudo::Never,
        guards: Vec::new(),
    };

    execute_flight_steps(
        &test_cask("tool", "2.3.4"),
        &[step],
        tmp.path(),
        Path::new("/Applications"),
        "postflight_steps",
    )?;

    let link = target_dir.join("tool");
    assert_eq!(
        lexically_normalized_path(&resolve_symlink_target(&link, std::fs::read_link(&link)?)),
        source_dir.join("tool")
    );
    Ok(())
}

#[test]
#[cfg(unix)]
fn structured_symlink_glob_rollback_removes_created_directory() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let staged = tmp.path().join("stage");
    file::create_dir_all(&staged)?;
    file::write(staged.join("one"), "one")?;
    file::write(staged.join("two"), "two")?;
    let target = tmp.path().join("links");
    let step = FlightStep::Symlink {
        source: FlightPath {
            base: FlightPathBase::StagedPath,
            path: "*".to_string(),
        },
        target: FlightPath {
            base: FlightPathBase::Literal,
            path: target.to_string_lossy().to_string(),
        },
        force: false,
        uninstall: false,
        source_glob: true,
        sudo: FlightSudo::Never,
        guards: Vec::new(),
    };
    let mut targets = FlightTargetTransaction::default();

    execute_flight_step(
        &test_cask("example", "1.0.0"),
        &step,
        &staged,
        Path::new("/Applications"),
        &mut targets,
    )?;
    assert!(target.is_dir());
    assert_eq!(
        targets.installed_directories(),
        std::slice::from_ref(&target)
    );
    assert!(!targets.installed_targets().contains(&target));
    assert_eq!(
        targets.uninstall_targets(),
        &BTreeMap::from([(target.join("one"), false), (target.join("two"), false),])
    );

    targets.rollback()?;

    assert!(target.symlink_metadata().is_err());

    file::create_dir_all(&target)?;
    let mut upgrade_targets = FlightTargetTransaction::default();
    upgrade_targets.previous_directories.insert(target.clone());
    execute_flight_step(
        &test_cask("example", "2.0.0"),
        &step,
        &staged,
        Path::new("/Applications"),
        &mut upgrade_targets,
    )?;
    assert_eq!(upgrade_targets.installed_directories(), [target]);
    upgrade_targets.commit()?;
    Ok(())
}

#[test]
fn obsolete_flight_directories_remove_only_empty_unclaimed_directories() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let empty = tmp.path().join("empty");
    let occupied = tmp.path().join("occupied");
    let current = tmp.path().join("current");
    for directory in [&empty, &occupied, &current] {
        file::create_dir_all(directory)?;
    }
    file::write(occupied.join("user-file"), "keep")?;
    let previous = BTreeSet::from([empty.clone(), occupied.clone(), current.clone()]);

    remove_obsolete_flight_directories(&previous, std::slice::from_ref(&current))?;

    assert!(empty.symlink_metadata().is_err());
    assert!(occupied.join("user-file").is_file());
    assert!(current.is_dir());
    Ok(())
}

#[test]
fn structured_symlink_rejects_empty_glob() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let target = tmp.path().join("links");
    let step = FlightStep::Symlink {
        source: FlightPath {
            base: FlightPathBase::StagedPath,
            path: "missing/*".to_string(),
        },
        target: FlightPath {
            base: FlightPathBase::Literal,
            path: target.to_string_lossy().to_string(),
        },
        force: false,
        uninstall: false,
        source_glob: true,
        sudo: FlightSudo::Never,
        guards: Vec::new(),
    };

    let err = execute_flight_steps(
        &test_cask("tool", "1.0.0"),
        &[step],
        tmp.path(),
        Path::new("/Applications"),
        "postflight_steps",
    )
    .unwrap_err();
    let err = format!("{err:#}");

    assert!(err.contains("did not match any paths"));
    assert!(target.symlink_metadata().is_err());
    Ok(())
}

#[test]
#[cfg(unix)]
fn structured_symlink_glob_replaces_dangling_target() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let source_dir = tmp.path().join("bin");
    file::create_dir_all(&source_dir)?;
    file::write(source_dir.join("one"), "one")?;
    file::write(source_dir.join("two"), "two")?;
    let target = tmp.path().join("links");
    file::make_symlink(Path::new("missing"), &target)?;
    let step = FlightStep::Symlink {
        source: FlightPath {
            base: FlightPathBase::StagedPath,
            path: "bin/*".to_string(),
        },
        target: FlightPath {
            base: FlightPathBase::Literal,
            path: target.to_string_lossy().to_string(),
        },
        force: false,
        uninstall: false,
        source_glob: true,
        sudo: FlightSudo::Never,
        guards: Vec::new(),
    };

    execute_flight_steps(
        &test_cask("tool", "1.0.0"),
        &[step],
        tmp.path(),
        Path::new("/Applications"),
        "postflight_steps",
    )?;

    assert!(target.is_dir());
    for name in ["one", "two"] {
        let link = target.join(name);
        assert_eq!(
            lexically_normalized_path(&resolve_symlink_target(&link, std::fs::read_link(&link)?)),
            source_dir.join(name)
        );
    }
    Ok(())
}

#[test]
#[cfg(unix)]
fn structured_symlink_replaces_directory_symlink_without_following_it() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let source = tmp.path().join("source");
    let unrelated = tmp.path().join("unrelated");
    let target = tmp.path().join("target");
    file::write(&source, "source")?;
    file::create_dir_all(&unrelated)?;
    file::make_symlink(&unrelated, &target)?;
    let step = FlightStep::Symlink {
        source: FlightPath {
            base: FlightPathBase::Literal,
            path: source.to_string_lossy().to_string(),
        },
        target: FlightPath {
            base: FlightPathBase::Literal,
            path: target.to_string_lossy().to_string(),
        },
        force: true,
        uninstall: false,
        source_glob: false,
        sudo: FlightSudo::Never,
        guards: Vec::new(),
    };

    execute_flight_steps(
        &test_cask("tool", "1.0.0"),
        &[step],
        tmp.path(),
        Path::new("/Applications"),
        "postflight_steps",
    )?;

    assert_eq!(
        lexically_normalized_path(&resolve_symlink_target(
            &target,
            std::fs::read_link(&target)?
        )),
        source
    );
    assert!(std::fs::read_dir(unrelated)?.next().is_none());
    Ok(())
}

#[test]
fn forced_symlink_command_uses_replacement_flags() {
    let no_dereference = if cfg!(target_os = "macos") {
        "-h"
    } else {
        "-n"
    };
    assert_eq!(
        symlink_command_args(Path::new("source"), Path::new("target")),
        ["-s", "-f", no_dereference, "--", "source", "target"]
    );
}

#[test]
#[cfg(unix)]
fn flight_guards_match_homebrew_for_dangling_symlinks() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let dangling = tmp.path().join("dangling");
    std::os::unix::fs::symlink("missing", &dangling)?;
    let cask = test_cask("example", "1.0.0");
    let path = FlightPath {
        base: FlightPathBase::Literal,
        path: dangling.to_string_lossy().to_string(),
    };

    assert!(!flight_guard_matches(
        &cask,
        &FlightGuard::IfExists(path.clone()),
        tmp.path(),
        Path::new("/Applications"),
    )?);
    assert!(flight_guard_matches(
        &cask,
        &FlightGuard::UnlessExists(path),
        tmp.path(),
        Path::new("/Applications"),
    )?);
    Ok(())
}

#[test]
#[cfg(unix)]
fn structured_symlink_replaces_dangling_target_without_force() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let source = tmp.path().join("source");
    let target = tmp.path().join("target");
    file::write(&source, "source")?;
    file::make_symlink(Path::new("missing"), &target)?;
    let step = FlightStep::Symlink {
        source: FlightPath {
            base: FlightPathBase::Literal,
            path: source.to_string_lossy().to_string(),
        },
        target: FlightPath {
            base: FlightPathBase::Literal,
            path: target.to_string_lossy().to_string(),
        },
        force: false,
        uninstall: false,
        source_glob: false,
        sudo: FlightSudo::Never,
        guards: vec![FlightGuard::UnlessExists(FlightPath {
            base: FlightPathBase::Literal,
            path: target.to_string_lossy().to_string(),
        })],
    };

    execute_flight_steps(
        &test_cask("example", "1.0.0"),
        &[step],
        tmp.path(),
        Path::new("/Applications"),
        "postflight_steps",
    )?;

    assert_eq!(
        lexically_normalized_path(&resolve_symlink_target(
            &target,
            std::fs::read_link(&target)?
        )),
        source
    );
    Ok(())
}

#[test]
#[cfg(unix)]
fn structured_symlink_replaces_previous_owned_target_without_force() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let stage = tmp.path().join("stage");
    let old_source = tmp.path().join("old");
    let new_source = stage.join("new");
    let target = tmp.path().join("target");
    file::create_dir_all(&stage)?;
    file::write(&old_source, "old")?;
    file::write(&new_source, "new")?;
    file::make_symlink(&old_source, &target)?;
    let step = FlightStep::Symlink {
        source: FlightPath {
            base: FlightPathBase::StagedPath,
            path: "new".to_string(),
        },
        target: FlightPath {
            base: FlightPathBase::Literal,
            path: target.to_string_lossy().to_string(),
        },
        force: false,
        uninstall: false,
        source_glob: false,
        sudo: FlightSudo::Never,
        guards: Vec::new(),
    };
    let mut targets = FlightTargetTransaction::default();
    targets.previous_symlinks.insert(target.clone());

    execute_flight_step(
        &test_cask("example", "2.0.0"),
        &step,
        &stage,
        Path::new("/Applications"),
        &mut targets,
    )?;
    assert_eq!(std::fs::read_link(&target)?, new_source);

    targets.rollback()?;
    assert_eq!(std::fs::read_link(target)?, old_source);
    Ok(())
}

#[test]
#[cfg(unix)]
fn structured_symlink_rollback_removes_link_with_created_parent() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let stage = tmp.path().join("stage");
    let source = stage.join("source");
    let target = tmp.path().join("external/nested/target");
    file::create_dir_all(&stage)?;
    file::create_dir_all(tmp.path().join("external"))?;
    file::write(&source, "source")?;
    let step = FlightStep::Symlink {
        source: FlightPath {
            base: FlightPathBase::StagedPath,
            path: "source".to_string(),
        },
        target: FlightPath {
            base: FlightPathBase::Literal,
            path: target.to_string_lossy().to_string(),
        },
        force: false,
        uninstall: false,
        source_glob: false,
        sudo: FlightSudo::Never,
        guards: Vec::new(),
    };
    let mut targets = FlightTargetTransaction::default();

    execute_flight_step(
        &test_cask("example", "1.0.0"),
        &step,
        &stage,
        Path::new("/Applications"),
        &mut targets,
    )?;
    assert!(target.symlink_metadata()?.file_type().is_symlink());

    targets.rollback()?;
    assert!(target.symlink_metadata().is_err());
    Ok(())
}

#[test]
#[cfg(unix)]
fn structured_symlink_force_refuses_to_replace_directory() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let source = tmp.path().join("source");
    let target = tmp.path().join("target");
    let link = target.join("source");
    file::write(&source, "source")?;
    file::create_dir_all(&link)?;
    file::write(link.join("keep"), "keep")?;
    let step = FlightStep::Symlink {
        source: FlightPath {
            base: FlightPathBase::Literal,
            path: source.to_string_lossy().to_string(),
        },
        target: FlightPath {
            base: FlightPathBase::Literal,
            path: target.to_string_lossy().to_string(),
        },
        force: true,
        uninstall: false,
        source_glob: false,
        sudo: FlightSudo::Never,
        guards: Vec::new(),
    };

    let err = execute_flight_steps(
        &test_cask("example", "1.0.0"),
        &[step],
        tmp.path(),
        Path::new("/Applications"),
        "postflight_steps",
    )
    .unwrap_err();

    assert!(format!("{err:#}").contains("refusing to replace structured symlink directory"));
    assert_eq!(file::read_to_string(link.join("keep"))?, "keep");
    Ok(())
}

#[test]
fn flight_target_transaction_restores_replaced_target() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let target = tmp.path().join("target");
    file::write(&target, "original")?;
    {
        let mut transaction = FlightTargetTransaction::default();
        transaction.protect(&target)?;
        let backup = transaction.backups[0].backup.as_ref().unwrap();
        let recovery = flight_backup_recovery_path(backup);
        assert!(recovery.is_file());
        assert_ne!(recovery.parent(), backup.parent());
        file::write(&target, "replacement")?;
    }
    assert_eq!(file::read_to_string(target)?, "original");
    Ok(())
}

#[test]
fn flight_target_transaction_retries_failed_restore() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let target = tmp.path().join("missing/target");
    let backup = tmp.path().join("backup");
    file::write(&backup, "original")?;
    let recovery = flight_backup_recovery_path(&backup);
    let target_parent = resolved_parent(&target)?;
    let backup_parent = Some(resolved_parent(&backup)?);
    let record = FlightRecoveryRecord {
        target: target.clone(),
        backup: Some(backup.clone()),
        target_parent: target_parent.clone(),
        backup_parent: backup_parent.clone(),
        receipt_caskroom: None,
        elevate: true,
    };
    write_durable_file(&recovery, &serde_json::to_vec_pretty(&record)?)?;
    let mut transaction = FlightTargetTransaction {
        backups: vec![ArtifactLinkBackup {
            target: target.clone(),
            backup: Some(backup.clone()),
            target_parent,
            backup_parent,
            elevate: true,
        }],
        receipt_caskroom: None,
        installed: Vec::new(),
        uninstall: BTreeMap::new(),
        previous_symlinks: BTreeSet::new(),
        copied_files: BTreeSet::new(),
        previous_directories: BTreeSet::new(),
        installed_directories: Vec::new(),
        committed: false,
    };

    assert!(transaction.rollback().is_err());
    assert_eq!(transaction.backups.len(), 1);
    assert!(backup.is_file());
    assert!(recovery.is_file());

    file::create_dir_all(target.parent().unwrap())?;
    transaction.rollback()?;
    assert!(transaction.backups.is_empty());
    assert_eq!(file::read_to_string(target)?, "original");
    assert!(recovery.symlink_metadata().is_err());
    Ok(())
}

#[test]
fn recovers_interrupted_flight_target_transaction() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let target = tmp.path().join("target");
    file::write(&target, "original")?;
    let mut transaction = FlightTargetTransaction::default();
    transaction.protect(&target)?;
    let backup = transaction.backups[0].backup.as_ref().unwrap();
    let recovery = flight_backup_recovery_path(backup);
    std::mem::forget(transaction);

    recover_flight_backup(&recovery)?;

    assert_eq!(file::read_to_string(&target)?, "original");
    assert!(recovery.symlink_metadata().is_err());
    Ok(())
}

#[test]
fn recovers_interrupted_new_flight_target() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let target = tmp.path().join("target");
    let mut transaction = FlightTargetTransaction::default();
    transaction.protect(&target)?;
    let recovery = flight_absent_recovery_path(&target);
    assert!(recovery.is_file());
    file::make_symlink(Path::new("source"), &target)?;
    std::mem::forget(transaction);

    recover_flight_backup(&recovery)?;

    assert!(target.symlink_metadata().is_err());
    assert!(recovery.symlink_metadata().is_err());
    Ok(())
}

#[test]
fn interrupted_new_flight_target_preserves_completed_receipt() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let target = tmp.path().join("target");
    let caskroom = tmp.path().join("Caskroom/example/1.0.0");
    file::create_dir_all(&caskroom)?;
    let mut transaction = FlightTargetTransaction::default();
    transaction.receipt_caskroom = Some(caskroom.clone());
    transaction.protect(&target)?;
    let recovery = flight_absent_recovery_path(&target);
    file::make_symlink(Path::new("source"), &target)?;
    let receipt = CaskReceipt {
        schema_version: 3,
        version: "1.0.0".to_string(),
        auto_updates: false,
        metadata_only_apps: Vec::new(),
        apps: Vec::new(),
        binaries: Vec::new(),
        fonts: Vec::new(),
        completions: Vec::new(),
        flight_directories: Vec::new(),
        generic: Vec::new(),
        pkg_ids: Vec::new(),
        targets: vec![CaskTargetRecord {
            path: target.clone(),
            fingerprint: cask_target_fingerprint(&target)?,
            uninstall: Some(true),
        }],
        prune_safe: false,
        prune_blocker: None,
        zap: None,
        official_tap: None,
    };
    file::write(
        caskroom.join(".mise-cask.toml"),
        toml::to_string_pretty(&receipt)?,
    )?;
    std::mem::forget(transaction);

    recover_flight_backup(&recovery)?;

    assert!(target.is_symlink());
    assert!(recovery.symlink_metadata().is_err());
    Ok(())
}

#[test]
fn interrupted_flight_recovery_preserves_recreated_target_and_backup() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let target = tmp.path().join("target");
    file::write(&target, "original")?;
    let mut transaction = FlightTargetTransaction::default();
    transaction.protect(&target)?;
    let backup = transaction.backups[0].backup.as_ref().unwrap().clone();
    let recovery = flight_backup_recovery_path(&backup);
    file::write(&target, "recreated")?;
    std::mem::forget(transaction);

    recover_flight_backup(&recovery)?;

    assert_eq!(file::read_to_string(&target)?, "recreated");
    assert_eq!(file::read_to_string(&backup)?, "original");
    assert!(recovery.is_file());

    let mut retry = FlightTargetTransaction::default();
    let err = retry.protect(&target).unwrap_err().to_string();
    assert!(err.contains("unresolved recovery"));
    assert_eq!(file::read_to_string(&backup)?, "original");

    file::remove_all(&target)?;
    recover_flight_backup(&recovery)?;
    assert_eq!(file::read_to_string(&target)?, "original");
    assert!(backup.symlink_metadata().is_err());
    assert!(recovery.symlink_metadata().is_err());
    Ok(())
}

#[test]
fn invalid_flight_recovery_does_not_block_later_installs() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let target = tmp.path().join("missing/target");
    let backup = tmp.path().join("backup");
    file::write(&backup, "original")?;
    let recovery = flight_backup_recovery_path(&backup);
    let record = FlightRecoveryRecord {
        target,
        backup: Some(backup.clone()),
        target_parent: tmp.path().join("unexpected-target-parent"),
        backup_parent: Some(resolved_parent(&backup)?),
        receipt_caskroom: None,
        elevate: true,
    };
    write_durable_file(&recovery, &serde_json::to_vec_pretty(&record)?)?;

    recover_flight_backup_or_warn(&recovery);

    assert!(recovery.is_file());
    assert_eq!(file::read_to_string(backup)?, "original");
    file::remove_all(recovery)?;
    Ok(())
}

#[test]
fn flight_recovery_rejects_backup_without_recorded_parent() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let target = tmp.path().join("target");
    let backup = tmp.path().join("backup");
    file::write(&backup, "original")?;
    let recovery = flight_backup_recovery_path(&backup);
    let record = FlightRecoveryRecord {
        target: target.clone(),
        backup: Some(backup.clone()),
        target_parent: resolved_parent(&target)?,
        backup_parent: None,
        receipt_caskroom: None,
        elevate: true,
    };
    write_durable_file(&recovery, &serde_json::to_vec_pretty(&record)?)?;

    let err = recover_flight_backup(&recovery).unwrap_err().to_string();

    assert!(err.contains("refusing to restore flight target through a changed parent"));
    assert!(backup.is_file());
    assert!(recovery.is_file());
    Ok(())
}

#[test]
fn flight_commit_reports_backup_without_recorded_parent() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let target = tmp.path().join("target");
    let backup = tmp.path().join("backup");
    file::write(&backup, "original")?;
    let mut transaction = FlightTargetTransaction {
        backups: vec![ArtifactLinkBackup {
            target: target.clone(),
            backup: Some(backup.clone()),
            target_parent: resolved_parent(&target)?,
            backup_parent: None,
            elevate: false,
        }],
        receipt_caskroom: None,
        installed: Vec::new(),
        uninstall: BTreeMap::new(),
        previous_symlinks: BTreeSet::new(),
        copied_files: BTreeSet::new(),
        previous_directories: BTreeSet::new(),
        installed_directories: Vec::new(),
        committed: false,
    };

    let err = transaction.commit().unwrap_err().to_string();

    assert!(err.contains("has no recorded parent"));
    assert!(backup.is_file());
    Ok(())
}

#[test]
#[cfg(unix)]
fn stale_flight_recovery_temp_file_does_not_block_recovery() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir()?;
    let recovery_root = tmp.path().join("recovery");
    let stale = recovery_root.join("stale.tmp");
    file::create_dir_all(&stale)?;
    file::write(stale.join("locked"), "content")?;
    std::fs::set_permissions(&stale, std::fs::Permissions::from_mode(0o000))?;

    let target = tmp.path().join("target");
    let backup = tmp.path().join("backup");
    file::write(&backup, "original")?;
    let recovery = recovery_root.join("valid.recovery");
    let record = FlightRecoveryRecord {
        target: target.clone(),
        backup: Some(backup.clone()),
        target_parent: resolved_parent(&target)?,
        backup_parent: Some(resolved_parent(&backup)?),
        receipt_caskroom: None,
        elevate: true,
    };
    write_durable_file(&recovery, &serde_json::to_vec_pretty(&record)?)?;

    recover_flight_backups_in(&recovery_root)?;

    assert_eq!(file::read_to_string(target)?, "original");
    assert!(recovery.symlink_metadata().is_err());
    assert!(stale.symlink_metadata().is_ok());
    std::fs::set_permissions(&stale, std::fs::Permissions::from_mode(0o700))?;
    Ok(())
}

#[test]
#[cfg(unix)]
fn flight_target_rollback_rejects_swapped_parent() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let prefix = tmp.path().join("prefix");
    let target = prefix.join("bin/example");
    file::create_dir_all(target.parent().unwrap())?;
    file::write(&target, "original")?;
    let mut transaction = FlightTargetTransaction::default();
    transaction.protect(&target)?;

    let saved_prefix = tmp.path().join("saved-prefix");
    file::rename(&prefix, &saved_prefix)?;
    let external = tmp.path().join("external");
    file::create_dir_all(external.join("bin"))?;
    let external_target = external.join("bin/example");
    file::write(&external_target, "external")?;
    file::make_symlink(&external, &prefix)?;

    assert!(transaction.rollback().is_err());
    assert_eq!(file::read_to_string(&external_target)?, "external");
    assert_eq!(transaction.backups.len(), 1);

    file::remove_file(&prefix)?;
    file::rename(&saved_prefix, &prefix)?;
    transaction.rollback()?;
    assert_eq!(file::read_to_string(&target)?, "original");
    Ok(())
}

#[test]
#[cfg(unix)]
fn flight_target_backup_survives_app_replacement() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let app = tmp.path().join("Example.app");
    let target = app.join("Contents/MacOS/example-link");
    file::create_dir_all(target.parent().unwrap())?;
    file::make_symlink(Path::new("original"), &target)?;
    let mut transaction = FlightTargetTransaction::default();

    transaction.protect(&target)?;
    let backup = transaction.backups[0].backup.as_ref().unwrap().clone();
    assert_eq!(backup.parent(), app.parent());
    file::remove_all(&app)?;
    file::create_dir_all(target.parent().unwrap())?;
    file::make_symlink(Path::new("replacement"), &target)?;

    transaction.rollback()?;
    assert_eq!(std::fs::read_link(target)?, PathBuf::from("original"));
    Ok(())
}

#[test]
#[cfg(unix)]
fn receipt_flight_symlinks_exclude_standard_and_drifted_targets() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let binary = tmp.path().join("bin/example");
    let flight = tmp.path().join("share/example");
    let retained = tmp.path().join("share/retained");
    let drifted = tmp.path().join("share/drifted");
    file::create_dir_all(binary.parent().unwrap())?;
    file::create_dir_all(flight.parent().unwrap())?;
    file::make_symlink(Path::new("binary-source"), &binary)?;
    file::make_symlink(Path::new("flight-source"), &flight)?;
    file::make_symlink(Path::new("retained-source"), &retained)?;
    file::make_symlink(Path::new("original-source"), &drifted)?;
    let records = [&binary, &flight, &retained, &drifted]
        .into_iter()
        .map(|path| {
            Ok(CaskTargetRecord {
                path: path.clone(),
                fingerprint: cask_target_fingerprint(path)?,
                uninstall: if path == &retained {
                    Some(false)
                } else if path == &binary {
                    None
                } else {
                    Some(true)
                },
            })
        })
        .collect::<Result<Vec<_>>>()?;
    file::remove_file(&drifted)?;
    file::make_symlink(Path::new("changed-source"), &drifted)?;
    let receipt = CaskReceipt {
        schema_version: 3,
        version: "1.0.0".to_string(),
        auto_updates: false,
        metadata_only_apps: Vec::new(),
        apps: Vec::new(),
        binaries: vec![binary],
        fonts: Vec::new(),
        completions: Vec::new(),
        flight_directories: Vec::new(),
        generic: Vec::new(),
        pkg_ids: Vec::new(),
        targets: records,
        prune_safe: false,
        prune_blocker: None,
        zap: None,
        official_tap: None,
    };

    assert_eq!(receipt_flight_symlink_targets(&receipt)?, vec![flight]);
    Ok(())
}

#[test]
fn staged_symlink_sources_become_caskroom_owned() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let stage = tmp.path().join("stage");
    let source = stage.join("AndroidNDK.app/Contents/NDK");
    file::create_dir_all(&source)?;
    file::write(source.join("ndk-build"), "binary")?;
    let temporary_caskroom = tmp.path().join("Caskroom/android-ndk/.mise-tmp");
    let target = tmp.path().join("share/android-ndk");
    let mut targets = FlightTargetTransaction::default();
    targets.protect(&target)?;
    file::create_dir_all(
        target
            .parent()
            .ok_or_else(|| err!("missing target parent"))?,
    )?;
    file::make_symlink(&source, &target)?;
    targets.record_installed(target.clone());

    durabilize_staged_symlink_targets(&stage, &temporary_caskroom, &mut targets)?;

    assert_eq!(
        std::fs::read_link(&target)?,
        temporary_caskroom.join(".homebrew-staged/AndroidNDK.app/Contents/NDK")
    );
    assert!(
        temporary_caskroom
            .join(".homebrew-staged/AndroidNDK.app/Contents/NDK/ndk-build")
            .is_file()
    );
    targets.commit()?;
    Ok(())
}

#[test]
fn staged_symlink_source_copies_reachable_internal_links() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let stage = tmp.path().join("stage");
    let source = stage.join("pkg/bin");
    let shared = stage.join("shared/data");
    file::create_dir_all(&source)?;
    file::create_dir_all(&shared)?;
    file::write(shared.join("value"), "content")?;
    file::make_symlink(&shared, &source.join("absolute"))?;
    file::make_symlink(Path::new("../../shared/data"), &source.join("relative"))?;
    let temporary_caskroom = tmp.path().join("Caskroom/example/.mise-tmp");
    let target = tmp.path().join("share/example");
    let mut targets = FlightTargetTransaction::default();
    targets.protect(&target)?;
    file::create_dir_all(target.parent().unwrap())?;
    file::make_symlink(&source, &target)?;
    targets.record_installed(target.clone());

    durabilize_staged_symlink_targets(&stage, &temporary_caskroom, &mut targets)?;

    let owned_stage = temporary_caskroom.join(".homebrew-staged");
    assert_eq!(
        std::fs::read_link(owned_stage.join("pkg/bin/absolute"))?,
        owned_stage.join("shared/data")
    );
    assert_eq!(
        std::fs::read_link(owned_stage.join("pkg/bin/relative"))?,
        PathBuf::from("../../shared/data")
    );
    assert_eq!(
        file::read_to_string(owned_stage.join("pkg/bin/absolute/value"))?,
        "content"
    );
    assert_eq!(
        file::read_to_string(owned_stage.join("pkg/bin/relative/value"))?,
        "content"
    );
    targets.commit()?;
    Ok(())
}

#[test]
fn staged_symlink_source_preserves_link_to_external_referent() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let stage = tmp.path().join("stage");
    let external = tmp.path().join("external");
    file::create_dir_all(&stage)?;
    file::create_dir_all(&external)?;
    file::write(external.join("value"), "content")?;
    let staged_link = stage.join("external-link");
    file::make_symlink(&external, &staged_link)?;
    let temporary_caskroom = tmp.path().join("Caskroom/example/.mise-tmp");
    let target = tmp.path().join("share/example");
    file::create_dir_all(target.parent().unwrap())?;
    file::make_symlink(&staged_link, &target)?;
    let mut targets = FlightTargetTransaction::default();
    targets.protect(&target)?;
    file::make_symlink(&staged_link, &target)?;
    targets.record_installed(target.clone());

    durabilize_staged_symlink_targets(&stage, &temporary_caskroom, &mut targets)?;

    let durable = temporary_caskroom.join(".homebrew-staged/external-link");
    assert_eq!(std::fs::read_link(&target)?, durable);
    assert_eq!(std::fs::read_link(&durable)?, external);
    file::remove_all(&stage)?;
    assert_eq!(file::read_to_string(target.join("value"))?, "content");
    targets.commit()?;
    Ok(())
}

#[test]
fn staged_symlink_source_accepts_canonical_stage_spelling() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let real_parent = tmp.path().join("real");
    let real_stage = real_parent.join("stage");
    file::create_dir_all(&real_stage)?;
    file::write(real_stage.join("value"), "content")?;
    let alias_parent = tmp.path().join("alias");
    file::make_symlink(&real_parent, &alias_parent)?;
    let stage = alias_parent.join("stage");
    let temporary_caskroom = tmp.path().join("Caskroom/example/.mise-tmp");
    let target = tmp.path().join("share/example");
    file::create_dir_all(target.parent().unwrap())?;
    let mut targets = FlightTargetTransaction::default();
    targets.protect(&target)?;
    file::make_symlink(&real_stage, &target)?;
    targets.record_installed(target.clone());

    durabilize_staged_symlink_targets(&stage, &temporary_caskroom, &mut targets)?;

    assert_eq!(file::read_to_string(target.join("value"))?, "content");
    targets.commit()?;
    Ok(())
}

#[test]
fn staged_artifact_closure_merges_a_parent_after_its_child() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let stage = tmp.path().join("stage");
    let parent = stage.join("parent");
    file::create_dir_all(&parent)?;
    file::write(parent.join("first"), "first")?;
    file::write(parent.join("second"), "second")?;
    let owned = tmp.path().join("owned");

    copy_staged_artifact_closure(&stage, &owned, &parent.join("first"))?;
    copy_staged_artifact_closure(&stage, &owned, &parent)?;

    assert_eq!(file::read_to_string(owned.join("parent/first"))?, "first");
    assert_eq!(file::read_to_string(owned.join("parent/second"))?, "second");
    Ok(())
}

#[test]
#[cfg(unix)]
fn staged_artifact_closure_rejects_intermediate_symlink_escape() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let stage = tmp.path().join("stage");
    let outside = tmp.path().join("outside");
    file::create_dir_all(&stage)?;
    file::create_dir_all(&outside)?;
    file::write(outside.join("secret"), "secret")?;
    file::make_symlink(&outside, &stage.join("link"))?;
    let owned = tmp.path().join("owned");

    let err = copy_staged_artifact_closure(&stage, &owned, &stage.join("link/secret"))
        .unwrap_err()
        .to_string();

    assert!(err.contains("escaped extraction root"));
    assert!(owned.symlink_metadata().is_err());
    Ok(())
}

#[test]
#[cfg(unix)]
fn structured_symlink_inside_stage_uses_relative_source() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let stage = tmp.path().join("stage");
    file::create_dir_all(stage.join("source"))?;
    let link = stage.join("nested/link");
    let step = FlightStep::Symlink {
        source: FlightPath {
            base: FlightPathBase::StagedPath,
            path: "source".to_string(),
        },
        target: FlightPath {
            base: FlightPathBase::StagedPath,
            path: "nested/link".to_string(),
        },
        force: false,
        uninstall: false,
        source_glob: false,
        sudo: FlightSudo::Never,
        guards: Vec::new(),
    };

    execute_flight_steps(
        &test_cask("example", "1.0.0"),
        &[step],
        &stage,
        Path::new("/Applications"),
        "preflight_steps",
    )?;

    assert_eq!(std::fs::read_link(link)?, PathBuf::from("../source"));
    Ok(())
}

#[test]
fn internal_staged_symlinks_remain_relative_and_untracked() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let stage = tmp.path().join("stage");
    let source = stage.join("Example.app/Contents/Resources/data");
    let link = stage.join("Example.app/Contents/data");
    file::create_dir_all(&source)?;
    file::create_dir_all(link.parent().unwrap())?;
    file::make_symlink(Path::new("Resources/data"), &link)?;
    let temporary_caskroom = tmp.path().join("Caskroom/example/.mise-tmp");
    let mut targets = FlightTargetTransaction::default();
    targets.record_installed(link.clone());

    durabilize_staged_symlink_targets(&stage, &temporary_caskroom, &mut targets)?;

    assert_eq!(std::fs::read_link(&link)?, PathBuf::from("Resources/data"));
    assert!(temporary_caskroom.symlink_metadata().is_err());
    Ok(())
}

#[test]
fn temporary_caskroom_symlink_sources_follow_activation() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let temporary_caskroom = tmp.path().join("Caskroom/example/.mise-tmp");
    let final_caskroom = tmp.path().join("Caskroom/example/1.0.0");
    let source = temporary_caskroom.join("bin/example");
    file::create_dir_all(source.parent().unwrap())?;
    file::write(&source, "binary")?;
    let target = tmp.path().join("bin/example");
    file::create_dir_all(target.parent().unwrap())?;
    let mut targets = FlightTargetTransaction::default();
    targets.protect(&target)?;
    file::make_symlink(&source, &target)?;
    targets.record_installed(target.clone());
    file::rename(&temporary_caskroom, &final_caskroom)?;

    retarget_transient_symlinks(
        &temporary_caskroom,
        &final_caskroom,
        &final_caskroom,
        &targets,
    )?;

    assert_eq!(
        std::fs::read_link(target)?,
        final_caskroom.join("bin/example")
    );
    targets.commit()?;
    Ok(())
}

#[test]
fn internal_temporary_caskroom_symlinks_follow_activation() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let temporary_caskroom = tmp.path().join("Caskroom/example/.mise-tmp");
    let final_caskroom = tmp.path().join("Caskroom/example/1.0.0");
    let source = temporary_caskroom.join("share/example/source");
    let target = temporary_caskroom.join("share/example/target");
    file::create_dir_all(source.parent().unwrap())?;
    file::write(&source, "content")?;
    file::make_symlink(&source, &target)?;
    file::rename(&temporary_caskroom, &final_caskroom)?;
    let installed_target = final_caskroom.join("share/example/target");

    retarget_transient_symlinks(
        &temporary_caskroom,
        &final_caskroom,
        &final_caskroom,
        &FlightTargetTransaction::default(),
    )?;

    assert_eq!(
        std::fs::read_link(installed_target)?,
        final_caskroom.join("share/example/source")
    );
    Ok(())
}

#[test]
fn parses_zoom_terminate_process_step() -> Result<()> {
    let mut cask = test_cask("zoom", "7.1.5.84650");
    cask.artifacts = vec![
        serde_json::json!({"uninstall": [{"pkgutil": "us.zoom.pkg.videomeeting"}]}),
        serde_json::json!({"pkg": ["zoomusInstallerFull.pkg"]}),
        serde_json::json!({
            "postflight_steps": [{
                "steps": [{
                    "type": "terminate_process",
                    "name": "/Applications/zoom.us.app",
                    "match": "full",
                    "attempts": 3,
                    "notices": [
                        "The Zoom package postinstall script launches the Zoom app",
                        "Attempting to close zoom.us.app to avoid unwanted user intervention"
                    ],
                    "failure_message": "Unable to forcibly close zoom.us.app"
                }]
            }]
        }),
    ];

    assert_eq!(
        cask_artifacts(&cask)?.postflight_steps,
        vec![FlightStep::TerminateProcess {
            name: "/Applications/zoom.us.app".to_string(),
            match_mode: ProcessMatch::Full,
            sudo: false,
            attempts: 3,
            must_succeed: false,
            notices: vec![
                "The Zoom package postinstall script launches the Zoom app".to_string(),
                "Attempting to close zoom.us.app to avoid unwanted user intervention".to_string(),
            ],
            failure_message: Some("Unable to forcibly close zoom.us.app".to_string()),
        }]
    );
    Ok(())
}

#[test]
fn completed_flight_action_names_are_receipt_stable() -> Result<()> {
    let cask = test_cask("example", "1.0.0");
    let stage = tempfile::tempdir()?;
    let source = stage.path().join("obsolete");
    std::fs::write(&source, "remove me")?;
    let steps = vec![FlightStep::Remove {
        paths: vec![FlightPath {
            path: "obsolete".to_string(),
            base: FlightPathBase::StagedPath,
        }],
        recursive: false,
    }];
    let mut completed = Vec::new();
    let mut targets = FlightTargetTransaction::default();

    execute_flight_steps_with_completion(
        &cask,
        &steps,
        stage.path(),
        Path::new("/Applications"),
        "postflight_steps",
        &mut targets,
        |index, step| {
            completed.push(format!("postflight_steps[{index}]:{}", step.kind()));
            Ok(())
        },
    )?;

    assert_eq!(completed, ["postflight_steps[0]:remove"]);
    assert!(!source.exists());
    Ok(())
}

#[test]
fn terminate_process_has_explicit_completed_action_kind() {
    let step = FlightStep::TerminateProcess {
        name: "zoom.us.app".to_string(),
        match_mode: ProcessMatch::Name,
        sudo: false,
        attempts: 1,
        must_succeed: false,
        notices: Vec::new(),
        failure_message: None,
    };

    assert_eq!(step.kind(), "terminate_process");
}

#[test]
fn terminate_process_defaults_match_homebrew() -> Result<()> {
    let cask = test_cask("example", "1.0.0");
    let step = parse_flight_step(
        &cask,
        "postflight_steps",
        &serde_json::json!({"type": "terminate_process", "name": "Example"}),
    )?;
    assert_eq!(
        step,
        FlightStep::TerminateProcess {
            name: "Example".to_string(),
            match_mode: ProcessMatch::Name,
            sudo: false,
            attempts: 1,
            must_succeed: false,
            notices: Vec::new(),
            failure_message: None,
        }
    );
    Ok(())
}

#[test]
fn terminate_process_rejects_malformed_metadata() {
    let cask = test_cask("example", "1.0.0");
    let invalid = [
        serde_json::json!({"type": "terminate_process"}),
        serde_json::json!({"type": "terminate_process", "name": ""}),
        serde_json::json!({"type": "terminate_process", "name": "x", "match": "prefix"}),
        serde_json::json!({"type": "terminate_process", "name": "x", "attempts": 0}),
        serde_json::json!({"type": "terminate_process", "name": "x", "attempts": 1.5}),
        serde_json::json!({"type": "terminate_process", "name": "x", "sudo": "yes"}),
        serde_json::json!({"type": "terminate_process", "name": "x", "must_succeed": 1}),
        serde_json::json!({"type": "terminate_process", "name": "x", "notices": [1]}),
        serde_json::json!({"type": "terminate_process", "name": "x", "failure_message": 1}),
        serde_json::json!({"type": "terminate_process", "name": "x", "unknown": true}),
    ];
    for value in invalid {
        assert!(parse_flight_step(&cask, "postflight_steps", &value).is_err());
    }
}

#[test]
fn terminate_process_retries_with_direct_argv_and_nonfatal_exhaustion() -> Result<()> {
    let step = FlightStep::TerminateProcess {
        name: "{{appdir}}/Example.app".to_string(),
        match_mode: ProcessMatch::Full,
        sudo: true,
        attempts: 3,
        must_succeed: false,
        notices: vec!["Closing {{version}}".to_string()],
        failure_message: Some("Unable to close {{version}}".to_string()),
    };
    let mut calls = Vec::new();
    let mut sleeps = Vec::new();
    execute_terminate_process(
        &step,
        Path::new("/tmp/stage"),
        Path::new("/Applications"),
        "1.2.3",
        |command, args, sudo| {
            calls.push((command.to_path_buf(), args.to_vec(), sudo));
            Err(err!("still running"))
        },
        |duration| sleeps.push(duration),
    )?;
    assert_eq!(calls.len(), 3);
    assert!(calls.iter().all(|(command, args, sudo)| {
        command == Path::new("/usr/bin/pkill")
            && args == &["-f", "/Applications/Example.app"]
            && *sudo
    }));
    assert_eq!(sleeps, vec![std::time::Duration::from_secs(1); 2]);
    Ok(())
}

#[test]
fn terminate_process_name_mode_stops_after_success() -> Result<()> {
    let step = FlightStep::TerminateProcess {
        name: "Example".to_string(),
        match_mode: ProcessMatch::Name,
        sudo: false,
        attempts: 3,
        must_succeed: true,
        notices: Vec::new(),
        failure_message: None,
    };
    let mut attempts = 0;
    execute_terminate_process(
        &step,
        Path::new("/tmp/stage"),
        Path::new("/Applications"),
        "1.0.0",
        |command, args, sudo| {
            attempts += 1;
            assert_eq!(command, Path::new("/usr/bin/killall"));
            assert_eq!(args, &["Example"]);
            assert!(!sudo);
            if attempts == 1 {
                Err(err!("retry"))
            } else {
                Ok(())
            }
        },
        |_| {},
    )?;
    assert_eq!(attempts, 2);
    Ok(())
}

#[test]
fn terminate_process_must_succeed_returns_final_error() {
    let step = FlightStep::TerminateProcess {
        name: "Example".to_string(),
        match_mode: ProcessMatch::Name,
        sudo: false,
        attempts: 1,
        must_succeed: true,
        notices: Vec::new(),
        failure_message: None,
    };
    let err = execute_terminate_process(
        &step,
        Path::new("/tmp/stage"),
        Path::new("/Applications"),
        "1.0.0",
        |_, _, _| Err(err!("still running")),
        |_| {},
    )
    .unwrap_err();
    assert!(err.to_string().contains("still running"));
}

#[test]
fn structured_run_expands_paths_args_and_env() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let prefix = tmp.path().join("homebrew");
    let _guard = BrewPrefixGuard::set(&prefix);
    let staged = tmp.path().join("stage");
    let appdir = tmp.path().join("Applications");
    file::create_dir_all(&staged)?;
    file::create_dir_all(&appdir)?;
    let result = staged.join("result");

    execute_flight_steps(
        &test_cask("example", "1.2.3"),
        &[FlightStep::Run {
            must_succeed: true,
            command: FlightPath {
                base: FlightPathBase::Literal,
                path: "/bin/sh".to_string(),
            },
            args: vec![
                "-c".to_string(),
                "printf '%s' \"$MISE_TEST:$1:$2:$3\" > \"$4\"".to_string(),
                "_".to_string(),
                "{{appdir}}".to_string(),
                "{{staged_path}}".to_string(),
                "{{HOMEBREW_PREFIX}}".to_string(),
                "{{staged_path}}/result".to_string(),
            ],
            env: BTreeMap::from([("MISE_TEST".to_string(), "version-{{version}}".to_string())]),
            sudo: false,
            guards: Vec::new(),
        }],
        &staged,
        &appdir,
        "postflight_steps",
    )?;

    assert_eq!(
        file::read_to_string(result)?,
        format!(
            "version-1.2.3:{}:{}:{}",
            appdir.display(),
            staged.display(),
            prefix.display()
        )
    );
    Ok(())
}

#[test]
fn structured_flight_steps_move_and_remove_staged_paths() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let staged = tmp.path();
    let bundle_dir = staged.join("WezTerm-nightly");
    let app = bundle_dir.join("WezTerm.app");
    file::create_dir_all(&app)?;

    execute_flight_steps(
        &test_cask("wezterm@nightly", "latest"),
        &[
            FlightStep::Move {
                source: FlightPath {
                    base: FlightPathBase::StagedPath,
                    path: "{WezTerm-*,wezterm-*}/WezTerm.app".to_string(),
                },
                target: FlightPath {
                    base: FlightPathBase::StagedPath,
                    path: ".".to_string(),
                },
                source_glob: true,
            },
            FlightStep::Remove {
                paths: vec![
                    FlightPath {
                        base: FlightPathBase::StagedPath,
                        path: "WezTerm-*".to_string(),
                    },
                    FlightPath {
                        base: FlightPathBase::StagedPath,
                        path: "wezterm-*".to_string(),
                    },
                ],
                recursive: true,
            },
        ],
        staged,
        staged,
        "preflight_steps",
    )?;

    assert!(staged.join("WezTerm.app").is_dir());
    assert!(!bundle_dir.exists());
    Ok(())
}

#[test]
#[cfg(unix)]
fn structured_set_permissions_step_changes_existing_staged_paths() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let staged = tmp.path();
    let cache = staged.join("Blender.app/Contents/Resources/5.2/python/lib/__pycache__");
    file::create_dir_all(&cache)?;
    let compiled = cache.join("module.pyc");
    file::write(&compiled, "pyc")?;
    let read_only = std::fs::Permissions::from_mode(0o555);
    std::fs::set_permissions(&compiled, read_only.clone())?;
    std::fs::set_permissions(&cache, read_only)?;

    execute_flight_steps(
        &test_cask("blender", "5.2.1"),
        &[FlightStep::SetPermissions {
            paths: vec![
                FlightPath {
                    base: FlightPathBase::StagedPath,
                    path: "*.app/**/__pycache__".to_string(),
                },
                FlightPath {
                    base: FlightPathBase::StagedPath,
                    path: "Missing.app".to_string(),
                },
            ],
            permissions: "u+w".to_string(),
            recursive: false,
        }],
        staged,
        staged,
        "preflight_steps",
    )?;

    assert_eq!(cache.metadata()?.permissions().mode() & 0o777, 0o755);
    assert_eq!(
        compiled.metadata()?.permissions().mode() & 0o777,
        0o555,
        "a non-recursive step leaves the directory contents alone"
    );
    assert!(!staged.join("Missing.app").exists());
    Ok(())
}

#[test]
#[cfg(unix)]
fn structured_set_permissions_step_recurses_by_default() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let staged = tmp.path().join("stage");
    let appdir = tmp.path().join("Applications");
    let binary = appdir.join("Tool.app/Contents/MacOS/tool");
    file::create_dir_all(binary.parent().unwrap())?;
    file::write(&binary, "#!/bin/sh\n")?;
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o644))?;
    let external = tmp.path().join("external");
    file::write(&external, "outside")?;
    std::fs::set_permissions(&external, std::fs::Permissions::from_mode(0o644))?;
    file::make_symlink(&external, &binary.with_file_name("link"))?;
    file::create_dir_all(&staged)?;

    execute_flight_steps(
        &test_cask("tool", "1.0.0"),
        &[FlightStep::SetPermissions {
            paths: vec![FlightPath {
                base: FlightPathBase::AppDir,
                path: "Tool.app/Contents/MacOS".to_string(),
            }],
            permissions: "0755".to_string(),
            recursive: true,
        }],
        &staged,
        &appdir,
        "postflight_steps",
    )?;

    assert_eq!(binary.metadata()?.permissions().mode() & 0o777, 0o755);
    assert_eq!(
        external.metadata()?.permissions().mode() & 0o777,
        0o644,
        "a symlink inside the tree must not carry the change outside it"
    );
    Ok(())
}

#[test]
fn structured_set_permissions_step_skips_when_no_path_exists() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    execute_flight_steps(
        &test_cask("tool", "1.0.0"),
        &[FlightStep::SetPermissions {
            paths: vec![FlightPath {
                base: FlightPathBase::StagedPath,
                path: "Missing-*".to_string(),
            }],
            permissions: "0755".to_string(),
            recursive: true,
        }],
        tmp.path(),
        tmp.path(),
        "preflight_steps",
    )
}

#[test]
fn rejects_unsupported_structured_flight_steps() {
    let mut cask = test_cask("battle-net", "1.0.0");
    cask.artifacts = vec![
        serde_json::json!({
            "preflight_steps": [{
                "steps": [{
                    "type": "mkdir_p",
                    "path": {"base": "staged_path", "path": "Battle.net-Setup.app"}
                }]
            }]
        }),
        serde_json::json!({"app": "Battle.net.app"}),
    ];

    let err = cask_artifacts(&cask).unwrap_err().to_string();
    assert!(err.contains("unsupported preflight_steps step type mkdir_p"));
}

#[test]
fn parses_structured_set_permissions_steps() -> Result<()> {
    let mut cask = test_cask("blender", "5.2.1");
    cask.artifacts = vec![
        serde_json::json!({
            "preflight_steps": [{
                "steps": [{
                    "type": "set_permissions",
                    "paths": [{"base": "staged_path", "path": "*.app/**/__pycache__"}],
                    "permissions": "u+w",
                    "non_recursive": true
                }]
            }]
        }),
        serde_json::json!({"app": "Blender.app"}),
        serde_json::json!({
            "postflight_steps": [{
                "steps": [{
                    "type": "set_permissions",
                    "paths": [{"base": "appdir", "path": "Blender.app/Contents/MacOS/Blender"}],
                    "permissions": "0755"
                }]
            }]
        }),
    ];

    let artifacts = cask_artifacts(&cask)?;
    assert_eq!(
        artifacts.preflight_steps,
        vec![FlightStep::SetPermissions {
            paths: vec![FlightPath {
                base: FlightPathBase::StagedPath,
                path: "*.app/**/__pycache__".to_string(),
            }],
            permissions: "u+w".to_string(),
            recursive: false,
        }]
    );
    assert_eq!(
        artifacts.postflight_steps,
        vec![FlightStep::SetPermissions {
            paths: vec![FlightPath {
                base: FlightPathBase::AppDir,
                path: "Blender.app/Contents/MacOS/Blender".to_string(),
            }],
            permissions: "0755".to_string(),
            recursive: true,
        }]
    );
    Ok(())
}

#[test]
fn rejects_malformed_structured_set_permissions_steps() {
    for (steps, message) in [
        (
            serde_json::json!([{
                "type": "set_permissions",
                "paths": [{"base": "staged_path", "path": "Tool.app"}]
            }]),
            "unsupported preflight_steps set_permissions step permissions",
        ),
        (
            serde_json::json!([{
                "type": "set_permissions",
                "paths": [{"base": "homebrew_prefix", "path": "bin/tool"}],
                "permissions": "0755"
            }]),
            "unsupported preflight_steps paths base homebrew_prefix",
        ),
        (
            serde_json::json!([{
                "type": "set_permissions",
                "paths": [{"base": "appdir", "path": "*.app"}],
                "permissions": "0755"
            }]),
            "unsupported preflight_steps paths glob outside staged_path *.app",
        ),
        (
            serde_json::json!([{
                "type": "set_permissions",
                "paths": [{"base": "staged_path", "path": "../Tool.app"}],
                "permissions": "0755"
            }]),
            "invalid preflight_steps paths path ../Tool.app",
        ),
        (
            serde_json::json!([{
                "type": "set_permissions",
                "paths": [{"base": "staged_path", "path": "Tool.app"}],
                "permissions": "0755",
                "sudo": true
            }]),
            "unsupported preflight_steps set_permissions step field sudo",
        ),
        (
            serde_json::json!([{
                "type": "set_permissions",
                "paths": [{"base": "staged_path", "path": "Tool.app"}],
                "permissions": "0755",
                "non_recursive": "true"
            }]),
            "preflight_steps non_recursive must be a boolean",
        ),
    ] {
        let mut cask = test_cask("tool", "1.0.0");
        cask.artifacts = vec![
            serde_json::json!({"preflight_steps": [{"steps": steps}]}),
            serde_json::json!({"app": "Tool.app"}),
        ];
        let err = cask_artifacts(&cask).unwrap_err().to_string();
        assert!(err.contains(message), "{err}");
    }
}

fn set_ownership_step(
    paths: &[(FlightPathBase, &str)],
    user: Option<&str>,
    group: &str,
    recursive: bool,
) -> FlightStep {
    FlightStep::SetOwnership {
        paths: paths
            .iter()
            .map(|(base, path)| FlightPath {
                base: *base,
                path: path.to_string(),
            })
            .collect(),
        user: user.map(str::to_string),
        group: group.to_string(),
        recursive,
    }
}

#[test]
fn parses_structured_set_ownership_steps() -> Result<()> {
    // Shapes taken from the Homebrew cask API: parsec, hummingbird,
    // proxy-audio-device, macfuse, anaconda, and mplabx-ide.
    let mut cask = test_cask("tool", "1.0.0");
    cask.artifacts = vec![
        serde_json::json!({"pkg": ["Tool.pkg"]}),
        serde_json::json!({"uninstall": [{"pkgutil": "com.example.tool"}]}),
        serde_json::json!({
            "postflight_steps": [{
                "steps": [
                    {"type": "set_ownership", "paths": [{"path": "~/.parsec"}]},
                    {
                        "type": "set_ownership",
                        "paths": [{"base": "staged_path", "path": "tool-macos-*-{{version}}/tool"}],
                        "user": "root"
                    },
                    {
                        "type": "set_ownership",
                        "paths": [{"path": "/Library/Audio/Plug-Ins/HAL/Tool.driver"}],
                        "user": "root",
                        "group": "wheel"
                    },
                    {
                        "type": "set_ownership",
                        "paths": [{"path": "/usr/local/include"}, {"path": "/usr/local/lib"}],
                        "non_recursive": true
                    },
                    {"type": "set_ownership", "paths": [{"base": "homebrew_prefix", "path": "anaconda3"}]},
                    {
                        "type": "set_ownership",
                        "paths": [{"base": "appdir", "path": "microchip/mplabx/{{version}}"}]
                    }
                ]
            }]
        }),
    ];

    let artifacts = cask_artifacts(&cask)?;
    assert_eq!(
        artifacts.postflight_steps,
        vec![
            set_ownership_step(
                &[(FlightPathBase::Literal, "~/.parsec")],
                None,
                "staff",
                true
            ),
            set_ownership_step(
                &[(FlightPathBase::StagedPath, "tool-macos-*-{{version}}/tool")],
                Some("root"),
                "staff",
                true
            ),
            set_ownership_step(
                &[(
                    FlightPathBase::Literal,
                    "/Library/Audio/Plug-Ins/HAL/Tool.driver"
                )],
                Some("root"),
                "wheel",
                true
            ),
            set_ownership_step(
                &[
                    (FlightPathBase::Literal, "/usr/local/include"),
                    (FlightPathBase::Literal, "/usr/local/lib")
                ],
                None,
                "staff",
                false
            ),
            set_ownership_step(
                &[(FlightPathBase::HomebrewPrefix, "anaconda3")],
                None,
                "staff",
                true
            ),
            set_ownership_step(
                &[(FlightPathBase::AppDir, "microchip/mplabx/{{version}}")],
                None,
                "staff",
                true
            ),
        ]
    );
    Ok(())
}

#[test]
fn rejects_malformed_structured_set_ownership_steps() {
    for (step, message) in [
        (
            serde_json::json!({"type": "set_ownership", "paths": [{"path": "relative/dir"}]}),
            "invalid postflight_steps set_ownership path relative/dir",
        ),
        (
            serde_json::json!({
                "type": "set_ownership",
                "paths": [{"base": "staged_path", "path": "../escape"}]
            }),
            "invalid postflight_steps set_ownership path ../escape",
        ),
        (
            serde_json::json!({
                "type": "set_ownership",
                "paths": [{"base": "appdir", "path": "*.app"}]
            }),
            "unsupported postflight_steps set_ownership glob outside staged_path *.app",
        ),
        (
            serde_json::json!({
                "type": "set_ownership",
                "paths": [{"path": "/opt/tool"}],
                "user": "root:wheel"
            }),
            "unsupported postflight_steps set_ownership user",
        ),
        (
            serde_json::json!({
                "type": "set_ownership",
                "paths": [{"path": "/opt/tool"}],
                "group": "-R"
            }),
            "unsupported postflight_steps set_ownership group",
        ),
        (
            serde_json::json!({
                "type": "set_ownership",
                "paths": [{"path": "/opt/tool"}],
                "sudo": false
            }),
            "unsupported postflight_steps set_ownership step field sudo",
        ),
        (
            serde_json::json!({
                "type": "set_ownership",
                "paths": [{"path": "/opt/tool"}],
                "non_recursive": "true"
            }),
            "postflight_steps non_recursive must be a boolean",
        ),
    ] {
        let mut cask = test_cask("tool", "1.0.0");
        cask.artifacts = vec![
            serde_json::json!({"app": "Tool.app"}),
            serde_json::json!({"postflight_steps": [{"steps": [step]}]}),
        ];
        let err = cask_artifacts(&cask).unwrap_err().to_string();
        assert!(err.contains(message), "{err}");
    }
}

#[test]
fn resolves_structured_set_ownership_paths() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(&tmp.path().join("prefix"));
    let stage = tmp.path().join("stage");
    let appdir = tmp.path().join("Applications");
    file::create_dir_all(stage.join("tool-macos-arm64-1.0.0"))?;
    file::write(stage.join("tool-macos-arm64-1.0.0/tool"), "")?;
    let cask = test_cask("tool", "1.0.0");
    let resolve = |base, path: &str| {
        ownership_flight_paths(
            &cask,
            &FlightPath {
                base,
                path: path.to_string(),
            },
            &stage,
            &appdir,
        )
    };

    assert_eq!(
        resolve(FlightPathBase::Literal, "~/.parsec")?,
        [mise_util::dirs::HOME.join(".parsec")]
    );
    assert_eq!(
        resolve(FlightPathBase::Literal, "/usr/local/lib")?,
        [PathBuf::from("/usr/local/lib")]
    );
    assert_eq!(
        resolve(FlightPathBase::StagedPath, "tool-macos-*-{{version}}/tool")?,
        [stage.join("tool-macos-arm64-1.0.0/tool")]
    );
    assert_eq!(
        resolve(FlightPathBase::HomebrewPrefix, "anaconda3")?,
        [tmp.path().join("prefix/anaconda3")]
    );
    assert_eq!(
        resolve(FlightPathBase::AppDir, "microchip/mplabx/{{version}}")?,
        [appdir.join("microchip/mplabx/1.0.0")]
    );
    Ok(())
}

#[test]
fn builds_set_ownership_chown_args() {
    let paths = [PathBuf::from("/opt/tool"), PathBuf::from("/usr/local/lib")];
    assert_eq!(
        set_ownership_args(&paths, "alice", "staff", true),
        ["-R", "--", "alice:staff", "/opt/tool", "/usr/local/lib"]
    );
    assert_eq!(
        set_ownership_args(&paths[..1], "root", "wheel", false),
        ["--", "root:wheel", "/opt/tool"]
    );
}

#[test]
fn structured_set_ownership_step_skips_when_no_path_exists() -> Result<()> {
    // Reaching chown would need sudo, so this passes only if the step returns
    // before elevating.
    let tmp = tempfile::tempdir()?;
    execute_flight_steps(
        &test_cask("tool", "1.0.0"),
        &[set_ownership_step(
            &[
                (FlightPathBase::StagedPath, "Missing-*"),
                (FlightPathBase::Literal, "/nonexistent/mise-set-ownership"),
            ],
            None,
            "staff",
            true,
        )],
        tmp.path(),
        tmp.path(),
        "postflight_steps",
    )
}

#[test]
fn rejects_structured_flight_step_group_controls() {
    let mut cask = test_cask("example", "1.0.0");
    cask.artifacts = vec![
        serde_json::json!({
            "preflight_steps": [{
                "if": {"arch": "arm64"},
                "steps": [{
                    "type": "remove",
                    "paths": [{"base": "staged_path", "path": "old"}]
                }]
            }]
        }),
        serde_json::json!({"app": "Example.app"}),
    ];

    let err = cask_artifacts(&cask).unwrap_err().to_string();
    assert!(err.contains("unsupported preflight_steps step group field if"));
}

#[test]
fn rejects_structured_flight_step_controls() {
    let mut cask = test_cask("miniconda", "25.5.1-1");
    cask.artifacts = vec![
        serde_json::json!({
            "postflight_steps": [{
                "steps": [{
                    "type": "remove",
                    "paths": [{"base": "staged_path", "path": "base/envs"}],
                    "recursive": true,
                    "guards": [{"condition": "if_exists", "path": "{{temp}}/miniconda-envs"}]
                }]
            }]
        }),
        serde_json::json!({"pkg": ["Miniconda.pkg"]}),
        serde_json::json!({"uninstall": [{"pkgutil": "com.anaconda.pkg"}]}),
    ];

    let err = cask_artifacts(&cask).unwrap_err().to_string();
    assert!(err.contains("unsupported postflight_steps remove step field guards"));
}

#[test]
fn structured_flight_boole_report_their_actual_context() {
    let cask = test_cask("example", "1.0.0");
    let copy = serde_json::json!({
        "type": "copy",
        "source": {"path": "source"},
        "target": {"path": "target"},
        "recursive": "yes"
    });
    let err = parse_flight_step(&cask, "preflight_steps", &copy)
        .unwrap_err()
        .to_string();
    assert!(err.contains("preflight_steps recursive must be a boolean"));
    assert!(!err.contains("terminate_process"));

    let run = serde_json::json!({
        "type": "run",
        "command": {"base": "staged_path", "path": "tool"},
        "sudo": "if_needed"
    });
    let err = parse_flight_step(&cask, "postflight_steps", &run)
        .unwrap_err()
        .to_string();
    assert!(err.contains("postflight_steps sudo must be a boolean"));
}

#[test]
fn rejects_baseless_relative_run_command_paths() {
    let cask = test_cask("example", "1.0.0");
    for path in ["bin/tool", "../tool", "./tool"] {
        let value = serde_json::json!({"path": path});
        let err = parse_run_command(&cask, "preflight_steps", Some(&value))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("invalid preflight_steps run command path"),
            "{err}"
        );
    }
}

#[test]
fn accepts_baseless_bare_and_absolute_run_commands() -> Result<()> {
    let cask = test_cask("example", "1.0.0");
    for path in ["xattr", "/usr/bin/xattr"] {
        let value = serde_json::json!({"path": path});
        assert_eq!(
            parse_run_command(&cask, "preflight_steps", Some(&value))?,
            FlightPath {
                base: FlightPathBase::Literal,
                path: path.to_string(),
            }
        );
    }
    Ok(())
}

#[test]
fn ensure_cask_shim_creates_parent_dir() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let shim_path = tmp.path().join("missing").join("cask_shim.rb");

    ensure_cask_shim(&shim_path)?;

    assert_eq!(file::read_to_string(&shim_path)?, CASK_SHIM_RB);
    Ok(())
}

#[test]
#[cfg(unix)]
fn cask_shim_supports_language_and_system_conditionals() -> Result<()> {
    let Some(ruby) = working_ruby() else {
        return Ok(());
    };
    let tmp = tempfile::tempdir()?;
    let shim = tmp.path().join("cask_shim.rb");
    let cask = tmp.path().join("example.rb");
    let result = tmp.path().join("result");
    file::write(&shim, CASK_SHIM_RB)?;
    file::write(
        &cask,
        r##"cask "example" do
  version "1.0.0"
  language "fr" do
    "fr"
  end
  language "en", default: true do
    "en-US"
  end
  suffix = on_system_conditional linux: "-linux", macos: "-macos"
  preflight do
    File.write staged_path/"result", "#{language}#{suffix}"
  end
end
"##,
    )?;

    let output = run_cask_shim(&ruby, &shim, &cask, tmp.path(), "1.0.0")?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let suffix = if cfg!(target_os = "macos") {
        "-macos"
    } else {
        "-linux"
    };
    assert_eq!(file::read_to_string(result)?, format!("en-US{suffix}"));
    Ok(())
}

#[test]
#[cfg(unix)]
fn cask_shim_arch_is_empty_for_a_cpu_the_stanza_does_not_name() -> Result<()> {
    let Some(ruby) = working_ruby() else {
        return Ok(());
    };
    // The CPU the shim sees is Ruby's, which need not be this binary's: an
    // Intel Ruby runs under Rosetta beside an ARM build.
    let host_cpu = std::process::Command::new(&ruby)
        .args(["-rrbconfig", "-e", r#"print RbConfig::CONFIG["host_cpu"]"#])
        .output()?;
    assert!(
        host_cpu.status.success(),
        "{}",
        String::from_utf8_lossy(&host_cpu.stderr)
    );
    let host_cpu = String::from_utf8(host_cpu.stdout)?;
    let (other, this) = if host_cpu.contains("arm") || host_cpu.contains("aarch64") {
        ("intel", "arm")
    } else {
        ("arm", "intel")
    };
    for (stanza, expected) in [
        (String::new(), "[]"),
        (format!(r#"arch {other}: "-other""#), "[]"),
        (format!(r#"arch {this}: "-this""#), "[-this]"),
    ] {
        let tmp = tempfile::tempdir()?;
        let shim = tmp.path().join("cask_shim.rb");
        let cask = tmp.path().join("example.rb");
        let result = tmp.path().join("result");
        file::write(&shim, CASK_SHIM_RB)?;
        file::write(
            &cask,
            format!(
                r##"cask "example" do
  version "1.0.0"
  {stanza}
  preflight do
    File.write staged_path/"result", "[#{{arch}}]"
  end
end
"##
            ),
        )?;

        let output = run_cask_shim(&ruby, &shim, &cask, tmp.path(), "1.0.0")?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(file::read_to_string(result)?, expected, "{stanza:?}");
    }
    Ok(())
}

#[test]
#[cfg(unix)]
fn cask_shim_supports_csv_version_array_helpers() -> Result<()> {
    let Some(ruby) = working_ruby() else {
        return Ok(());
    };
    let tmp = tempfile::tempdir()?;
    let shim = tmp.path().join("cask_shim.rb");
    let cask = tmp.path().join("example.rb");
    let result = tmp.path().join("result");
    file::write(&shim, CASK_SHIM_RB)?;
    file::write(
        &cask,
        r#"cask "example" do
  version "2.2.1-nightly42,20628"
  url "https://example.com/OrbStack_v#{version.csv.first}_#{version.csv.second}.dmg"
  auto_updates true
  preflight do
    stripped = version.sub(/^[\d.]+-/, "")
    captured = version.sub(/.*(nightly)(\d+).*/) { Regexp.last_match(2) }
    modern = (MacOS.version >= :el_capitan) == OS.mac?
    File.write staged_path/"result", [version.csv.second, stripped, captured, modern].join(" ")
  end
end
"#,
    )?;

    let output = run_cask_shim(&ruby, &shim, &cask, tmp.path(), "2.2.1-nightly42,20628")?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        file::read_to_string(result)?,
        "20628 nightly42,20628 42 true"
    );
    Ok(())
}

#[test]
#[cfg(unix)]
fn cask_shim_runs_golden_gate_blocks_only_on_macos_27() -> Result<()> {
    let Some(ruby) = working_ruby() else {
        return Ok(());
    };
    for (host, expected) in [
        ("27.1", "exact newer older release"),
        ("26.2", "older"),
        ("28.0", "newer release"),
    ] {
        let tmp = tempfile::tempdir()?;
        let shim = tmp.path().join("cask_shim.rb");
        let cask = tmp.path().join("example.rb");
        let result = tmp.path().join("result");
        file::write(
            &shim,
            format!("{}{CASK_SHIM_RB}", crate::brew::tag::fake_macos_host(host)),
        )?;
        file::write(
            &cask,
            r#"matched = []
cask "example" do
  version "1.0.0"
  on_golden_gate { matched << "exact" }
  on_golden_gate(:or_newer) { matched << "newer" }
  on_golden_gate(:or_older) { matched << "older" }
  preflight do
    matched << "release" if MacOS.version >= :golden_gate
    File.write staged_path/"result", matched.join(" ")
  end
end
"#,
        )?;

        let output = run_cask_shim(&ruby, &shim, &cask, tmp.path(), "1.0.0")?;
        assert!(
            output.status.success(),
            "{host}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(file::read_to_string(result)?, expected, "{host}");
    }
    Ok(())
}

#[test]
#[cfg(unix)]
fn cask_shim_supports_completion_stanzas_and_system_command() -> Result<()> {
    let Some(ruby) = working_ruby() else {
        return Ok(());
    };
    let tmp = tempfile::tempdir()?;
    let shim = tmp.path().join("cask_shim.rb");
    let cask = tmp.path().join("example.rb");
    file::write(&shim, CASK_SHIM_RB)?;
    mise_util::file::write(tmp.path().join("kubectl"), "kubectl")?;
    // Modeled on the docker-desktop cask: completion stanzas plus a
    // postflight that symlinks kubectl via system_command.
    file::write(
        &cask,
        r##"cask "example" do
  version "1.0.0"
  app "Example.app"
  binary "#{appdir}/Example.app/Contents/Resources/bin/example"
  bash_completion "#{appdir}/Example.app/Contents/Resources/etc/example.bash-completion"
  zsh_completion "#{appdir}/Example.app/Contents/Resources/etc/example.zsh-completion"
  fish_completion "#{appdir}/Example.app/Contents/Resources/etc/example.fish-completion"
  generate_completions_from_executable "#{appdir}/Example.app/Contents/Resources/bin/example", "completion",
                                       shell_parameter_format: :cobra,
                                       shells: [:bash, :zsh, :fish]
  manpage "#{appdir}/Example.app/Contents/Resources/man/example.1"
  preflight_steps do
    raise "structured steps must run only in Rust"
  end
  postflight_steps do
    raise "structured steps must run only in Rust"
  end
  uninstall_preflight_steps do
    raise "mise never runs uninstall steps"
  end
  uninstall_postflight_steps do
    raise "mise never runs uninstall steps"
  end
  postflight do
    kubectl_target = staged_path/"kubectl-link"
    next if kubectl_target.exist?
    system_command "/bin/ln", args: ["-sfn", staged_path/"kubectl", kubectl_target],
                              sudo: false
    echoed = system_command "/bin/echo", args: ["-n", "hello"], print_stderr: false
    File.write staged_path/"result", echoed.stdout if echoed.success?
    # A no-args executable whose path contains spaces and shell
    # metacharacters must run via argv, not a shell command line.
    spaced = system_command staged_path/"my tool $HOME"
    File.write staged_path/"spaced-result", spaced.stdout
  end
end
"##,
    )?;
    let spaced_tool = tmp.path().join("my tool $HOME");
    mise_util::file::write(&spaced_tool, "#!/bin/sh\nprintf spaced-ok\n")?;
    file::make_executable(&spaced_tool)?;

    let output = run_cask_shim_hook(&ruby, &shim, &cask, tmp.path(), "1.0.0", "postflight")?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read_link(tmp.path().join("kubectl-link"))?,
        tmp.path().join("kubectl")
    );
    assert_eq!(file::read_to_string(tmp.path().join("result"))?, "hello");
    assert_eq!(
        file::read_to_string(tmp.path().join("spaced-result"))?,
        "spaced-ok"
    );
    Ok(())
}

#[test]
#[cfg(unix)]
fn cask_shim_system_command_reports_denied_sudo() -> Result<()> {
    let Some(ruby) = working_ruby() else {
        return Ok(());
    };
    let tmp = tempfile::tempdir()?;
    let shim = tmp.path().join("cask_shim.rb");
    let cask = tmp.path().join("example.rb");
    file::write(&shim, CASK_SHIM_RB)?;
    file::write(
        &cask,
        r#"cask "example" do
  version "1.0.0"
  preflight do
    system_command "/usr/bin/true", args: ["--flag"], sudo: true
  end
end
"#,
    )?;

    // MISE_BREW_CASK_SUDO is unset, which must behave as "deny".
    let output = run_cask_shim(&ruby, &shim, &cask, tmp.path(), "1.0.0")?;
    if nix::unistd::geteuid().is_root() {
        // root never needs to elevate, so the hook succeeds
        assert!(output.status.success());
        return Ok(());
    }
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("needs sudo"), "{stderr}");
    assert!(stderr.contains("sudo /usr/bin/true --flag"), "{stderr}");
    Ok(())
}

#[test]
#[cfg(unix)]
fn cask_shim_system_command_reports_failed_commands() -> Result<()> {
    let Some(ruby) = working_ruby() else {
        return Ok(());
    };
    let tmp = tempfile::tempdir()?;
    let shim = tmp.path().join("cask_shim.rb");
    let cask = tmp.path().join("example.rb");
    file::write(&shim, CASK_SHIM_RB)?;
    file::write(
        &cask,
        r#"cask "example" do
  version "1.0.0"
  preflight do
    system_command "/usr/bin/false"
  end
end
"#,
    )?;

    let output = run_cask_shim(&ruby, &shim, &cask, tmp.path(), "1.0.0")?;
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("command failed (exit 1): /usr/bin/false"),
        "{stderr}"
    );
    Ok(())
}

#[test]
#[cfg(unix)]
fn cask_shim_reports_missing_system_conditional() -> Result<()> {
    let Some(ruby) = working_ruby() else {
        return Ok(());
    };
    let tmp = tempfile::tempdir()?;
    let shim = tmp.path().join("cask_shim.rb");
    let cask = tmp.path().join("example.rb");
    let (conditional, platform) = if cfg!(target_os = "macos") {
        ("linux: \"-linux\"", "macos")
    } else {
        ("macos: \"-macos\"", "linux")
    };
    file::write(&shim, CASK_SHIM_RB)?;
    file::write(
        &cask,
        format!("cask \"example\" do\n  on_system_conditional {conditional}\nend\n"),
    )?;

    let output = run_cask_shim(&ruby, &shim, &cask, tmp.path(), "1.0.0")?;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains(&format!(
        "Error: cask uses `on_system_conditional without {platform}`"
    )));
    Ok(())
}

#[test]
fn detects_suffixless_zip_archives() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let archive = tmp.path().join("stable");
    std::fs::write(&archive, b"PK\x03\x04suffixless zip")?;

    assert_eq!(
        ExtractionFormat::detect(&archive, "visual-studio-code-1.127.0-stable")?,
        ExtractionFormat::Zip
    );
    Ok(())
}

#[test]
fn detects_suffixless_dmg_archives() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let archive = tmp.path().join("download");
    let mut contents = vec![0; 1024];
    contents[512..524].copy_from_slice(b"koly\0\0\0\x04\0\0\x02\0");
    std::fs::write(&archive, contents)?;

    assert!(is_dmg_archive(&archive, "raycast-1.104.24-download")?);
    Ok(())
}

#[test]
fn rejects_malformed_suffixless_dmg_trailers() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let archive = tmp.path().join("download");
    let mut contents = vec![0; 1024];
    contents[512..520].copy_from_slice(b"koly\0\0\0\x04");
    std::fs::write(&archive, contents)?;

    assert!(!is_dmg_archive(&archive, "raycast-1.104.24-download")?);
    Ok(())
}

#[test]
fn does_not_sniff_named_archives_as_dmg() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let archive = tmp.path().join("archive.zip");
    let mut contents = vec![0; 1024];
    contents[..4].copy_from_slice(b"PK\x03\x04");
    contents[512..524].copy_from_slice(b"koly\0\0\0\x04\0\0\x02\0");
    std::fs::write(&archive, contents)?;

    assert!(!is_dmg_archive(&archive, "archive.zip")?);
    assert!(is_dmg_archive(&archive, "Installer.DMG")?);
    assert_eq!(
        ExtractionFormat::detect(&archive, "archive.zip")?,
        ExtractionFormat::Zip
    );
    Ok(())
}

#[test]
fn leaves_suffixless_raw_binaries_raw() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let archive = tmp.path().join("claude");
    let mut contents = vec![0; 1024];
    contents[..10].copy_from_slice(b"#!/bin/sh\n");
    std::fs::write(&archive, contents)?;

    assert!(!is_dmg_archive(&archive, "claude-1.0.0-claude")?);
    assert_eq!(
        ExtractionFormat::detect(&archive, "claude-1.0.0-claude")?,
        ExtractionFormat::Raw
    );
    Ok(())
}

#[test]
fn stages_bare_pkg_using_declared_artifact_name() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let archive = tmp.path().join("2026.7.1343.0");
    std::fs::write(&archive, b"xar!bare pkg")?;
    let mut cask = test_cask("cloudflare-warp", "2026.7.1343.0");
    cask.url = "https://example.com/version/2026.7.1343.0".to_string();
    cask.artifacts = vec![
        serde_json::json!({"pkg": ["Cloudflare_WARP_2026.7.1343.0.pkg"]}),
        serde_json::json!({"uninstall": [{"pkgutil": "com.cloudflare.warp"}]}),
    ];

    assert_eq!(
        raw_cask_artifact_name(&cask, &archive, "cached-name")?,
        ("Cloudflare_WARP_2026.7.1343.0.pkg".to_string(), false)
    );
    Ok(())
}

fn test_tar_gz(path: &str, contents: &[u8]) -> Result<Vec<u8>> {
    let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let mut builder = jdx_tar::Builder::new(encoder);
    let mut header = jdx_tar::Header::new_gnu(jdx_tar::EntryType::File);
    header.set_size(contents.len() as u64);
    header.set_mode(0o755);
    builder.append_data(&mut header, path, contents)?;
    Ok(builder.into_inner()?.finish()?)
}

/// A zip behind `prefix`, the way Steam publishes its download.
fn test_zip(prefix: &[u8], files: &[(&str, &[u8])]) -> Result<Vec<u8>> {
    use std::io::Write;
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, contents) in files {
        writer.start_file(*name, zip::write::SimpleFileOptions::default())?;
        writer.write_all(contents)?;
    }
    let mut bytes = prefix.to_vec();
    bytes.extend(writer.finish()?.into_inner());
    Ok(bytes)
}

#[test]
fn extracts_the_declared_nested_container() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    // No extension to go by, and no zip signature at the start.
    let archive = tmp.path().join("appdmg_osx.zip.984652b88a97");
    let inner = test_tar_gz("Steam.app/Contents/MacOS/steam", b"steam")?;
    std::fs::write(
        &archive,
        test_zip(
            &[0x99; 20],
            &[
                ("SteamMacBootstrapper.tar.gz", &inner),
                ("SteamMacBootstrapper.version", b"1"),
            ],
        )?,
    )?;
    let mut cask = test_cask("steam", "6.1");
    cask.container.kind = Some("zip".to_string());
    cask.container.nested = Some("SteamMacBootstrapper.tar.gz".to_string());
    let stage = tmp.path().join("stage");

    extract_archive_into(&cask, &archive, &stage, None)?;

    assert_eq!(
        std::fs::read(stage.join("Steam.app/Contents/MacOS/steam"))?,
        b"steam"
    );
    assert!(!stage.join("SteamMacBootstrapper.version").exists());
    assert!(!tmp.path().join(".stage-container").exists());
    Ok(())
}

#[test]
fn rejects_a_nested_container_it_cannot_extract() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let archive = tmp.path().join("widget.zip");
    std::fs::write(&archive, test_zip(&[], &[("notes.txt", b"notes")])?)?;
    std::fs::write(tmp.path().join("outside.tar.gz"), test_tar_gz("a", b"a")?)?;
    let stage = tmp.path().join("stage");

    for (nested, message) in [
        ("missing.tar.gz", "was not found in the download"),
        ("../outside.tar.gz", "must stay inside the download"),
        ("notes.txt", "unsupported nested container"),
    ] {
        let mut cask = test_cask("widget", "1.0.0");
        cask.container.nested = Some(nested.to_string());
        let err = extract_archive_into(&cask, &archive, &stage, None).unwrap_err();
        assert!(err.to_string().contains(message), "{nested}: {err}");
        assert!(!tmp.path().join(".stage-container").exists());
    }
    Ok(())
}

#[test]
fn honors_the_declared_container_type() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let archive = tmp.path().join("widget.zip");
    std::fs::write(&archive, test_zip(&[], &[("widget", b"widget")])?)?;
    let stage = tmp.path().join("stage");
    let mut cask = test_cask("widget", "1.0.0");
    cask.url = "https://example.com/widget.zip".to_string();

    cask.container.kind = Some("naked".to_string());
    extract_archive_into(&cask, &archive, &stage, None)?;
    assert!(stage.join("widget.zip").is_file());
    assert!(!stage.join("widget").exists());

    // An old-style tar has no ustar magic to identify it by.
    let mut builder = jdx_tar::Builder::new(Vec::new());
    let mut header = jdx_tar::Header::new_gnu(jdx_tar::EntryType::File);
    header.set_size(3);
    header.set_mode(0o644);
    builder.append_data(&mut header, "old", &b"old"[..])?;
    let mut tar = builder.into_inner()?;
    // Drop the magic, then redo the header checksum, which counts its own
    // field as spaces.
    tar[257..265].fill(0);
    tar[148..156].fill(b' ');
    let checksum: u32 = tar[..512].iter().map(|byte| u32::from(*byte)).sum();
    tar[148..156].copy_from_slice(format!("{checksum:06o}\0 ").as_bytes());
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    std::io::Write::write_all(&mut encoder, &tar)?;
    std::fs::write(&archive, encoder.finish()?)?;
    cask.container.kind = Some("tar".to_string());
    extract_archive_into(&cask, &archive, &stage, None)?;
    assert_eq!(std::fs::read(stage.join("old"))?, b"old");

    cask.container.kind = Some("rar".to_string());
    let err = extract_archive_into(&cask, &archive, &stage, None).unwrap_err();
    assert!(err.to_string().contains("unsupported container type :rar"));
    Ok(())
}

#[test]
fn reads_the_container_from_api_metadata() -> Result<()> {
    let cask = cask_from_api_json(
        serde_json::json!({
            "token": "steam",
            "version": "6.1",
            "url": "https://example.com/appdmg_osx.zip.abc",
            "container": {"nested": "Bootstrapper.tar.gz", "type": "zip"},
        }),
        None,
    )?;
    assert_eq!(cask.container.kind.as_deref(), Some("zip"));
    assert_eq!(
        cask.container.nested.as_deref(),
        Some("Bootstrapper.tar.gz")
    );
    Ok(())
}

#[test]
fn detects_a_single_nested_dmg() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let dmg = tmp.path().join("Display Pilot 2Setup.dmg");
    std::fs::write(&dmg, b"nested dmg")?;

    assert_eq!(single_nested_cask_archive(tmp.path())?, Some(dmg));
    Ok(())
}

#[test]
fn archive_filename_decodes_percent_escapes() {
    assert_eq!(
        archive_filename(
            "https://github.com/google/fonts/raw/main/ofl/mplus1code/MPLUS1Code%5Bwght%5D.ttf"
        ),
        Some("MPLUS1Code[wght].ttf".to_string())
    );
    assert_eq!(
        archive_filename(
            "https://github.com/google/fonts/raw/main/ofl/aronesans/AROneSans%5BARRR%2Cwght%5D.ttf"
        ),
        Some("AROneSans[ARRR,wght].ttf".to_string())
    );
    assert_eq!(
        archive_filename("https://example.com/Some%20App%201.2.dmg"),
        Some("Some App 1.2.dmg".to_string())
    );
}

#[test]
fn archive_filename_keeps_escapes_that_decode_outside_the_staging_dir() {
    // `%2F` and `%00` survive URL normalization, so the guard is what keeps
    // them from becoming a separator or a truncating NUL in the staged name.
    // The encoded segment is inert as a path component.
    for url in [
        "https://example.com/evil%2F..%2Fpwned.ttf",
        "https://example.com/tool%00.pkg",
    ] {
        let name = archive_filename(url).expect("url has a final path segment");
        assert!(!name.contains(['/', '\0']), "{url} staged as {name}");
    }
}

#[test]
fn archive_filename_has_no_segment_when_the_path_is_only_dot_segments() {
    // `url::Url::parse` resolves encoded dot segments away, so they never
    // reach the decoding guard; the result is an empty final segment.
    for url in [
        "https://example.com/",
        "https://example.com/%2E",
        "https://example.com/%2E%2E",
    ] {
        assert_eq!(archive_filename(url).as_deref(), Some(""), "{url}");
    }
    assert_eq!(
        archive_filename("https://example.com/a/%2E%2E/b.ttf").as_deref(),
        Some("b.ttf")
    );
}

#[test]
fn raw_artifact_name_falls_back_when_the_url_has_no_final_segment() -> Result<()> {
    // Staging under an empty name would target the staging directory itself.
    let tmp = tempfile::tempdir()?;
    let archive = tmp.path().join("cached-name");
    std::fs::write(&archive, b"#!/bin/sh\n")?;
    let mut cask = test_cask("example", "1.0.0");
    cask.url = "https://example.com/%2E%2E".to_string();

    assert_eq!(
        raw_cask_artifact_name(&cask, &archive, "cached-name")?,
        ("cached-name".to_string(), true)
    );
    Ok(())
}

/// `?` is an ordinary character in a macOS or Linux file name, so a cask that
/// escapes one in its URL must still decode to the name it declares.
#[test]
#[cfg(not(windows))]
fn archive_filename_decodes_names_windows_would_reject() {
    assert_eq!(
        archive_filename("https://example.com/Foo%3F.ttf").as_deref(),
        Some("Foo?.ttf")
    );
    assert_eq!(
        archive_filename("https://example.com/Bar%2A%7CBaz.ttf").as_deref(),
        Some("Bar*|Baz.ttf")
    );
}

#[test]
fn stages_a_font_whose_url_percent_encodes_its_name() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let archive = tmp.path().join("cached-name");
    std::fs::write(&archive, b"\0\x01\0\0font")?;
    let mut cask = test_cask("font-m-plus-1-code", "1.0.0");
    cask.url = "https://github.com/google/fonts/raw/main/ofl/mplus1code/MPLUS1Code%5Bwght%5D.ttf"
        .to_string();
    cask.artifacts = vec![serde_json::json!({
        "font": ["MPLUS1Code[wght].ttf"],
        "target": "/$HOME/Library/Fonts/MPLUS1Code[wght].ttf",
    })];

    // The staged name is what `stage_font` then looks the artifact up by.
    let (staged, _) = raw_cask_artifact_name(&cask, &archive, "cached-name")?;
    assert_eq!(staged, "MPLUS1Code[wght].ttf");

    let stage = tmp.path().join("stage");
    std::fs::create_dir_all(&stage)?;
    std::fs::write(stage.join(&staged), b"font")?;
    let font = cask_artifacts(&cask)?.fonts.into_iter().next().unwrap();
    assert_eq!(
        find_file_artifact(&stage, &font.source),
        Some(stage.join(&staged))
    );
    Ok(())
}

#[test]
fn raw_executable_keeps_url_filename() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let archive = tmp.path().join("cached-name");
    std::fs::write(&archive, b"#!/bin/sh\n")?;
    let mut cask = test_cask("claude", "1.0.0");
    cask.url = "https://example.com/claude".to_string();

    assert_eq!(
        raw_cask_artifact_name(&cask, &archive, "cached-name")?,
        ("claude".to_string(), true)
    );
    Ok(())
}

#[test]
fn raw_opaque_url_stages_the_declared_binary() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let archive = tmp.path().join("cached-name");
    file::write(&archive, "#!/bin/sh\necho fixture\n")?;
    let mut cask = test_cask("example", "1.0.0");
    cask.url = "https://example.com/download/?file=tool-arm64".to_string();
    cask.artifacts = vec![serde_json::json!({
        "binary": ["tool-arm64", {"target": "tool"}],
    })];
    let (name, executable) = raw_cask_artifact_name(&cask, &archive, "cached-name")?;
    assert_eq!(name, "tool-arm64");
    assert!(executable);
    let stage = tmp.path().join("stage");
    let caskroom = tmp.path().join("caskroom");
    file::create_dir_all(&stage)?;
    file::create_dir_all(&caskroom)?;
    file::copy(&archive, stage.join(name))?;
    let binary = cask_artifacts(&cask)?.binaries.remove(0);
    stage_binary(&stage, &caskroom, &cask, &[], &binary)?;
    link_binary_for(&caskroom, &cask, Path::new("/Applications"), &binary)?;
    assert_eq!(
        file::read_to_string(tmp.path().join("bin/tool"))?,
        "#!/bin/sh\necho fixture\n"
    );
    Ok(())
}

#[test]
fn raw_opaque_url_does_not_guess_ambiguous_or_unsafe_binary_names() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let archive = tmp.path().join("cached-name");
    file::write(&archive, "raw")?;
    let mut cask = test_cask("example", "1.0.0");
    cask.url = "https://example.com/download/".to_string();
    for source in [
        "../tool",
        "/tool",
        "dir/tool",
        "dir\\tool",
        "$APPDIR/tool",
        ".",
        "..",
        ".metadata",
        ".mise-hidden",
    ] {
        cask.artifacts = vec![serde_json::json!({"binary": [source]})];
        assert_eq!(
            raw_cask_artifact_name(&cask, &archive, "cached-name")?.0,
            "cached-name",
            "{source}"
        );
    }
    cask.artifacts = vec![
        serde_json::json!({"binary": ["first"]}),
        serde_json::json!({"binary": ["second"]}),
    ];
    assert_eq!(
        raw_cask_artifact_name(&cask, &archive, "cached-name")?.0,
        "cached-name"
    );
    cask.url = "https://example.com/original".to_string();
    cask.artifacts = vec![serde_json::json!({"binary": ["other"]})];
    assert_eq!(
        raw_cask_artifact_name(&cask, &archive, "cached-name")?.0,
        "original"
    );
    Ok(())
}

#[test]
fn detects_a_single_suffixless_nested_archive() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let archive = tmp.path().join("download");
    std::fs::write(&archive, b"PK\x03\x04nested zip")?;

    assert_eq!(single_nested_cask_archive(tmp.path())?, Some(archive));
    Ok(())
}

#[test]
fn detects_a_single_nested_archive_with_macos_metadata() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let archive = tmp.path().join("nested.zip");
    std::fs::write(&archive, b"PK\x03\x04nested zip")?;
    file::create_dir_all(tmp.path().join("__MACOSX"))?;
    std::fs::write(tmp.path().join("__MACOSX/._nested.zip"), b"metadata")?;

    assert_eq!(single_nested_cask_archive(tmp.path())?, Some(archive));
    Ok(())
}

#[test]
fn does_not_expand_unsupported_nested_formats() -> Result<()> {
    for filename in [
        "payload.gz",
        "archive.rar",
        "archive.tar.br",
        "archive.tar.lz4",
        "archive.tar.sz",
    ] {
        let tmp = tempfile::tempdir()?;
        std::fs::write(tmp.path().join(filename), b"unsupported")?;
        assert_eq!(single_nested_cask_archive(tmp.path())?, None);
    }
    Ok(())
}

#[test]
fn does_not_expand_multiple_or_raw_nested_files() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let archive = tmp.path().join("nested.zip");
    std::fs::write(&archive, b"PK\x03\x04nested zip")?;
    std::fs::write(tmp.path().join("readme.txt"), b"readme")?;
    assert_eq!(single_nested_cask_archive(tmp.path())?, None);

    file::remove_file(tmp.path().join("readme.txt"))?;
    file::remove_file(&archive)?;
    std::fs::write(tmp.path().join("binary"), b"#!/bin/sh\n")?;
    assert_eq!(single_nested_cask_archive(tmp.path())?, None);
    Ok(())
}

#[test]
fn artifact_lookup_ignores_macos_metadata_directories() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let metadata_app = tmp.path().join("__MACOSX/Pearcleaner.app");
    file::create_dir_all(&metadata_app)?;

    assert_eq!(find_app(tmp.path(), "Pearcleaner.app"), None);

    let app = tmp.path().join("Pearcleaner.app");
    file::create_dir_all(&app)?;

    assert_eq!(find_app(tmp.path(), "Pearcleaner.app"), Some(app));
    Ok(())
}

#[test]
fn artifact_lookup_matches_app_bundle_case_insensitively() -> Result<()> {
    // Homebrew cask `yaak` declares `app "yaak.app"` but the DMG ships
    // `Yaak.app`. Default macOS APFS is case-insensitive; exact match must
    // not be required.
    let tmp = tempfile::tempdir()?;
    let app = tmp.path().join("Yaak.app");
    file::create_dir_all(&app)?;

    assert_eq!(find_app(tmp.path(), "yaak.app"), Some(app.clone()));
    assert_eq!(find_app(tmp.path(), "Yaak.app"), Some(app));
    assert_eq!(find_app(tmp.path(), "Other.app"), None);
    Ok(())
}

#[test]
fn artifact_lookup_prefers_exact_case_over_earlier_fallback() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let fallback = tmp.path().join("Yaak.app");
    let exact = fallback.join("Contents/yaak.app");
    file::create_dir_all(&exact)?;

    assert_eq!(find_app(tmp.path(), "yaak.app"), Some(exact));
    Ok(())
}

#[test]
fn artifact_lookup_skips_macos_metadata_for_case_insensitive_match() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    file::create_dir_all(tmp.path().join("__MACOSX/Yaak.app"))?;
    let app = tmp.path().join("Yaak.app");
    file::create_dir_all(&app)?;

    assert_eq!(find_app(tmp.path(), "yaak.app"), Some(app));
    Ok(())
}

#[test]
fn find_app_ignores_file_that_matches_app_name() -> Result<()> {
    // A same-named regular file must not shadow a later .app directory.
    let tmp = tempfile::tempdir()?;
    std::fs::write(tmp.path().join("yaak.app"), b"not a bundle")?;
    let app = tmp.path().join("nested/Yaak.app");
    file::create_dir_all(&app)?;

    assert_eq!(find_app(tmp.path(), "yaak.app"), Some(app));
    Ok(())
}

#[cfg(unix)]
#[test]
fn artifact_lookup_resolves_through_a_flight_created_symlink() -> Result<()> {
    // gcloud-cli's last preflight step symlinks
    // `staged_path/google-cloud-sdk` at the SDK copied into the prefix, so
    // every `binary` source resolves only by traversing that link. The walk
    // cannot enter it.
    let tmp = tempfile::tempdir()?;
    let stage = tmp.path().join("stage");
    let installed = tmp.path().join("share/google-cloud-sdk");
    file::create_dir_all(&stage)?;
    file::create_dir_all(installed.join("bin"))?;
    mise_util::file::write(
        installed.join("bin/git-credential-gcloud.sh"),
        "credential helper",
    )?;
    std::os::unix::fs::symlink(&installed, stage.join("google-cloud-sdk"))?;

    // The artifact's real location, not the path through the link: callers
    // decide copy-vs-symlink from it, and the stage does not outlive the
    // install.
    assert_eq!(
        find_file_artifact(&stage, "google-cloud-sdk/bin/git-credential-gcloud.sh"),
        Some(file::desymlink_path(
            &installed.join("bin/git-credential-gcloud.sh")
        ))
    );
    Ok(())
}

#[test]
fn artifact_lookup_rejects_sources_that_escape_the_root() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let stage = tmp.path().join("stage");
    file::create_dir_all(&stage)?;
    mise_util::file::write(tmp.path().join("outside"), "not ours")?;

    assert_eq!(find_file_artifact(&stage, "../outside"), None);
    assert_eq!(
        find_file_artifact(&stage, &tmp.path().join("outside").to_string_lossy()),
        None
    );
    Ok(())
}

#[test]
fn relative_artifact_path_refuses_names_it_cannot_contain() {
    let root = Path::new("/stage");

    assert_eq!(
        relative_artifact_path(root, Path::new("bin/op")),
        Some(PathBuf::from("/stage/bin/op"))
    );
    assert_eq!(
        relative_artifact_path(root, Path::new("./bin/op")),
        Some(PathBuf::from("/stage/./bin/op"))
    );
    // Names that would resolve to `root` itself, which `find_app`'s
    // directory predicate would accept as the bundle.
    assert_eq!(relative_artifact_path(root, Path::new("")), None);
    assert_eq!(relative_artifact_path(root, Path::new(".")), None);
    assert_eq!(relative_artifact_path(root, Path::new("./")), None);
    // Escapes.
    assert_eq!(relative_artifact_path(root, Path::new("../op")), None);
    assert_eq!(
        relative_artifact_path(root, Path::new("bin/../../op")),
        None
    );
    assert_eq!(relative_artifact_path(root, Path::new("/etc/passwd")), None);
    // Resource-fork copies the walk skips.
    assert_eq!(
        relative_artifact_path(root, Path::new("__MACOSX/Yaak.app")),
        None
    );
    assert_eq!(
        relative_artifact_path(root, Path::new("payload/__MACOSX/op")),
        None
    );
}

#[test]
fn path_ends_with_ignore_ascii_case_matches_components() {
    assert!(path_ends_with_ignore_ascii_case(
        Path::new("payload/Yaak.app"),
        Path::new("yaak.app")
    ));
    assert!(path_ends_with_ignore_ascii_case(
        Path::new("Yaak.app"),
        Path::new("yaak.app")
    ));
    assert!(!path_ends_with_ignore_ascii_case(
        Path::new("Yaak.app"),
        Path::new("Other.app")
    ));
    assert!(!path_ends_with_ignore_ascii_case(
        Path::new("Yaak.app"),
        Path::new("")
    ));
    assert!(!path_ends_with_ignore_ascii_case(
        Path::new("Yaak.app"),
        Path::new("/Yaak.app")
    ));
}

#[test]
fn maps_preflight_generated_wrapper_from_extract_stage() -> Result<()> {
    // VLC: preflight writes `#{staged_path}/vlc.wrapper.sh` while preflight
    // staged_path is the extract stage, not the temp Caskroom. API binary
    // source is `$HOMEBREW_PREFIX/Caskroom/vlc/<ver>/vlc.wrapper.sh`.
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let prefix = tmp.path().join("homebrew");
    let _guard = BrewPrefixGuard::set(&prefix);
    let cask = test_cask("vlc", "3.0.23");
    let stage = tmp.path().join("extract");
    let tmp_caskroom = tmp.path().join("tmp-caskroom");
    file::create_dir_all(&stage)?;
    file::create_dir_all(&tmp_caskroom)?;
    let wrapper = stage.join("vlc.wrapper.sh");
    std::fs::write(&wrapper, "#!/bin/sh\n")?;

    let binary = BinaryArtifact {
        source: "$HOMEBREW_PREFIX/Caskroom/vlc/3.0.23/vlc.wrapper.sh".to_string(),
        target: Some("vlc".to_string()),
    };

    assert_eq!(
        find_binary_source(&stage, &tmp_caskroom, &cask, &binary)?,
        wrapper
    );
    Ok(())
}

#[test]
fn prefers_temp_caskroom_wrapper_over_extract_stage() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let prefix = tmp.path().join("homebrew");
    let _guard = BrewPrefixGuard::set(&prefix);
    let cask = test_cask("vlc", "3.0.23");
    let stage = tmp.path().join("extract");
    let tmp_caskroom = tmp.path().join("tmp-caskroom");
    file::create_dir_all(&stage)?;
    file::create_dir_all(&tmp_caskroom)?;
    std::fs::write(stage.join("vlc.wrapper.sh"), "#!/bin/sh\necho stage\n")?;
    let preferred = tmp_caskroom.join("vlc.wrapper.sh");
    std::fs::write(&preferred, "#!/bin/sh\necho caskroom\n")?;

    let binary = BinaryArtifact {
        source: "$HOMEBREW_PREFIX/Caskroom/vlc/3.0.23/vlc.wrapper.sh".to_string(),
        target: Some("vlc".to_string()),
    };

    assert_eq!(
        find_binary_source(&stage, &tmp_caskroom, &cask, &binary)?,
        preferred
    );
    Ok(())
}

#[test]
fn parses_app_artifact_targets() {
    let value: Value =
        serde_json::json!({"app": ["Firefox.app", {"target": "Firefox Nightly.app"}]});
    assert_eq!(
        parse_app_artifact(&value),
        Some(AppArtifact {
            source: "Firefox.app".to_string(),
            target: Some("Firefox Nightly.app".to_string())
        })
    );
}

#[test]
fn parses_binary_artifact_targets() {
    let value: Value = serde_json::json!({"binary": ["op"], "target": "$HOMEBREW_PREFIX/bin/op"});
    assert_eq!(
        parse_binary_artifact(&value),
        Some(BinaryArtifact {
            source: "op".to_string(),
            target: Some("$HOMEBREW_PREFIX/bin/op".to_string())
        })
    );
}

#[test]
fn parses_binary_artifacts_and_generated_completions() -> Result<()> {
    let mut cask = test_cask("1password-cli", "2.34.1");
    cask.artifacts = vec![
        serde_json::json!({"binary": ["op"], "target": "$HOMEBREW_PREFIX/bin/op"}),
        serde_json::json!({
            "generate_completions_from_executable": [
                "op",
                "completion",
                {"shells": ["bash", "zsh", "fish"]}
            ]
        }),
        serde_json::json!({"zap": [{"trash": "~/.config/op"}]}),
    ];

    assert_eq!(
        cask_artifacts(&cask)?,
        CaskArtifacts {
            binaries: vec![BinaryArtifact {
                source: "op".to_string(),
                target: Some("$HOMEBREW_PREFIX/bin/op".to_string())
            }],
            generated_completions: vec![GeneratedCompletionArtifact {
                executable: "op".to_string(),
                args: vec!["completion".to_string()],
                base_name: None,
                shell_parameter_format: None,
                shells: vec![
                    CompletionShell::Bash,
                    CompletionShell::Zsh,
                    CompletionShell::Fish,
                ],
            }],
            ..Default::default()
        }
    );
    Ok(())
}

#[test]
fn accepts_empty_zap_artifact() -> Result<()> {
    let mut cask = test_cask("widget", "1.2.3");
    cask.artifacts = vec![
        serde_json::json!({"binary": ["widget"]}),
        serde_json::json!({"zap": []}),
    ];

    assert_eq!(
        cask_artifacts(&cask)?,
        CaskArtifacts {
            binaries: vec![BinaryArtifact {
                source: "widget".to_string(),
                target: None
            }],
            ..Default::default()
        }
    );
    Ok(())
}

#[test]
fn rejects_generated_completions_with_no_shells() {
    let value = serde_json::json!({
        "generate_completions_from_executable": ["op", {"shells": []}]
    });

    let err = parse_generated_completion_artifact(&value)
        .unwrap_err()
        .to_string();

    assert!(err.contains("requires at least one shell"));
}

#[test]
fn rejects_generated_completions_with_unknown_options() {
    let value = serde_json::json!({
        "generate_completions_from_executable": ["op", {"shell": "bash"}]
    });

    let err = parse_generated_completion_artifact(&value)
        .unwrap_err()
        .to_string();

    assert!(err.contains("unsupported generate_completions_from_executable field shell"));
}

#[test]
fn parses_declared_completion_artifacts() -> Result<()> {
    let mut cask = test_cask("ghostty", "1.2.0");
    cask.artifacts = vec![
        serde_json::json!({"app": "Ghostty.app"}),
        serde_json::json!({
            "bash_completion": [
                "$APPDIR/Ghostty.app/Contents/Resources/bash-completion/completions/ghostty.bash"
            ],
            "target": "$HOMEBREW_PREFIX/etc/bash_completion.d/ghostty"
        }),
        serde_json::json!({
            "fish_completion": [
                "$APPDIR/Ghostty.app/Contents/Resources/fish/vendor_completions.d/ghostty.fish"
            ],
            "target": "$HOMEBREW_PREFIX/share/fish/vendor_completions.d/ghostty.fish"
        }),
        serde_json::json!({
            "zsh_completion": [
                "$APPDIR/Ghostty.app/Contents/Resources/zsh/site-functions/_ghostty"
            ],
            "target": "$HOMEBREW_PREFIX/share/zsh/site-functions/_ghostty"
        }),
    ];

    assert_eq!(
            cask_artifacts(&cask)?.completions,
            vec![
                CompletionArtifact {
                    shell: CompletionShell::Bash,
                    source: "$APPDIR/Ghostty.app/Contents/Resources/bash-completion/completions/ghostty.bash"
                        .to_string(),
                    target: Some("$HOMEBREW_PREFIX/etc/bash_completion.d/ghostty".to_string()),
                },
                CompletionArtifact {
                    shell: CompletionShell::Fish,
                    source: "$APPDIR/Ghostty.app/Contents/Resources/fish/vendor_completions.d/ghostty.fish"
                        .to_string(),
                    target: Some(
                        "$HOMEBREW_PREFIX/share/fish/vendor_completions.d/ghostty.fish"
                            .to_string()
                    ),
                },
                CompletionArtifact {
                    shell: CompletionShell::Zsh,
                    source: "$APPDIR/Ghostty.app/Contents/Resources/zsh/site-functions/_ghostty"
                        .to_string(),
                    target: Some("$HOMEBREW_PREFIX/share/zsh/site-functions/_ghostty".to_string()),
                },
            ]
        );
    Ok(())
}

#[test]
fn completion_target_paths_match_homebrew_names() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());

    assert_eq!(
        completion_target_path(CompletionShell::Bash, "ghostty.bash")?,
        tmp.path().join("etc/bash_completion.d/ghostty")
    );
    assert_eq!(
        completion_target_path(CompletionShell::Fish, "ghostty")?,
        tmp.path()
            .join("share/fish/vendor_completions.d/ghostty.fish")
    );
    assert_eq!(
        completion_target_path(CompletionShell::Zsh, "ghostty")?,
        tmp.path().join("share/zsh/site-functions/_ghostty")
    );
    assert_eq!(
        generated_completion_target_path(CompletionShell::Pwsh, "ghostty")?,
        tmp.path().join("share/pwsh/completions/_ghostty.ps1")
    );
    Ok(())
}

#[test]
fn stages_and_links_declared_completion() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let stage = tmp.path().join("stage");
    let caskroom = tmp.path().join("caskroom");
    file::create_dir_all(stage.join("completions"))?;
    file::create_dir_all(&caskroom)?;
    mise_util::file::write(stage.join("completions/ghostty.bash"), "complete")?;
    let cask = test_cask("ghostty", "1.0.0");
    let completion = CompletionArtifact {
        shell: CompletionShell::Bash,
        source: "completions/ghostty.bash".to_string(),
        target: None,
    };
    let artifacts = CaskArtifacts {
        completions: vec![completion.clone()],
        ..Default::default()
    };
    let target = completion.target_path()?;

    stage_completion(&stage, &caskroom, &cask, &[], &completion)?;
    link_completion(&cask, &artifacts, &caskroom, &target)?;

    assert_eq!(
        mise_util::file::read_to_string(caskroom.join("etc/bash_completion.d/ghostty"))?,
        "complete"
    );
    assert_eq!(
        std::fs::read_link(&target)?,
        caskroom.join("etc/bash_completion.d/ghostty")
    );
    assert_eq!(mise_util::file::read_to_string(target)?, "complete");
    Ok(())
}

#[test]
fn declared_completion_source_maps_caskroom_path_to_temp_caskroom() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let stage = tmp.path().join("stage");
    let caskroom = tmp.path().join("tmp-caskroom");
    let cask = test_cask("foo", "1.0.0");
    file::create_dir_all(&stage)?;
    file::create_dir_all(caskroom.join("etc/bash_completion.d"))?;
    mise_util::file::write(caskroom.join("etc/bash_completion.d/foo"), "complete")?;
    let completion = CompletionArtifact {
        shell: CompletionShell::Bash,
        source: "$HOMEBREW_PREFIX/Caskroom/foo/1.0.0/etc/bash_completion.d/foo".to_string(),
        target: Some("$HOMEBREW_PREFIX/etc/bash_completion.d/foo".to_string()),
    };

    stage_completion(&stage, &caskroom, &cask, &[], &completion)?;

    assert_eq!(
        mise_util::file::read_to_string(caskroom.join("etc/bash_completion.d/foo"))?,
        "complete"
    );
    Ok(())
}

#[test]
fn declared_completion_source_maps_caskroom_path_to_extract_stage() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let stage = tmp.path().join("stage");
    let caskroom = tmp.path().join("tmp-caskroom");
    let cask = test_cask("foo", "1.0.0");
    file::create_dir_all(stage.join("share/completions"))?;
    file::create_dir_all(&caskroom)?;
    mise_util::file::write(stage.join("share/completions/foo.bash"), "complete")?;
    let completion = CompletionArtifact {
        shell: CompletionShell::Bash,
        source: "$HOMEBREW_PREFIX/Caskroom/foo/1.0.0/share/completions/foo.bash".to_string(),
        target: Some("$HOMEBREW_PREFIX/etc/bash_completion.d/foo".to_string()),
    };

    stage_completion(&stage, &caskroom, &cask, &[], &completion)?;

    assert_eq!(
        mise_util::file::read_to_string(caskroom.join("etc/bash_completion.d/foo"))?,
        "complete"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn link_completion_adopts_homebrew_app_symlink() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let cask = test_cask("docker-desktop", "2.0.0");
    let caskroom = caskroom_version_dir(CaskManager::BrewCask, &cask.token, &cask.version);
    let app = AppArtifact {
        source: "Docker.app".to_string(),
        target: Some("$HOMEBREW_PREFIX/Applications/Docker.app".to_string()),
    };
    let completion = CompletionArtifact {
        shell: CompletionShell::Bash,
        source: "$APPDIR/Docker.app/Contents/Resources/etc/docker.bash-completion".to_string(),
        target: Some("$HOMEBREW_PREFIX/etc/bash_completion.d/docker".to_string()),
    };
    let artifacts = CaskArtifacts {
        apps: vec![app.clone()],
        completions: vec![completion.clone()],
        ..Default::default()
    };
    let relative = Path::new("etc/bash_completion.d/docker");
    let target = tmp.path().join(relative);
    let caskroom_completion = caskroom.join(relative);
    let app_completion =
        app_target_path(app.target_name()?)?.join("Contents/Resources/etc/docker.bash-completion");
    file::create_dir_all(caskroom_completion.parent().unwrap())?;
    file::create_dir_all(app_completion.parent().unwrap())?;
    file::create_dir_all(target.parent().unwrap())?;
    mise_util::file::write(&caskroom_completion, "new")?;
    mise_util::file::write(&app_completion, "homebrew")?;
    file::make_symlink(&app_completion, &target)?;

    link_completion(&cask, &artifacts, &caskroom, &target)?;

    assert_eq!(std::fs::read_link(&target)?, caskroom_completion);
    assert_eq!(mise_util::file::read_to_string(target)?, "new");
    Ok(())
}

#[cfg(unix)]
#[test]
fn link_completion_rejects_other_file_in_declared_app() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let cask = test_cask("foo", "2.0.0");
    let app = AppArtifact {
        source: "Example.app".to_string(),
        target: Some("$HOMEBREW_PREFIX/Applications/Example.app".to_string()),
    };
    let completion = CompletionArtifact {
        shell: CompletionShell::Bash,
        source: "$APPDIR/Example.app/Contents/Resources/etc/expected.bash".to_string(),
        target: Some("$HOMEBREW_PREFIX/etc/bash_completion.d/foo".to_string()),
    };
    let artifacts = CaskArtifacts {
        apps: vec![app.clone()],
        completions: vec![completion.clone()],
        ..Default::default()
    };
    let target = completion.target_path()?;
    let app_resources = app_target_path(app.target_name()?)?.join("Contents/Resources/etc");
    let expected = app_resources.join("expected.bash");
    let other = app_resources.join("other.bash");
    file::create_dir_all(&app_resources)?;
    file::create_dir_all(target.parent().unwrap())?;
    mise_util::file::write(expected, "expected")?;
    mise_util::file::write(&other, "other")?;
    file::make_symlink(&other, &target)?;

    let err = ensure_completion_target_replaceable(&cask, &artifacts, &target)
        .unwrap_err()
        .to_string();

    assert!(err.contains("is not owned by cask 'foo'"));
    assert_eq!(std::fs::read_link(&target)?, other);
    Ok(())
}

#[cfg(unix)]
#[test]
fn link_completion_rejects_target_owned_by_another_cask() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let cask = test_cask("foo", "2.0.0");
    let caskroom = caskroom_version_dir(CaskManager::BrewCask, &cask.token, &cask.version);
    let other_caskroom = caskroom_version_dir(CaskManager::BrewCask, "other", "1.0.0");
    let relative = Path::new("etc/bash_completion.d/foo");
    let target = tmp.path().join(relative);
    file::create_dir_all(caskroom.join("etc/bash_completion.d"))?;
    file::create_dir_all(other_caskroom.join("etc/bash_completion.d"))?;
    file::create_dir_all(target.parent().unwrap())?;
    mise_util::file::write(caskroom.join(relative), "new")?;
    mise_util::file::write(other_caskroom.join(relative), "other")?;
    file::make_symlink(&other_caskroom.join(relative), &target)?;

    let err = link_completion(&cask, &CaskArtifacts::default(), &caskroom, &target)
        .unwrap_err()
        .to_string();

    assert!(err.contains("is not owned by cask 'foo'"));
    assert_eq!(std::fs::read_link(&target)?, other_caskroom.join(relative));
    Ok(())
}

#[cfg(unix)]
#[test]
fn stages_generated_completion_output() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let stage = tmp.path().join("stage");
    let caskroom = tmp.path().join("caskroom");
    file::create_dir_all(&stage)?;
    file::create_dir_all(&caskroom)?;
    let executable = stage.join("op");
    mise_util::file::write(
        &executable,
        "#!/bin/sh\nprintf '%s|%s|%s' \"$1\" \"$2\" \"$SHELL\"\n",
    )?;
    let cask = test_cask("1password-cli", "2.34.1");
    let completion = GeneratedCompletionArtifact {
        executable: "op".to_string(),
        args: vec!["completion".to_string()],
        base_name: None,
        shell_parameter_format: None,
        shells: vec![CompletionShell::Bash],
    };

    stage_generated_completions(&stage, &caskroom, &cask, &[], &completion)?;

    assert_eq!(
        mise_util::file::read_to_string(caskroom.join("etc/bash_completion.d/op"))?,
        "completion|bash|bash"
    );
    Ok(())
}

#[test]
fn generated_completion_executable_expands_appdir() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let stage = tmp.path().join("stage");
    let caskroom = tmp.path().join("caskroom");
    file::create_dir_all(&stage)?;
    file::create_dir_all(&caskroom)?;
    let app_executable = tmp.path().join("Applications/Foo.app/Contents/MacOS/foo");
    file::create_dir_all(app_executable.parent().unwrap())?;
    mise_util::file::write(&app_executable, "app cli")?;
    let cask = test_cask("foo", "1.0.0");
    let completion = GeneratedCompletionArtifact {
        executable: "$APPDIR/Foo.app/Contents/MacOS/foo".to_string(),
        args: vec![],
        base_name: None,
        shell_parameter_format: None,
        shells: vec![CompletionShell::Bash],
    };
    let apps = [AppArtifact {
        source: "Foo.app".to_string(),
        target: Some("$HOMEBREW_PREFIX/Applications/Foo.app".to_string()),
    }];

    assert_eq!(
        find_generated_completion_executable(&stage, &caskroom, &cask, &apps, &completion,)?,
        app_executable
    );
    Ok(())
}

#[test]
fn appdir_artifact_source_matches_app_case_insensitively() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let prefix_appdir = tmp.path().join("Applications");
    let relative = "foo.app/Contents/MacOS/foo";
    file::create_dir_all(prefix_appdir.join(relative).parent().unwrap())?;
    mise_util::file::write(prefix_appdir.join(relative), "prefix")?;
    let apps = [
        AppArtifact {
            source: "Other.app".to_string(),
            target: None,
        },
        AppArtifact {
            source: "foo.app".to_string(),
            target: Some("$HOMEBREW_PREFIX/Applications/foo.app".to_string()),
        },
    ];

    assert_eq!(
        appdir_artifact_source("$APPDIR/Foo.app/Contents/MacOS/foo", &apps)?,
        Some(prefix_appdir.join(relative)),
    );
    Ok(())
}

#[test]
fn stages_and_links_a_nested_appdir_bundle() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let appdir = tmp.path().join("Applications");
    let nested = appdir.join("Parent.app/Contents/Applications/Child.app");
    file::create_dir_all(nested.join("Contents"))?;
    file::write(nested.join("Contents/Info.plist"), "bundle contents")?;
    let stage = tmp.path().join("stage");
    let caskroom = tmp.path().join("caskroom");
    file::create_dir_all(&stage)?;
    file::create_dir_all(&caskroom)?;
    let mut cask = test_cask("example", "1.0.0");
    cask.appdir = Some(appdir.clone());
    let apps = [AppArtifact {
        source: "Parent.app".to_string(),
        target: None,
    }];
    let binary = BinaryArtifact {
        source: "$APPDIR/Parent.app/Contents/Applications/Child.app".to_string(),
        target: Some("$APPDIR/Child.app".to_string()),
    };
    stage_binary(&stage, &caskroom, &cask, &apps, &binary)?;
    link_binary_for(&caskroom, &cask, &appdir, &binary)?;
    let target = appdir.join("Child.app");
    assert_eq!(target.canonicalize()?, nested.canonicalize()?);
    assert_eq!(
        file::read_to_string(target.join("Contents/Info.plist"))?,
        "bundle contents"
    );
    // Completion lookup still requires a regular file.
    assert!(find_completion_source(&stage, &caskroom, &cask, &apps, &binary.source)?.is_none());
    let escape = BinaryArtifact {
        source: "$APPDIR/Parent.app/../../outside".to_string(),
        target: binary.target.clone(),
    };
    assert!(stage_binary(&stage, &caskroom, &cask, &apps, &escape).is_err());
    Ok(())
}

#[test]
fn generated_completion_executable_prefers_staged_prefix_binary() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let stage = tmp.path().join("stage");
    let caskroom = tmp.path().join("caskroom");
    file::create_dir_all(tmp.path().join("bin"))?;
    file::create_dir_all(caskroom.join("bin"))?;
    mise_util::file::write(tmp.path().join("bin/op"), "old")?;
    mise_util::file::write(caskroom.join("bin/op"), "new")?;
    let cask = test_cask("1password-cli", "2.34.1");
    let completion = GeneratedCompletionArtifact {
        executable: "$HOMEBREW_PREFIX/bin/op".to_string(),
        args: vec![],
        base_name: None,
        shell_parameter_format: None,
        shells: vec![CompletionShell::Bash],
    };

    assert_eq!(
        find_generated_completion_executable(&stage, &caskroom, &cask, &[], &completion,)?,
        caskroom.join("bin/op")
    );
    Ok(())
}

#[test]
fn generated_completion_args_expand_the_homebrew_prefix() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let caskroom = tmp.path().join("staged");
    let cask = test_cask("ngrok", "3.39.13,msmi2kd3cjc,a");
    let args = vec![
        "SHELL=/bin/bash".to_string(),
        "$HOMEBREW_PREFIX/Caskroom/ngrok/3.39.13,msmi2kd3cjc,a/ngrok".to_string(),
        "$HOMEBREW_PREFIX/bin/other".to_string(),
        "completion".to_string(),
    ];

    assert_eq!(
        expand_generated_completion_args(&caskroom, &cask, &args),
        vec![
            "SHELL=/bin/bash".to_string(),
            caskroom.join("ngrok").to_string_lossy().into_owned(),
            tmp.path().join("bin/other").to_string_lossy().into_owned(),
            "completion".to_string(),
        ]
    );
    Ok(())
}

#[test]
fn rejects_ambiguous_generated_completion_bare_executable() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let stage = tmp.path().join("stage");
    let caskroom = tmp.path().join("caskroom");
    file::create_dir_all(stage.join("a"))?;
    file::create_dir_all(stage.join("b"))?;
    file::create_dir_all(&caskroom)?;
    mise_util::file::write(stage.join("a/tool"), "a")?;
    mise_util::file::write(stage.join("b/tool"), "b")?;
    let cask = test_cask("tool", "1.0.0");
    let completion = GeneratedCompletionArtifact {
        executable: "tool".to_string(),
        args: vec![],
        base_name: None,
        shell_parameter_format: None,
        shells: vec![CompletionShell::Bash],
    };

    let err = find_generated_completion_executable(&stage, &caskroom, &cask, &[], &completion)
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("completion executable 'tool' is ambiguous")
    );
    Ok(())
}

#[test]
fn rejects_ambiguous_generated_completion_nested_executable() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let stage = tmp.path().join("stage");
    let caskroom = tmp.path().join("caskroom");
    file::create_dir_all(stage.join("a/bin"))?;
    file::create_dir_all(stage.join("b/bin"))?;
    file::create_dir_all(&caskroom)?;
    mise_util::file::write(stage.join("a/bin/tool"), "a")?;
    mise_util::file::write(stage.join("b/bin/tool"), "b")?;
    let cask = test_cask("tool", "1.0.0");
    let completion = GeneratedCompletionArtifact {
        executable: "bin/tool".to_string(),
        args: vec![],
        base_name: None,
        shell_parameter_format: None,
        shells: vec![CompletionShell::Bash],
    };

    let err = find_generated_completion_executable(&stage, &caskroom, &cask, &[], &completion)
        .unwrap_err();

    assert!(
        err.to_string()
            .contains("completion executable 'bin/tool' is ambiguous")
    );
    Ok(())
}

#[test]
fn remove_obsolete_completions_removes_only_caskroom_symlinks() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let cask = test_cask("foo", "2.0.0");
    let old_caskroom = caskroom_version_dir(CaskManager::BrewCask, &cask.token, "1.0.0");
    let other_caskroom = caskroom_version_dir(CaskManager::BrewCask, "other", "1.0.0");
    let relative = Path::new("etc/bash_completion.d/foo");
    let target = tmp.path().join(relative);
    let dangling_target = tmp.path().join("etc/bash_completion.d/dangling-foo");
    let other_target = tmp.path().join("etc/bash_completion.d/other-foo");
    let regular_target = tmp.path().join("etc/bash_completion.d/regular-foo");
    file::create_dir_all(old_caskroom.join("etc/bash_completion.d"))?;
    file::create_dir_all(other_caskroom.join("etc/bash_completion.d"))?;
    file::create_dir_all(target.parent().unwrap())?;
    mise_util::file::write(old_caskroom.join(relative), "old")?;
    mise_util::file::write(other_caskroom.join(relative), "old")?;
    mise_util::file::write(&regular_target, "old")?;
    file::make_symlink(&old_caskroom.join(relative), &target)?;
    file::make_symlink(
        &old_caskroom.join("etc/bash_completion.d/dangling"),
        &dangling_target,
    )?;
    file::make_symlink(&other_caskroom.join(relative), &other_target)?;

    remove_obsolete_completions(
        &cask,
        &[
            target.clone(),
            dangling_target.clone(),
            other_target.clone(),
            regular_target.clone(),
        ],
        &[],
    )?;

    assert!(target.symlink_metadata().is_err());
    assert!(dangling_target.symlink_metadata().is_err());
    assert!(other_target.symlink_metadata().is_ok());
    assert!(regular_target.symlink_metadata().is_ok());
    Ok(())
}

#[cfg(unix)]
#[test]
fn remove_obsolete_completions_removes_dangling_symlinks_with_symlinked_prefix() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let real_prefix = tmp.path().join("homebrew-real");
    let prefix = tmp.path().join("homebrew");
    file::create_dir_all(&real_prefix)?;
    file::make_symlink(&real_prefix, &prefix)?;
    let _guard = BrewPrefixGuard::set(&prefix);
    let cask = test_cask("foo", "2.0.0");
    let old_caskroom = caskroom_version_dir(CaskManager::BrewCask, &cask.token, "1.0.0");
    let relative = Path::new("etc/bash_completion.d/dangling");
    let target = prefix.join("etc/bash_completion.d/foo");
    file::create_dir_all(old_caskroom.join("etc/bash_completion.d"))?;
    file::create_dir_all(target.parent().unwrap())?;
    file::make_symlink(&old_caskroom.join(relative), &target)?;

    remove_obsolete_completions(&cask, std::slice::from_ref(&target), &[])?;

    assert!(target.symlink_metadata().is_err());
    Ok(())
}

#[test]
fn completion_shell_parameter_formats_match_homebrew() {
    let (args, env) =
        completion_shell_parameter(Some("cobra"), CompletionShell::Zsh, Path::new("tool"));
    assert_eq!(args, vec!["completion".to_string(), "zsh".to_string()]);
    assert_eq!(env, Vec::<(String, String)>::new());

    let (args, env) =
        completion_shell_parameter(Some("click"), CompletionShell::Fish, Path::new("my-tool"));
    assert!(args.is_empty());
    assert_eq!(
        env,
        vec![("_MY_TOOL_COMPLETE".to_string(), "fish_source".to_string())]
    );

    let (args, env) =
        completion_shell_parameter(Some("clap"), CompletionShell::Bash, Path::new("tool"));
    assert!(args.is_empty());
    assert_eq!(env, vec![("COMPLETE".to_string(), "bash".to_string())]);

    let (args, env) = completion_shell_parameter(
        Some("--autocomplete=init:"),
        CompletionShell::Pwsh,
        Path::new("tool"),
    );
    assert_eq!(args, vec!["--autocomplete=init:powershell".to_string()]);
    assert_eq!(env, Vec::<(String, String)>::new());
}

#[test]
fn detects_lifecycle_hooks() {
    let mut cask = test_cask("gimp", "3.2.4");
    cask.artifacts = vec![
        serde_json::json!({"preflight": null}),
        serde_json::json!({"app": ["GIMP.app"]}),
    ];

    assert!(has_lifecycle_hook(&cask, "preflight"));
    assert!(!has_lifecycle_hook(&cask, "postflight"));
}

#[test]
fn maps_generated_caskroom_binary_to_temp_caskroom() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let prefix = tmp.path().join("homebrew");
    let _guard = BrewPrefixGuard::set(&prefix);
    let cask = test_cask("gimp", "3.2.4");
    let tmp_caskroom = tmp.path().join("tmp-caskroom");
    let generated = tmp_caskroom.join("gimp.wrapper.sh");
    file::create_dir_all(&tmp_caskroom)?;
    std::fs::write(&generated, "#!/bin/sh\n")?;

    let source = "$HOMEBREW_PREFIX/Caskroom/gimp/3.2.4/gimp.wrapper.sh";

    assert_eq!(
        generated_caskroom_artifact(&tmp_caskroom, &cask, source),
        Some(generated)
    );
    Ok(())
}

#[test]
fn rejects_generated_caskroom_binary_parent_dirs() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let prefix = tmp.path().join("homebrew");
    let _guard = BrewPrefixGuard::set(&prefix);
    let cask = test_cask("gimp", "3.2.4");
    let tmp_caskroom = tmp.path().join("tmp-caskroom");
    let source = "$HOMEBREW_PREFIX/Caskroom/gimp/3.2.4/../escape";

    assert_eq!(
        generated_caskroom_artifact(&tmp_caskroom, &cask, source),
        None
    );
    Ok(())
}

#[test]
fn parses_pkg_artifacts() {
    let value: Value = serde_json::json!({"pkg": ["OpenJDK.pkg"]});
    assert_eq!(
        parse_pkg_artifact(&value).unwrap(),
        Some(PkgArtifact {
            source: "OpenJDK.pkg".to_string(),
            choices: Vec::new(),
        })
    );
}

#[test]
fn parses_and_installs_generic_artifact() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let stage = tmp.path().join("stage");
    let source = stage.join("libcblite-4.1.0/include/cbl");
    file::create_dir_all(&source)?;
    file::write(source.join("CouchbaseLite.h"), "header")?;
    let value = serde_json::json!({
        "artifact": [
            "libcblite-4.1.0/include/cbl",
            {"target": "$HOMEBREW_PREFIX/include/cbl"}
        ],
        "target": "$HOMEBREW_PREFIX/include/cbl"
    });
    let artifact = parse_generic_artifact(&value)?.ok_or_else(|| err!("missing artifact"))?;
    assert_eq!(
        artifact,
        GenericArtifact {
            source: "libcblite-4.1.0/include/cbl".to_string(),
            target: "$HOMEBREW_PREFIX/include/cbl".to_string(),
        }
    );

    let mut targets = FlightTargetTransaction::default();
    let temporary_caskroom = tmp.path().join("Caskroom/example/.mise-tmp");
    install_generic_artifact(&stage, &temporary_caskroom, &artifact, &mut targets)?;
    assert_eq!(
        file::read_to_string(tmp.path().join("include/cbl/CouchbaseLite.h"))?,
        "header"
    );
    assert_eq!(
        file::read_to_string(
            temporary_caskroom.join("libcblite-4.1.0/include/cbl/CouchbaseLite.h")
        )?,
        "header"
    );
    assert_eq!(
        std::fs::read_link(temporary_caskroom.join("libcblite-4.1.0/include/cbl"))?,
        tmp.path().join("include/cbl")
    );
    assert_eq!(
        targets.installed_targets(),
        [tmp.path().join("include/cbl")]
    );
    assert_eq!(targets.backups.len(), 1);
    assert!(!targets.backups[0].elevate);
    targets.commit()?;
    Ok(())
}

#[test]
#[cfg(unix)]
fn generic_artifact_rejects_extraction_source_symlink_escape() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let stage = tmp.path().join("stage");
    let outside = tmp.path().join("outside");
    file::create_dir_all(&stage)?;
    file::create_dir_all(&outside)?;
    file::write(outside.join("secret"), "external")?;
    file::make_symlink(&outside, &stage.join("payload"))?;
    let artifact = GenericArtifact {
        source: "payload".to_string(),
        target: "$HOMEBREW_PREFIX/share/example".to_string(),
    };
    let mut targets = FlightTargetTransaction::default();

    let err = install_generic_artifact(
        &stage,
        &tmp.path().join("Caskroom/example/.mise-tmp"),
        &artifact,
        &mut targets,
    )
    .unwrap_err()
    .to_string();

    assert!(err.contains("outside the extraction root"));
    assert!(tmp.path().join("share/example").symlink_metadata().is_err());
    Ok(())
}

#[test]
#[cfg(unix)]
fn generic_artifact_rejects_caskroom_source_symlink_escape() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let stage = tmp.path().join("stage");
    let source = stage.join("payload/include/example");
    file::create_dir_all(&source)?;
    file::write(source.join("example.h"), "header")?;
    let temporary_caskroom = tmp.path().join("Caskroom/example/.mise-tmp");
    let outside = tmp.path().join("outside");
    file::create_dir_all(&temporary_caskroom)?;
    file::create_dir_all(&outside)?;
    file::make_symlink(&outside, &temporary_caskroom.join("payload"))?;
    let artifact = GenericArtifact {
        source: "payload/include/example".to_string(),
        target: "$HOMEBREW_PREFIX/include/example".to_string(),
    };
    let mut targets = FlightTargetTransaction::default();

    let err = install_generic_artifact(&stage, &temporary_caskroom, &artifact, &mut targets)
        .unwrap_err()
        .to_string();

    assert!(err.contains("outside the caskroom"));
    assert!(
        tmp.path()
            .join("include/example")
            .symlink_metadata()
            .is_err()
    );
    Ok(())
}

#[test]
#[cfg(unix)]
fn rejects_generic_artifact_target_through_external_symlink() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let prefix = tmp.path().join("homebrew");
    let external = tmp.path().join("external");
    file::create_dir_all(&prefix)?;
    file::create_dir_all(&external)?;
    std::os::unix::fs::symlink(&external, prefix.join("lib"))?;
    let _guard = BrewPrefixGuard::set(&prefix);

    let err = generic_artifact_target_path("$HOMEBREW_PREFIX/lib/example")
        .unwrap_err()
        .to_string();
    assert!(err.contains("must stay below"));
    Ok(())
}

#[test]
#[cfg(unix)]
fn generic_copy_revalidates_target_after_symlink_swap() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let prefix = tmp.path().join("homebrew");
    let external = tmp.path().join("external");
    let library = prefix.join("lib");
    file::create_dir_all(&library)?;
    file::create_dir_all(&external)?;
    let _guard = BrewPrefixGuard::set(&prefix);
    let target = generic_artifact_target_path("$HOMEBREW_PREFIX/lib/example")?;

    std::fs::remove_dir(&library)?;
    std::os::unix::fs::symlink(&external, &library)?;

    let err = validate_generic_copy_target(&target)
        .unwrap_err()
        .to_string();
    assert!(err.contains("refusing generic artifact copy outside Homebrew prefix"));
    Ok(())
}

#[test]
#[cfg(unix)]
fn trusted_operation_parent_stays_bound_after_ancestor_swap() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let prefix = tmp.path().join("homebrew");
    let library = prefix.join("lib");
    file::create_dir_all(&library)?;
    let external = tmp.path().join("external");
    file::create_dir_all(external.join("lib"))?;
    let _guard = BrewPrefixGuard::set(&prefix);
    let target = library.join("example");
    let parent = open_trusted_operation_parent(&target, true, false)?;
    let source = tmp.path().join("source");
    file::create_dir_all(&source)?;
    file::write(source.join("payload"), "installed")?;

    let saved_prefix = tmp.path().join("saved-homebrew");
    file::rename(&prefix, &saved_prefix)?;
    file::make_symlink(&external, &prefix)?;
    copy_cask_artifact_at(&source, &parent.fd, std::ffi::OsStr::new("example"))?;

    assert_eq!(
        file::read_to_string(saved_prefix.join("lib/example/payload"))?,
        "installed"
    );
    assert!(external.join("lib/example").symlink_metadata().is_err());
    remove_all_at(&parent.fd, std::ffi::OsStr::new("example"))?;
    assert!(saved_prefix.join("lib/example").symlink_metadata().is_err());

    file::remove_file(&prefix)?;
    file::rename(&saved_prefix, &prefix)?;
    Ok(())
}

#[test]
#[cfg(unix)]
fn trusted_operation_parent_accepts_symlinked_prefix() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let real_prefix = tmp.path().join("real-homebrew");
    file::create_dir_all(real_prefix.join("lib"))?;
    let configured_prefix = tmp.path().join("homebrew");
    file::make_symlink(&real_prefix, &configured_prefix)?;
    let _guard = BrewPrefixGuard::set(&configured_prefix);
    let target = configured_prefix.join("lib/example");

    let parent = open_trusted_operation_parent(&target, true, false)?;
    assert_eq!(
        parent.stable_path()?,
        std::fs::canonicalize(real_prefix.join("lib"))?
    );
    file::write(parent.path()?.join("example"), "installed")?;

    assert_eq!(
        file::read_to_string(real_prefix.join("lib/example"))?,
        "installed"
    );
    Ok(())
}

#[test]
#[cfg(unix)]
fn trusted_operation_parent_creates_missing_directories() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let prefix = tmp.path().join("homebrew");
    file::create_dir_all(&prefix)?;
    let _guard = BrewPrefixGuard::set(&prefix);
    let target = prefix.join("share/example/include/example.h");

    let parent = open_trusted_operation_parent(&target, true, true)?;

    file::write(parent.path()?.join("example.h"), "header")?;
    assert_eq!(file::read_to_string(&target)?, "header");
    Ok(())
}

#[test]
#[cfg(unix)]
fn sudo_invoking_ids_are_trusted_only_for_effective_root() {
    assert_eq!(sudo_invoking_id_from(0, Some("501")), Some(501));
    assert_eq!(sudo_invoking_id_from(1000, Some("501")), None);
    assert_eq!(sudo_invoking_id_from(0, Some("0")), None);
    assert_eq!(sudo_invoking_id_from(0, Some("invalid")), None);
}

#[test]
fn permission_detection_follows_wrapped_error_sources() {
    let err = jdx_err::Report::from(nix::errno::Errno::EACCES)
        .wrap_err("cannot create operation directory");

    assert!(is_permission_denied(&err));
}

#[test]
#[cfg(unix)]
fn elevated_generic_target_allows_only_group_writable_prefix() {
    let prefix = Path::new("/usr/local");

    assert!(strict_elevated_directory_is_trusted(
        prefix, prefix, 0, 0o775
    ));
    assert!(!strict_elevated_directory_is_trusted(
        Path::new("/usr/local/include"),
        prefix,
        0,
        0o775,
    ));
    assert!(!strict_elevated_directory_is_trusted(
        prefix, prefix, 0, 0o777
    ));
    assert!(!strict_elevated_directory_is_trusted(
        prefix, prefix, 501, 0o755
    ));
}

#[test]
#[cfg(unix)]
fn unprivileged_generic_rollback_restores_backup_when_target_is_absent() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let prefix = tmp.path().join("homebrew");
    let target = prefix.join("include/example.h");
    file::create_dir_all(target.parent().unwrap())?;
    file::write(&target, "original")?;
    let _guard = BrewPrefixGuard::set(&prefix);
    let mut transaction = FlightTargetTransaction::default();

    transaction.protect_generic(&target)?;
    assert!(target.symlink_metadata().is_err());
    transaction.rollback()?;

    assert_eq!(file::read_to_string(&target)?, "original");
    Ok(())
}

#[test]
#[cfg(unix)]
fn trusted_generic_rename_rejects_swapped_prefix() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let prefix = tmp.path().join("homebrew");
    let library = prefix.join("lib");
    file::create_dir_all(&library)?;
    let _guard = BrewPrefixGuard::set(&prefix);
    let target = library.join("example");
    let backup = library.join("example.backup");
    let expected_parent = resolved_parent(&target)?;
    file::write(&backup, "original")?;

    let saved_prefix = tmp.path().join("saved-homebrew");
    file::rename(&prefix, &saved_prefix)?;
    let external = tmp.path().join("external");
    file::create_dir_all(external.join("lib"))?;
    file::write(external.join("lib/example"), "external")?;
    file::write(external.join("lib/example.backup"), "attacker")?;
    file::make_symlink(&external, &prefix)?;

    let err = rename_trusted_generic_target(&backup, &target, &expected_parent)
        .unwrap_err()
        .to_string();

    assert!(err.contains("changed generic artifact parent"));
    assert_eq!(
        file::read_to_string(external.join("lib/example"))?,
        "external"
    );
    assert_eq!(
        file::read_to_string(external.join("lib/example.backup"))?,
        "attacker"
    );
    file::remove_file(&prefix)?;
    file::rename(&saved_prefix, &prefix)?;
    Ok(())
}

#[test]
#[cfg(unix)]
fn private_staging_cleanup_rejects_replaced_directory() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let prefix = tmp.path().join("homebrew");
    let library = prefix.join("lib");
    file::create_dir_all(&library)?;
    let _guard = BrewPrefixGuard::set(&prefix);
    let parent = open_trusted_operation_parent(&library.join("target"), true, false)?;
    let staging_name = std::ffi::OsStr::new(".mise-copy-test");
    let staging_path = library.join(staging_name);
    file::create_dir_all(&staging_path)?;
    std::fs::set_permissions(&staging_path, std::fs::Permissions::from_mode(0o700))?;
    let staging = TrustedOperationParent {
        fd: nix::fcntl::openat(
            &parent.fd,
            staging_name,
            nix::fcntl::OFlag::O_RDONLY
                | nix::fcntl::OFlag::O_DIRECTORY
                | nix::fcntl::OFlag::O_NOFOLLOW,
            nix::sys::stat::Mode::empty(),
        )?,
    };
    let saved = library.join("saved-staging");
    file::rename(&staging_path, &saved)?;
    file::create_dir_all(&staging_path)?;

    let err = remove_private_staging_dir(&parent, &staging, staging_name)
        .unwrap_err()
        .to_string();

    assert!(err.contains("was replaced"));
    assert!(staging_path.is_dir());
    assert!(saved.is_dir());
    Ok(())
}

#[test]
#[cfg(unix)]
fn obsolete_generic_cleanup_skips_mutable_parent_directories() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let obsolete = tmp.path().join("lib/obsolete");
    let modified = tmp.path().join("lib/modified");
    file::create_dir_all(obsolete.parent().unwrap())?;
    std::fs::set_permissions(
        obsolete.parent().unwrap(),
        std::fs::Permissions::from_mode(0o777),
    )?;
    file::write(&obsolete, "owned")?;
    file::write(&modified, "owned")?;
    let records = vec![
        CaskTargetRecord {
            path: obsolete.clone(),
            fingerprint: cask_target_fingerprint(&obsolete)?,
            uninstall: None,
        },
        CaskTargetRecord {
            path: modified.clone(),
            fingerprint: cask_target_fingerprint(&modified)?,
            uninstall: None,
        },
    ];
    file::write(&modified, "user change")?;

    remove_obsolete_generic_artifacts(&records, &[])?;

    assert_eq!(file::read_to_string(obsolete)?, "owned");
    assert_eq!(file::read_to_string(modified)?, "user change");
    Ok(())
}

#[test]
#[cfg(unix)]
fn obsolete_generic_cleanup_allows_owner_group_writable_prefix() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let prefix = tmp.path().join("homebrew");
    let library = prefix.join("lib");
    file::create_dir_all(&library)?;
    std::fs::set_permissions(&prefix, std::fs::Permissions::from_mode(0o775))?;
    std::fs::set_permissions(&library, std::fs::Permissions::from_mode(0o775))?;
    let _guard = BrewPrefixGuard::set(&prefix);
    let obsolete = library.join("obsolete");
    file::write(&obsolete, "owned")?;
    let records = vec![CaskTargetRecord {
        path: obsolete.clone(),
        fingerprint: cask_target_fingerprint(&obsolete)?,
        uninstall: None,
    }];

    remove_obsolete_generic_artifacts(&records, &[])?;

    assert!(obsolete.symlink_metadata().is_err());
    Ok(())
}

#[test]
fn parses_pkg_installer_choices() {
    let value: Value = serde_json::json!({
        "pkg": [
            "Microsoft_Outlook_Installer.pkg",
            {"choices": [
                {
                    "choiceIdentifier": "com.microsoft.autoupdate",
                    "choiceAttribute": "selected",
                    "attributeSetting": 0
                },
                {
                    "choiceIdentifier": "com.example.tools",
                    "choiceAttribute": "customLocation",
                    "attributeSetting": "/opt/example"
                }
            ]}
        ]
    });
    assert_eq!(
        parse_pkg_artifact(&value).unwrap(),
        Some(PkgArtifact {
            source: "Microsoft_Outlook_Installer.pkg".to_string(),
            choices: vec![
                PkgChoice {
                    identifier: "com.microsoft.autoupdate".to_string(),
                    change: PkgChoiceChange::Selected(false),
                },
                PkgChoice {
                    identifier: "com.example.tools".to_string(),
                    change: PkgChoiceChange::CustomLocation("/opt/example".to_string()),
                },
            ],
        })
    );
}

#[test]
fn rejects_unsupported_pkg_options() {
    let choice = |choice: Value| serde_json::json!({"pkg": ["Widget.pkg", {"choices": [choice]}]});
    for value in [
        serde_json::json!({"pkg": ["Widget.pkg", {"allow_untrusted": true}]}),
        serde_json::json!({"pkg": ["Widget.pkg", {"choices": {"choiceIdentifier": "a"}}]}),
        serde_json::json!({"pkg": ["Widget.pkg", {"choices": []}, {}]}),
        choice(serde_json::json!({})),
        // Each of installer's three keys is required.
        choice(serde_json::json!({"choiceIdentifier": "a", "attributeSetting": 1})),
        choice(serde_json::json!({"choiceIdentifier": "a", "choiceAttribute": "selected"})),
        choice(serde_json::json!({"choiceAttribute": "selected", "attributeSetting": 1})),
        // Settings are 0/1 or a customLocation path.
        choice(
            serde_json::json!({"choiceIdentifier": "a", "choiceAttribute": "selected", "attributeSetting": true}),
        ),
        choice(
            serde_json::json!({"choiceIdentifier": "a", "choiceAttribute": "selected", "attributeSetting": 0.5}),
        ),
        choice(
            serde_json::json!({"choiceIdentifier": "a", "choiceAttribute": "selected", "attributeSetting": null}),
        ),
        choice(
            serde_json::json!({"choiceIdentifier": ["a"], "choiceAttribute": "selected", "attributeSetting": 1}),
        ),
        choice(
            serde_json::json!({"choiceIdentifier": "", "choiceAttribute": "selected", "attributeSetting": 1}),
        ),
        choice(
            serde_json::json!({"choiceIdentifier": "a", "choiceAttribute": "selected", "attributeSetting": 1, "extra": 1}),
        ),
        // The setting must suit the attribute, and the attribute must be one
        // installer documents.
        choice(
            serde_json::json!({"choiceIdentifier": "a", "choiceAttribute": "selected", "attributeSetting": "/opt"}),
        ),
        choice(
            serde_json::json!({"choiceIdentifier": "a", "choiceAttribute": "selected", "attributeSetting": 2}),
        ),
        choice(
            serde_json::json!({"choiceIdentifier": "a", "choiceAttribute": "customLocation", "attributeSetting": 0}),
        ),
        choice(
            serde_json::json!({"choiceIdentifier": "a", "choiceAttribute": "customLocation", "attributeSetting": ""}),
        ),
        choice(
            serde_json::json!({"choiceIdentifier": "a", "choiceAttribute": "hidden", "attributeSetting": 1}),
        ),
    ] {
        assert!(parse_pkg_artifact(&value).is_err(), "{value}");
    }
}

#[test]
fn writes_pkg_choices_as_installer_plist() -> Result<()> {
    let choices = [
        PkgChoice {
            identifier: "com.microsoft.autoupdate".to_string(),
            change: PkgChoiceChange::Selected(false),
        },
        PkgChoice {
            identifier: "com.example.tools".to_string(),
            change: PkgChoiceChange::CustomLocation("/opt/example".to_string()),
        },
        PkgChoice {
            identifier: "com.example.docs".to_string(),
            change: PkgChoiceChange::Visible(true),
        },
    ];

    let parsed = plist::Value::from_reader_xml(pkg_choices_plist(&choices)?.as_slice())?;

    let mut outlook = plist::Dictionary::new();
    outlook.insert("attributeSetting".into(), plist::Value::Integer(0.into()));
    outlook.insert("choiceAttribute".into(), "selected".into());
    outlook.insert("choiceIdentifier".into(), "com.microsoft.autoupdate".into());
    let mut tools = plist::Dictionary::new();
    tools.insert("attributeSetting".into(), "/opt/example".into());
    tools.insert("choiceAttribute".into(), "customLocation".into());
    tools.insert("choiceIdentifier".into(), "com.example.tools".into());
    let mut docs = plist::Dictionary::new();
    docs.insert("attributeSetting".into(), plist::Value::Integer(1.into()));
    docs.insert("choiceAttribute".into(), "visible".into());
    docs.insert("choiceIdentifier".into(), "com.example.docs".into());
    assert_eq!(
        parsed,
        plist::Value::Array(vec![outlook.into(), tools.into(), docs.into()])
    );
    Ok(())
}

#[test]
fn passes_pkg_choices_to_installer() {
    let source = Path::new("/stage/Widget.pkg");
    assert_eq!(
        pkg_installer_args(source, None),
        ["-pkg", "/stage/Widget.pkg", "-target", "/"]
    );
    assert_eq!(
        pkg_installer_args(source, Some(Path::new("/tmp/choices.xml"))),
        [
            "-pkg",
            "/stage/Widget.pkg",
            "-target",
            "/",
            "-applyChoiceChangesXML",
            "/tmp/choices.xml"
        ]
    );
}

#[test]
fn parses_uninstall_pkgutil_ids() -> Result<()> {
    let mut cask = test_cask("temurin", "26.0.1,8");
    cask.artifacts = vec![
        serde_json::json!({"uninstall": [{"pkgutil": "net.temurin.26.jdk"}]}),
        serde_json::json!({"pkg": ["OpenJDK26U-jdk.pkg"]}),
    ];

    assert_eq!(
        cask_artifacts(&cask)?,
        CaskArtifacts {
            pkgs: vec![PkgArtifact {
                source: "OpenJDK26U-jdk.pkg".to_string(),
                choices: Vec::new(),
            }],
            pkg_ids: vec!["net.temurin.26.jdk".to_string()],
            ..Default::default()
        }
    );
    Ok(())
}

#[test]
fn detects_pkgutil_query_matches() {
    assert!(pkgutil_output_has_match(
        b"com.pioneer.rekordbox.7.2.14.0323\n"
    ));
    assert!(!pkgutil_output_has_match(b""));
    assert!(!pkgutil_output_has_match(b"\n"));
}

#[test]
fn receipt_pkg_ids_keep_only_registered_receipts() {
    let declared = [
        "com.google.drivefs.arm64",
        "com.google.drivefs.filesystems.dfsfuse.arm64",
        "com.google.drivefs.filesystems.dfsfuse.x86_64",
        "com.google.drivefs.shortcuts",
        "com.google.drivefs.x86_64",
    ]
    .map(String::from);
    let registered = ["com.google.drivefs.arm64", "com.google.drivefs.shortcuts"];

    let ids = resolve_installed_pkg_ids(&declared, |pattern| {
        Some(
            registered
                .iter()
                .filter(|id| **id == pattern)
                .map(|id| id.to_string())
                .collect(),
        )
    });

    assert_eq!(
        ids,
        vec![
            "com.google.drivefs.arm64".to_string(),
            "com.google.drivefs.shortcuts".to_string()
        ]
    );
}

#[test]
fn receipt_pkg_ids_keep_matching_patterns_and_fall_back_when_unmatched() {
    let declared = vec![
        "com.example.pkg.*".to_string(),
        "com.example.other".to_string(),
    ];
    let ids = resolve_installed_pkg_ids(&declared, |pattern| {
        Some(if pattern == "com.example.pkg.*" {
            vec!["com.example.pkg.a".to_string()]
        } else {
            Vec::new()
        })
    });
    assert_eq!(ids, vec!["com.example.pkg.*".to_string()]);

    assert_eq!(
        resolve_installed_pkg_ids(&declared, |_| Some(Vec::new())),
        declared
    );
}

#[test]
fn receipt_pkg_ids_keep_patterns_whose_lookup_failed() {
    let declared = vec![
        "com.example.matched".to_string(),
        "com.example.unknown".to_string(),
        "com.example.absent".to_string(),
    ];
    let ids = resolve_installed_pkg_ids(&declared, |pattern| match pattern {
        "com.example.matched" => Some(vec![pattern.to_string()]),
        "com.example.unknown" => None,
        _ => Some(Vec::new()),
    });
    assert_eq!(
        ids,
        vec![
            "com.example.matched".to_string(),
            "com.example.unknown".to_string()
        ]
    );
}

#[test]
fn receipt_persists_resolved_pkg_ids() -> Result<()> {
    let cask = test_cask("google-drive", "132.0.0");
    let declared = vec![
        "com.google.drivefs.arm64".to_string(),
        "com.google.drivefs.x86_64".to_string(),
    ];
    let artifacts = CaskArtifacts {
        pkg_ids: resolve_installed_pkg_ids(&declared, |pattern| {
            Some(if pattern.ends_with("arm64") {
                vec![pattern.to_string()]
            } else {
                Vec::new()
            })
        }),
        ..Default::default()
    };
    let temp = tempfile::tempdir()?;
    let version_dir = temp.path().join("google-drive").join(&cask.version);
    file::create_dir_all(&version_dir)?;
    write_receipt_with_flight_targets(
        &version_dir,
        &cask,
        &artifacts,
        &[],
        &BTreeMap::new(),
        &[],
        &[],
    )?;

    let receipt = read_receipt(&version_dir)?.expect("receipt was written");
    assert_eq!(
        receipt.pkg_ids,
        vec!["com.google.drivefs.arm64".to_string()]
    );
    Ok(())
}

#[test]
fn ignores_zap_pkgutil_ids_for_pkg_receipts() -> Result<()> {
    let mut cask = test_cask("google-japanese-ime", "3.33.6130");
    cask.artifacts = vec![
        serde_json::json!({"uninstall": [{"pkgutil": "com.google.pkg.GoogleJapaneseInput"}]}),
        serde_json::json!({"pkg": ["GoogleJapaneseInput.pkg"]}),
        serde_json::json!({"zap": [{"pkgutil": "com.google.pkg.Keystone"}]}),
    ];

    assert_eq!(
        cask_artifacts(&cask)?,
        CaskArtifacts {
            pkgs: vec![PkgArtifact {
                source: "GoogleJapaneseInput.pkg".to_string(),
                choices: Vec::new(),
            }],
            pkg_ids: vec!["com.google.pkg.GoogleJapaneseInput".to_string()],
            ..Default::default()
        }
    );
    Ok(())
}

#[test]
fn rejects_pkg_artifacts_without_pkgutil_ids() {
    let mut cask = test_cask("example", "1.0.0");
    cask.artifacts = vec![serde_json::json!({"pkg": ["Example.pkg"]})];

    let err = cask_artifacts(&cask).unwrap_err().to_string();
    assert!(err.contains("pkg artifacts require pkgutil ids"));
}

#[test]
fn rejects_empty_pkgutil_patterns() {
    for pkgutil in [
        serde_json::json!(""),
        serde_json::json!(" \n\t"),
        serde_json::json!(["", " \t"]),
    ] {
        let mut cask = test_cask("example", "1.0.0");
        cask.artifacts = vec![
            serde_json::json!({"uninstall": [{"pkgutil": pkgutil}]}),
            serde_json::json!({"pkg": ["Example.pkg"]}),
        ];

        let err = cask_artifacts(&cask).unwrap_err().to_string();
        assert!(err.contains("pkg artifacts require pkgutil ids"));
    }
}

#[test]
fn rejects_pkg_artifacts_with_only_zap_pkgutil_ids() {
    let mut cask = test_cask("example", "1.0.0");
    cask.artifacts = vec![
        serde_json::json!({"pkg": ["Example.pkg"]}),
        serde_json::json!({"zap": [{"pkgutil": "com.example.cleanup"}]}),
    ];

    let err = cask_artifacts(&cask).unwrap_err().to_string();
    assert!(err.contains("pkg artifacts require pkgutil ids in uninstall metadata"));
}

#[test]
fn parses_font_artifact() {
    let value: Value = serde_json::json!({"font": "SauceCodeProNerdFont-Regular.ttf"});
    assert_eq!(
        parse_font_artifact(&value),
        Some(FontArtifact {
            source: "SauceCodeProNerdFont-Regular.ttf".to_string(),
            target: None,
        })
    );
}

#[test]
fn parses_font_artifact_with_target() {
    let value: Value = serde_json::json!({"font": ["SauceCodeProNerdFont-Regular.ttf", {"target": "CustomName.ttf"}]});
    assert_eq!(
        parse_font_artifact(&value),
        Some(FontArtifact {
            source: "SauceCodeProNerdFont-Regular.ttf".to_string(),
            target: Some("CustomName.ttf".to_string()),
        })
    );
}

#[test]
fn parses_font_cask_artifacts() -> Result<()> {
    let mut cask = test_cask("font-sauce-code-pro-nerd-font", "3.4.0");
    cask.artifacts = vec![
        serde_json::json!({"font": "SauceCodeProNerdFont-Regular.ttf"}),
        serde_json::json!({"font": "SauceCodeProNerdFont-Bold.ttf"}),
    ];

    assert_eq!(
        cask_artifacts(&cask)?,
        CaskArtifacts {
            fonts: vec![
                FontArtifact {
                    source: "SauceCodeProNerdFont-Regular.ttf".to_string(),
                    target: None,
                },
                FontArtifact {
                    source: "SauceCodeProNerdFont-Bold.ttf".to_string(),
                    target: None,
                },
            ],
            ..Default::default()
        }
    );
    Ok(())
}

#[test]
fn parses_completion_artifacts_and_skips_manpage_artifacts() -> Result<()> {
    let mut cask = test_cask("ghostty", "1.2.0");
    cask.artifacts = vec![
        serde_json::json!({"app": "Ghostty.app"}),
        serde_json::json!({"manpage": ["ghostty.1"]}),
        serde_json::json!({"bash_completion": ["ghostty"]}),
        serde_json::json!({"fish_completion": ["ghostty"]}),
        serde_json::json!({"zsh_completion": ["ghostty"]}),
    ];

    let artifacts = cask_artifacts(&cask)?;
    assert_eq!(artifacts.apps.len(), 1);
    assert_eq!(artifacts.completions.len(), 3);
    assert_eq!(artifacts.fonts.len(), 0);
    Ok(())
}

#[test]
fn font_only_cask_is_valid() -> Result<()> {
    let mut cask = test_cask("font-test", "1.0.0");
    cask.artifacts = vec![serde_json::json!({"font": "TestFont.ttf"})];

    let artifacts = cask_artifacts(&cask)?;
    assert_eq!(artifacts.fonts.len(), 1);
    Ok(())
}

#[test]
fn font_filename_from_source() -> Result<()> {
    let font = FontArtifact {
        source: "MyFont-Regular.ttf".to_string(),
        target: None,
    };
    assert_eq!(font_filename(&font)?, "MyFont-Regular.ttf");
    Ok(())
}

#[test]
fn font_filename_simple_target() -> Result<()> {
    let font = FontArtifact {
        source: "MyFont.ttf".to_string(),
        target: Some("RenamedFont.ttf".to_string()),
    };
    assert_eq!(font_filename(&font)?, "RenamedFont.ttf");
    Ok(())
}

#[test]
fn font_filename_target_with_home_and_absolute_fonts_path() -> Result<()> {
    // Simulates the JetBrainsMono pattern:
    // target: "/$HOME/Library/Fonts/JetBrainsMonoNerdFontPropo-ThinItalic.ttf"
    let target = "/$HOME/Library/Fonts/JetBrainsMonoNerdFontPropo-ThinItalic.ttf".to_string();
    let font = FontArtifact {
        source: "JetBrainsMonoNerdFontPropo-ThinItalic.ttf".to_string(),
        target: Some(target),
    };
    assert_eq!(
        font_filename(&font)?,
        "JetBrainsMonoNerdFontPropo-ThinItalic.ttf"
    );
    Ok(())
}

#[test]
fn font_filename_target_with_home_expansion() -> Result<()> {
    // $HOME without leading slash: "$HOME/Library/Fonts/Font.ttf"
    let target = "$HOME/Library/Fonts/SomeFont.ttf";
    let font = FontArtifact {
        source: "SomeFont.ttf".to_string(),
        target: Some(target.to_string()),
    };
    assert_eq!(font_filename(&font)?, "SomeFont.ttf");
    Ok(())
}

#[test]
fn font_filename_target_with_tilde_expansion() -> Result<()> {
    // ~/Library/Fonts/Font.ttf should expand to <home>/Library/Fonts/Font.ttf
    let target = "~/Library/Fonts/TildeFont.ttf";
    let font = FontArtifact {
        source: "TildeFont.ttf".to_string(),
        target: Some(target.to_string()),
    };
    assert_eq!(font_filename(&font)?, "TildeFont.ttf");
    Ok(())
}

#[test]
fn font_target_path_from_simple_target() -> Result<()> {
    let font = FontArtifact {
        source: "MyFont.ttf".to_string(),
        target: Some("MyFont.ttf".to_string()),
    };
    let expected = font_dir().join("MyFont.ttf");
    assert_eq!(font_target_path(&font)?, expected);
    Ok(())
}

#[test]
fn font_target_path_from_source_only() -> Result<()> {
    let font = FontArtifact {
        source: "FontAwesome.otf".to_string(),
        target: None,
    };
    let expected = font_dir().join("FontAwesome.otf");
    assert_eq!(font_target_path(&font)?, expected);
    Ok(())
}

#[test]
fn font_target_path_with_home_absolute_target() -> Result<()> {
    // Regression: absolute target with $HOME under ~/Library/Fonts
    // should resolve to the correct path
    let target = "/$HOME/Library/Fonts/JetBrainsMono.ttf".to_string();
    let font = FontArtifact {
        source: "JetBrainsMono.ttf".to_string(),
        target: Some(target),
    };
    let expected = font_dir().join("JetBrainsMono.ttf");
    assert_eq!(font_target_path(&font)?, expected);
    Ok(())
}

#[test]
fn font_target_path_with_tilde_target() -> Result<()> {
    // ~/Library/Fonts/Font.ttf should resolve to correct path
    let target = "~/Library/Fonts/TildeFont.ttf".to_string();
    let font = FontArtifact {
        source: "TildeFont.ttf".to_string(),
        target: Some(target),
    };
    let expected = font_dir().join("TildeFont.ttf");
    assert_eq!(font_target_path(&font)?, expected);
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn linux_font_dir_uses_xdg_data_home() {
    assert_eq!(font_dir(), mise_util::env::XDG_DATA_HOME.join("fonts"));
}

#[cfg(target_os = "linux")]
#[test]
fn linux_font_target_preserves_xdg_subdirectories() -> Result<()> {
    let target = font_dir().join("nerd-fonts").join("NestedFont.ttf");
    let font = FontArtifact {
        source: "NestedFont.ttf".to_string(),
        target: Some(target.to_string_lossy().to_string()),
    };

    assert_eq!(font_filename(&font)?, "nerd-fonts/NestedFont.ttf");
    assert_eq!(font_target_path(&font)?, target);
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn linux_supports_font_only_casks() -> Result<()> {
    let mut cask = test_cask("font-test", "1.0.0");
    cask.artifacts = vec![serde_json::json!({"font": "TestFont.ttf"})];
    let artifacts = cask_artifacts(&cask)?;

    validate_platform_support(&cask, &artifacts)
}

#[cfg(target_os = "linux")]
#[test]
fn linux_rejects_non_font_casks() -> Result<()> {
    let mut cask = test_cask("example", "1.0.0");
    cask.artifacts = vec![serde_json::json!({"app": "Example.app"})];
    let artifacts = cask_artifacts(&cask)?;

    let err = validate_platform_support(&cask, &artifacts)
        .unwrap_err()
        .to_string();
    assert!(err.contains("only font-only casks"));
    assert!(matches!(
        platform_unavailable_state(&cask, &artifacts),
        Some(PackageState::Unavailable { .. })
    ));
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn linux_skips_casks_with_unparseable_artifacts() -> Result<()> {
    let mut cask = test_cask("example-appimage", "1.0.0");
    cask.artifacts = vec![serde_json::json!({"app_image": ["Example.AppImage"]})];
    let req = PackageRequest {
        name: cask.token.clone(),
        version: None,
        tap_url: None,
        desired: crate::PackageDesiredState::Present,
    };

    let state = package_state(&req, &cask, None)?;
    assert!(
        matches!(&state, PackageState::Unavailable { .. }),
        "{state:?}"
    );
    Ok(())
}

#[test]
fn app_only_casks_ignore_pkgutil_ids() -> Result<()> {
    let mut cask = test_cask("example", "1.0.0");
    cask.artifacts = vec![
        serde_json::json!({"uninstall": [{"pkgutil": "com.example.helper"}]}),
        serde_json::json!({"app": "Example.app"}),
    ];

    assert_eq!(
        cask_artifacts(&cask)?,
        CaskArtifacts {
            apps: vec![AppArtifact {
                source: "Example.app".to_string(),
                target: None,
            }],
            ..Default::default()
        }
    );
    Ok(())
}

#[test]
fn binary_targets_default_to_prefix_bin() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());

    assert_eq!(
        binary_target_path("op", Path::new("/Applications"))?,
        tmp.path().join("bin/op")
    );
    assert_eq!(
        binary_target_path("sbin/op", Path::new("/Applications"))?,
        tmp.path().join("sbin/op")
    );
    assert_eq!(
        binary_target_path("$HOMEBREW_PREFIX/bin/op", Path::new("/Applications"))?,
        tmp.path().join("bin/op")
    );
    for relative in [
        "share/zsh/site-functions/_widget",
        "etc/bash_completion.d/widget",
        "share/fish/vendor_completions.d/widget.fish",
    ] {
        assert_eq!(
            binary_target_path(
                &format!("$HOMEBREW_PREFIX/{relative}"),
                Path::new("/Applications")
            )?,
            tmp.path().join(relative)
        );
    }
    Ok(())
}

#[test]
fn binary_targets_must_stay_under_an_allowed_root() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());

    // Targets outside both the prefix and /usr/local are rejected.
    let err = binary_target_path("/opt/elsewhere/bin/op", Path::new("/Applications"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("must be under"));
    let err = binary_target_path("../op", Path::new("/Applications"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("must not contain '..'"));
    Ok(())
}

#[test]
fn binary_targets_allow_absolute_usr_local() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());

    // Casks like docker-desktop hardcode absolute /usr/local targets; these
    // are honored even when the prefix is elsewhere (arm64 /opt/homebrew).
    assert_eq!(
        binary_target_path("/usr/local/bin/docker", Path::new("/Applications"))?,
        PathBuf::from("/usr/local/bin/docker")
    );
    assert_eq!(
        binary_target_path(
            "/usr/local/cli-plugins/docker-compose",
            Path::new("/Applications")
        )?,
        PathBuf::from("/usr/local/cli-plugins/docker-compose")
    );
    Ok(())
}

#[test]
fn appdir_binary_targets_are_contained() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    assert_eq!(
        binary_target_path("$APPDIR/Surge Dashboard.app", Path::new("/Applications"))?,
        PathBuf::from("/Applications/Surge Dashboard.app")
    );
    let prefix_appdir = tmp.path().join("Applications");
    assert_eq!(
        binary_target_path("$APPDIR/Surge Dashboard.app", &prefix_appdir)?,
        prefix_appdir.join("Surge Dashboard.app")
    );
    for target in [
        "$APPDIR/../secret",
        "$APPDIR//absolute",
        "$APPDIR/Surge.app/../../secret",
        "prefix/$APPDIR/secret",
    ] {
        assert!(
            binary_target_path(target, Path::new("/Applications")).is_err(),
            "accepted {target}"
        );
    }
    Ok(())
}

#[test]
fn caskroom_binary_paths_support_contained_appdir_targets() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let caskroom = tmp.path().join("Caskroom/surge/1.0.0");
    let appdir = tmp.path().join("Applications");
    let binary = BinaryArtifact {
        source: "$APPDIR/Surge.app/Contents/Applications/Surge Dashboard.app".to_string(),
        target: Some("$APPDIR/Surge Dashboard.app".to_string()),
    };
    assert_eq!(
        caskroom_binary_path(&caskroom, &appdir, &binary)?,
        caskroom.join("Surge Dashboard.app")
    );
    Ok(())
}

#[test]
fn caskroom_binary_paths_preserve_prefix_relative_target() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let caskroom = tmp.path().join("Caskroom/example/1.0.0");
    let binary = BinaryArtifact {
        source: "op".to_string(),
        target: Some("$HOMEBREW_PREFIX/sbin/op".to_string()),
    };

    assert_eq!(
        caskroom_binary_path(&caskroom, Path::new("/Applications"), &binary)?,
        caskroom.join("sbin/op")
    );
    Ok(())
}

#[test]
fn caskroom_binary_paths_strip_usr_local_root() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let caskroom = tmp.path().join("Caskroom/docker-desktop/1.0.0");
    let binary = BinaryArtifact {
        source: "$APPDIR/Docker.app/Contents/Resources/bin/docker".to_string(),
        target: Some("/usr/local/bin/docker".to_string()),
    };

    assert_eq!(
        caskroom_binary_path(&caskroom, Path::new("/Applications"), &binary)?,
        caskroom.join("bin/docker")
    );
    Ok(())
}

#[test]
fn installed_cask_version_uses_only_recorded_legacy_targets() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let cask = test_cask("app-only", "1.0.0");
    let app = AppArtifact {
        source: "Example.app".to_string(),
        target: Some("$HOMEBREW_PREFIX/Applications/Example.app".to_string()),
    };
    let caskroom = caskroom_version_dir(CaskManager::BrewCask, &cask.token, &cask.version);
    file::create_dir_all(&caskroom)?;
    file::create_dir_all(app_target_path(app.target_name()?)?)?;
    let receipt = CaskReceipt {
        schema_version: 0,
        version: cask.version.clone(),
        auto_updates: false,
        metadata_only_apps: Vec::new(),
        apps: vec![app_target_path(app.target_name()?)?],
        binaries: vec![],
        fonts: vec![],
        completions: vec![],
        flight_directories: vec![],
        generic: vec![],
        pkg_ids: vec![],
        targets: Vec::new(),
        prune_safe: false,
        prune_blocker: None,
        zap: None,
        official_tap: None,
    };
    mise_util::file::write(
        caskroom.join(".mise-cask.toml"),
        toml::to_string_pretty(&receipt)?,
    )?;

    assert_eq!(
        mise_installed_cask_version(&cask)?,
        Some("1.0.0".to_string())
    );
    Ok(())
}

#[test]
fn installed_cask_version_rejects_unknown_receipt_schema() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let cask = test_cask("future", "1.0.0");
    let caskroom = caskroom_version_dir(CaskManager::BrewCask, &cask.token, &cask.version);
    file::create_dir_all(&caskroom)?;
    let receipt = CaskReceipt {
        schema_version: 4,
        version: cask.version.clone(),
        auto_updates: false,
        metadata_only_apps: Vec::new(),
        apps: Vec::new(),
        binaries: Vec::new(),
        fonts: Vec::new(),
        completions: Vec::new(),
        flight_directories: Vec::new(),
        generic: Vec::new(),
        pkg_ids: Vec::new(),
        targets: Vec::new(),
        prune_safe: false,
        prune_blocker: None,
        zap: None,
        official_tap: None,
    };
    file::write(
        caskroom.join(".mise-cask.toml"),
        toml::to_string_pretty(&receipt)?,
    )?;

    assert_eq!(mise_installed_cask_version(&cask)?, None);
    Ok(())
}

#[test]
fn cask_prune_removes_only_receipt_owned_direct_artifacts() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let state_dir = tmp.path().join("state");
    let cask = test_cask("example", "1.0.0");
    let app = AppArtifact {
        source: "Example.app".to_string(),
        target: Some("$HOMEBREW_PREFIX/Applications/Example.app".to_string()),
    };
    let target = app_target_path(app.target_name()?)?;
    file::create_dir_all(&target)?;
    file::write(target.join("version"), "1.0.0")?;
    let version_dir = caskroom_version_dir(CaskManager::BrewCask, &cask.token, &cask.version);
    file::create_dir_all(version_dir.join("Example.app"))?;
    file::write(version_dir.join("Example.app/version"), "1.0.0")?;
    write_receipt_with_flight_targets(
        &version_dir,
        &cask,
        &CaskArtifacts {
            apps: vec![app],
            ..Default::default()
        },
        &[],
        &BTreeMap::new(),
        &[],
        &[],
    )?;

    let plan = cask_prune_plan_from_tokens(&BTreeSet::new(), &state_dir, false)?;
    assert_eq!(plan.remove.len(), 1);
    assert!(plan.skipped.is_empty());
    assert_eq!(apply_cask_prune_plan_in(&plan, true, &state_dir)?, 0);
    assert!(target.exists());

    assert_eq!(apply_cask_prune_plan_in(&plan, false, &state_dir)?, 1);
    assert!(!target.exists());
    assert!(!caskroom_token_dir(CaskManager::BrewCask, &cask.token).exists());
    assert!(!cask_journal_pending_in(
        &state_dir,
        CaskManager::BrewCask,
        &cask.token
    ));
    Ok(())
}

/// The links mise makes for a `$APPDIR` binary: `<prefix>/bin` to the
/// Caskroom, and the Caskroom to the installed app.
#[cfg(unix)]
#[test]
fn cask_prune_follows_an_appdir_binary_only_into_its_own_app() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let state_dir = tmp.path().join("state");
    let cask = test_cask("example", "1.0.0");
    let app = AppArtifact {
        source: "Example.app".to_string(),
        target: Some("$HOMEBREW_PREFIX/Applications/Example.app".to_string()),
    };
    let app_target = app_target_path(app.target_name()?)?;
    file::create_dir_all(app_target.join("Contents/MacOS"))?;
    file::write(app_target.join("Contents/MacOS/real"), "#!/bin/sh\n")?;
    // An app may ship the binary as a link that leaves the bundle.
    let outside = tmp.path().join("outside");
    file::write(&outside, "#!/bin/sh\n")?;
    std::os::unix::fs::symlink(&outside, app_target.join("Contents/MacOS/linked"))?;
    let version_dir = caskroom_version_dir(CaskManager::BrewCask, &cask.token, &cask.version);
    file::create_dir_all(version_dir.join("bin"))?;
    std::os::unix::fs::symlink(&app_target, version_dir.join("Example.app"))?;
    let mut binaries = Vec::new();
    for name in ["real", "linked"] {
        let staged = version_dir.join("bin").join(name);
        std::os::unix::fs::symlink(app_target.join("Contents/MacOS").join(name), &staged)?;
        let target = prefix::prefix().join("bin").join(name);
        file::create_dir_all(target.parent().unwrap())?;
        std::os::unix::fs::symlink(&staged, &target)?;
        binaries.push(BinaryArtifact {
            source: format!("$APPDIR/Example.app/Contents/MacOS/{name}"),
            target: Some(format!("$HOMEBREW_PREFIX/bin/{name}")),
        });
    }
    write_receipt_with_flight_targets(
        &version_dir,
        &cask,
        &CaskArtifacts {
            apps: vec![app],
            binaries,
            ..Default::default()
        },
        &[],
        &BTreeMap::new(),
        &[],
        &[],
    )?;
    let plan = cask_prune_plan_from_tokens(&BTreeSet::new(), &state_dir, false)?;
    assert_eq!(plan.remove.len(), 1, "{:?}", plan.skipped);

    // The Caskroom entry now leads somewhere the cask did not install.
    let other_app = prefix::prefix().join("Applications/Other.app/real");
    file::create_dir_all(other_app.parent().unwrap())?;
    file::write(&other_app, "#!/bin/sh\n")?;
    let staged = version_dir.join("bin/real");
    for elsewhere in [
        other_app,
        outside.clone(),
        app_target.join("../Other.app/real"),
    ] {
        std::fs::remove_file(&staged)?;
        std::os::unix::fs::symlink(&elsewhere, &staged)?;
        let refused = cask_prune_plan_from_tokens(&BTreeSet::new(), &state_dir, false)?;
        assert!(refused.remove.is_empty(), "{}", elsewhere.display());
        assert!(
            refused.skipped[0]
                .reason
                .contains("binary target is not an owned Caskroom symlink"),
            "{:?}",
            refused.skipped
        );
    }
    std::fs::remove_file(&staged)?;
    std::os::unix::fs::symlink(app_target.join("Contents/MacOS/real"), &staged)?;

    // A prefix link that skips the Caskroom is not the link mise made.
    let target = prefix::prefix().join("bin/real");
    std::fs::remove_file(&target)?;
    std::os::unix::fs::symlink(app_target.join("Contents/MacOS/real"), &target)?;
    assert!(!binary_link_is_owned(
        &target,
        &version_dir,
        std::slice::from_ref(&app_target)
    ));
    std::fs::remove_file(&target)?;
    std::os::unix::fs::symlink(&staged, &target)?;

    assert_eq!(apply_cask_prune_plan_in(&plan, false, &state_dir)?, 1);
    assert!(!app_target.exists());
    assert!(
        prefix::prefix()
            .join("bin/real")
            .symlink_metadata()
            .is_err()
    );
    assert!(
        prefix::prefix()
            .join("bin/linked")
            .symlink_metadata()
            .is_err()
    );
    assert!(outside.exists());
    assert!(!caskroom_token_dir(CaskManager::BrewCask, &cask.token).exists());
    Ok(())
}

#[test]
fn cask_prune_keeps_nonempty_token_directory_and_continues() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let state_dir = tmp.path().join("state");
    let staged_target = write_test_app_receipt(&test_cask("a-staged", "1.0.0"), "Staged.app")?;
    let clean_target = write_test_app_receipt(&test_cask("b-clean", "1.0.0"), "Clean.app")?;
    let staged_token_dir = caskroom_token_dir(CaskManager::BrewCask, "a-staged");
    file::create_dir_all(staged_token_dir.join(".mise-tmp-interrupted"))?;

    let plan = cask_prune_plan_from_tokens(&BTreeSet::new(), &state_dir, false)?;
    assert_eq!(plan.remove.len(), 2);

    assert_eq!(apply_cask_prune_plan_in(&plan, false, &state_dir)?, 2);
    assert!(!staged_target.exists());
    assert!(!clean_target.exists());
    assert!(staged_token_dir.join(".mise-tmp-interrupted").is_dir());
    assert!(!caskroom_token_dir(CaskManager::BrewCask, "b-clean").exists());
    assert!(!cask_journal_pending_in(
        &state_dir,
        CaskManager::BrewCask,
        "a-staged"
    ));
    assert!(!cask_journal_pending_in(
        &state_dir,
        CaskManager::BrewCask,
        "b-clean"
    ));
    Ok(())
}

#[test]
fn cask_prune_skips_configured_drifted_and_legacy_casks() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let state_dir = tmp.path().join("state");

    let configured = test_cask("configured", "1.0.0");
    let configured_dir = caskroom_version_dir(
        CaskManager::BrewCask,
        &configured.token,
        &configured.version,
    );
    let configured_target = tmp.path().join("Applications/Configured.app");
    file::create_dir_all(&configured_target)?;
    file::create_dir_all(configured_dir.join("Configured.app"))?;
    write_receipt_with_flight_targets(
        &configured_dir,
        &configured,
        &CaskArtifacts {
            apps: vec![AppArtifact {
                source: "Configured.app".to_string(),
                target: Some("$HOMEBREW_PREFIX/Applications/Configured.app".to_string()),
            }],
            ..Default::default()
        },
        &[],
        &BTreeMap::new(),
        &[],
        &[],
    )?;

    let drifted = test_cask("drifted", "1.0.0");
    let drifted_dir = caskroom_version_dir(CaskManager::BrewCask, &drifted.token, &drifted.version);
    let drifted_target = tmp.path().join("Applications/Drifted.app");
    file::create_dir_all(&drifted_target)?;
    file::create_dir_all(drifted_dir.join("Drifted.app"))?;
    write_receipt_with_flight_targets(
        &drifted_dir,
        &drifted,
        &CaskArtifacts {
            apps: vec![AppArtifact {
                source: "Drifted.app".to_string(),
                target: Some("$HOMEBREW_PREFIX/Applications/Drifted.app".to_string()),
            }],
            ..Default::default()
        },
        &[],
        &BTreeMap::new(),
        &[],
        &[],
    )?;
    file::write(drifted_target.join("changed"), "changed")?;

    let legacy = test_cask("legacy", "1.0.0");
    let legacy_dir = caskroom_version_dir(CaskManager::BrewCask, &legacy.token, &legacy.version);
    file::create_dir_all(&legacy_dir)?;
    file::write(
        legacy_dir.join(".mise-cask.toml"),
        toml::to_string_pretty(&CaskReceipt {
            schema_version: 2,
            version: legacy.version.clone(),
            auto_updates: false,
            metadata_only_apps: Vec::new(),
            apps: Vec::new(),
            binaries: Vec::new(),
            fonts: Vec::new(),
            completions: Vec::new(),
            flight_directories: Vec::new(),
            generic: Vec::new(),
            pkg_ids: Vec::new(),
            targets: Vec::new(),
            prune_safe: false,
            prune_blocker: None,
            zap: None,
            official_tap: None,
        })?,
    )?;

    let plan = cask_prune_plan_from_tokens(
        &BTreeSet::from([configured.token.clone()]),
        &state_dir,
        false,
    )?;
    assert!(plan.remove.is_empty());
    assert_eq!(
        plan.skipped
            .iter()
            .map(|skip| skip.token.as_str())
            .collect::<Vec<_>>(),
        vec!["drifted", "legacy"]
    );
    Ok(())
}

#[test]
fn cask_prune_skips_shared_targets_and_pending_transactions() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let state_dir = tmp.path().join("state");

    write_test_app_receipt(&test_cask("shared-a", "1.0.0"), "Shared.app")?;
    write_test_app_receipt(&test_cask("shared-b", "1.0.0"), "Shared.app")?;
    write_test_app_receipt(&test_cask("single", "1.0.0"), "Multi.app")?;
    write_test_app_receipt(&test_cask("multi", "1.0.0"), "Multi.app")?;
    write_test_app_receipt(&test_cask("multi", "2.0.0"), "Multi.app")?;
    write_test_app_receipt(&test_cask("pending", "1.0.0"), "Pending.app")?;
    let journal_dir = state_dir.join("brew-cask/pending");
    file::create_dir_all(&journal_dir)?;
    file::write(journal_dir.join("1.0.0.json"), "{}")?;

    let plan = cask_prune_plan_from_tokens(&BTreeSet::new(), &state_dir, false)?;
    assert!(plan.remove.is_empty());
    assert_eq!(plan.skipped.len(), 5);
    for token in ["shared-a", "shared-b"] {
        assert!(plan.skipped.iter().any(|skip| {
            skip.token == token && skip.reason.contains("also claimed by another cask")
        }));
    }
    assert!(plan.skipped.iter().any(|skip| {
        skip.token == "pending"
            && skip
                .reason
                .contains("incomplete cask transaction is pending")
    }));
    assert!(plan.skipped.iter().any(|skip| {
        skip.token == "single" && skip.reason.contains("also claimed by another cask")
    }));
    assert!(
        plan.skipped
            .iter()
            .any(|skip| { skip.token == "multi" && skip.reason.contains("expected exactly one") })
    );
    Ok(())
}

#[test]
fn cask_prune_rechecks_shared_targets_before_removal() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let state_dir = tmp.path().join("state");
    let target = write_test_app_receipt(&test_cask("planned", "1.0.0"), "Shared.app")?;
    let plan = cask_prune_plan_from_tokens(&BTreeSet::new(), &state_dir, false)?;
    assert_eq!(plan.remove.len(), 1);

    write_test_app_receipt(&test_cask("late-claim", "1.0.0"), "Shared.app")?;

    assert_eq!(apply_cask_prune_plan_in(&plan, false, &state_dir)?, 0);
    assert!(target.exists());
    assert!(caskroom_token_dir(CaskManager::BrewCask, "planned").exists());
    Ok(())
}

#[test]
fn cask_prune_rechecks_homebrew_ownership_before_removal() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let state_dir = tmp.path().join("state");
    let target = write_test_app_receipt(&test_cask("claimed", "1.0.0"), "Claimed.app")?;
    let plan = cask_prune_plan_from_tokens(&BTreeSet::new(), &state_dir, false)?;
    assert_eq!(plan.remove.len(), 1);

    file::create_dir_all(caskroom_token_dir(CaskManager::BrewCask, "claimed").join(".metadata"))?;

    assert_eq!(apply_cask_prune_plan_in(&plan, false, &state_dir)?, 0);
    assert!(target.exists());
    assert!(caskroom_token_dir(CaskManager::BrewCask, "claimed").exists());
    Ok(())
}

#[test]
fn prune_containment_rejects_parent_components() {
    let root = Path::new("/Applications");
    assert!(path_is_below(Path::new("/Applications/Example.app"), root));
    assert!(!path_is_below(Path::new("/Applications"), root));
    assert!(!path_is_below(
        Path::new("/Applications/../etc/example"),
        root
    ));
}

#[test]
fn cask_prune_fails_closed_when_a_receipt_is_corrupt() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let state_dir = tmp.path().join("state");
    write_test_app_receipt(&test_cask("clean", "1.0.0"), "Clean.app")?;
    let corrupt_dir = caskroom_version_dir(CaskManager::BrewCask, "corrupt", "1.0.0");
    file::create_dir_all(&corrupt_dir)?;
    file::write(corrupt_dir.join(".mise-cask.toml"), "not = [valid")?;

    let plan = cask_prune_plan_from_tokens(&BTreeSet::new(), &state_dir, false)?;

    assert!(plan.remove.is_empty());
    assert!(plan.skipped.iter().any(|skip| {
        skip.token == "corrupt" && skip.reason.contains("receipt could not be read")
    }));
    assert!(plan.skipped.iter().any(|skip| {
        skip.token == "clean" && skip.reason.contains("could not be indexed completely")
    }));
    Ok(())
}

#[cfg(unix)]
#[test]
fn cask_prune_fails_closed_when_a_token_directory_is_unreadable() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let state_dir = tmp.path().join("state");
    write_test_app_receipt(&test_cask("clean", "1.0.0"), "Clean.app")?;
    let unreadable = caskroom_token_dir(CaskManager::BrewCask, "unreadable");
    file::create_dir_all(&unreadable)?;
    std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000))?;

    let plan = cask_prune_plan_from_tokens(&BTreeSet::new(), &state_dir, false);
    std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o755))?;
    let plan = plan?;

    assert!(plan.remove.is_empty());
    assert!(plan.skipped.iter().any(|skip| {
        skip.token == "unreadable" && skip.reason.contains("directory could not be read")
    }));
    assert!(plan.skipped.iter().any(|skip| {
        skip.token == "clean" && skip.reason.contains("could not be indexed completely")
    }));
    Ok(())
}

#[test]
fn cask_prune_receipt_rejects_pkg_and_lifecycle_casks() -> Result<()> {
    let mut cask = test_cask("example", "1.0.0");
    let direct = CaskArtifacts {
        apps: vec![AppArtifact {
            source: "Example.app".to_string(),
            target: None,
        }],
        ..Default::default()
    };
    assert_eq!(cask_prune_blocker(&cask, &direct), None);

    cask.appdir = Some(PathBuf::from("/Users/example/Applications"));
    assert_eq!(
        cask_prune_blocker(&cask, &direct).as_deref(),
        Some("per-cask app directories are not supported for pruning")
    );
    cask.appdir = None;

    cask.artifacts = vec![serde_json::json!({"uninstall": [{"quit": "com.example"}]})];
    assert!(cask_prune_blocker(&cask, &direct).is_some());

    cask.artifacts.clear();
    let pkg = CaskArtifacts {
        pkgs: vec![PkgArtifact {
            source: "Example.pkg".to_string(),
            choices: Vec::new(),
        }],
        pkg_ids: vec!["com.example.pkg".to_string()],
        ..Default::default()
    };
    assert!(cask_prune_blocker(&cask, &pkg).is_some());

    let wrapper = CaskArtifacts {
        command_wrappers: vec![CommandWrapperArtifact {
            name: "example".to_string(),
            target: None,
            content: None,
            executable: Some("$APPDIR/Example.app/Contents/MacOS/example".to_string()),
            args: Vec::new(),
            env: BTreeMap::new(),
        }],
        ..Default::default()
    };
    assert_eq!(
        cask_prune_blocker(&cask, &wrapper).as_deref(),
        Some("command wrapper artifacts are not supported for pruning")
    );
    Ok(())
}

/// Install a self-updating cask with an app and a binary link, the shape of
/// OrbStack, whose receipt never permits a plain prune.
fn write_self_updating_receipt(token: &str) -> Result<(PathBuf, PathBuf)> {
    let mut cask = test_cask(token, "1.0.0");
    cask.auto_updates = true;
    let app = AppArtifact {
        source: "Updater.app".to_string(),
        target: Some("$HOMEBREW_PREFIX/Applications/Updater.app".to_string()),
    };
    let binary = BinaryArtifact {
        source: format!("bin/{token}"),
        target: Some(format!("$HOMEBREW_PREFIX/bin/{token}")),
    };
    let app_target = app_target_path(app.target_name()?)?;
    file::create_dir_all(&app_target)?;
    file::write(app_target.join("version"), "1.0.0")?;
    let version_dir = caskroom_version_dir(CaskManager::BrewCask, &cask.token, &cask.version);
    let binary_source = version_dir.join("bin").join(token);
    file::create_dir_all(version_dir.join("bin"))?;
    file::write(&binary_source, "#!/bin/sh\n")?;
    let binary_target = binary.target_path(Path::new("/Applications"))?;
    file::create_dir_all(binary_target.parent().unwrap())?;
    std::os::unix::fs::symlink(&binary_source, &binary_target)?;
    write_receipt_with_flight_targets(
        &version_dir,
        &cask,
        &CaskArtifacts {
            apps: vec![app],
            binaries: vec![binary],
            ..Default::default()
        },
        &[],
        &BTreeMap::new(),
        &[],
        &[],
    )?;
    Ok((app_target, binary_target))
}

#[test]
fn cask_prune_force_removes_a_self_updated_cask() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let state_dir = tmp.path().join("state");
    let (app_target, binary_target) = write_self_updating_receipt("updater")?;
    file::write(app_target.join("version"), "2.0.0")?;

    let plan = cask_prune_plan_from_tokens(&BTreeSet::new(), &state_dir, false)?;
    assert!(plan.remove.is_empty());
    assert_eq!(plan.skipped.len(), 1);
    assert!(plan.skipped[0].forceable);
    assert!(
        plan.skipped[0]
            .reason
            .contains("metadata-only app ownership")
    );

    let plan = cask_prune_plan_from_tokens(&BTreeSet::new(), &state_dir, true)?;
    assert!(plan.skipped.is_empty());
    assert_eq!(plan.remove.len(), 1);
    assert!(
        plan.remove[0]
            .forced
            .as_deref()
            .is_some_and(|reason| reason.contains("metadata-only app ownership"))
    );

    assert_eq!(apply_cask_prune_plan_in(&plan, false, &state_dir)?, 1);
    assert!(!app_target.exists());
    assert!(binary_target.symlink_metadata().is_err());
    assert!(!caskroom_token_dir(CaskManager::BrewCask, "updater").exists());
    assert!(!cask_journal_pending_in(
        &state_dir,
        CaskManager::BrewCask,
        "updater"
    ));
    Ok(())
}

#[test]
fn cask_prune_force_preserves_pkg_casks() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let state_dir = tmp.path().join("state");
    let cask = test_cask("example", "1.0.0");
    let version_dir = caskroom_version_dir(CaskManager::BrewCask, &cask.token, &cask.version);
    file::create_dir_all(&version_dir)?;
    write_receipt_with_flight_targets(
        &version_dir,
        &cask,
        &CaskArtifacts {
            pkgs: vec![PkgArtifact {
                source: "Example.pkg".to_string(),
                choices: Vec::new(),
            }],
            pkg_ids: vec!["com.example.pkg".to_string()],
            ..Default::default()
        },
        &[],
        &BTreeMap::new(),
        &[],
        &[],
    )?;

    for force in [false, true] {
        let plan = cask_prune_plan_from_tokens(&BTreeSet::new(), &state_dir, force)?;
        assert!(plan.remove.is_empty());
        assert_eq!(plan.skipped.len(), 1);
        let skipped = &plan.skipped[0];
        assert_eq!(skipped.token, cask.token);
        assert!(!skipped.forceable);
        assert!(
            skipped
                .reason
                .contains("the vendor's uninstall instructions")
        );
        assert_eq!(apply_cask_prune_plan_in(&plan, false, &state_dir)?, 0);
        assert!(read_receipt(&version_dir)?.is_some());
    }
    Ok(())
}

#[test]
fn cask_prune_force_keeps_a_link_that_now_points_elsewhere() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let state_dir = tmp.path().join("state");
    let (app_target, binary_target) = write_self_updating_receipt("updater")?;
    let other = tmp.path().join("other/updater");
    file::create_dir_all(other.parent().unwrap())?;
    file::write(&other, "#!/bin/sh\n")?;
    std::fs::remove_file(&binary_target)?;
    std::os::unix::fs::symlink(&other, &binary_target)?;

    let plan = cask_prune_plan_from_tokens(&BTreeSet::new(), &state_dir, true)?;
    assert_eq!(plan.remove.len(), 1);

    assert_eq!(apply_cask_prune_plan_in(&plan, false, &state_dir)?, 1);
    assert!(!app_target.exists());
    assert_eq!(std::fs::read_link(&binary_target)?, other);
    assert!(!caskroom_token_dir(CaskManager::BrewCask, "updater").exists());
    Ok(())
}

#[test]
fn cask_prune_force_removes_a_receipt_without_prune_metadata() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let state_dir = tmp.path().join("state");
    let target = write_test_app_receipt(&test_cask("legacy", "1.0.0"), "Legacy.app")?;
    let version_dir = caskroom_version_dir(CaskManager::BrewCask, "legacy", "1.0.0");
    let mut receipt = read_receipt(&version_dir)?.unwrap();
    receipt.schema_version = 2;
    receipt.prune_safe = false;
    file::write(
        version_dir.join(".mise-cask.toml"),
        toml::to_string_pretty(&receipt)?,
    )?;

    let plan = cask_prune_plan_from_tokens(&BTreeSet::new(), &state_dir, false)?;
    assert!(plan.remove.is_empty());
    assert!(plan.skipped[0].forceable);

    let plan = cask_prune_plan_from_tokens(&BTreeSet::new(), &state_dir, true)?;
    assert_eq!(plan.remove.len(), 1);
    assert_eq!(apply_cask_prune_plan_in(&plan, false, &state_dir)?, 1);
    assert!(!target.exists());
    assert!(!caskroom_token_dir(CaskManager::BrewCask, "legacy").exists());
    Ok(())
}

#[test]
fn cask_management_reports_who_owns_an_installed_cask() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());

    let owned = test_cask("owned", "1.0.0");
    write_test_app_receipt(&owned, "Owned.app")?;
    assert_eq!(cask_management(&owned), PackageManagement::Mise);

    let homebrew = test_cask("homebrew", "1.0.0");
    file::create_dir_all(caskroom_token_dir(CaskManager::BrewCask, "homebrew").join(".metadata"))?;
    assert_eq!(cask_management(&homebrew), PackageManagement::Homebrew);

    // Homebrew's records can't be inspected when a Caskroom path component is a file.
    let unreadable = test_cask("unreadable", "1.0.0");
    file::write(
        caskroom_token_dir(CaskManager::BrewCask, "unreadable"),
        "not a directory",
    )?;
    assert_eq!(cask_management(&unreadable), PackageManagement::Unknown);

    // A same-named Homebrew cask is a different install for macos-app.
    let mut app = test_cask("homebrew", "1.0.0");
    app.manager = CaskManager::MacosApp;
    assert_eq!(cask_management(&app), PackageManagement::Mise);
    Ok(())
}

#[test]
fn cask_prune_force_still_refuses_casks_it_cannot_attribute() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let state_dir = tmp.path().join("state");

    write_test_app_receipt(&test_cask("homebrew", "1.0.0"), "Homebrew.app")?;
    file::create_dir_all(caskroom_token_dir(CaskManager::BrewCask, "homebrew").join(".metadata"))?;
    file::create_dir_all(caskroom_version_dir(
        CaskManager::BrewCask,
        "unrecorded",
        "1.0.0",
    ))?;
    write_test_app_receipt(&test_cask("pending", "1.0.0"), "Pending.app")?;
    let journal_dir = state_dir.join("brew-cask/pending");
    file::create_dir_all(&journal_dir)?;
    file::write(journal_dir.join("1.0.0.json"), "{}")?;
    write_test_app_receipt(&test_cask("shared-a", "1.0.0"), "Shared.app")?;
    write_test_app_receipt(&test_cask("shared-b", "1.0.0"), "Shared.app")?;
    let ancient_dir = caskroom_version_dir(CaskManager::BrewCask, "ancient", "1.0.0");
    file::create_dir_all(&ancient_dir)?;
    file::write(
        ancient_dir.join(".mise-cask.toml"),
        "schema_version = 1\nversion = \"1.0.0\"\n",
    )?;

    let plan = cask_prune_plan_from_tokens(&BTreeSet::new(), &state_dir, true)?;
    assert!(plan.remove.is_empty());
    assert_eq!(
        plan.skipped
            .iter()
            .map(|skip| (skip.token.as_str(), skip.forceable))
            .collect::<Vec<_>>(),
        vec![
            ("ancient", false),
            ("homebrew", false),
            ("pending", false),
            ("shared-a", false),
            ("shared-b", false),
            ("unrecorded", false),
        ]
    );
    Ok(())
}

/// Record `app` as owned by a `macos-app` entry, which keeps its receipts in
/// mise's state directory rather than the Caskroom.
fn write_macos_app_claim(state_dir: &Path, token: &str, app: &Path) -> Result<()> {
    let receipt_dir = state_dir.join("macos-apps").join(token).join("1.0.0");
    file::create_dir_all(&receipt_dir)?;
    file::write(
        receipt_dir.join(".mise-cask.toml"),
        toml::to_string_pretty(&CaskReceipt {
            schema_version: 3,
            version: "1.0.0".to_string(),
            auto_updates: true,
            metadata_only_apps: vec![app.to_path_buf()],
            apps: vec![app.to_path_buf()],
            binaries: Vec::new(),
            fonts: Vec::new(),
            completions: Vec::new(),
            flight_directories: Vec::new(),
            generic: Vec::new(),
            pkg_ids: Vec::new(),
            targets: Vec::new(),
            prune_safe: false,
            prune_blocker: None,
            zap: None,
            official_tap: None,
        })?,
    )
}

#[test]
fn cask_prune_keeps_an_app_a_macos_app_entry_owns() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let state_dir = tmp.path().join("state");
    let (forced_app, _) = write_self_updating_receipt("updater")?;
    let plain_app = write_test_app_receipt(&test_cask("plain", "1.0.0"), "Plain.app")?;
    write_macos_app_claim(&state_dir, "updater-app", &forced_app)?;
    write_macos_app_claim(&state_dir, "plain-app", &plain_app)?;

    for force in [false, true] {
        let plan = cask_prune_plan_from_tokens(&BTreeSet::new(), &state_dir, force)?;
        assert!(plan.remove.is_empty());
        assert_eq!(plan.skipped.len(), 2);
        for skip in &plan.skipped {
            assert!(!skip.forceable, "{}", skip.token);
            assert!(
                skip.reason.contains("claimed by another cask"),
                "{}",
                skip.reason
            );
        }
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn cask_claims_match_other_spellings_and_ignore_the_asking_cask() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let state_dir = tmp.path().join("state");
    let app = write_test_app_receipt(&test_cask("plain", "1.0.0"), "Plain.app")?;
    let alias = tmp.path().join("alias");
    std::os::unix::fs::symlink(app.parent().unwrap(), &alias)?;
    let spelled = alias.join(app.file_name().unwrap());
    write_macos_app_claim(&state_dir, "plain", &spelled)?;

    let claims = CaskClaims::read_in(&state_dir)?;
    assert!(claims.claimed_by_another(CaskManager::BrewCask, "plain", &app));
    assert!(claims.claimed_by_another(CaskManager::MacosApp, "plain", &spelled));
    assert!(claims.claimed_by_another(CaskManager::BrewCask, "other", &spelled));

    file::remove_all(state_dir.join("macos-apps"))?;
    let claims = CaskClaims::read_in(&state_dir)?;
    assert!(!claims.claimed_by_another(CaskManager::BrewCask, "plain", &app));
    assert!(!claims.claimed_by_another(CaskManager::BrewCask, "plain", &spelled));
    assert!(claims.claimed_by_another(CaskManager::MacosApp, "plain", &spelled));
    Ok(())
}

#[test]
fn cask_prune_force_rechecks_macos_app_claims_before_removal() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let state_dir = tmp.path().join("state");
    let (app_target, _) = write_self_updating_receipt("updater")?;
    let plan = cask_prune_plan_from_tokens(&BTreeSet::new(), &state_dir, true)?;
    assert_eq!(plan.remove.len(), 1);

    write_macos_app_claim(&state_dir, "updater-app", &app_target)?;

    assert_eq!(apply_cask_prune_plan_in(&plan, false, &state_dir)?, 0);
    assert!(app_target.exists());
    assert!(caskroom_token_dir(CaskManager::BrewCask, "updater").exists());
    Ok(())
}

#[test]
fn cask_prune_offers_force_only_when_force_would_remove_the_cask() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let state_dir = tmp.path().join("state");
    // Both self-updating casks record the same app, so neither can be forced.
    write_self_updating_receipt("updater-a")?;
    write_self_updating_receipt("updater-b")?;

    let plan = cask_prune_plan_from_tokens(&BTreeSet::new(), &state_dir, false)?;
    assert!(plan.remove.is_empty());
    assert_eq!(
        plan.skipped
            .iter()
            .map(|skip| (skip.token.as_str(), skip.forceable))
            .collect::<Vec<_>>(),
        vec![("updater-a", false), ("updater-b", false)]
    );
    assert!(
        plan.skipped
            .iter()
            .all(|skip| skip.reason.contains("claimed by another cask"))
    );
    Ok(())
}

#[test]
fn cask_prune_force_rechecks_homebrew_ownership_before_removal() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let state_dir = tmp.path().join("state");
    let (app_target, _) = write_self_updating_receipt("updater")?;
    let plan = cask_prune_plan_from_tokens(&BTreeSet::new(), &state_dir, true)?;
    assert_eq!(plan.remove.len(), 1);

    file::create_dir_all(caskroom_token_dir(CaskManager::BrewCask, "updater").join(".metadata"))?;

    assert_eq!(apply_cask_prune_plan_in(&plan, false, &state_dir)?, 0);
    assert!(app_target.exists());
    Ok(())
}

#[test]
fn any_version_journal_marks_token_pending() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let journal_dir = tmp.path().join("brew-cask/example");
    file::create_dir_all(&journal_dir)?;
    file::write(journal_dir.join("0.9.0.json"), "{}")?;
    file::write(journal_dir.join("1.0.0.json"), "{}")?;

    assert!(cask_journal_pending_in(
        tmp.path(),
        CaskManager::BrewCask,
        "example"
    ));
    assert!(!cask_journal_pending_in(
        tmp.path(),
        CaskManager::BrewCask,
        "other"
    ));
    remove_cask_journals_in(tmp.path(), CaskManager::BrewCask, "example")?;
    assert!(!cask_journal_pending_in(
        tmp.path(),
        CaskManager::BrewCask,
        "example"
    ));
    Ok(())
}

#[test]
fn installed_cask_version_rejects_binary_state_without_receipt() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let cask = test_cask("binary-only", "1.0.0");
    let binary = BinaryArtifact {
        source: "op".to_string(),
        target: Some("$HOMEBREW_PREFIX/bin/op".to_string()),
    };
    file::create_dir_all(caskroom_version_dir(
        CaskManager::BrewCask,
        &cask.token,
        &cask.version,
    ))?;

    assert_eq!(mise_installed_cask_version(&cask)?, None);

    let target = binary.target_path(Path::new("/Applications"))?;
    file::create_dir_all(target.parent().unwrap())?;
    mise_util::file::write(&target, "binary")?;

    assert_eq!(mise_installed_cask_version(&cask)?, None);
    Ok(())
}

#[test]
fn installed_cask_version_does_not_invent_wrapper_from_current_api() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let cask = test_cask("firefox", "153.0.1");
    let app = AppArtifact {
        source: "Firefox.app".to_string(),
        target: Some("$HOMEBREW_PREFIX/Applications/Firefox.app".to_string()),
    };
    let wrapper = CommandWrapperArtifact {
        name: "firefox".to_string(),
        target: Some("$HOMEBREW_PREFIX/bin/firefox".to_string()),
        content: None,
        executable: Some("$APPDIR/Firefox.app/Contents/MacOS/firefox".to_string()),
        args: Vec::new(),
        env: BTreeMap::new(),
    };
    let caskroom = caskroom_version_dir(CaskManager::BrewCask, &cask.token, &cask.version);
    file::create_dir_all(&caskroom)?;
    let app_target = app_target_path(app.target_name()?)?;
    file::create_dir_all(&app_target)?;
    let receipt = CaskReceipt {
        schema_version: 0,
        version: cask.version.clone(),
        auto_updates: false,
        metadata_only_apps: Vec::new(),
        apps: vec![app_target],
        binaries: Vec::new(),
        fonts: Vec::new(),
        completions: Vec::new(),
        flight_directories: Vec::new(),
        generic: Vec::new(),
        pkg_ids: Vec::new(),
        targets: Vec::new(),
        prune_safe: false,
        prune_blocker: None,
        zap: None,
        official_tap: None,
    };
    file::write(
        caskroom.join(".mise-cask.toml"),
        toml::to_string_pretty(&receipt)?,
    )?;

    assert_eq!(
        mise_installed_cask_version(&cask)?,
        Some(cask.version.clone())
    );

    let target = wrapper.target_path()?;
    file::create_dir_all(target.parent().unwrap())?;
    file::write(target, "wrapper")?;
    assert_eq!(mise_installed_cask_version(&cask)?, Some(cask.version));
    Ok(())
}

#[cfg(unix)]
#[test]
fn stages_and_links_binary_artifact() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let stage = tmp.path().join("stage");
    file::create_dir_all(&stage)?;
    mise_util::file::write(stage.join("op"), "binary")?;
    let caskroom = caskroom_version_dir(CaskManager::BrewCask, "binary-only", "1.0.0");
    file::create_dir_all(&caskroom)?;
    let cask = test_cask("binary-only", "1.0.0");
    let binary = BinaryArtifact {
        source: "op".to_string(),
        target: Some("$HOMEBREW_PREFIX/bin/op".to_string()),
    };

    stage_binary(&stage, &caskroom, &cask, &[], &binary)?;
    link_binary(&caskroom, Path::new("/Applications"), &binary)?;

    let target = binary.target_path(Path::new("/Applications"))?;
    assert_eq!(std::fs::read_link(&target)?, caskroom.join("bin/op"));
    assert_eq!(mise_util::file::read_to_string(&target)?, "binary");
    Ok(())
}

#[cfg(unix)]
#[test]
fn keeps_the_payload_beside_a_stage_sourced_binary() -> Result<()> {
    // codex ships a package layout: the launcher execs a helper beside it and
    // reads a manifest naming its resource directories. The cask declares only
    // `binary "bin/codex"`, so copying that one file out of the stage leaves a
    // launcher with nothing to exec, and it falls back to whatever stale copy
    // another install left on the machine.
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let stage = tmp.path().join("stage");
    file::create_dir_all(stage.join("bin"))?;
    file::create_dir_all(stage.join("resources"))?;
    mise_util::file::write(stage.join("bin/tool"), "launcher")?;
    mise_util::file::write(stage.join("bin/tool-helper"), "helper")?;
    mise_util::file::write(stage.join("package.json"), "{}")?;
    mise_util::file::write(stage.join("resources/data"), "data")?;
    let caskroom = caskroom_version_dir(CaskManager::BrewCask, "payload-cask", "1.0.0");
    file::create_dir_all(&caskroom)?;
    let cask = test_cask("payload-cask", "1.0.0");
    let binary = BinaryArtifact {
        source: "bin/tool".to_string(),
        target: Some("$HOMEBREW_PREFIX/bin/tool".to_string()),
    };

    assert!(payload_backed_binary(&stage, &binary));
    durabilize_stage_payload(&stage, &caskroom, &[])?;
    stage_binary(&stage, &caskroom, &cask, &[], &binary)?;
    link_binary(&caskroom, Path::new("/Applications"), &binary)?;

    // The decisive check: staging is over, so the stage is gone.
    file::remove_all(&stage)?;
    let target = binary.target_path(Path::new("/Applications"))?;
    assert_eq!(std::fs::read_link(&target)?, caskroom.join("bin/tool"));
    assert_eq!(mise_util::file::read_to_string(&target)?, "launcher");
    assert!(
        mise_util::file::is_executable(&caskroom.join("bin/tool")),
        "a payload the cask ships without the bit still has to run"
    );
    for (path, contents) in [
        ("bin/tool-helper", "helper"),
        ("package.json", "{}"),
        ("resources/data", "data"),
    ] {
        assert_eq!(
            mise_util::file::read_to_string(caskroom.join(path))?,
            contents,
            "payload entry '{path}' must survive beside the binary"
        );
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn links_a_stage_sourced_binary_into_its_payload_when_the_target_moves_it() -> Result<()> {
    // A payload that nests its binary deeper than the target path cannot rely
    // on the two coinciding, so the caskroom entry has to link back into the
    // tree rather than become a copy standing outside it.
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let stage = tmp.path().join("stage");
    file::create_dir_all(stage.join("pkg/bin"))?;
    file::create_dir_all(stage.join("pkg/lib"))?;
    mise_util::file::write(stage.join("pkg/bin/tool"), "launcher")?;
    mise_util::file::write(stage.join("pkg/lib/support"), "support")?;
    let caskroom = caskroom_version_dir(CaskManager::BrewCask, "nested-payload", "1.0.0");
    file::create_dir_all(&caskroom)?;
    let cask = test_cask("nested-payload", "1.0.0");
    let binary = BinaryArtifact {
        source: "pkg/bin/tool".to_string(),
        target: Some("$HOMEBREW_PREFIX/bin/tool".to_string()),
    };

    durabilize_stage_payload(&stage, &caskroom, &[])?;
    stage_binary(&stage, &caskroom, &cask, &[], &binary)?;

    let staged = caskroom.join("bin/tool");
    assert_eq!(
        std::fs::read_link(&staged)?,
        caskroom.join("pkg/bin/tool"),
        "must link into the payload, not copy the launcher out of it"
    );
    assert!(mise_util::file::is_executable(
        &caskroom.join("pkg/bin/tool")
    ));
    file::remove_all(&stage)?;
    assert_eq!(mise_util::file::read_to_string(&staged)?, "launcher");
    assert!(
        std::fs::read_link(&staged)?
            .parent()
            .and_then(Path::parent)
            .is_some_and(|root| root.join("lib").is_dir())
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn merges_a_linked_payload_directory_into_an_existing_caskroom_directory() -> Result<()> {
    // A generic artifact already created `payload/` in the caskroom, and the
    // stage reaches its payload through a directory link. The merge has to
    // follow that link to copy the binary, but only while it stays in the stage.
    let tmp = tempfile::tempdir()?;
    let stage = tmp.path().join("stage");
    let outside = tmp.path().join("outside");
    file::create_dir_all(stage.join("real/bin"))?;
    file::create_dir_all(&outside)?;
    mise_util::file::write(stage.join("real/bin/tool"), "launcher")?;
    mise_util::file::write(outside.join("secret"), "secret")?;
    std::os::unix::fs::symlink("real", stage.join("payload"))?;
    std::os::unix::fs::symlink(&outside, stage.join("external"))?;
    let caskroom = tmp.path().join("caskroom");
    file::create_dir_all(caskroom.join("payload/docs"))?;
    file::create_dir_all(caskroom.join("external"))?;

    durabilize_stage_payload(&stage, &caskroom, &[])?;

    assert_eq!(
        mise_util::file::read_to_string(caskroom.join("payload/bin/tool"))?,
        "launcher"
    );
    assert!(caskroom.join("payload/docs").is_dir());
    assert!(
        caskroom.join("external/secret").symlink_metadata().is_err(),
        "a link out of the stage must not be merged"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn keeps_payload_file_links_pointing_into_the_caskroom() -> Result<()> {
    // A launcher linked to a sibling file has to stay linked, or a postflight
    // edit to that file never reaches the installed binary. A link into an app
    // bundle the merge skips is copied, since the bundle will not be there.
    let tmp = tempfile::tempdir()?;
    let stage = tmp.path().join("stage");
    file::create_dir_all(stage.join("pkg/bin"))?;
    file::create_dir_all(stage.join("pkg/lib"))?;
    file::create_dir_all(stage.join("Example.app/Contents/MacOS"))?;
    mise_util::file::write(stage.join("pkg/lib/tool"), "launcher")?;
    mise_util::file::write(stage.join("Example.app/Contents/MacOS/example"), "app")?;
    std::os::unix::fs::symlink("../lib/tool", stage.join("pkg/bin/relative"))?;
    std::os::unix::fs::symlink(stage.join("pkg/lib/tool"), stage.join("pkg/bin/absolute"))?;
    std::os::unix::fs::symlink(
        "../../Example.app/Contents/MacOS/example",
        stage.join("pkg/bin/example"),
    )?;
    // An artifact phase already created `pkg/bin`, so its entries are merged
    // one by one rather than copied as a tree.
    let caskroom = tmp.path().join("caskroom");
    file::create_dir_all(caskroom.join("pkg/bin"))?;
    let app = AppArtifact {
        source: "Example.app".to_string(),
        target: None,
    };

    durabilize_stage_payload(&stage, &caskroom, &[app])?;
    file::remove_all(&stage)?;

    assert_eq!(
        std::fs::read_link(caskroom.join("pkg/bin/relative"))?,
        Path::new("../lib/tool")
    );
    assert_eq!(
        std::fs::read_link(caskroom.join("pkg/bin/absolute"))?,
        Path::new("../lib/tool")
    );
    mise_util::file::write(caskroom.join("pkg/lib/tool"), "edited")?;
    for link in ["relative", "absolute"] {
        assert_eq!(
            mise_util::file::read_to_string(caskroom.join("pkg/bin").join(link))?,
            "edited"
        );
    }
    let example = caskroom.join("pkg/bin/example");
    assert!(!example.is_symlink());
    assert_eq!(mise_util::file::read_to_string(&example)?, "app");
    Ok(())
}

#[cfg(unix)]
#[test]
fn points_a_link_reached_through_a_directory_link_at_its_caskroom_file() -> Result<()> {
    // `payload` links to `real/nested`, so `../../lib/tool` from inside it
    // reaches `lib/tool`. Kept verbatim at `caskroom/payload/tool`, the same
    // text would climb out of the caskroom.
    let tmp = tempfile::tempdir()?;
    let stage = tmp.path().join("stage");
    file::create_dir_all(stage.join("real/nested"))?;
    file::create_dir_all(stage.join("lib"))?;
    mise_util::file::write(stage.join("lib/tool"), "launcher")?;
    std::os::unix::fs::symlink("../../lib/tool", stage.join("real/nested/tool"))?;
    std::os::unix::fs::symlink("real/nested", stage.join("payload"))?;
    let caskroom = tmp.path().join("caskroom");
    file::create_dir_all(caskroom.join("payload"))?;

    durabilize_stage_payload(&stage, &caskroom, &[])?;
    file::remove_all(&stage)?;

    let link = caskroom.join("payload/tool");
    assert_eq!(std::fs::read_link(&link)?, Path::new("../lib/tool"));
    assert_eq!(mise_util::file::read_to_string(&link)?, "launcher");
    assert_eq!(
        std::fs::read_link(caskroom.join("real/nested/tool"))?,
        Path::new("../../lib/tool"),
        "a link copied in place keeps its relative target"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn rebases_links_inside_a_payload_directory_missing_from_the_caskroom() -> Result<()> {
    // `caskroom/pkg` exists but `pkg/bin` does not, so `bin` is copied into
    // it. An absolute link inside has to point into the caskroom, or it
    // dangles once the stage is gone, and has to survive activation renaming
    // the caskroom even though `bin` is read-only by then. A directory link
    // stays a link, so a link back to its own directory does not recurse.
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir()?;
    let stage = tmp.path().join("stage");
    file::create_dir_all(stage.join("pkg/bin"))?;
    file::create_dir_all(stage.join("pkg/lib"))?;
    mise_util::file::write(stage.join("pkg/lib/tool"), "launcher")?;
    std::os::unix::fs::symlink(stage.join("pkg/lib/tool"), stage.join("pkg/bin/launcher"))?;
    std::os::unix::fs::symlink(".", stage.join("pkg/bin/current"))?;
    std::fs::set_permissions(
        stage.join("pkg/bin"),
        std::fs::Permissions::from_mode(0o555),
    )?;
    let tmp_caskroom = tmp.path().join("tmp-caskroom");
    let caskroom = tmp.path().join("caskroom");
    file::create_dir_all(tmp_caskroom.join("pkg"))?;

    durabilize_stage_payload(&stage, &tmp_caskroom, &[])?;
    std::fs::set_permissions(
        stage.join("pkg/bin"),
        std::fs::Permissions::from_mode(0o755),
    )?;
    file::remove_all(&stage)?;
    std::fs::rename(&tmp_caskroom, &caskroom)?;
    let activated = retarget_transient_symlinks(
        &tmp_caskroom,
        &caskroom,
        &caskroom,
        &FlightTargetTransaction::default(),
    );

    let bin = caskroom.join("pkg/bin");
    let mode = std::fs::metadata(&bin)?.permissions().mode();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755))?;
    activated?;
    assert_eq!(mode & 0o777, 0o555);
    let launcher = bin.join("launcher");
    assert_eq!(std::fs::read_link(&launcher)?, Path::new("../lib/tool"));
    assert_eq!(mise_util::file::read_to_string(&launcher)?, "launcher");
    assert_eq!(std::fs::read_link(bin.join("current"))?, Path::new("."));
    Ok(())
}

#[cfg(unix)]
#[test]
fn retargets_a_payload_binary_link_when_the_caskroom_is_renamed() -> Result<()> {
    // The payload link is absolute and points into the temporary caskroom,
    // which only exists until activation renames it. `symlinks_under` takes a
    // *minimum* depth, so the walk reaches a link nested under `bin/` and
    // rewrites it onto the final caskroom rather than leaving it dangling.
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let stage = tmp.path().join("stage");
    file::create_dir_all(stage.join("pkg/bin"))?;
    mise_util::file::write(stage.join("pkg/bin/tool"), "launcher")?;
    let final_caskroom = caskroom_version_dir(CaskManager::BrewCask, "renamed-payload", "1.0.0");
    let tmp_caskroom = tmp.path().join("tmp-caskroom");
    file::create_dir_all(&tmp_caskroom)?;
    let cask = test_cask("renamed-payload", "1.0.0");
    let binary = BinaryArtifact {
        source: "pkg/bin/tool".to_string(),
        target: Some("$HOMEBREW_PREFIX/bin/tool".to_string()),
    };

    durabilize_stage_payload(&stage, &tmp_caskroom, &[])?;
    stage_binary(&stage, &tmp_caskroom, &cask, &[], &binary)?;
    assert_eq!(
        std::fs::read_link(tmp_caskroom.join("bin/tool"))?,
        tmp_caskroom.join("pkg/bin/tool")
    );

    // Activation: the temporary caskroom becomes the installed one.
    file::create_dir_all(final_caskroom.parent().unwrap())?;
    std::fs::rename(&tmp_caskroom, &final_caskroom)?;
    retarget_transient_symlinks(
        &tmp_caskroom,
        &final_caskroom,
        &final_caskroom,
        &FlightTargetTransaction::default(),
    )?;

    let staged = final_caskroom.join("bin/tool");
    assert_eq!(
        std::fs::read_link(&staged)?,
        final_caskroom.join("pkg/bin/tool"),
        "the link must follow the caskroom it was renamed into"
    );
    file::remove_all(&stage)?;
    assert_eq!(mise_util::file::read_to_string(&staged)?, "launcher");
    Ok(())
}

#[cfg(unix)]
#[test]
fn stages_same_basename_binaries_without_collision() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let stage = tmp.path().join("stage");
    file::create_dir_all(stage.join("bin"))?;
    file::create_dir_all(stage.join("sbin"))?;
    mise_util::file::write(stage.join("bin/op"), "bin")?;
    mise_util::file::write(stage.join("sbin/op"), "sbin")?;
    let caskroom = caskroom_version_dir(CaskManager::BrewCask, "binary-only", "1.0.0");
    file::create_dir_all(&caskroom)?;
    let cask = test_cask("binary-only", "1.0.0");
    let bin = BinaryArtifact {
        source: "bin/op".to_string(),
        target: Some("$HOMEBREW_PREFIX/bin/op".to_string()),
    };
    let sbin = BinaryArtifact {
        source: "sbin/op".to_string(),
        target: Some("$HOMEBREW_PREFIX/sbin/op".to_string()),
    };

    stage_binary(&stage, &caskroom, &cask, &[], &bin)?;
    stage_binary(&stage, &caskroom, &cask, &[], &sbin)?;
    link_binary(&caskroom, Path::new("/Applications"), &bin)?;
    link_binary(&caskroom, Path::new("/Applications"), &sbin)?;

    assert_eq!(
        mise_util::file::read_to_string(bin.target_path(Path::new("/Applications"))?)?,
        "bin"
    );
    assert_eq!(
        mise_util::file::read_to_string(sbin.target_path(Path::new("/Applications"))?)?,
        "sbin"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn binary_source_prefers_hook_generated_caskroom_file() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let stage = tmp.path().join("stage");
    file::create_dir_all(&stage)?;
    mise_util::file::write(stage.join("op"), "stage")?;
    let caskroom = caskroom_version_dir(CaskManager::BrewCask, "binary-only", "1.0.0");
    file::create_dir_all(&caskroom)?;
    mise_util::file::write(caskroom.join("op"), "hook")?;
    let cask = test_cask("binary-only", "1.0.0");
    let binary = BinaryArtifact {
        source: "op".to_string(),
        target: Some("$HOMEBREW_PREFIX/bin/op".to_string()),
    };

    stage_binary(&stage, &caskroom, &cask, &[], &binary)?;

    assert_eq!(
        mise_util::file::read_to_string(caskroom.join("bin/op"))?,
        "hook"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn links_rather_than_copies_a_binary_behind_a_flight_symlink() -> Result<()> {
    // gcloud-cli's preflight installs the SDK under the prefix and leaves
    // `staged_path/google-cloud-sdk` as a link to it. The launcher derives
    // CLOUDSDK_ROOT_DIR from the resolved path of `$0`, so copying it into
    // the caskroom — out of the tree holding `lib/` — would stage a broken
    // binary. It has to be linked, like Homebrew does.
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let stage = tmp.path().join("stage");
    let installed = tmp.path().join("share/google-cloud-sdk");
    file::create_dir_all(&stage)?;
    file::create_dir_all(installed.join("bin"))?;
    file::create_dir_all(installed.join("lib"))?;
    mise_util::file::write(installed.join("bin/gcloud"), "launcher")?;
    std::os::unix::fs::symlink(&installed, stage.join("google-cloud-sdk"))?;
    let caskroom = caskroom_version_dir(CaskManager::BrewCask, "gcloud-cli", "531.0.0");
    file::create_dir_all(&caskroom)?;
    let cask = test_cask("gcloud-cli", "531.0.0");
    let binary = BinaryArtifact {
        source: "google-cloud-sdk/bin/gcloud".to_string(),
        target: Some("$HOMEBREW_PREFIX/bin/gcloud".to_string()),
    };

    stage_binary(&stage, &caskroom, &cask, &[], &binary)?;

    let staged = caskroom.join("bin/gcloud");
    assert_eq!(
        std::fs::read_link(&staged)?,
        file::desymlink_path(&installed.join("bin/gcloud")),
        "must link into the SDK tree, not copy the launcher out of it"
    );
    // Still resolves, and `lib/` is a sibling of the link target.
    assert_eq!(mise_util::file::read_to_string(&staged)?, "launcher");
    assert!(
        std::fs::read_link(&staged)?
            .parent()
            .and_then(Path::parent)
            .is_some_and(|root| root.join("lib").is_dir())
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn links_a_stage_symlink_at_its_target_so_it_survives_teardown() -> Result<()> {
    // The walk matches symlink entries by name and `is_file` follows them,
    // so a stage-local link to a durable binary comes back as a stage path
    // that resolves outside the stage. Linking the caskroom entry at that
    // literal path would dangle the moment staging tears the stage down.
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let stage = tmp.path().join("stage");
    let durable = tmp.path().join("opt/vendor/tool");
    file::create_dir_all(&stage)?;
    file::create_dir_all(durable.parent().unwrap())?;
    mise_util::file::write(&durable, "durable")?;
    std::os::unix::fs::symlink(&durable, stage.join("tool"))?;
    let caskroom = caskroom_version_dir(CaskManager::BrewCask, "linked-binary", "1.0.0");
    file::create_dir_all(&caskroom)?;
    let cask = test_cask("linked-binary", "1.0.0");
    let binary = BinaryArtifact {
        source: "tool".to_string(),
        target: Some("$HOMEBREW_PREFIX/bin/tool".to_string()),
    };

    stage_binary(&stage, &caskroom, &cask, &[], &binary)?;

    let staged = caskroom.join("bin/tool");
    assert_eq!(
        std::fs::read_link(&staged)?,
        file::desymlink_path(&durable),
        "must link the real location, not the path through the stage"
    );
    // The decisive check: staging is over, so the stage is gone.
    file::remove_all(&stage)?;
    assert_eq!(mise_util::file::read_to_string(&staged)?, "durable");
    Ok(())
}

#[cfg(unix)]
#[test]
fn stages_generic_artifact_through_a_symlinked_stage() -> Result<()> {
    // The lookup resolves links it traverses, so the source can be
    // contained by the stage without sharing its literal prefix. A lexical
    // strip would fail here even though the containment check passes.
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let real_stage = tmp.path().join("real-stage");
    let payload = real_stage.join("libcblite-4.1.0/include/cbl");
    file::create_dir_all(&payload)?;
    file::write(payload.join("CouchbaseLite.h"), "header")?;
    std::os::unix::fs::symlink(
        real_stage.join("libcblite-4.1.0"),
        real_stage.join("current"),
    )?;
    let stage = tmp.path().join("stage");
    std::os::unix::fs::symlink(&real_stage, &stage)?;
    let artifact = GenericArtifact {
        source: "current/include/cbl".to_string(),
        target: "$HOMEBREW_PREFIX/include/cbl".to_string(),
    };

    let mut targets = FlightTargetTransaction::default();
    let temporary_caskroom = tmp.path().join("Caskroom/example/.mise-tmp");
    install_generic_artifact(&stage, &temporary_caskroom, &artifact, &mut targets)?;

    assert_eq!(
        file::read_to_string(tmp.path().join("include/cbl/CouchbaseLite.h"))?,
        "header"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn copies_a_binary_whose_link_stays_inside_a_symlinked_stage() -> Result<()> {
    // Mirror of the case above with the link pointing back into the stage,
    // reached through a stage path that is itself a symlink (a symlinked
    // `~/Library/Caches`). The resolved source then differs lexically from
    // `stage`, and treating that as a durable location would leave a
    // dangling binary once the stage is torn down.
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let real_stage = tmp.path().join("real-stage");
    file::create_dir_all(real_stage.join("payload/bin"))?;
    mise_util::file::write(real_stage.join("payload/bin/tool"), "tool")?;
    std::os::unix::fs::symlink(real_stage.join("payload"), real_stage.join("link"))?;
    let stage = tmp.path().join("stage");
    std::os::unix::fs::symlink(&real_stage, &stage)?;
    let caskroom = caskroom_version_dir(CaskManager::BrewCask, "linked-stage", "1.0.0");
    file::create_dir_all(&caskroom)?;
    let cask = test_cask("linked-stage", "1.0.0");
    let binary = BinaryArtifact {
        source: "link/bin/tool".to_string(),
        target: Some("$HOMEBREW_PREFIX/bin/tool".to_string()),
    };

    stage_binary(&stage, &caskroom, &cask, &[], &binary)?;

    let staged = caskroom.join("bin/tool");
    assert!(
        !staged.is_symlink(),
        "stage content must be copied, not linked"
    );
    assert_eq!(mise_util::file::read_to_string(&staged)?, "tool");
    Ok(())
}

#[cfg(unix)]
#[test]
fn stages_absolute_binary_source_from_pkg_install() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let stage = tmp.path().join("stage");
    file::create_dir_all(&stage)?;
    let pkg_binary = tmp
        .path()
        .join("Library/Application Support/org.pqrs/Karabiner-Elements/bin/karabiner_cli");
    if let Some(parent) = pkg_binary.parent() {
        file::create_dir_all(parent)?;
    }
    mise_util::file::write(&pkg_binary, "pkg binary")?;
    let caskroom = caskroom_version_dir(CaskManager::BrewCask, "karabiner-elements", "16.1.0");
    file::create_dir_all(&caskroom)?;
    let cask = test_cask("karabiner-elements", "16.1.0");
    let binary = BinaryArtifact {
        source: pkg_binary.to_string_lossy().to_string(),
        target: Some("$HOMEBREW_PREFIX/bin/karabiner_cli".to_string()),
    };

    stage_binary(&stage, &caskroom, &cask, &[], &binary)?;
    link_binary(&caskroom, Path::new("/Applications"), &binary)?;

    let staged = caskroom.join("bin/karabiner_cli");
    assert_eq!(std::fs::read_link(&staged)?, pkg_binary);
    let target = binary.target_path(Path::new("/Applications"))?;
    assert_eq!(std::fs::read_link(&target)?, staged);
    assert_eq!(mise_util::file::read_to_string(&target)?, "pkg binary");
    Ok(())
}

#[cfg(unix)]
#[test]
fn reports_missing_target_for_dangling_staged_binary_symlink() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let stage = tmp.path().join("stage");
    file::create_dir_all(&stage)?;
    let pkg_binary = tmp
        .path()
        .join("Library/Application Support/org.pqrs/Karabiner-Elements/bin/karabiner_cli");
    if let Some(parent) = pkg_binary.parent() {
        file::create_dir_all(parent)?;
    }
    mise_util::file::write(&pkg_binary, "pkg binary")?;
    let caskroom = caskroom_version_dir(CaskManager::BrewCask, "karabiner-elements", "16.1.0");
    file::create_dir_all(&caskroom)?;
    let cask = test_cask("karabiner-elements", "16.1.0");
    let binary = BinaryArtifact {
        source: pkg_binary.to_string_lossy().to_string(),
        target: Some("$HOMEBREW_PREFIX/bin/karabiner_cli".to_string()),
    };

    stage_binary(&stage, &caskroom, &cask, &[], &binary)?;
    file::remove_file(&pkg_binary)?;
    let err = link_binary(&caskroom, Path::new("/Applications"), &binary)
        .unwrap_err()
        .to_string();

    assert!(err.contains("was staged but symlink target"));
    assert!(err.contains(&pkg_binary.to_string_lossy().to_string()));
    Ok(())
}

#[test]
fn cask_appdir_uses_prefix_for_prefix_targeted_apps() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let app = AppArtifact {
        source: "Example.app".to_string(),
        target: Some("$HOMEBREW_PREFIX/Applications/Example.app".to_string()),
    };

    assert_eq!(cask_appdir(&[app])?, tmp.path().join("Applications"));
    Ok(())
}

#[test]
fn nested_app_source_defaults_to_validated_bundle_basename() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    for source in [
        "Example.app",
        "nested/Example.app",
        "nested/deeper/Example.app",
    ] {
        let app = AppArtifact {
            source: source.into(),
            target: None,
        };
        assert_eq!(app.target_name()?, "Example.app");
        let artifacts = CaskArtifacts {
            apps: vec![app],
            ..Default::default()
        };
        assert_eq!(
            artifacts.app_target_paths()?,
            [target_app_dir()?.join("Example.app")]
        );
    }
    for target in ["Renamed.app", "$HOMEBREW_PREFIX/Applications/Renamed.app"] {
        let app = AppArtifact {
            source: "nested/Example.app".into(),
            target: Some(target.into()),
        };
        assert_eq!(app.target_name()?, target);
    }
    for source in [
        "",
        ".",
        "..",
        "/tmp/Example.app",
        "../Example.app",
        "nested/../Example.app",
        "Example.app/",
        "nested/",
        "Example\0.app",
        "nested\\Example.app",
        "__MACOSX/Example.app",
    ] {
        let app = AppArtifact {
            source: source.into(),
            target: None,
        };
        assert!(app.target_name().is_err(), "accepted {source:?}");
    }
    Ok(())
}

#[test]
fn nested_app_sources_reject_duplicate_targets() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let appdir = tmp.path().canonicalize()?.join("Applications");
    let mut guard = EnvVarGuard::new();
    guard.set(APP_DIR_ENV, &appdir);
    let mut cask = test_cask("example", "1.0.0");
    for second in [
        serde_json::json!({"app": ["two/Example.app"]}),
        serde_json::json!({"app": ["two/Other.app", {"target": "Example.app"}]}),
        serde_json::json!({"app": ["two/Other.app", {"target": appdir.join("Example.app")}]}),
        // Distinct application paths still share a Caskroom bundle basename.
        serde_json::json!({"app": ["two/Other.app", {"target": appdir.join("subdir/Example.app")}]}),
    ] {
        cask.artifacts = vec![serde_json::json!({"app": ["one/Example.app"]}), second];
        let error = cask_artifacts(&cask)?
            .app_target_paths()
            .unwrap_err()
            .to_string();
        assert!(error.contains("duplicate app target"), "{error}");
        assert!(error.contains("Example.app"), "{error}");
    }
    cask.artifacts[1] = serde_json::json!({"app": ["two/Example.app", {"target": "Renamed.app"}]});
    assert_eq!(
        cask_artifacts(&cask)?.app_target_paths()?,
        [appdir.join("Example.app"), appdir.join("Renamed.app")]
    );
    assert!(!appdir.exists());
    Ok(())
}

#[test]
fn app_sources_reject_case_only_target_collisions() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let appdir = tmp.path().canonicalize()?.join("Applications");
    let mut guard = EnvVarGuard::new();
    guard.set(APP_DIR_ENV, &appdir);
    let mut cask = test_cask("example", "1.0.0");
    for second in [
        serde_json::json!({"app": ["two/example.app"]}),
        serde_json::json!({"app": ["two/Other.app", {"target": "example.app"}]}),
        serde_json::json!({"app": ["two/Other.app", {"target": appdir.join("example.app")}]}),
        // Different app directories still collide in the shared Caskroom.
        serde_json::json!({"app": ["two/Other.app", {"target": appdir.join("subdir/example.app")}]}),
    ] {
        cask.artifacts = vec![serde_json::json!({"app": ["one/Example.app"]}), second];
        let error = cask_artifacts(&cask)?
            .app_target_paths()
            .unwrap_err()
            .to_string();
        assert!(error.contains("duplicate app target"), "{error}");
        assert!(error.contains("example.app"), "{error}");
    }
    assert!(!appdir.exists());
    Ok(())
}

#[test]
fn app_sources_reject_unicode_equivalent_target_collisions() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let appdir = tmp.path().canonicalize()?.join("Applications");
    let mut guard = EnvVarGuard::new();
    guard.set(APP_DIR_ENV, &appdir);
    let mut cask = test_cask("example", "1.0.0");
    for (first, second) in [
        ("Caf\u{e9}.app", "Cafe\u{301}.app"),
        ("Cafe\u{301}.app", "Caf\u{e9}.app"),
        ("CAF\u{c9}.app", "cafe\u{301}.app"),
        ("\u{ac00}.app", "\u{1100}\u{1161}.app"),
        // Case folding equates these names; lowercasing does not.
        ("ϐ.app", "β.app"),
        ("β.app", "ϐ.app"),
        ("ς.app", "σ.app"),
        ("Straße.app", "STRASSE.app"),
        // Normalize before folding so the accent precedes ypogegrammeni
        // before the latter folds from a combining mark to a letter.
        ("\u{3b1}\u{345}\u{301}.app", "\u{3ac}\u{3b9}.app"),
    ] {
        for artifact in [
            serde_json::json!({"app": [format!("two/{second}")]}),
            serde_json::json!({"app": ["two/Other.app", {"target": second}]}),
            serde_json::json!({"app": ["two/Other.app", {"target": appdir.join(second)}]}),
            // Different app directories still collide in the shared Caskroom.
            serde_json::json!({"app": ["two/Other.app", {"target": appdir.join("subdir").join(second)}]}),
        ] {
            cask.artifacts = vec![
                serde_json::json!({"app": [format!("one/{first}")]}),
                artifact,
            ];
            let error = cask_artifacts(&cask)?
                .app_target_paths()
                .unwrap_err()
                .to_string();
            assert!(error.contains("duplicate app target"), "{error}");
            assert!(error.contains(second), "{error}");
        }
    }
    // Preserve original spelling and do not strip accents from distinct names.
    cask.artifacts = vec![
        serde_json::json!({"app": ["one/Cafe\u{301}.app"]}),
        serde_json::json!({"app": ["two/Cafe.app"]}),
    ];
    assert_eq!(
        cask_artifacts(&cask)?.app_target_paths()?,
        [appdir.join("Cafe\u{301}.app"), appdir.join("Cafe.app")]
    );
    assert!(!appdir.exists());
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn nested_app_source_installs_under_bundle_basename() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = trusted_tempdir()?;
    let root = tmp.path().canonicalize()?;
    let appdir = root.join("Applications");
    let mut guard = EnvVarGuard::new();
    guard.set(APP_DIR_ENV, &appdir);
    let stage = root.join("stage");
    let caskroom = root.join("Caskroom/example/1.0.0");
    let source = "nested/Example.app";
    file::create_dir_all(stage.join(source).join("Contents"))?;
    file::write(stage.join(source).join("Contents/payload"), "example")?;
    let app = AppArtifact {
        source: source.into(),
        target: None,
    };

    assert_eq!(
        install_app(
            &stage,
            &caskroom,
            &app,
            AppInstallOptions {
                suggest_adopt: false,
                manager: CaskManager::BrewCask,
                require_unowned: false,
                keep_caskroom_copy: true,
                adopt: false,
                verify_adopt: false,
                defer_if_running: false
            }
        )?,
        AppInstall::Installed {
            metadata_only: false
        }
    );
    for bundle in [appdir.join("Example.app"), caskroom.join("Example.app")] {
        assert_eq!(
            file::read_to_string(bundle.join("Contents/payload"))?,
            "example"
        );
    }
    assert!(!appdir.join("nested").exists());
    assert!(!caskroom.join("nested").exists());
    Ok(())
}

#[test]
fn app_target_path_defaults_to_applications() -> Result<()> {
    let _lock = ENV_LOCK.lock().unwrap();
    let mut _guard = EnvVarGuard::new();
    _guard.remove(APP_DIR_ENV);
    assert_eq!(
        app_target_path("Firefox.app")?,
        PathBuf::from("/Applications/Firefox.app")
    );
    Ok(())
}

#[test]
fn parse_app_artifact_target_without_slash_is_preserved() {
    // The Homebrew API commonly renders `app` targets as a bare bundle
    // name. Parsing must keep it verbatim and must not consult the override.
    let _lock = ENV_LOCK.lock().unwrap();
    let mut _guard = EnvVarGuard::new();
    _guard.set(APP_DIR_ENV, "/tmp/should-not-be-used");
    let value: Value =
        serde_json::json!({"app": ["Firefox.app", {"target": "Firefox Nightly.app"}]});
    assert_eq!(
        parse_app_artifact(&value),
        Some(AppArtifact {
            source: "Firefox.app".to_string(),
            target: Some("Firefox Nightly.app".to_string()),
        })
    );
}

#[test]
fn parse_app_artifact_preserves_prefix_target() {
    // A `$HOMEBREW_PREFIX`-anchored target must survive parsing so that
    // `cask_appdir`/`app_target_path` can route it into the prefix.
    let _lock = ENV_LOCK.lock().unwrap();
    let mut _guard = EnvVarGuard::new();
    _guard.set(APP_DIR_ENV, "/tmp/should-not-be-used");
    let value: Value = serde_json::json!({
        "app": ["Example.app", {"target": "$HOMEBREW_PREFIX/Applications/Example.app"}]
    });
    assert_eq!(
        parse_app_artifact(&value),
        Some(AppArtifact {
            source: "Example.app".to_string(),
            target: Some("$HOMEBREW_PREFIX/Applications/Example.app".to_string()),
        })
    );
}

#[test]
fn app_target_path_honours_appdir_override() -> Result<()> {
    let _lock = ENV_LOCK.lock().unwrap();
    let tmp = tempfile::tempdir()?;
    // target_app_dir canonicalizes the override, so compare against the
    // resolved base (macOS tempdirs live under the `/var` symlink).
    let base = tmp.path().canonicalize()?;
    let mut _guard = EnvVarGuard::new();
    _guard.set(APP_DIR_ENV, &base);
    assert_eq!(app_target_path("Firefox.app")?, base.join("Firefox.app"));
    Ok(())
}

#[test]
fn app_target_path_accepts_absolute_target_under_override() -> Result<()> {
    let _lock = ENV_LOCK.lock().unwrap();
    let tmp = tempfile::tempdir()?;
    let base = tmp.path().canonicalize()?;
    let mut _guard = EnvVarGuard::new();
    _guard.set(APP_DIR_ENV, &base);
    let target = base.join("Firefox.app");
    assert_eq!(app_target_path(&target.to_string_lossy())?, target);
    Ok(())
}

#[test]
fn app_target_path_relocates_default_applications_target() -> Result<()> {
    // The Homebrew API frequently hardcodes an absolute
    // `/Applications/Foo.app` target (e.g. the firefox cask). With an
    // override configured this must be relocated into it.
    let _lock = ENV_LOCK.lock().unwrap();
    let tmp = tempfile::tempdir()?;
    let base = tmp.path().canonicalize()?;
    let mut _guard = EnvVarGuard::new();
    _guard.set(APP_DIR_ENV, &base);
    assert_eq!(
        app_target_path("/Applications/Firefox.app")?,
        base.join("Firefox.app")
    );
    Ok(())
}

#[test]
fn app_target_path_relocation_preserves_subdirectories() -> Result<()> {
    let _lock = ENV_LOCK.lock().unwrap();
    let tmp = tempfile::tempdir()?;
    let base = tmp.path().canonicalize()?;
    let mut _guard = EnvVarGuard::new();
    _guard.set(APP_DIR_ENV, &base);
    assert_eq!(
        app_target_path("/Applications/JetBrains/IDEA.app")?,
        base.join("JetBrains/IDEA.app")
    );
    Ok(())
}

#[test]
fn app_target_path_defaults_keep_absolute_applications_target() -> Result<()> {
    // Without an override, an absolute `/Applications` target is accepted
    // as-is (no relocation).
    let _lock = ENV_LOCK.lock().unwrap();
    let mut _guard = EnvVarGuard::new();
    _guard.remove(APP_DIR_ENV);
    assert_eq!(
        app_target_path("/Applications/Firefox.app")?,
        PathBuf::from("/Applications/Firefox.app")
    );
    Ok(())
}

#[test]
fn app_target_path_rejects_target_outside_override() -> Result<()> {
    let _lock = ENV_LOCK.lock().unwrap();
    let tmp = tempfile::tempdir()?;
    let base = tmp.path().canonicalize()?;
    let mut _guard = EnvVarGuard::new();
    _guard.set(APP_DIR_ENV, &base);
    let err = app_target_path("/Users/someone/Evil.app")
        .unwrap_err()
        .to_string();
    assert!(err.contains(&base.to_string_lossy().to_string()), "{err}");
    assert!(!err.contains("/Applications"), "{err}");
    Ok(())
}

#[test]
fn cask_appdir_uses_override() -> Result<()> {
    let _lock = ENV_LOCK.lock().unwrap();
    let tmp = tempfile::tempdir()?;
    let base = tmp.path().canonicalize()?;
    let _prefix = BrewPrefixGuard::set(&base.join("prefix"));
    let appdir = base.join("appdir");
    let mut _guard = EnvVarGuard::new();
    _guard.set(APP_DIR_ENV, &appdir);
    let app = AppArtifact {
        source: "Example.app".to_string(),
        target: None,
    };
    assert_eq!(cask_appdir(&[app])?, appdir);
    Ok(())
}

#[test]
fn command_wrapper_target_path_uses_override() -> Result<()> {
    let _lock = ENV_LOCK.lock().unwrap();
    let tmp = tempfile::tempdir()?;
    let base = tmp.path().canonicalize()?;
    let appdir = base.join("appdir");
    let mut _guard = EnvVarGuard::new();
    _guard.set(APP_DIR_ENV, &appdir);
    // Only `$APPDIR`-anchored targets resolve into the appdir; a bare name
    // lands under the prefix's bin, so anchor the target to exercise the
    // override path.
    let wrapper = CommandWrapperArtifact {
        name: "gimp".to_string(),
        target: Some("$APPDIR/GIMP.app/Contents/MacOS/gimp".to_string()),
        content: None,
        executable: None,
        args: Vec::new(),
        env: BTreeMap::new(),
    };
    assert_eq!(
        wrapper.target_path()?,
        appdir.join("GIMP.app/Contents/MacOS/gimp"),
    );
    Ok(())
}

#[test]
fn allowed_appdir_roots_has_no_duplicates() -> Result<()> {
    let _lock = ENV_LOCK.lock().unwrap();
    let tmp = tempfile::tempdir()?;
    let base = tmp.path().canonicalize()?;
    let _prefix = BrewPrefixGuard::set(&base.join("prefix"));

    let mut _guard = EnvVarGuard::new();
    _guard.remove(APP_DIR_ENV);
    let roots = allowed_appdir_roots()?;
    let unique: BTreeSet<_> = roots.iter().collect();
    assert_eq!(unique.len(), roots.len(), "{roots:?}");
    assert!(roots.contains(&PathBuf::from("/Applications")));

    let appdir = base.join("appdir");
    _guard.set(APP_DIR_ENV, &appdir);
    let roots = allowed_appdir_roots()?;
    let unique: BTreeSet<_> = roots.iter().collect();
    assert_eq!(unique.len(), roots.len(), "{roots:?}");
    assert!(roots.contains(&appdir));
    Ok(())
}

#[test]
fn binary_target_path_accepts_override_appdir() -> Result<()> {
    let _lock = ENV_LOCK.lock().unwrap();
    let tmp = tempfile::tempdir()?;
    let base = tmp.path().canonicalize()?;
    let appdir = base.join("appdir");
    let mut _guard = EnvVarGuard::new();
    _guard.set(APP_DIR_ENV, &appdir);
    assert_eq!(
        binary_target_path("$APPDIR/Foo.app/Contents/MacOS/foo", &appdir)?,
        appdir.join("Foo.app/Contents/MacOS/foo"),
    );
    Ok(())
}

#[test]
fn ensure_trusted_appdir_refuses_world_writable_ancestor() -> Result<()> {
    // Regression guard for the CI failure: a world-writable ancestor (as
    // `/tmp` is, mode 1777) must be refused, because any local user could
    // substitute components beneath it. Real application directories are
    // never world-writable.
    let tmp = trusted_tempdir()?;
    let base = tmp.path().canonicalize()?;
    let shared = base.join("shared");
    file::create_dir_all(&shared)?;
    let mode = std::fs::Permissions::from_mode(0o1777);
    std::fs::set_permissions(&shared, mode)?;
    let err = match ensure_trusted_appdir(&shared.join("Applications")) {
        Ok(_) => panic!("expected world-writable ancestor to be refused"),
        Err(err) => err.to_string(),
    };
    assert!(err.contains("untrusted directory"), "{err}");
    Ok(())
}

#[test]
fn ensure_trusted_appdir_creates_missing_tail() -> Result<()> {
    let tmp = trusted_tempdir()?;
    let base = tmp.path().canonicalize()?;
    let appdir = base.join("Applications");
    ensure_trusted_appdir(&appdir)?;
    assert!(appdir.symlink_metadata()?.file_type().is_dir());
    // Idempotent when the directory already exists.
    ensure_trusted_appdir(&appdir)?;
    Ok(())
}

#[test]
fn ensure_trusted_appdir_rejects_symlinked_tail() -> Result<()> {
    // Simulate a symlink planted on the not-yet-existing appdir tail
    // between validation and mutation: it must be rejected, not followed.
    let tmp = trusted_tempdir()?;
    let base = tmp.path().canonicalize()?;
    let elsewhere = base.join("elsewhere");
    file::create_dir_all(&elsewhere)?;
    let appdir = base.join("Applications");
    std::os::unix::fs::symlink(&elsewhere, &appdir)?;
    let err = match ensure_trusted_appdir(&appdir) {
        Ok(_) => panic!("expected symlinked appdir tail to be rejected"),
        Err(err) => err.to_string(),
    };
    // Must fail because the tail is a symlink, not because an ancestor was
    // untrusted (which is a different guard).
    assert!(err.contains("cannot open operation directory"), "{err}");
    assert!(!err.contains("untrusted directory"), "{err}");
    Ok(())
}

#[test]
fn ensure_trusted_appdir_stays_bound_after_same_uid_replacement() -> Result<()> {
    // The reviewer's scenario: after validation, a same-uid process swaps
    // the accepted appdir for a different directory (or symlink). Because
    // the descriptor is retained and mutations are addressed through it,
    // writes still land in the originally validated directory.
    let tmp = trusted_tempdir()?;
    let base = tmp.path().canonicalize()?;
    let appdir = base.join("Applications");
    let parent = ensure_trusted_appdir(&appdir)?;

    // Swap the validated directory aside and put an attacker-controlled
    // path in its place.
    let stashed = base.join("stashed");
    std::fs::rename(&appdir, &stashed)?;
    let attacker = base.join("attacker");
    file::create_dir_all(&attacker)?;
    std::os::unix::fs::symlink(&attacker, &appdir)?;

    // Writing through the bound descriptor path must reach the original
    // directory (now at `stashed`), never the attacker's directory.
    let bound = parent.path()?;
    mise_util::file::write(bound.join("canary"), "bound")?;
    assert!(stashed.join("canary").is_file());
    assert!(!attacker.join("canary").exists());
    Ok(())
}

#[cfg(unix)]
#[test]
fn discard_read_only_app_stage_without_following_symlinks() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir()?;
    let stage = tmp.path().join("stage");
    let nested = stage.join("Example.app/Contents");
    file::create_dir_all(&nested)?;
    std::fs::write(nested.join("helper"), "")?;
    let outside = tmp.path().join("outside");
    file::create_dir_all(&outside)?;
    std::os::unix::fs::symlink(&outside, nested.join("link"))?;
    for path in [&nested, &stage.join("Example.app"), &outside] {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o555))?;
    }
    remove_app_stage_at(
        std::fs::File::open(tmp.path())?,
        std::ffi::OsStr::new("stage"),
    )?;
    assert!(!stage.exists());
    assert_eq!(outside.metadata()?.permissions().mode() & 0o777, 0o555);
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn cask_app_allows_recursive_quarantine_removal_on_read_only_files() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let tmp = trusted_tempdir()?;
    let base = tmp.path().canonicalize()?;
    let parent = ensure_trusted_appdir(&base.join("Applications"))?;
    let source = base.join("payload");
    file::create_dir_all(source.join("Contents"))?;
    let helper = source.join("Contents/helper");
    let outside = base.join("outside");
    for path in [&helper, &outside] {
        std::fs::write(path, "")?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o555))?;
    }
    std::os::unix::fs::symlink(&outside, source.join("link"))?;

    ditto_into(
        &source,
        &parent.fd,
        std::ffi::OsStr::new("Copied.app"),
        CaskManager::BrewCask,
    )?;
    let mode = |path: &Path| -> Result<u32> { Ok(path.metadata()?.permissions().mode() & 0o777) };
    assert_eq!(mode(&outside)?, 0o555);
    assert_eq!(mode(&helper)?, 0o555);
    let copied = base.join("Applications/Copied.app");
    // xattr itself follows symlinks. Only test removal inside the copied bundle.
    std::fs::remove_file(copied.join("link"))?;
    assert!(
        std::process::Command::new("/usr/bin/xattr")
            .args(["-dr", "com.apple.quarantine"])
            .arg(&copied)
            .status()?
            .success()
    );
    assert_eq!(mode(&copied.join("Contents/helper"))?, 0o755);
    Ok(())
}

// `ditto` only exists on macOS, and app artifacts are macOS-only in
// practice (Linux cask support is font-only).
#[cfg(target_os = "macos")]
#[test]
fn ditto_into_stays_bound_after_directory_replacement() -> Result<()> {
    // Bind the appdir, then have a same-uid replacement swap the directory
    // pathname for an attacker-controlled one. The fd-bound copy must still
    // land in the originally validated directory.
    let tmp = trusted_tempdir()?;
    let base = tmp.path().canonicalize()?;
    let appdir = base.join("Applications");
    let parent = ensure_trusted_appdir(&appdir)?;

    let source = base.join("payload");
    file::create_dir_all(&source)?;
    mise_util::file::write(source.join("marker"), "payload")?;

    let stashed = base.join("stashed");
    std::fs::rename(&appdir, &stashed)?;
    let attacker = base.join("attacker");
    file::create_dir_all(&attacker)?;
    std::os::unix::fs::symlink(&attacker, &appdir)?;

    ditto_into(
        &source,
        &parent.fd,
        std::ffi::OsStr::new("Copied.app"),
        CaskManager::BrewCask,
    )?;
    assert!(stashed.join("Copied.app/marker").is_file());
    assert!(!attacker.join("Copied.app").exists());
    Ok(())
}

#[test]
fn ensure_trusted_appdir_walks_from_unreplaceable_root() -> Result<()> {
    // The appdir is never re-opened via a scanned ancestor pathname: the
    // walk starts at `/` and descends only through verified descriptors.
    // Swapping an intermediate component for another same-uid-owned real
    // directory before the call therefore cannot be reached through a
    // previously-resolved root, and a symlink swap is rejected outright.
    let tmp = trusted_tempdir()?;
    let base = tmp.path().canonicalize()?;
    let middle = base.join("middle");
    file::create_dir_all(&middle)?;
    let appdir = middle.join("Applications");
    let parent = ensure_trusted_appdir(&appdir)?;
    assert!(appdir.symlink_metadata()?.file_type().is_dir());

    // Replace the intermediate component with a same-uid symlink: the next
    // walk must refuse it rather than following it.
    let attacker = base.join("attacker");
    file::create_dir_all(&attacker)?;
    std::fs::remove_dir_all(&middle)?;
    std::os::unix::fs::symlink(&attacker, &middle)?;
    assert!(ensure_trusted_appdir(&appdir).is_err());
    // Nothing was created inside the attacker's directory.
    assert!(!attacker.join("Applications").exists());
    drop(parent);
    Ok(())
}

#[test]
fn ditto_into_rejects_preplanted_symlink_destination() -> Result<()> {
    // A same-uid process creates the predictable temporary name as a
    // symlink before the copy. The copy must fail closed rather than follow
    // it, so nothing is written outside the verified directory.
    let tmp = trusted_tempdir()?;
    let base = tmp.path().canonicalize()?;
    let appdir = base.join("Applications");
    let parent = ensure_trusted_appdir(&appdir)?;

    let source = base.join("payload");
    file::create_dir_all(&source)?;
    mise_util::file::write(source.join("marker"), "payload")?;

    let attacker = base.join("attacker");
    file::create_dir_all(&attacker)?;
    let tmp_name = std::ffi::OsStr::new("Foo.mise-tmp-abc");
    std::os::unix::fs::symlink(&attacker, appdir.join(tmp_name))?;

    // Fails at `mkdirat` (EEXIST) before `ditto` is ever spawned, so this
    // holds on platforms without `ditto` too.
    let err = match ditto_into(&source, &parent.fd, tmp_name, CaskManager::BrewCask) {
        Ok(()) => panic!("expected pre-planted symlink destination to be refused"),
        Err(err) => err.to_string(),
    };
    assert!(err.contains("cannot create staging directory"), "{err}");
    assert!(!attacker.join("marker").exists());
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn repair_app_permissions_does_not_traverse_bundle_symlinks() -> Result<()> {
    // A cask bundle may contain a symlink pointing outside the application
    // directory. The recursive flag/permission repair must not follow it and
    // change the referent.
    let tmp = trusted_tempdir()?;
    let base = tmp.path().canonicalize()?;
    let appdir = base.join("Applications");
    let parent = ensure_trusted_appdir(&appdir)?;

    let outside = base.join("outside.txt");
    mise_util::file::write(&outside, "keep")?;
    let status = std::process::Command::new("/bin/chmod")
        .args(["644"])
        .arg(&outside)
        .status()?;
    assert!(status.success());

    let bundle = appdir.join("Victim.app");
    file::create_dir_all(&bundle)?;
    std::os::unix::fs::symlink(&outside, bundle.join("link"))?;

    repair_app_permissions_at(&parent, std::ffi::OsStr::new("Victim.app"));

    // The referent keeps its mode and gains no flags.
    let mode = std::process::Command::new("/usr/bin/stat")
        .args(["-f", "%Sp"])
        .arg(&outside)
        .output()?;
    let mode = String::from_utf8_lossy(&mode.stdout).trim().to_string();
    assert_eq!(mode, "-rw-r--r--", "referent mode changed: {mode}");
    let flags = std::process::Command::new("/usr/bin/stat")
        .args(["-f", "%Sf"])
        .arg(&outside)
        .output()?;
    let flags = String::from_utf8_lossy(&flags.stdout).trim().to_string();
    assert!(
        flags.is_empty() || flags == "-",
        "referent flags set: {flags}"
    );
    assert_eq!(mise_util::file::read_to_string(&outside)?, "keep");
    Ok(())
}

#[test]
fn empty_appdir_override_falls_back_to_applications() -> Result<()> {
    let _lock = ENV_LOCK.lock().unwrap();
    let mut _guard = EnvVarGuard::new();
    _guard.set(APP_DIR_ENV, "");
    assert_eq!(
        app_target_path("Firefox.app")?,
        PathBuf::from("/Applications/Firefox.app")
    );
    assert!(app_target_path("/etc/passwd").is_err());
    Ok(())
}

#[test]
fn relative_appdir_override_is_rejected() -> Result<()> {
    let _lock = ENV_LOCK.lock().unwrap();
    let mut _guard = EnvVarGuard::new();
    _guard.set(APP_DIR_ENV, "relative/apps");
    assert!(app_target_path("Firefox.app").is_err());
    Ok(())
}

#[test]
fn appdir_override_with_parent_dir_is_rejected() -> Result<()> {
    let _lock = ENV_LOCK.lock().unwrap();
    let mut _guard = EnvVarGuard::new();
    _guard.set(APP_DIR_ENV, "/Applications/../etc");
    assert!(app_target_path("Firefox.app").is_err());
    Ok(())
}

#[test]
fn appdir_override_root_alias_is_rejected() -> Result<()> {
    // Alternate spellings of the filesystem root must not become the
    // containment boundary.
    let _lock = ENV_LOCK.lock().unwrap();
    for alias in ["/.", "//", "/./."] {
        let mut _guard = EnvVarGuard::new();
        _guard.set(APP_DIR_ENV, alias);
        assert!(
            app_target_path("Firefox.app").is_err(),
            "expected {alias} to be rejected"
        );
    }
    Ok(())
}

#[test]
fn appdir_override_with_symlink_to_root_is_rejected() -> Result<()> {
    let _lock = ENV_LOCK.lock().unwrap();
    let tmp = tempfile::tempdir()?;
    // An override that resolves to the filesystem root would make `/` the
    // containment boundary for privileged mutations, so it must be
    // rejected — including when reached through a symlink.
    let link = tmp.path().join("link-to-root");
    std::os::unix::fs::symlink("/", &link)?;
    let mut _guard = EnvVarGuard::new();
    _guard.set(APP_DIR_ENV, &link);
    let err = app_target_path("Firefox.app").unwrap_err().to_string();
    assert!(
        err.contains("must not resolve to the filesystem root"),
        "{err}"
    );
    Ok(())
}

#[test]
fn appdir_override_with_benign_symlink_is_resolved() -> Result<()> {
    let _lock = ENV_LOCK.lock().unwrap();
    let tmp = tempfile::tempdir()?;
    // A symlink whose target is an ordinary directory (not root) is
    // accepted, but the boundary is the resolved real path so privileged
    // mutations cannot be redirected through the link.
    let real = tmp.path().join("real");
    file::create_dir_all(&real)?;
    let real = real.canonicalize()?;
    let link = tmp.path().join("link");
    std::os::unix::fs::symlink(&real, &link)?;
    let mut _guard = EnvVarGuard::new();
    _guard.set(APP_DIR_ENV, &link);
    assert_eq!(app_target_path("Firefox.app")?, real.join("Firefox.app"));
    Ok(())
}

#[test]
fn package_appdir_expands_home_and_uses_the_same_path_validation() -> Result<()> {
    assert_eq!(
        package_app_dir("~/Applications")?,
        mise_util::env::HOME.join("Applications")
    );
    for invalid in ["relative/Applications", "/Applications/../etc", "/"] {
        assert!(
            package_app_dir(invalid).is_err(),
            "expected {invalid} to be rejected"
        );
    }
    Ok(())
}

#[test]
fn package_appdir_takes_precedence_over_the_global_appdir() -> Result<()> {
    let _lock = ENV_LOCK.lock().unwrap();
    let tmp = tempfile::tempdir()?;
    let global = tmp.path().join("global");
    let package = tmp.path().join("package");
    let mut guard = EnvVarGuard::new();
    guard.set(APP_DIR_ENV, &global);

    let mut cask = test_cask("example", "1.0.0");
    cask.appdir = Some(package.clone());
    assert_eq!(
        cask_app_target_path(&cask, "/Applications/Example.app")?,
        package.join("Example.app")
    );
    Ok(())
}

#[test]
fn package_appdir_applies_to_appdir_binary_artifacts() -> Result<()> {
    let _lock = ENV_LOCK.lock().unwrap();
    let tmp = tempfile::tempdir()?;
    let package = tmp.path().join("package");
    let mut guard = EnvVarGuard::new();
    guard.set(APP_DIR_ENV, "relative");
    let mut cask = test_cask("example", "1.0.0");
    cask.appdir = Some(package.clone());

    assert_eq!(
        cask_binary_target_path(
            &cask,
            "$APPDIR/Example.app/Contents/MacOS/example",
            &package
        )?,
        package.join("Example.app/Contents/MacOS/example")
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn appdir_upgrade_removes_the_unchanged_previously_owned_app() -> Result<()> {
    let _lock = ENV_LOCK.lock().unwrap();
    let tmp = trusted_tempdir()?;
    let root = tmp.path().canonicalize()?;
    let _guard = BrewPrefixGuard::set(&root);
    let cask = test_cask("example", "2.0.0");
    let old_target = root.join("old/Example.app");
    file::create_dir_all(old_target.join("Contents"))?;
    file::write(old_target.join("Contents/version"), "1.0.0")?;
    let receipt = CaskReceipt {
        schema_version: 3,
        version: "1.0.0".to_string(),
        auto_updates: false,
        metadata_only_apps: Vec::new(),
        apps: vec![old_target.clone()],
        binaries: Vec::new(),
        fonts: Vec::new(),
        completions: Vec::new(),
        flight_directories: Vec::new(),
        generic: Vec::new(),
        pkg_ids: Vec::new(),
        targets: vec![CaskTargetRecord {
            path: old_target.clone(),
            fingerprint: cask_target_fingerprint(&old_target)?,
            uninstall: None,
        }],
        prune_safe: true,
        prune_blocker: None,
        zap: None,
        official_tap: None,
    };

    remove_obsolete_app_targets(&cask, Some(&receipt), &[root.join("new/Example.app")]);

    assert!(!old_target.exists());
    Ok(())
}

#[cfg(unix)]
#[test]
fn appdir_upgrade_keeps_a_previously_owned_app_that_changed() -> Result<()> {
    let _lock = ENV_LOCK.lock().unwrap();
    let tmp = trusted_tempdir()?;
    let root = tmp.path().canonicalize()?;
    let _guard = BrewPrefixGuard::set(&root);
    let cask = test_cask("example", "2.0.0");
    let old_target = root.join("old/Example.app");
    file::create_dir_all(old_target.join("Contents"))?;
    file::write(old_target.join("Contents/version"), "1.0.0")?;
    let receipt = CaskReceipt {
        schema_version: 3,
        version: "1.0.0".to_string(),
        auto_updates: false,
        metadata_only_apps: Vec::new(),
        apps: vec![old_target.clone()],
        binaries: Vec::new(),
        fonts: Vec::new(),
        completions: Vec::new(),
        flight_directories: Vec::new(),
        generic: Vec::new(),
        pkg_ids: Vec::new(),
        targets: vec![CaskTargetRecord {
            path: old_target.clone(),
            fingerprint: cask_target_fingerprint(&old_target)?,
            uninstall: None,
        }],
        prune_safe: true,
        prune_blocker: None,
        zap: None,
        official_tap: None,
    };
    file::write(old_target.join("Contents/version"), "changed")?;

    remove_obsolete_app_targets(&cask, Some(&receipt), &[root.join("new/Example.app")]);

    assert!(old_target.exists());
    Ok(())
}

#[cfg(unix)]
#[test]
fn appdir_upgrade_keeps_an_app_now_claimed_by_another_cask() -> Result<()> {
    let _lock = ENV_LOCK.lock().unwrap();
    let tmp = trusted_tempdir()?;
    let root = tmp.path().canonicalize()?;
    let _guard = BrewPrefixGuard::set(&root);
    let cask = test_cask("original", "2.0.0");
    let old_target = root.join("old/Example.app");
    file::create_dir_all(old_target.join("Contents"))?;
    file::write(old_target.join("Contents/version"), "1.0.0")?;
    let receipt = CaskReceipt {
        schema_version: 3,
        version: "1.0.0".to_string(),
        auto_updates: false,
        metadata_only_apps: Vec::new(),
        apps: vec![old_target.clone()],
        binaries: Vec::new(),
        fonts: Vec::new(),
        completions: Vec::new(),
        flight_directories: Vec::new(),
        generic: Vec::new(),
        pkg_ids: Vec::new(),
        targets: vec![CaskTargetRecord {
            path: old_target.clone(),
            fingerprint: cask_target_fingerprint(&old_target)?,
            uninstall: None,
        }],
        prune_safe: true,
        prune_blocker: None,
        zap: None,
        official_tap: None,
    };
    let other = caskroom_version_dir(CaskManager::BrewCask, "other", "1.0.0");
    file::create_dir_all(&other)?;
    let mut legacy_owner = receipt.clone();
    legacy_owner.targets.clear();
    file::write(
        other.join(".mise-cask.toml"),
        toml::to_string_pretty(&legacy_owner)?,
    )?;

    remove_obsolete_app_targets(&cask, Some(&receipt), &[root.join("new/Example.app")]);

    assert!(old_target.exists());
    Ok(())
}

#[test]
fn dependency_appdir_uses_its_own_package_setting() {
    let parent = PathBuf::from("/Applications");
    let dependency = PathBuf::from("/Users/example/Applications");
    let options = ManagerPackageOptions::BrewCask {
        adopt: BTreeSet::new(),
        appdirs: BTreeMap::from([("dependency".to_string(), dependency.clone())]),
        homebrew_metadata: false,
    };
    let request = PackageRequest {
        name: "dependency".to_string(),
        version: None,
        tap_url: None,
        desired: crate::PackageDesiredState::Present,
    };

    assert_eq!(
        cask_appdir_for_request(&request, &options, Some(&parent)),
        Some(dependency)
    );
}

#[cfg(unix)]
#[test]
fn failed_app_activation_preserves_caskroom_copy() -> Result<()> {
    let tmp = trusted_tempdir()?;
    let base = tmp.path().canonicalize()?;
    let appdir = base.join("Applications");
    let parent = ensure_trusted_appdir(&appdir)?;
    let target = appdir.join("Example.app");
    file::create_dir_all(&target)?;
    file::write(target.join("version"), "old")?;

    let caskroom_app = base.join("Caskroom/example/2.0.0/Example.app");
    file::create_dir_all(&caskroom_app)?;
    file::write(caskroom_app.join("version"), "staged")?;

    // The stage holds no staged bundle, so the swap has nothing to rename.
    let stage = create_stage_dir_at(&parent.fd, std::ffi::OsStr::new(".mise-tmp-test"))?;
    let result = activate_app_at(
        &parent,
        std::ffi::OsStr::new("Example.app"),
        &stage,
        std::ffi::OsStr::new("Example.mise-old-test"),
        &caskroom_app,
        &target,
        Replacement::Allow {
            suggest_adopt: false,
        },
    );

    assert!(result.is_err());
    assert!(!caskroom_app.symlink_metadata()?.file_type().is_symlink());
    assert_eq!(
        file::read_to_string(caskroom_app.join("version"))?,
        "staged"
    );
    assert_eq!(file::read_to_string(target.join("version"))?, "old");
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn upgrades_app_with_protected_existing_contents() -> Result<()> {
    let tmp = trusted_tempdir()?;
    // ensure_trusted_appdir walks the appdir with O_NOFOLLOW, so use a
    // canonical base (macOS tempdirs sit under the `/var` symlink).
    let base = tmp.path().canonicalize()?;
    let target = base.join("Docker.app");
    let protected_dir = target.join("Contents/Resources");
    file::create_dir_all(&protected_dir)?;
    mise_util::file::write(protected_dir.join("docker"), "old")?;
    let status = std::process::Command::new("/bin/chmod")
        .args(["+a", "everyone deny delete_child"])
        .arg(&protected_dir)
        .status()?;
    assert!(status.success());

    let tmp_target = base.join(".mise-tmp-test/Docker.app");
    file::create_dir_all(&tmp_target)?;
    mise_util::file::write(tmp_target.join("version"), "new")?;

    // swap_app_at addresses entries by name relative to the verified appdir
    // descriptor, so open the containing directory and use bare names.
    let parent = ensure_trusted_appdir(&base)?;
    let old_name = std::ffi::OsString::from("Docker.mise-old-test");
    let old_target = base.join(&old_name);
    let stage = open_dir_nofollow_at(&parent.fd, ".mise-tmp-test")?;
    let result = swap_app_at(
        &parent,
        std::ffi::OsStr::new("Docker.app"),
        &stage,
        &old_name,
        // This repro replaces an app it owns; the no-replace path is covered
        // by activation_refuses_an_app_that_appeared_during_staging.
        true,
    );

    // Remove the ACL so tempfile can clean up even when the repro fails.
    if old_target.exists() {
        let status = std::process::Command::new("/bin/chmod")
            .arg("-RN")
            .arg(&old_target)
            .status()?;
        assert!(status.success());
    }

    result?;
    assert_eq!(
        mise_util::file::read_to_string(target.join("version"))?,
        "new"
    );
    assert!(!old_target.exists());
    Ok(())
}

#[cfg(unix)]
#[test]
fn remove_obsolete_binary_links_removes_only_caskroom_symlinks() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let cask = test_cask("binary-only", "2.0.0");
    let old_caskroom = caskroom_version_dir(CaskManager::BrewCask, &cask.token, "1.0.0");
    file::create_dir_all(old_caskroom.join("bin"))?;
    mise_util::file::write(old_caskroom.join("bin/old"), "old")?;
    let old_target = tmp.path().join("bin/old");
    file::create_dir_all(old_target.parent().unwrap())?;
    file::make_symlink(&old_caskroom.join("bin/old"), &old_target)?;

    let external = tmp.path().join("external/outside");
    file::create_dir_all(external.parent().unwrap())?;
    mise_util::file::write(&external, "outside")?;
    let external_target = tmp.path().join("bin/outside");
    file::make_symlink(&external, &external_target)?;

    remove_obsolete_binary_links(
        &cask,
        &[old_target.clone(), external_target.clone()],
        &[tmp.path().join("bin/new")],
    )?;

    assert!(old_target.symlink_metadata().is_err());
    assert!(external_target.symlink_metadata().is_ok());
    Ok(())
}

/// An `$APPDIR` binary is two links: `<prefix>/bin` to the Caskroom, and the
/// Caskroom to the installed app. Only the first decides ownership.
#[cfg(unix)]
#[test]
fn remove_obsolete_binary_links_follows_only_the_prefix_link() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let cask = test_cask("example", "2.0.0");
    let token_dir = caskroom_token_dir(CaskManager::BrewCask, &cask.token);
    let old_bin = token_dir.join("1.0.0/bin");
    file::create_dir_all(&old_bin)?;
    let app_bin = tmp.path().join("Applications/Example.app/Contents/MacOS");
    file::create_dir_all(&app_bin)?;
    mise_util::file::write(app_bin.join("kept"), "kept")?;
    let bin = tmp.path().join("bin");
    file::create_dir_all(&bin)?;

    // The new app version may or may not still ship what the old entry named.
    let mut owned = Vec::new();
    for name in ["kept", "gone"] {
        file::make_symlink(&app_bin.join(name), &old_bin.join(name))?;
        file::make_symlink(&old_bin.join(name), &bin.join(name))?;
        owned.push(bin.join(name));
    }
    // A reinstall of the same version has already replaced the entry.
    file::make_symlink(&old_bin.join("replaced"), &bin.join("replaced"))?;
    owned.push(bin.join("replaced"));

    // Links that were pointed elsewhere since the install.
    let elsewhere = [
        ("direct", app_bin.join("kept")),
        ("indirect", bin.join("direct")),
        ("escape", token_dir.join("missing/../../outside")),
    ];
    let mut foreign = Vec::new();
    for (name, destination) in elsewhere {
        file::make_symlink(&destination, &bin.join(name))?;
        foreign.push(bin.join(name));
    }

    let previous = [owned.clone(), foreign.clone()].concat();
    remove_obsolete_binary_links(&cask, &previous, &[])?;

    for target in owned {
        assert!(target.symlink_metadata().is_err(), "{}", target.display());
    }
    for target in foreign {
        assert!(target.symlink_metadata().is_ok(), "{}", target.display());
    }
    assert!(app_bin.join("kept").is_file());
    Ok(())
}

#[test]
fn installed_cask_version_does_not_invent_pkg_ids_from_current_api() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let cask = test_cask("pkg-only", "1.0.0");
    let caskroom = caskroom_version_dir(CaskManager::BrewCask, &cask.token, &cask.version);
    file::create_dir_all(&caskroom)?;
    let receipt = CaskReceipt {
        schema_version: 0,
        version: cask.version.clone(),
        auto_updates: false,
        metadata_only_apps: Vec::new(),
        apps: vec![],
        binaries: vec![],
        fonts: vec![],
        completions: vec![],
        flight_directories: vec![],
        generic: vec![],
        pkg_ids: vec![],
        targets: Vec::new(),
        prune_safe: false,
        prune_blocker: None,
        zap: None,
        official_tap: None,
    };
    mise_util::file::write(
        caskroom.join(".mise-cask.toml"),
        toml::to_string_pretty(&receipt)?,
    )?;

    assert_eq!(
        mise_installed_cask_version(&cask)?,
        Some("1.0.0".to_string())
    );
    Ok(())
}

#[test]
fn installed_cask_version_rejects_app_state_without_receipt() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let cask = test_cask("actual-token", "1.0.0");
    let app = AppArtifact {
        source: "Example.app".to_string(),
        target: Some("$HOMEBREW_PREFIX/Applications/Example.app".to_string()),
    };
    file::create_dir_all(caskroom_version_dir(
        CaskManager::BrewCask,
        &cask.token,
        &cask.version,
    ))?;

    assert_eq!(mise_installed_cask_version(&cask)?, None);

    file::create_dir_all(app_target_path(app.target_name()?)?)?;
    assert_eq!(mise_installed_cask_version(&cask)?, None);
    Ok(())
}

#[test]
fn installed_cask_version_rejects_completion_state_without_receipt() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let cask = test_cask("completion-only", "1.0.0");
    let completion = CompletionArtifact {
        shell: CompletionShell::Zsh,
        source: "ghostty".to_string(),
        target: None,
    };
    file::create_dir_all(caskroom_version_dir(
        CaskManager::BrewCask,
        &cask.token,
        &cask.version,
    ))?;

    assert_eq!(mise_installed_cask_version(&cask)?, None);

    let target = completion.target_path()?;
    file::create_dir_all(target.parent().unwrap())?;
    mise_util::file::write(target, "complete")?;
    assert_eq!(mise_installed_cask_version(&cask)?, None);
    Ok(())
}

#[test]
fn installed_cask_version_uses_metadata_token() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let cask = test_cask("metadata-token", "2.0.0");
    let app = AppArtifact {
        source: "Example.app".to_string(),
        target: Some("$HOMEBREW_PREFIX/Applications/Example.app".to_string()),
    };
    file::create_dir_all(caskroom_version_dir(
        CaskManager::BrewCask,
        "configured-name",
        &cask.version,
    ))?;
    file::create_dir_all(app_target_path(app.target_name()?)?)?;

    assert_eq!(mise_installed_cask_version(&cask)?, None);

    let caskroom = caskroom_version_dir(CaskManager::BrewCask, &cask.token, &cask.version);
    file::create_dir_all(&caskroom)?;
    let receipt = CaskReceipt {
        schema_version: 0,
        version: cask.version.clone(),
        auto_updates: false,
        metadata_only_apps: Vec::new(),
        apps: vec![app_target_path(
            "$HOMEBREW_PREFIX/Applications/Example.app",
        )?],
        binaries: Vec::new(),
        fonts: Vec::new(),
        completions: Vec::new(),
        flight_directories: Vec::new(),
        generic: Vec::new(),
        pkg_ids: Vec::new(),
        targets: Vec::new(),
        prune_safe: false,
        prune_blocker: None,
        zap: None,
        official_tap: None,
    };
    file::write(
        caskroom.join(".mise-cask.toml"),
        toml::to_string_pretty(&receipt)?,
    )?;
    assert_eq!(
        mise_installed_cask_version(&cask)?,
        Some("2.0.0".to_string())
    );
    Ok(())
}

#[test]
fn installed_version_ignores_homebrew_metadata() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let token_dir = caskroom_token_dir(CaskManager::BrewCask, "actual-token");
    file::create_dir_all(token_dir.join("2.0.0"))?;
    file::create_dir_all(token_dir.join(".metadata/2.0.0/timestamp/Casks"))?;
    file::create_dir_all(token_dir.join(".mise-tmp-interrupted"))?;
    file::create_dir_all(token_dir.join(".mise-backup-interrupted"))?;

    assert_eq!(
        installed_version(CaskManager::BrewCask, "actual-token"),
        Some("2.0.0".to_string())
    );
    Ok(())
}

#[test]
fn installed_versions_preserve_conflict_presence_with_multiple_versions() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let token_dir = caskroom_token_dir(CaskManager::BrewCask, "conflicting-cask");
    file::create_dir_all(token_dir.join("1.0.0"))?;
    file::create_dir_all(token_dir.join("2.0.0"))?;

    assert_eq!(
        installed_version(CaskManager::BrewCask, "conflicting-cask"),
        None
    );
    assert_eq!(
        installed_versions(CaskManager::BrewCask, "conflicting-cask").len(),
        2
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn failed_activation_restores_caskroom_and_external_links() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let cask = test_cask("completion-only", "1.0.0");
    let destination = caskroom_version_dir(CaskManager::BrewCask, &cask.token, &cask.version);
    let staged = caskroom_tmp_dir(&cask);
    let relative = Path::new("etc/bash_completion.d/tool");
    file::create_dir_all(destination.join(relative).parent().unwrap())?;
    file::create_dir_all(staged.join(relative).parent().unwrap())?;
    mise_util::file::write(destination.join(relative), "previous")?;
    mise_util::file::write(staged.join(relative), "replacement")?;
    let target = tmp.path().join(relative);
    let new_target = tmp.path().join("bin/new-tool");
    file::create_dir_all(target.parent().unwrap())?;
    file::create_dir_all(new_target.parent().unwrap())?;
    file::make_symlink(&destination.join(relative), &target)?;
    let mut link_transaction =
        ArtifactLinkTransaction::begin(vec![target.clone(), new_target.clone()])?;

    let err = replace_caskroom(&cask, &staged, &destination, || {
        file::make_symlink(&destination.join(relative), &target)?;
        file::make_symlink(&destination.join("bin/new-tool"), &new_target)?;
        Err(err!("link failed"))
    })
    .unwrap_err();
    link_transaction.rollback()?;

    assert_eq!(err.to_string(), "link failed");
    assert_eq!(mise_util::file::read_to_string(&target)?, "previous");
    assert!(new_target.symlink_metadata().is_err());
    assert!(!caskroom_backup_dir(&cask).exists());
    Ok(())
}

#[test]
fn remove_stale_versions_keeps_current_version_and_homebrew_metadata() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let token_dir = caskroom_token_dir(CaskManager::BrewCask, "actual-token");
    file::create_dir_all(token_dir.join("1.0.0"))?;
    file::create_dir_all(token_dir.join("2.0.0"))?;
    let metadata = token_dir.join(".metadata/2.0.0/timestamp/Casks");
    file::create_dir_all(&metadata)?;
    mise_util::file::write(metadata.join("actual-token.json"), "metadata")?;

    remove_stale_versions(&token_dir, "2.0.0")?;

    assert!(!token_dir.join("1.0.0").exists());
    assert!(token_dir.join("2.0.0").exists());
    assert_eq!(
        mise_util::file::read_to_string(metadata.join("actual-token.json"))?,
        "metadata"
    );
    Ok(())
}

#[test]
fn fetch_git_clone_and_stage_clones_and_restructures_only_path() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;

    // Create a local git repo to clone from
    let repo = tmp.path().join("repo.git");
    std::fs::create_dir_all(repo.join("fonts").join("sample"))?;
    std::fs::write(
        repo.join("fonts").join("sample").join("font.ttf"),
        "initial content",
    )?;
    std::fs::write(
        repo.join("fonts").join("sample").join("font-bold.ttf"),
        "bold",
    )?;

    std::fs::write(repo.join("unrelated.ttf"), "another font")?;
    std::fs::write(
        repo.join(".gitattributes"),
        "fonts/sample/notes.txt text eol=crlf\n",
    )?;
    std::fs::write(repo.join("fonts/sample/notes.txt"), "notes\n")?;
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("fonts", repo.join("current"))?;
        std::fs::create_dir(repo.join("links"))?;
        std::os::unix::fs::symlink("../unrelated.ttf", repo.join("links/escape"))?;
    }
    std::fs::create_dir(repo.join("fonts/[x]"))?;
    std::fs::write(repo.join("fonts/[x]/literal"), "literal")?;
    std::fs::create_dir(repo.join("fonts/x"))?;
    std::fs::write(repo.join("fonts/x/other"), "other")?;

    // Use --initial-branch to avoid depending on the configured default branch name.
    let repo_str = repo.to_string_lossy().to_string();
    let run = |args: &[&str]| -> Result<()> {
        let mut cmd = std::process::Command::new("git");
        mise_util::git::sanitize_git_command(&mut cmd);
        if !cmd.args(args).status()?.success() {
            bail!("git {} failed", args.join(" "));
        }
        Ok(())
    };
    run(&["-C", &repo_str, "init", "-q", "--initial-branch=main"])?;
    run(&[
        "-C",
        &repo_str,
        "-c",
        "user.email=test@test",
        "-c",
        "user.name=test",
        "add",
        "-A",
    ])?;
    run(&[
        "-C",
        &repo_str,
        "-c",
        "user.email=test@test",
        "-c",
        "user.name=test",
        "commit",
        "-q",
        "-m",
        "baseline",
    ])?;

    // Create a dedicated branch with different content to verify branch selection.
    run(&["-C", &repo_str, "checkout", "-q", "-b", "fonts-v2"])?;
    std::fs::write(
        repo.join("fonts").join("sample").join("font.ttf"),
        "branch content",
    )?;
    run(&[
        "-C",
        &repo_str,
        "-c",
        "user.email=test@test",
        "-c",
        "user.name=test",
        "commit",
        "-q",
        "-a",
        "-m",
        "updated fonts",
    ])?;

    run(&["-C", &repo_str, "checkout", "-q", "main"])?;
    run(&["-C", &repo_str, "config", "uploadpack.allowFilter", "true"])?;
    run(&[
        "-C",
        &repo_str,
        "config",
        "uploadpack.allowAnySHA1InWant",
        "true",
    ])?;

    let url = format!("file://{}", repo.display());

    let cask = Cask {
        token: "font-test".to_string(),
        aliases: vec![],
        old_tokens: vec![],
        version: "latest".to_string(),
        auto_updates: false,
        url,
        url_specs: CaskUrlSpecs {
            branch: Some("fonts-v2".to_string()),
            only_path: Some("fonts/sample".to_string()),
        },
        sha256: Some("no_check".to_string()),
        artifacts: vec![],
        depends_on: CaskDependencies::default(),
        container: Default::default(),
        conflicts_with: CaskConflicts::default(),
        ruby_source_path: None,
        ruby_source_checksum: None,
        tap_git_head: None,
        caveats: None,
        raw_base: None,
        tap_name: None,
        manager: CaskManager::BrewCask,
        appdir: None,
    };

    // Inspect the clone before staging deletes it. A sparse working tree
    // alone wouldn't prove we avoided downloading the unrelated font.
    let checkout = tmp.path().join("checkout");
    clone_cask(&cask, &checkout, None)?;
    assert!(!checkout.join("unrelated.ttf").exists());
    let git = |args: &[&str]| -> Result<String> {
        let mut cmd = std::process::Command::new("git");
        mise_util::git::sanitize_git_command(&mut cmd);
        let output = cmd.current_dir(&checkout).args(args).output()?;
        assert!(output.status.success(), "{output:?}");
        Ok(String::from_utf8(output.stdout)?)
    };
    assert_eq!(
        git(&["config", "--local", "core.hooksPath"])?.trim(),
        "/dev/null"
    );
    let unrelated = git(&["rev-parse", "HEAD:unrelated.ttf"])?;
    let objects = git(&["rev-list", "--objects", "--missing=print", "HEAD"])?;
    assert!(
        objects
            .lines()
            .any(|line| line.strip_prefix('?') == Some(unrelated.trim())),
        "{objects}"
    );

    let staged = fetch_git_clone_and_stage(&cask, None)?;
    let stage = staged.path();

    assert!(stage.join("font.ttf").is_file());
    assert!(stage.join("font-bold.ttf").is_file());
    assert_eq!(std::fs::read(stage.join("notes.txt"))?, b"notes\r\n");
    // Verify the content from the dedicated branch, not the default branch.
    assert_eq!(
        std::fs::read_to_string(stage.join("font.ttf"))?,
        "branch content"
    );

    #[cfg(unix)]
    {
        let mut escaped = cask.clone();
        escaped.url_specs.only_path = Some("links".into());
        let err = fetch_git_clone_and_stage(&escaped, None).unwrap_err();
        assert!(err.to_string().contains("symlink escapes"), "{err}");

        let mut linked = cask.clone();
        linked.url_specs.only_path = Some("current/sample/".into());
        let linked_stage = fetch_git_clone_and_stage(&linked, None)?;
        let stage = linked_stage.path();
        assert_ne!(stage, staged.path());
        assert_eq!(
            std::fs::read_to_string(stage.join("font.ttf"))?,
            "branch content"
        );
    }

    let mut literal = cask.clone();
    literal.url_specs.only_path = Some("fonts/[x]".into());
    let literal_checkout = tmp.path().join("literal");
    clone_cask(&literal, &literal_checkout, None)?;
    assert!(literal_checkout.join("fonts/[x]/literal").is_file());
    assert!(!literal_checkout.join("fonts/x").exists());

    let mut root = cask.clone();
    root.url_specs.only_path = Some(String::new());
    let root_stage = fetch_git_clone_and_stage(&root, None)?;
    assert!(root_stage.path().join("fonts/sample/font.ttf").is_file());
    assert!(!root_stage.path().join(".git").exists());
    assert!(stage.join("font.ttf").is_file());

    // Pinned casks use the original full-clone path and still stage only
    // the requested directory.
    let mut pinned = cask.clone();
    pinned.url_specs.branch = Some(Git::new(&repo).current_sha()?);
    let pinned_stage = fetch_git_clone_and_stage(&pinned, None)?;
    assert_eq!(
        std::fs::read_to_string(pinned_stage.path().join("font.ttf"))?,
        "initial content"
    );
    assert!(!pinned_stage.path().join("unrelated.ttf").exists());

    // A server can advertise filtering but reject the requested filter.
    run(&[
        "-C",
        &repo_str,
        "config",
        "uploadpackfilter.blob:none.allow",
        "false",
    ])?;
    let fallback = tmp.path().join("fallback");
    clone_cask(&cask, &fallback, None)?;
    assert!(fallback.join("unrelated.ttf").is_file());
    assert_eq!(
        std::fs::read_to_string(fallback.join("fonts/sample/font.ttf"))?,
        "branch content"
    );
    Ok(())
}

#[test]
fn git_only_path_must_be_a_contained_directory() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let checkout = tmp.path().join("checkout");
    let nested = checkout.join("fonts/sample");
    file::create_dir_all(&nested)?;
    file::write(checkout.join("file"), "not a directory")?;
    let cask = test_cask("font-test", "latest");

    assert_eq!(
        git_only_path_source(&cask, &checkout, Path::new("fonts/sample"))?,
        nested.canonicalize()?
    );
    assert!(git_only_path_source(&cask, &checkout, Path::new("../outside")).is_err());
    assert!(git_only_path_source(&cask, &checkout, Path::new("missing")).is_err());
    assert!(git_only_path_source(&cask, &checkout, Path::new("file")).is_err());
    Ok(())
}

#[cfg(unix)]
#[test]
fn git_only_path_rejects_symlink_escape() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let checkout = tmp.path().join("checkout");
    let outside = tmp.path().join("outside");
    file::create_dir_all(&checkout)?;
    file::create_dir_all(&outside)?;
    file::make_symlink(&outside, &checkout.join("escaped"))?;
    let cask = test_cask("font-test", "latest");

    assert!(git_only_path_source(&cask, &checkout, Path::new("escaped")).is_err());
    Ok(())
}

/// Verifies receipt equality and install mode independently govern skip decisions.
#[test]
fn installed_cask_skip_depends_on_mode_and_receipt_equality() {
    let mut cask = test_cask("example", "release,build");
    for (auto_updates, recorded, mode, expected) in [
        (true, "release", InstallMode::Install, true),
        (true, "release", InstallMode::Upgrade, false),
        (true, "release,build", InstallMode::Install, true),
        (true, "release,build", InstallMode::Upgrade, true),
        (false, "release", InstallMode::Install, false),
        (false, "release", InstallMode::Upgrade, false),
        (false, "release,build", InstallMode::Install, true),
        (false, "release,build", InstallMode::Upgrade, true),
    ] {
        cask.auto_updates = auto_updates;
        assert_eq!(
            should_skip_installed(&cask, recorded, mode),
            expected,
            "auto_updates={auto_updates}, recorded={recorded}, upgrade={}",
            mode == InstallMode::Upgrade,
        );
    }
}

/// Checks Homebrew token precedence, comparability, and symmetric ordering,
/// including trailing tokens reached after the two token indexes diverge.
#[test]
fn auto_updates_compares_homebrew_version_tokens_with_matching_component_counts() {
    use std::cmp::Ordering::{Equal, Greater, Less};

    for (live, current, expected) in [
        ("1", "2", Some(Less)),
        ("1.9", "1.10", Some(Less)),
        ("2.0", "1.99", Some(Greater)),
        ("1.02", "01.2", Some(Equal)),
        ("0.000", "00.0", Some(Equal)),
        (
            "999999999999999999999999999999",
            "1000000000000000000000000000000",
            Some(Less),
        ),
        ("1", "1.0", None),
        ("", "1", None),
        ("1.", "1.0", None),
        ("1..0", "1.0.0", Some(Equal)),
        ("1.0-p1", "1.p1", Some(Equal)),
        ("1.0a", "1a.0-0-1", Some(Less)),
        ("1.0a", "1a.0-0-0", Some(Equal)),
        ("1.2.3alpha4", "1.2.3A4", Some(Equal)),
        ("1.2.3beta2", "1.2.3B2", Some(Equal)),
        ("1.2.3pre9", "1.2.3PRE9", Some(Equal)),
        ("1.2.3rc3", "1.2.3RC3", Some(Equal)),
        ("1.2.3-p34", "1.2.3-P34", Some(Equal)),
        ("1.2.3alpha4", "1.2.3beta2", Some(Less)),
        ("1.2.3beta2", "1.2.3pre3", Some(Less)),
        ("1.2.3pre3", "1.2.3rc2", Some(Less)),
        ("1.2.3rc3", "1.2.3", Some(Less)),
        ("1.2.3", "1.2.3a", Some(Less)),
        ("1.2.3", "1.2.3-p34", Some(Less)),
        ("1.2.3.post34", "1.2.3.post35", Some(Less)),
        ("1.2.3.post34", "1.2.3", None),
        ("HEAD-abcdef", "HEAD-fedcba", Some(Equal)),
        ("HEAD", "2", Some(Greater)),
        ("1.", "1", Some(Equal)),
        ("1.0-beta", "1.0", Some(Less)),
        ("1,2", "1.2", None),
        ("foo", "goo", Some(Less)),
        (" 1", "2", Some(Less)),
        ("+1", "2", Some(Less)),
    ] {
        assert_eq!(
            compare_app_versions(live, current),
            expected,
            "{live:?}, {current:?}"
        );
        assert_eq!(
            compare_app_versions(current, live),
            expected.map(std::cmp::Ordering::reverse)
        );
    }
}

/// Covers upgrade eligibility across short, build, combined, and unavailable
/// bundle versions, including casks with multiple version candidates.
#[test]
fn auto_updates_matches_homebrew_short_build_decisions() {
    for (current, short, build, expected) in [
        ("2.61", Some("2.57"), Some("2057"), true),
        ("2.61", Some("2.62"), Some("2057"), false),
        ("2.61", Some("2.61"), Some("2057"), false),
        ("2057", Some("2.61"), Some("2057"), false),
        ("2.61,3000", Some("2.61"), Some("2057"), false),
        ("2.61,3000,2057", Some("2.61"), Some("2057"), false),
        ("2.61-2057", Some("2.61"), Some("2057"), false),
        ("2.61-2057", Some("2.61"), Some("2058"), false),
        ("2.61-2057", Some("2.61"), Some("2056"), true),
        ("3.6.4-28955b81", Some("3.6.4"), Some("3.6.4"), false),
        ("2.61,2057", Some("2057"), Some("3000"), false),
        ("2.61,2056,2055", Some("2.61"), Some("2057"), false),
        ("2.61,3000", None, Some("2057"), true),
        ("2.61,3000,2057", None, Some("2057"), false),
        ("2.61,3000", None, Some("3001"), false),
        ("1.0", Some("1"), Some("200"), false),
        ("2", None, None, false),
        ("2", Some("0"), Some("0.0"), false),
        ("2", Some("0.0"), Some("1"), true),
        ("2", Some("1"), Some("0"), true),
        ("2", Some(" \t"), Some("1"), true),
        ("2", Some("1"), None, true),
        ("2.5.2,4000", Some("2.5.2(3329)"), Some("3329"), false),
        ("2.5.2,4.4", Some("2.5.2 (3.3)"), Some("3.3"), false),
        ("2.5.2,4000", Some("2.5.2 \t(3329)"), Some("3329"), false),
        ("2.5.3,4000", Some("2.5.2(3329)"), Some("3329"), true),
        ("1.2.3", Some("1.2.3rc3"), None, true),
        ("1.2.3", Some("1.2.3-p34"), None, false),
        ("1a.0-0-1", Some("1.0a"), None, true),
        ("latest", Some("1"), Some("1"), false),
    ] {
        assert_eq!(
            app_version_outdated(current, short, build, None),
            expected,
            "current={current}, short={short:?}, build={build:?}"
        );
    }
}

/// A short version still equal to the install record means the app has not
/// updated itself, so it is outdated even when its component count differs
/// from the cask version (Firefox 158.0.1 against 159.0).
#[test]
fn auto_updates_treats_an_unchanged_recorded_version_as_outdated() {
    for (current, short, recorded, expected) in [
        ("159.0", "158.0.1", Some("158.0.1"), true),
        ("4.2.4", "4.2", Some("4.2"), true),
        ("159.0", "158.0.1", None, false),
        // The app updated itself past the record to an incomparable version.
        ("159.0", "158.0.2", Some("158.0.1"), false),
        // A comparable newer app still wins over a stale record.
        ("2.0", "2.1", Some("2.1"), false),
        // Several version candidates fall through to the build comparison.
        ("2.61,3000", "2.60.1", Some("2.60.1"), false),
        // A comma-separated record never matches: its second field is not
        // reliably the app's build, so Homebrew does not use it here either.
        ("4.2.4", "2.61", Some("2.61,3000"), false),
    ] {
        assert_eq!(
            app_version_outdated(current, Some(short), None, recorded),
            expected,
            "current={current}, short={short}, recorded={recorded:?}"
        );
    }
}

#[test]
fn auto_updates_pkg_casks_upgrade_only_from_an_older_receipt() {
    let versions = |values: &[&str]| values.iter().map(|v| v.to_string()).collect::<Vec<_>>();
    let cask = "16.113.26091740";
    // Every comparable receipt is older: upgrade. An incomparable helper
    // receipt (different component count) must not block it.
    assert_eq!(
        pkg_upgrade_skip_reason(cask, &versions(&["16.112.26081010", "1.0"])),
        None
    );
    // The software updated itself to the cask version or past it.
    for installed in [
        &["16.113.26091740"][..],
        &["16.114.26100110"],
        &["1.0", "16.113.26091740"],
        &["16.112.26081010", "16.114.26100110"],
    ] {
        assert_eq!(
            pkg_upgrade_skip_reason(cask, &versions(installed)),
            Some("skipped: installed package is current or newer"),
            "{installed:?}"
        );
    }
    // Nothing comparable, or nothing readable, never upgrades.
    for installed in [&[][..], &["1.0"], &["0"]] {
        assert_eq!(
            pkg_upgrade_skip_reason(cask, &versions(installed)),
            Some("skipped: installed package version is unreadable or incomparable"),
            "{installed:?}"
        );
    }
    // A placeholder receipt comparable to the cask version must not veto an
    // upgrade that a genuinely older receipt calls for.
    assert_eq!(
        pkg_upgrade_skip_reason("1.2", &versions(&["0.0", "1.1"])),
        None
    );
    assert_eq!(
        pkg_upgrade_skip_reason("1.2", &versions(&["0.0"])),
        Some("skipped: installed package version is unreadable or incomparable")
    );
    // Comma-separated cask versions compare against their leading version.
    assert_eq!(
        pkg_upgrade_skip_reason("1.102.4,abc123", &versions(&["1.102.3"])),
        None
    );
    assert_eq!(
        pkg_upgrade_skip_reason("1.102.4,abc123", &versions(&["1.102.4"])),
        Some("skipped: installed package is current or newer")
    );
}

#[test]
fn reads_pkg_version_from_pkgutil_info_plist() -> Result<()> {
    let info = br#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>install-location</key>
	<string>/</string>
	<key>install-time</key>
	<integer>1789000000</integer>
	<key>pkg-version</key>
	<string>16.113.26091740</string>
	<key>pkgid</key>
	<string>com.microsoft.package.Microsoft_Outlook.app</string>
	<key>receipt-plist-version</key>
	<real>1</real>
	<key>volume</key>
	<string>/</string>
</dict>
</plist>
"#;
    assert_eq!(pkg_info_version(info)?, "16.113.26091740");
    assert!(pkg_info_version(b"<plist version=\"1.0\"><dict></dict></plist>").is_err());
    Ok(())
}

#[test]
fn pkg_receipt_versions_keep_readable_receipts_after_partial_failures() {
    let versions = pkg_receipt_versions_from_ids(["missing", "current", "malformed"], |id| {
        match id {
            "current" => Some(
                br#"<plist version="1.0"><dict><key>pkg-version</key><string>1.102.4</string></dict></plist>"#
                    .to_vec(),
            ),
            "malformed" => Some(br#"<plist version="1.0"><dict></dict></plist>"#.to_vec()),
            _ => None,
        }
    });
    assert_eq!(versions, ["1.102.4"]);
}

#[test]
fn finds_outermost_app_bundles_in_pkg_receipt_dirs() {
    // `pkgutil --only-dirs --files` output is relative to install-location and
    // lists every directory, including the ones inside each bundle.
    let dirs = "Applications
Applications/Tailscale.app
Applications/Tailscale.app/Contents
Applications/Tailscale.app/Contents/PlugIns/IPNExtension.appex
Applications/Tailscale.app/Contents/Library/LoginItems/Helper.app
Library/Application Support/Tailscale
";
    assert_eq!(
        receipt_app_bundles("/", dirs),
        [PathBuf::from("/Applications/Tailscale.app")]
    );
    // A receipt rooted below / resolves its relative paths against it.
    assert_eq!(
        receipt_app_bundles(
            "Applications",
            "Karabiner-Elements.app\nKarabiner-Elements.app/Contents\n"
        ),
        [PathBuf::from("/Applications/Karabiner-Elements.app")]
    );
    assert!(receipt_app_bundles("/", "usr/local/bin\n").is_empty());
    // The install location can be the bundle itself, with a payload of
    // `Contents/...`.
    assert_eq!(
        receipt_app_bundles(
            "/Applications/NoMachine.app",
            "Contents\nContents/MacOS\nContents/Frameworks/Helper.app\n"
        ),
        [PathBuf::from("/Applications/NoMachine.app")]
    );
}

#[test]
fn auto_updates_pkg_cask_upgrade_consults_package_receipts() -> Result<()> {
    let mut cask = test_cask("microsoft-outlook", "16.113.26091740");
    cask.auto_updates = true;
    cask.artifacts = vec![
        serde_json::json!({"pkg": ["Microsoft_Outlook_Installer.pkg"]}),
        serde_json::json!({"uninstall": [{"pkgutil": "com.microsoft.package.Microsoft_Outlook.app"}]}),
    ];
    let artifacts = cask_artifacts(&cask)?;
    let receipt = CaskReceipt {
        schema_version: 3,
        version: "16.112.26081010".to_string(),
        auto_updates: true,
        metadata_only_apps: Vec::new(),
        apps: Vec::new(),
        binaries: Vec::new(),
        fonts: Vec::new(),
        completions: Vec::new(),
        flight_directories: Vec::new(),
        generic: Vec::new(),
        pkg_ids: vec!["com.microsoft.package.Microsoft_Outlook.app".to_string()],
        targets: Vec::new(),
        prune_safe: false,
        prune_blocker: None,
        zap: None,
        official_tap: None,
    };

    let reason = installed_skip_reason(
        &cask,
        &artifacts,
        Some(&receipt),
        Some("16.112.26081010"),
        InstallMode::Upgrade,
    )?;
    // Without pkgutil (off macOS) the receipt is unreadable, which skips. The
    // point is that the pkg path is taken instead of the app-only refusal.
    #[cfg(not(target_os = "macos"))]
    assert_eq!(
        reason,
        Some("skipped: installed package version is unreadable or incomparable")
    );
    assert_ne!(reason, Some("skipped: requires a single owned app"));
    Ok(())
}

/// Verifies both plist encodings preserve optional version strings and that
/// malformed, missing, or directory-backed plist inputs return errors.
#[test]
fn auto_updates_reads_string_versions_from_xml_and_binary_plists() -> Result<()> {
    let tmp = trusted_tempdir()?;
    let app = tmp.path().join("Example.app");
    file::create_dir_all(app.join("Contents"))?;
    let path = app.join("Contents/Info.plist");
    for binary in [false, true] {
        for (short, build) in [
            (Some("1.02"), None),
            (None, Some("2057")),
            (Some("2.5.2(3329)"), Some("3329")),
            (None, None),
        ] {
            let mut dict = plist::Dictionary::new();
            for (key, value) in [
                ("CFBundleShortVersionString", short),
                ("CFBundleVersion", build),
            ] {
                if let Some(value) = value {
                    dict.insert(key.into(), plist::Value::String(value.into()));
                }
            }
            let plist = plist::Value::Dictionary(dict);
            if binary {
                plist.to_file_binary(&path)?;
            } else {
                plist.to_file_xml(&path)?;
            }
            let version = read_app_version(&app)?;
            assert_eq!(version.short.as_deref(), short);
            assert_eq!(version.build.as_deref(), build);
        }
    }
    file::write(&path, "invalid plist")?;
    assert!(read_app_version(&app).is_err());
    std::fs::remove_file(&path)?;
    assert!(read_app_version(&app).is_err());
    file::create_dir_all(&path)?;
    assert!(read_app_version(&app).is_err());
    assert!(read_app_version(&tmp.path().join("Missing.app")).is_err());
    Ok(())
}

/// A self-updating cask may move its one owned bundle to a new appdir, but the
/// old bundle remains the live version and running-app authority until the
/// replacement is durable. The new destination is intentionally unowned, so
/// installation will refuse a manual or another cask's bundle there.
#[test]
fn brew_cask_auto_update_appdir_relocation_checks_old_owned_bundle() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = trusted_tempdir()?;
    let mut guard = EnvVarGuard::new();
    guard.set(APP_DIR_ENV, tmp.path().join("default"));
    let old = tmp.path().join("old/Example.app");
    let new = tmp.path().join("new");
    file::create_dir_all(old.join("Contents"))?;
    let mut plist = plist::Dictionary::new();
    plist.insert(
        "CFBundleShortVersionString".into(),
        plist::Value::String("1.0.0".into()),
    );
    plist::Value::Dictionary(plist).to_file_xml(old.join("Contents/Info.plist"))?;

    let mut cask = test_cask("example", "2.0.0");
    cask.auto_updates = true;
    cask.appdir = Some(new.clone());
    cask.artifacts = vec![serde_json::json!({"app": ["Example.app"]})];
    let artifacts = cask_artifacts(&cask)?;
    let receipt = CaskReceipt {
        schema_version: 3,
        version: "1.0.0".to_string(),
        auto_updates: true,
        metadata_only_apps: Vec::new(),
        apps: vec![old.clone()],
        binaries: Vec::new(),
        fonts: Vec::new(),
        completions: Vec::new(),
        flight_directories: Vec::new(),
        generic: Vec::new(),
        pkg_ids: Vec::new(),
        targets: Vec::new(),
        prune_safe: false,
        prune_blocker: None,
        zap: None,
        official_tap: None,
    };

    assert_eq!(
        installed_skip_reason(
            &cask,
            &artifacts,
            Some(&receipt),
            Some("1.0.0"),
            InstallMode::Upgrade
        )?,
        None,
        "an outdated owned bundle permits a safe relocation"
    );
    assert!(requires_unowned_target(
        CaskManager::BrewCask,
        false,
        Some(&receipt),
        &cask_app_target_path(&cask, "Example.app")?
    ));

    // Removing an override is the same relocation in reverse: Upgrade still
    // assesses the old owned bundle before it considers the default appdir.
    cask.appdir = None;
    assert_eq!(
        installed_skip_reason(
            &cask,
            &artifacts,
            Some(&receipt),
            Some("1.0.0"),
            InstallMode::Upgrade
        )?,
        None
    );

    let mut current = plist::Dictionary::new();
    current.insert(
        "CFBundleShortVersionString".into(),
        plist::Value::String("2.0.0".into()),
    );
    plist::Value::Dictionary(current).to_file_xml(old.join("Contents/Info.plist"))?;
    assert_eq!(
        installed_skip_reason(
            &cask,
            &artifacts,
            Some(&receipt),
            Some("1.0.0"),
            InstallMode::Upgrade
        )?,
        Some("skipped: installed app is current or newer"),
        "a newer or equal old owned bundle must still block relocation"
    );
    Ok(())
}

#[test]
fn brew_cask_install_preserves_same_version_when_appdir_changes() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut cask = test_cask("example", "1.0.0");
    cask.appdir = Some(tmp.path().join("new"));
    cask.artifacts = vec![serde_json::json!({"app": ["Example.app"]})];
    let artifacts = cask_artifacts(&cask)?;
    let receipt = CaskReceipt {
        schema_version: 3,
        version: "1.0.0".to_string(),
        auto_updates: false,
        metadata_only_apps: Vec::new(),
        apps: vec![tmp.path().join("old/Example.app")],
        binaries: Vec::new(),
        fonts: Vec::new(),
        completions: Vec::new(),
        flight_directories: Vec::new(),
        generic: Vec::new(),
        pkg_ids: Vec::new(),
        targets: Vec::new(),
        prune_safe: false,
        prune_blocker: None,
        zap: None,
        official_tap: None,
    };
    assert_eq!(
        installed_skip_reason(
            &cask,
            &artifacts,
            Some(&receipt),
            Some("1.0.0"),
            InstallMode::Install
        )?,
        Some("already installed")
    );
    assert!(requires_unowned_target(
        CaskManager::BrewCask,
        false,
        Some(&receipt),
        &cask_app_target_path(&cask, "Example.app")?
    ));
    Ok(())
}

#[test]
fn app_target_path_equivalence_follows_the_fixture_filesystem() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let spelled = tmp.path().join("Example.app");
    file::create_dir_all(&spelled)?;
    let case_variant = tmp.path().join("example.app");

    // On common Linux CI filesystems the second spelling is distinct and does
    // not resolve. On a case-insensitive macOS volume it resolves to the same
    // fixture, exercising the conservative receipt/cleanup path without ever
    // touching a real application directory.
    assert_eq!(
        paths_resolve_to_same_target(&spelled, &case_variant),
        case_variant.exists()
    );
    Ok(())
}

/// Nested helpers match the bundle; app extensions and sibling bundles sharing
/// a prefix do not.
#[test]
fn running_app_matches_bundle_processes_by_path_component() {
    let app = Path::new("/Applications/Google Chrome.app");
    for (listing, expected) in [
        (
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome\n",
            true,
        ),
        (
            "/sbin/launchd\n/Applications/Google Chrome.app/Contents/Frameworks/Google Chrome Framework.framework/Versions/153.0.8010.37/Helpers/Google Chrome Helper (Renderer).app/Contents/MacOS/Google Chrome Helper (Renderer)\n",
            true,
        ),
        (
            "  /Applications/Google Chrome.app/Contents/MacOS/Google Chrome  \r\n",
            true,
        ),
        ("/Applications/Google Chrome.app\n", true),
        (
            "/Applications/Google Chrome.app 2/Contents/MacOS/Google Chrome\n",
            false,
        ),
        (
            "/Applications/Google Chrome.appx/Contents/MacOS/Google Chrome\n",
            false,
        ),
        (
            "/Applications/Google Chrome Canary.app/Contents/MacOS/Google Chrome\n",
            false,
        ),
        (
            "/Applications/Google Chrome.app/Contents/PlugIns/ServiceExtension.appex/Contents/MacOS/ServiceExtension\n",
            false,
        ),
        (
            "/Applications/Google Chrome.app/Contents/PlugIns/Widgets.APPEX/Contents/MacOS/Widgets\n",
            false,
        ),
        (
            "/Applications/Google Chrome.app/Contents/PlugIns/Widgets.appex/Contents/MacOS/Widgets\n/Applications/Google Chrome.app/Contents/MacOS/Google Chrome\n",
            true,
        ),
        ("Google Chrome\n-/bin/zsh\n<defunct>\n", false),
        ("", false),
        ("\n\n", false),
    ] {
        assert_eq!(
            app_has_live_process(app, listing.as_bytes()),
            expected,
            "listing={listing:?}"
        );
    }
    let mixed = b"/Applications/Goo\xffgle Chrome.app/Contents/MacOS/x\n/Applications/Google Chrome.app/Contents/MacOS/Google Chrome\n";
    assert!(app_has_live_process(app, mixed));
    assert!(!app_has_live_process(
        app,
        b"/Applications/Goo\xffgle Chrome.app/Contents/MacOS/x\n"
    ));
}

/// Runs `executable`, a link to `/bin/cat`, until it is killed or its stdin
/// closes. A copied platform binary would be killed on exec, so it is a link.
///
/// Returns once the process has echoed a byte, which proves it is past its
/// exec. Before that `ps` can miss its path, so a check made straight after
/// `spawn` failed now and then.
#[cfg(target_os = "macos")]
fn launch_from_bundle(executable: &Path) -> Result<std::process::Child> {
    use std::io::{Read, Write};

    std::os::unix::fs::symlink("/bin/cat", executable)?;
    let mut child = std::process::Command::new(executable)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    child.stdin.as_mut().unwrap().write_all(b"\n")?;
    child.stdout.as_mut().unwrap().read_exact(&mut [0])?;
    Ok(child)
}

/// A process launched from inside the bundle is seen until it exits.
#[cfg(target_os = "macos")]
#[test]
fn running_app_sees_a_process_launched_from_the_bundle() -> Result<()> {
    let tmp = trusted_tempdir()?;
    let app = tmp.path().join("Sleeper.app");
    let executable = app.join("Contents/MacOS/Sleeper");
    file::create_dir_all(executable.parent().unwrap())?;
    assert!(!app_is_running(&app));
    let mut child = launch_from_bundle(&executable)?;
    let running = app_is_running(&app);
    child.kill()?;
    child.wait()?;
    assert!(running);
    assert!(!app_is_running(&app));
    Ok(())
}

/// An app extension that macOS keeps alive while the app is closed does not
/// count as the app running; the app's own executable still does.
#[cfg(target_os = "macos")]
#[test]
fn running_app_ignores_a_process_launched_from_an_app_extension() -> Result<()> {
    let tmp = trusted_tempdir()?;
    let app = tmp.path().join("Sleeper.app");
    let extension = app.join("Contents/PlugIns/Service.appex/Contents/MacOS/Service");
    let executable = app.join("Contents/MacOS/Sleeper");
    file::create_dir_all(extension.parent().unwrap())?;
    file::create_dir_all(executable.parent().unwrap())?;
    let mut service = launch_from_bundle(&extension)?;
    let extension_only = app_is_running(&app);
    let mut main = launch_from_bundle(&executable)?;
    let with_main = app_is_running(&app);
    for child in [&mut service, &mut main] {
        child.kill()?;
        child.wait()?;
    }
    assert!(!extension_only);
    assert!(with_main);
    Ok(())
}

/// A running app defers the swap without leaving the staged copy behind, and
/// the swap proceeds once the app has exited.
#[cfg(target_os = "macos")]
#[test]
fn defers_a_running_self_updating_app_at_the_swap() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = trusted_tempdir()?;
    let root = tmp.path().canonicalize()?;
    let _guard = BrewPrefixGuard::set(&root);
    let stage = root.join("stage");
    let caskroom = root.join("Caskroom/example/2.0.0");
    let appdir = root.join("Applications");
    let target = appdir.join("Example.app");
    file::create_dir_all(stage.join("Example.app/Contents"))?;
    file::create_dir_all(target.join("Contents/MacOS"))?;
    file::write(stage.join("Example.app/Contents/app"), "downloaded")?;
    file::write(target.join("Contents/app"), "installed")?;
    let executable = target.join("Contents/MacOS/Example");
    let app = AppArtifact {
        source: "Example.app".to_string(),
        target: Some("$HOMEBREW_PREFIX/Applications/Example.app".to_string()),
    };

    let mut child = launch_from_bundle(&executable)?;
    let result = install_app(
        &stage,
        &caskroom,
        &app,
        AppInstallOptions {
            suggest_adopt: false,
            manager: CaskManager::BrewCask,
            require_unowned: false,
            keep_caskroom_copy: false,
            adopt: false,
            verify_adopt: false,
            defer_if_running: true,
        },
    );
    child.kill()?;
    child.wait()?;
    assert_eq!(result?, AppInstall::Running);
    assert_eq!(
        std::fs::read_to_string(target.join("Contents/app"))?,
        "installed"
    );
    assert!(!caskroom.join("Example.app").exists());
    let leftovers = std::fs::read_dir(&appdir)?
        .map(|entry| Ok(entry?.file_name()))
        .collect::<Result<Vec<_>>>()?;
    assert_eq!(leftovers, vec![std::ffi::OsString::from("Example.app")]);

    assert_eq!(
        install_app(
            &stage,
            &caskroom,
            &app,
            AppInstallOptions {
                suggest_adopt: false,
                manager: CaskManager::BrewCask,
                require_unowned: false,
                keep_caskroom_copy: false,
                adopt: false,
                verify_adopt: false,
                defer_if_running: true
            }
        )?,
        AppInstall::Installed {
            metadata_only: true
        }
    );
    assert_eq!(
        std::fs::read_to_string(target.join("Contents/app"))?,
        "downloaded"
    );
    Ok(())
}

/// Checks that symlinked bundle components and FIFO plists are rejected before
/// live version data can be trusted or a FIFO read can block the caller.
#[cfg(unix)]
#[test]
fn auto_updates_refuses_symlinked_and_nonregular_plist_paths() -> Result<()> {
    let tmp = trusted_tempdir()?;
    let original = tmp.path().join("Original.app");
    file::create_dir_all(original.join("Contents"))?;
    let mut dict = plist::Dictionary::new();
    dict.insert(
        "CFBundleShortVersionString".into(),
        plist::Value::String("1".into()),
    );
    plist::Value::Dictionary(dict).to_file_xml(original.join("Contents/Info.plist"))?;
    for component in ["", "Contents", "Contents/Info.plist"] {
        let app = tmp.path().join(format!("Linked-{}.app", component.len()));
        let destination = if component.is_empty() {
            app.clone()
        } else {
            app.join(component)
        };
        file::create_dir_all(destination.parent().unwrap())?;
        std::os::unix::fs::symlink(original.join(component), destination)?;
        assert!(read_app_version(&app).is_err(), "component={component}");
    }
    let fifo_app = tmp.path().join("Fifo.app");
    file::create_dir_all(fifo_app.join("Contents"))?;
    assert!(
        std::process::Command::new("mkfifo")
            .arg(fifo_app.join("Contents/Info.plist"))
            .status()?
            .success()
    );
    assert!(read_app_version(&fifo_app).is_err());
    Ok(())
}

#[cfg(unix)]
#[test]
fn structured_run_respects_failure_policy() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut cask = test_cask("example", "1.0");
    for (policy, succeeds) in [(None, false), (Some(true), false), (Some(false), true)] {
        let mut step = serde_json::json!({
            "type": "run", "command": {"path": "/usr/bin/false"}
        });
        if let Some(policy) = policy {
            step["must_succeed"] = policy.into();
        }
        cask.artifacts = vec![
            serde_json::json!({"app": ["Example.app"]}),
            serde_json::json!({"postflight_steps": [{"steps": [step]}]}),
        ];
        let artifacts = cask_artifacts(&cask)?;
        assert_eq!(
            execute_flight_steps(
                &cask,
                &artifacts.postflight_steps,
                tmp.path(),
                tmp.path(),
                "postflight_steps"
            )
            .is_ok(),
            succeeds
        );
    }
    let signaled = serde_json::json!({
        "type": "run", "command": {"path": "/bin/sh"},
        "args": ["-c", "kill -TERM $$"], "must_succeed": false
    });
    let step = parse_flight_step(&cask, "postflight_steps", &signaled)?;
    let err = execute_flight_steps(&cask, &[step], tmp.path(), tmp.path(), "postflight_steps")
        .expect_err("signal termination must remain an error");
    assert!(matches!(
        err.downcast_ref::<mise_util::errors::ProcessError>(),
        Some(mise_util::errors::ProcessError::ScriptFailed(_, Some(status), _)) if status.code().is_none()
    ));
    let invalid = serde_json::json!({"type": "run", "command": {"path": "/usr/bin/false"}, "must_succeed": "false"});
    assert!(parse_flight_step(&cask, "postflight_steps", &invalid).is_err());
    let missing = serde_json::json!({"type": "run", "command": {"path": "/mise-nonexistent-command"}, "must_succeed": false});
    let step = parse_flight_step(&cask, "postflight_steps", &missing)?;
    assert!(
        execute_flight_steps(&cask, &[step], tmp.path(), tmp.path(), "postflight_steps").is_err()
    );
    Ok(())
}

#[test]
fn macos_app_records_state_outside_the_homebrew_caskroom() {
    let _lock = ENV_LOCK.lock().unwrap();
    let prefix = tempfile::tempdir().unwrap();
    let _guard = BrewPrefixGuard::set(prefix.path());

    let cask_dir = caskroom_token_dir(CaskManager::BrewCask, "nuvio");
    let app_dir = caskroom_token_dir(CaskManager::MacosApp, "nuvio");

    // The same token under two managers must not resolve to one directory,
    // or installing both would have them overwrite each other's records.
    assert_ne!(cask_dir, app_dir);
    assert!(cask_dir.starts_with(prefix.path()));
    assert!(!app_dir.starts_with(prefix.path().join("Caskroom")));
}

#[test]
fn declared_app_cask_populates_only_the_fields_an_app_install_reads() -> Result<()> {
    let spec = crate::options::AppSpec {
        url: "https://example.com/Nuvio-1.1.20-arm64.dmg".to_string(),
        sha256: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".to_string(),
        artifact: "Nuvio.app".to_string(),
        version: "1.1.20".to_string(),
    };
    let cask = declared_app_cask("nuvio", &spec)?;

    assert_eq!(cask.token, "nuvio");
    assert_eq!(cask.version, "1.1.20");
    assert_eq!(cask.url, spec.url);
    assert_eq!(
        cask.sha256.as_deref(),
        Some("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
    );
    assert_eq!(cask.manager, CaskManager::MacosApp);
    assert_eq!(cask.label(), "macos-app");
    // An inline declaration pins one artifact, so mise always owns the bundle.
    assert!(!cask.auto_updates);
    // No Homebrew provenance: nothing to evaluate, fetch, or arbitrate.
    assert!(cask.ruby_source_path.is_none());
    assert!(cask.tap_git_head.is_none());
    assert!(cask.raw_base.is_none());
    assert!(cask.depends_on.formula.is_empty());
    assert!(cask.depends_on.cask.is_empty());

    let artifacts = cask_artifacts(&cask)?;
    assert_eq!(artifacts.apps.len(), 1);
    assert_eq!(artifacts.apps[0].source, "Nuvio.app");
    Ok(())
}

/// An app-only cask shaped like the published Homebrew metadata for Figma.
fn app_only_cask() -> Cask {
    let mut cask = test_cask("figma", "126.11.11");
    cask.url = "https://desktop.figma.com/mac-arm/Figma-126.11.11.zip".to_string();
    cask.sha256 =
        Some("d52d56de2bf91e5e5d6feb2215c14d49a009a2cee9a3e5708e24f54f514bc2cc".to_string());
    cask.auto_updates = true;
    cask.raw_base = Some(HOMEBREW_CASK_RAW.to_string());
    cask.aliases = vec!["figma-desktop".to_string()];
    cask.conflicts_with.cask = vec!["figma@beta".to_string()];
    cask.artifacts = vec![
        serde_json::json!({ "uninstall": [{ "quit": "com.figma.agent" }] }),
        serde_json::json!({ "app": ["Figma.app"], "target": "/Applications/Figma.app" }),
        serde_json::json!({ "zap": [{ "trash": ["~/Library/Application Support/Figma"] }] }),
    ];
    cask
}

#[test]
fn cask_backed_app_installs_the_casks_app_as_macos_app() -> Result<()> {
    let mut source = app_only_cask();
    source.container.nested = Some("Figma.tar.gz".to_string());
    let cask = app_cask_from_homebrew("design", source)?;
    assert_eq!(cask.container.nested.as_deref(), Some("Figma.tar.gz"));

    // Recorded under the config's name and mise's own state, never the Caskroom.
    assert_eq!(cask.token, "design");
    assert_eq!(cask.manager, CaskManager::MacosApp);
    assert!(!cask.manager.uses_homebrew_caskroom());
    assert!(cask.aliases.is_empty());
    assert!(cask.conflicts_with.cask.is_empty());
    assert!(cask.raw_base.is_none());
    // The download comes from the cask, verified by its checksum.
    assert_eq!(cask.version, "126.11.11");
    assert_eq!(
        cask.url,
        "https://desktop.figma.com/mac-arm/Figma-126.11.11.zip"
    );
    assert_eq!(
        cask.sha256.as_deref(),
        Some("d52d56de2bf91e5e5d6feb2215c14d49a009a2cee9a3e5708e24f54f514bc2cc")
    );
    // A self-updating app is treated as brew-cask treats it.
    assert!(cask.auto_updates);
    // Only the app is kept, so the uninstall stanza cannot block pruning.
    assert_eq!(cask.artifacts.len(), 1);
    let artifacts = cask_artifacts(&cask)?;
    assert_eq!(artifacts.apps.len(), 1);
    assert_eq!(artifacts.apps[0].source, "Figma.app");
    assert!(cask_prune_blocker(&cask, &artifacts).is_none());
    Ok(())
}

#[test]
fn cask_backed_app_refuses_casks_that_install_more_than_an_app() {
    let mut with_binary = app_only_cask();
    with_binary.artifacts.push(serde_json::json!({
        "binary": ["$APPDIR/Figma.app/Contents/MacOS/figma"]
    }));
    let err = app_cask_from_homebrew("figma", with_binary).unwrap_err();
    assert!(
        err.to_string()
            .contains("installs binaries as well as an app"),
        "{err}"
    );
    assert!(err.to_string().contains("brew-cask"), "{err}");

    let mut with_hook = app_only_cask();
    with_hook
        .artifacts
        .push(serde_json::json!({ "postflight": null }));
    let err = app_cask_from_homebrew("figma", with_hook).unwrap_err();
    assert!(err.to_string().contains("install steps"), "{err}");

    let mut no_app = app_only_cask();
    no_app.artifacts = vec![serde_json::json!({ "font": ["Example.ttf"] })];
    let err = app_cask_from_homebrew("figma", no_app).unwrap_err();
    assert!(err.to_string().contains("fonts"), "{err}");
}

#[test]
fn cask_backed_app_refuses_unverifiable_or_dependent_casks() {
    let mut no_check = app_only_cask();
    no_check.sha256 = Some("no_check".to_string());
    let err = app_cask_from_homebrew("figma", no_check).unwrap_err();
    assert!(err.to_string().contains("no checksum"), "{err}");

    let mut missing = app_only_cask();
    missing.sha256 = None;
    assert!(app_cask_from_homebrew("figma", missing).is_err());

    let mut dependent = app_only_cask();
    dependent.depends_on.cask = vec!["other".to_string()];
    let err = app_cask_from_homebrew("figma", dependent).unwrap_err();
    assert!(err.to_string().contains("depends on"), "{err}");

    let mut traversing = app_only_cask();
    traversing.version = "../1".to_string();
    assert!(app_cask_from_homebrew("figma", traversing).is_err());
    assert!(app_cask_from_homebrew("../escape", app_only_cask()).is_err());
}

#[test]
fn declared_app_cask_rejects_a_traversing_package_name() {
    let spec = crate::options::AppSpec {
        url: "https://example.com/a.dmg".to_string(),
        sha256: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".to_string(),
        artifact: "A.app".to_string(),
        version: "1.0.0".to_string(),
    };
    assert!(declared_app_cask("../escape", &spec).is_err());
}

#[test]
fn macos_app_and_brew_cask_differ_in_platform_and_pin_support() {
    let cask = BrewCaskManager::new();
    let app = BrewCaskManager::new_macos_app();

    assert_eq!(cask.name(), "brew-cask");
    assert_eq!(app.name(), "macos-app");

    // A cask exists only at its current version; an inline declaration names
    // its own URL and checksum, so the pin is all it can install.
    assert!(!cask.supports_version_pins());
    assert!(app.supports_version_pins());

    // brew-cask serves Linux font casks; an .app bundle is macOS-only.
    assert_eq!(app.is_available(), cfg!(target_os = "macos"));
}

#[test]
fn declared_app_cask_rejects_a_traversing_version() {
    // `version` is joined into the install-record and journal paths, so an
    // unvalidated one could place records outside the manager's state root.
    let spec = crate::options::AppSpec {
        url: "https://example.com/a.dmg".to_string(),
        sha256: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".to_string(),
        artifact: "A.app".to_string(),
        version: "../../escape".to_string(),
    };
    assert!(declared_app_cask("nuvio", &spec).is_err());
}

#[test]
fn install_journals_are_scoped_per_manager() {
    let state = Path::new("/tmp/mise-test-state");
    let cask = cask_journal_path_in(state, CaskManager::BrewCask, "nuvio", "1.0.0");
    let app = cask_journal_path_in(state, CaskManager::MacosApp, "nuvio", "1.0.0");

    // A shared journal would let one manager's pending or failed transaction
    // hide or clean up the other's install of the same token.
    assert_ne!(cask, app);
    // brew-cask keeps its existing location, so journals written by older
    // versions are still found.
    assert_eq!(
        cask,
        state.join("brew-cask").join("nuvio").join("1.0.0.json")
    );

    assert!(!cask_journal_pending_in(
        state,
        CaskManager::MacosApp,
        "nuvio"
    ));
}

#[test]
fn a_blocked_version_is_held_back_and_changes_nothing() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    let why = "needs macOS 99 or later";
    let request = PackageRequest {
        name: "font-example".to_string(),
        version: None,
        tap_url: None,
        desired: crate::PackageDesiredState::Present,
    };
    let mut cask = test_cask("font-example", "2.0");
    cask.artifacts = vec![serde_json::json!({"font": ["Example.ttf"]})];

    // a new machine
    let state = package_state(&request, &cask, Some(why))?;
    assert_eq!(
        state.incompatible_reason(),
        Some("brew-cask:font-example: 2.0 needs macOS 99 or later")
    );
    let error = keep_installed(&cask, why, InstallMode::Install).unwrap_err();
    assert!(error.to_string().contains(why), "{error:#}");

    let receipt =
        caskroom_version_dir(CaskManager::BrewCask, "font-example", "1.0").join(".mise-cask.toml");
    file::create_dir_all(receipt.parent().unwrap())?;
    file::write(&receipt, "version = \"1.0\"\n")?;
    assert_eq!(
        package_state(&request, &cask, Some(why))?,
        PackageState::Installed {
            version: "1.0".to_string()
        }
    );
    assert_eq!(
        keep_installed(&cask, why, InstallMode::Upgrade)?,
        "kept the installed version: 2.0 needs macOS 99 or later"
    );
    assert_eq!(
        cask_update(&cask, Some(why.to_string()))?,
        PackageUpdate::held(why, "2.0")
    );

    // artifacts mise cannot read do not matter when they are not installed
    let mut unreadable = cask.clone();
    unreadable.artifacts = vec![serde_json::json!({"hologram": ["Example"]})];
    assert_eq!(
        cask_update(&unreadable, Some(why.to_string()))?,
        PackageUpdate::held(why, "2.0")
    );

    // nothing is held back from a cask that is at its version
    cask.version = "1.0".to_string();
    assert_eq!(
        cask_update(&cask, Some(why.to_string()))?.state,
        UpdateState::Current
    );
    Ok(())
}

#[test]
fn a_cask_backed_macos_app_keeps_what_the_app_needs() -> Result<()> {
    let mut cask = test_cask("example", "2.0");
    cask.sha256 = Some("0".repeat(64));
    cask.url = "https://example.com/Example.zip".to_string();
    cask.artifacts = vec![serde_json::json!({"app": ["Example.app"]})];
    cask.depends_on = serde_json::from_value(serde_json::json!({
        "macos": {">=": ["27"]},
        "arch": [{"type": "arm", "bits": 64}],
    }))?;
    let app = app_cask_from_homebrew("mine", cask.clone())?;
    assert_eq!(app.depends_on.macos, cask.depends_on.macos);
    assert_eq!(app.depends_on.arch, cask.depends_on.arch);
    Ok(())
}

#[test]
fn macos_app_status_ignores_a_same_named_homebrew_cask() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = tempfile::tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());

    // Homebrew owns a cask called "nuvio" in its Caskroom.
    let token_dir = caskroom_token_dir(CaskManager::BrewCask, "nuvio");
    file::create_dir_all(token_dir.join(".metadata/9.9.9"))?;
    file::create_dir_all(token_dir.join("9.9.9"))?;

    let spec = crate::options::AppSpec {
        url: "https://example.com/Nuvio.dmg".to_string(),
        sha256: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".to_string(),
        artifact: "Nuvio.app".to_string(),
        version: "1.1.20".to_string(),
    };
    let app_cask = declared_app_cask("nuvio", &spec)?;
    let req = PackageRequest {
        name: "nuvio".to_string(),
        version: Some("1.1.20".to_string()),
        tap_url: None,
        desired: crate::PackageDesiredState::Present,
    };

    // The macos-app entry is a different install in a different state root, so
    // Homebrew's 9.9.9 must not be reported as its state. On linux an .app is
    // unavailable, which is also proof the Homebrew probe was skipped — that
    // probe returns before the platform check.
    let state = package_state(&req, &app_cask, None)?;
    if cfg!(target_os = "macos") {
        assert_eq!(state, PackageState::Missing);
    } else {
        assert!(state.is_unavailable(), "{state:?}");
        assert!(
            state
                .unavailable_reason()
                .is_some_and(|r| r.starts_with("macos-app:")),
            "{state:?}"
        );
    }

    // The same token under brew-cask still sees Homebrew as the owner.
    let mut cask_cask = app_cask.clone();
    cask_cask.manager = CaskManager::BrewCask;
    assert!(matches!(
        package_state(&req, &cask_cask, None)?,
        PackageState::VersionMismatch { installed } if installed == "9.9.9"
    ));
    Ok(())
}

#[test]
fn rejects_a_target_that_appears_after_the_early_ownership_check() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = trusted_tempdir()?;
    let root = tmp.path().canonicalize()?;
    let _guard = BrewPrefixGuard::set(&root);
    let stage = root.join("stage");
    let caskroom = root.join("Caskroom/example/1.0.0");
    file::create_dir_all(stage.join("Example.app/Contents"))?;
    let app = AppArtifact {
        source: "Example.app".to_string(),
        target: Some("$HOMEBREW_PREFIX/Applications/Example.app".to_string()),
    };
    let opts = AppInstallOptions {
        suggest_adopt: false,
        manager: CaskManager::MacosApp,
        require_unowned: true,
        keep_caskroom_copy: true,
        adopt: false,
        verify_adopt: false,
        defer_if_running: false,
    };

    // The early check passed (nothing at the target), then something else
    // created the bundle while the archive was downloading.
    file::create_dir_all(root.join("Applications/Example.app/Contents"))?;
    mise_util::file::write(root.join("Applications/Example.app/Contents/app"), "theirs")?;

    let err = install_app(&stage, &caskroom, &app, opts)
        .unwrap_err()
        .to_string();
    assert!(err.contains("already exists"), "{err}");
    assert!(err.contains("is not owned by this entry"), "{err}");
    assert!(err.starts_with("macos-app:"), "{err}");

    // The bundle that appeared is left exactly as it was.
    assert_eq!(
        mise_util::file::read_to_string(root.join("Applications/Example.app/Contents/app"))?,
        "theirs"
    );
    Ok(())
}

#[test]
fn macos_app_refuses_a_target_whose_content_is_not_ours() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = trusted_tempdir()?;
    let root = tmp.path().canonicalize()?;
    let _guard = BrewPrefixGuard::set(&root);
    let stage = root.join("stage");
    let caskroom = root.join("Caskroom/example/1.0.0");
    file::create_dir_all(stage.join("Example.app/Contents"))?;
    mise_util::file::write(stage.join("Example.app/Contents/app"), "ours")?;
    let target = root.join("Applications/Example.app/Contents");
    file::create_dir_all(&target)?;
    mise_util::file::write(target.join("app"), "theirs")?;
    let app = AppArtifact {
        source: "Example.app".to_string(),
        target: Some("$HOMEBREW_PREFIX/Applications/Example.app".to_string()),
    };

    // A bundle that differs from the one being installed belongs to someone:
    // Homebrew, another declaration, or a person. Refuse and leave it alone.
    let err = install_app(
        &stage,
        &caskroom,
        &app,
        AppInstallOptions {
            suggest_adopt: false,
            manager: CaskManager::MacosApp,
            require_unowned: true,
            keep_caskroom_copy: true,
            adopt: false,
            verify_adopt: false,
            defer_if_running: false,
        },
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("already exists"), "{err}");
    assert!(err.contains("is not owned by this entry"), "{err}");
    assert!(err.starts_with("macos-app:"), "{err}");
    assert_eq!(
        mise_util::file::read_to_string(target.join("app"))?,
        "theirs"
    );
    Ok(())
}

#[test]
fn macos_app_adopts_an_identical_target_only_with_adopt() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = trusted_tempdir()?;
    let root = tmp.path().canonicalize()?;
    let _guard = BrewPrefixGuard::set(&root);
    let stage = root.join("stage");
    let caskroom = root.join("Caskroom/example/1.0.0");
    file::create_dir_all(stage.join("Example.app/Contents"))?;
    mise_util::file::write(stage.join("Example.app/Contents/app"), "ours")?;
    let target = root.join("Applications/Example.app/Contents");
    file::create_dir_all(&target)?;
    mise_util::file::write(target.join("app"), "ours")?;
    let app = AppArtifact {
        source: "Example.app".to_string(),
        target: Some("$HOMEBREW_PREFIX/Applications/Example.app".to_string()),
    };

    // Without adopt, an identical bundle at an unowned target is still refused.
    // Adoption records ownership and so authorizes every later replacement,
    // which is not a claim to make implicitly on someone else's app.
    let err = install_app(
        &stage,
        &caskroom,
        &app,
        AppInstallOptions {
            suggest_adopt: false,
            manager: CaskManager::MacosApp,
            require_unowned: true,
            keep_caskroom_copy: true,
            adopt: false,
            verify_adopt: false,
            defer_if_running: false,
        },
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("is not owned by this entry"), "{err}");
    assert!(err.contains("set adopt = true"), "{err}");

    // With adopt, the identical bundle is taken over in place — never swapped,
    // since a swap revokes the app's TCC grants even when content matches.
    assert_eq!(
        install_app(
            &stage,
            &caskroom,
            &app,
            AppInstallOptions {
                suggest_adopt: false,
                manager: CaskManager::MacosApp,
                require_unowned: true,
                keep_caskroom_copy: true,
                adopt: true,
                verify_adopt: true,
                defer_if_running: false,
            },
        )?,
        AppInstall::Installed {
            metadata_only: true
        }
    );
    // The bundle on disk is untouched — no copy was made beside it either.
    assert_eq!(mise_util::file::read_to_string(target.join("app"))?, "ours");
    assert!(!caskroom.join("Example.app").exists());
    Ok(())
}

/// Replacing a bundle that already matches the staged artifact resets the app's
/// macOS Privacy & Security grants for no gain, so an owned target whose
/// contents are identical must be kept in place rather than swapped.
///
/// This is reached on an ordinary re-install: an interrupted run leaves a
/// pending transaction journal, which masks the receipt's recorded version, so
/// the "already installed" skip never fires — while the receipt still proves
/// ownership and so clears the unowned-target refusal.
#[test]
fn macos_app_keeps_an_identical_owned_bundle_in_place() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = trusted_tempdir()?;
    let root = tmp.path().canonicalize()?;
    let _guard = BrewPrefixGuard::set(&root);
    let stage = root.join("stage");
    let caskroom = root.join("Caskroom/example/1.0.0");
    file::create_dir_all(stage.join("Example.app/Contents"))?;
    mise_util::file::write(stage.join("Example.app/Contents/app"), "ours")?;
    let bundle = root.join("Applications/Example.app");
    file::create_dir_all(bundle.join("Contents"))?;
    mise_util::file::write(bundle.join("Contents/app"), "ours")?;
    let app = AppArtifact {
        source: "Example.app".to_string(),
        target: Some("$HOMEBREW_PREFIX/Applications/Example.app".to_string()),
    };
    let before = bundle.symlink_metadata()?;

    // No adoption opt-in: adopt authorizes taking over someone else's app, and
    // this entry already owns this target.
    assert_eq!(
        install_app(
            &stage,
            &caskroom,
            &app,
            AppInstallOptions {
                suggest_adopt: false,
                manager: CaskManager::MacosApp,
                require_unowned: false,
                keep_caskroom_copy: true,
                adopt: false,
                verify_adopt: true,
                defer_if_running: false,
            },
        )?,
        AppInstall::Installed {
            metadata_only: false
        }
    );

    // Same inode: the bundle was never swapped, so its TCC grants survive. A
    // changed inode here is exactly the failure this manager exists to avoid.
    assert_eq!(
        std::os::unix::fs::MetadataExt::ino(&bundle.symlink_metadata()?),
        std::os::unix::fs::MetadataExt::ino(&before),
        "the identical owned bundle was replaced rather than kept in place"
    );
    assert_eq!(
        mise_util::file::read_to_string(bundle.join("Contents/app"))?,
        "ours"
    );
    // The install record still points at the installed bundle.
    assert_eq!(
        std::fs::read_link(caskroom.join("Example.app"))?,
        root.join("Applications/Example.app")
    );
    Ok(())
}

/// The counterpart to [`macos_app_keeps_an_identical_owned_bundle_in_place`]:
/// keeping the bundle is conditional on the contents matching, so an owned
/// target whose bundle differs is still replaced. Without this, "keep what we
/// own" would silently stop installing updates.
///
/// macOS-only: replacing the bundle runs `ditto`.
#[cfg(target_os = "macos")]
#[test]
fn macos_app_replaces_an_owned_bundle_that_differs() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = trusted_tempdir()?;
    let root = tmp.path().canonicalize()?;
    let _guard = BrewPrefixGuard::set(&root);
    let stage = root.join("stage");
    let caskroom = root.join("Caskroom/example/1.0.0");
    file::create_dir_all(stage.join("Example.app/Contents"))?;
    mise_util::file::write(stage.join("Example.app/Contents/app"), "new")?;
    let bundle = root.join("Applications/Example.app");
    file::create_dir_all(bundle.join("Contents"))?;
    mise_util::file::write(bundle.join("Contents/app"), "old")?;
    let app = AppArtifact {
        source: "Example.app".to_string(),
        target: Some("$HOMEBREW_PREFIX/Applications/Example.app".to_string()),
    };

    assert_eq!(
        install_app(
            &stage,
            &caskroom,
            &app,
            AppInstallOptions {
                suggest_adopt: false,
                manager: CaskManager::MacosApp,
                require_unowned: false,
                keep_caskroom_copy: true,
                adopt: false,
                verify_adopt: true,
                defer_if_running: false,
            },
        )?,
        AppInstall::Installed {
            metadata_only: false
        }
    );
    assert_eq!(
        mise_util::file::read_to_string(bundle.join("Contents/app"))?,
        "new"
    );
    Ok(())
}

/// Staging is keyed on the manager as well as the token and version, and runs
/// before the app-mutation lock. Sharing the directory would let two managers
/// installing the same token at the same version `remove_all` each other's
/// extract tree and stage the wrong payload.
#[test]
fn staging_directories_are_scoped_per_manager() -> Result<()> {
    let spec = crate::options::AppSpec {
        url: "https://example.com/Nuvio.dmg".to_string(),
        sha256: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".to_string(),
        artifact: "Nuvio.app".to_string(),
        version: "1.1.20".to_string(),
    };
    let declared = declared_app_cask("nuvio", &spec)?;
    let mut brewed = declared.clone();
    brewed.manager = CaskManager::BrewCask;
    assert_eq!(declared.token, brewed.token);
    assert_eq!(declared.version, brewed.version);

    assert_ne!(
        cask_staging_dir(&declared, "cask-extract"),
        cask_staging_dir(&brewed, "cask-extract"),
    );
    Ok(())
}

/// Ownership is per target, not per token. A receipt for one app must not
/// authorize replacing a different app the declaration later points at — by
/// renaming `artifact`, or by moving the app directory.
#[test]
fn cask_ownership_does_not_follow_a_changed_target() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let owned_path = tmp.path().join("old/Nuvio.app");
    file::create_dir_all(&owned_path)?;
    let owned = owned_path.as_path();
    let renamed_path = tmp.path().join("old/Other.app");
    let renamed = renamed_path.as_path();
    let relocated_path = tmp.path().join("new/Nuvio.app");
    let relocated = relocated_path.as_path();

    let receipt = CaskReceipt {
        schema_version: 3,
        version: "1.1.20".to_string(),
        auto_updates: false,
        metadata_only_apps: Vec::new(),
        apps: vec![owned.to_path_buf()],
        binaries: Vec::new(),
        fonts: Vec::new(),
        completions: Vec::new(),
        flight_directories: Vec::new(),
        generic: Vec::new(),
        pkg_ids: Vec::new(),
        targets: Vec::new(),
        prune_safe: true,
        prune_blocker: None,
        zap: None,
        official_tap: None,
    };

    // The recorded target may be replaced: that is an ordinary upgrade.
    assert!(!requires_unowned_target(
        CaskManager::BrewCask,
        false,
        Some(&receipt),
        owned
    ));

    // A renamed artifact names a target the receipt never covered. Without
    // this, changing `artifact` to an app someone else owns would replace it
    // while the stale receipt made the token look installed.
    assert!(requires_unowned_target(
        CaskManager::BrewCask,
        false,
        Some(&receipt),
        renamed
    ));

    // Same for the app directory moving out from under a valid receipt.
    assert!(requires_unowned_target(
        CaskManager::BrewCask,
        false,
        Some(&receipt),
        relocated
    ));

    // A first brew-cask install retains Homebrew's established overwrite
    // behavior, while macos-app still refuses an unowned target.
    assert!(!requires_unowned_target(
        CaskManager::BrewCask,
        false,
        None,
        owned
    ));
    assert!(requires_unowned_target(
        CaskManager::MacosApp,
        false,
        None,
        owned
    ));

    // A per-cask appdir is a destination the user never had Homebrew's
    // behavior for, so an unrelated app already there is not replaced.
    assert!(requires_unowned_target(
        CaskManager::BrewCask,
        true,
        None,
        owned
    ));

    // An adopted app is recorded in metadata_only_apps and is owned too.
    let adopted = CaskReceipt {
        apps: Vec::new(),
        metadata_only_apps: vec![owned.to_path_buf()],
        ..receipt
    };
    assert!(!requires_unowned_target(
        CaskManager::BrewCask,
        false,
        Some(&adopted),
        owned
    ));
    assert!(requires_unowned_target(
        CaskManager::BrewCask,
        false,
        Some(&adopted),
        renamed
    ));

    // brew-cask's Caskroom arbitrates tokens, but a new appdir destination is
    // still unowned and must not be overwritten merely because the token has
    // a receipt elsewhere.
    assert!(!requires_unowned_target(
        CaskManager::BrewCask,
        false,
        None,
        renamed
    ));
    Ok(())
}

#[cfg(unix)]
#[test]
fn app_target_ownership_does_not_follow_a_replaced_bundle_symlink() -> Result<()> {
    let tmp = trusted_tempdir()?;
    let old = tmp.path().join("old/Example.app");
    let new = tmp.path().join("new/Example.app");
    file::create_dir_all(&old)?;
    let receipt = CaskReceipt {
        schema_version: 3,
        version: "1.0.0".to_string(),
        auto_updates: false,
        metadata_only_apps: Vec::new(),
        apps: vec![old.clone()],
        binaries: Vec::new(),
        fonts: Vec::new(),
        completions: Vec::new(),
        flight_directories: Vec::new(),
        generic: Vec::new(),
        pkg_ids: Vec::new(),
        targets: Vec::new(),
        prune_safe: false,
        prune_blocker: None,
        zap: None,
        official_tap: None,
    };
    file::create_dir_all(new.parent().unwrap())?;
    file::remove_all(&old)?;
    file::create_dir_all(&new)?;
    std::os::unix::fs::symlink(&new, &old)?;

    assert!(paths_resolve_to_same_target(&old, &new));
    assert!(requires_unowned_target(
        CaskManager::BrewCask,
        false,
        Some(&receipt),
        &new
    ));
    Ok(())
}

/// The descriptor-bound fingerprint must agree with the path-based one exactly.
/// Receipts on disk store these digests, so any divergence would make every
/// installed cask look modified.
#[test]
fn descriptor_bound_fingerprint_matches_the_path_based_one() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().canonicalize()?;
    let bundle = root.join("Example.app");

    // A tree with every entry kind the digest distinguishes, nested, plus
    // names that sort differently as bytes than as path components.
    file::create_dir_all(bundle.join("Contents/MacOS"))?;
    file::create_dir_all(bundle.join("Contents/Resources/nested/deeper"))?;
    file::create_dir_all(bundle.join("Contents/empty-dir"))?;
    mise_util::file::write(bundle.join("Contents/Info.plist"), "plist")?;
    mise_util::file::write(bundle.join("Contents/MacOS/Example"), "binary\0bytes")?;
    mise_util::file::write(bundle.join("Contents/Resources/a.txt"), "")?;
    mise_util::file::write(
        bundle.join("Contents/Resources/a-b.txt"),
        "dash sorts before /",
    )?;
    mise_util::file::write(
        bundle.join("Contents/Resources/nested/deeper/leaf"),
        "leaf contents",
    )?;
    std::os::unix::fs::symlink("MacOS/Example", bundle.join("Contents/link"))?;
    std::os::unix::fs::symlink("../../nowhere", bundle.join("Contents/Resources/dangling"))?;

    let parent = nix::dir::Dir::open(
        root.as_path(),
        nix::fcntl::OFlag::O_RDONLY | nix::fcntl::OFlag::O_DIRECTORY,
        nix::sys::stat::Mode::empty(),
    )?;
    let name = std::ffi::OsStr::new("Example.app");

    assert_eq!(
        cask_target_fingerprint_at(&parent, name)?,
        cask_target_fingerprint(&bundle)?,
    );

    // A missing entry is an error, not a digest of nothing.
    assert!(cask_target_fingerprint_at(&parent, std::ffi::OsStr::new("file")).is_err());

    // The other two kinds at the top level, not just inside a directory walk.
    mise_util::file::write(root.join("file"), "top level file")?;
    std::os::unix::fs::symlink("file", root.join("link"))?;
    assert_eq!(
        cask_target_fingerprint_at(&parent, std::ffi::OsStr::new("file"))?,
        cask_target_fingerprint(&root.join("file"))?,
    );
    assert_eq!(
        cask_target_fingerprint_at(&parent, std::ffi::OsStr::new("link"))?,
        cask_target_fingerprint(&root.join("link"))?,
    );

    // A change anywhere in the tree must move the digest, or the comparison
    // this protects would accept a modified bundle.
    let before = cask_target_fingerprint_at(&parent, name)?;
    mise_util::file::write(
        bundle.join("Contents/Resources/nested/deeper/leaf"),
        "changed",
    )?;
    assert_ne!(cask_target_fingerprint_at(&parent, name)?, before);
    Ok(())
}

/// `O_NOFOLLOW` refuses a symlink, but not a directory swapped for another
/// directory between the `fstatat` that classified it and the `openat` that
/// reads it. The race cannot be run deterministically, so the swap is
/// performed directly against a stale classification.
#[test]
fn fingerprint_refuses_an_entry_replaced_after_classification() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().canonicalize()?;
    file::create_dir_all(root.join("a"))?;
    mise_util::file::write(root.join("a/marker"), "original")?;

    let parent = nix::dir::Dir::open(
        root.as_path(),
        nix::fcntl::OFlag::O_RDONLY | nix::fcntl::OFlag::O_DIRECTORY,
        nix::sys::stat::Mode::empty(),
    )?;
    let name = std::ffi::OsStr::new("a");
    let classified =
        nix::sys::stat::fstatat(&parent, name, nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW)?;

    // Unchanged: the descriptor is the entry that was classified.
    assert!(open_verified_at(&parent, name, &classified, nix::fcntl::OFlag::O_DIRECTORY).is_ok());

    // Replaced by a different directory — same kind, so O_NOFOLLOW and
    // O_DIRECTORY both still succeed and only the identity check catches it.
    file::create_dir_all(root.join("b"))?;
    mise_util::file::write(root.join("b/marker"), "attacker")?;
    file::remove_all(root.join("a"))?;
    std::fs::rename(root.join("b"), root.join("a"))?;

    let err = open_verified_at(&parent, name, &classified, nix::fcntl::OFlag::O_DIRECTORY)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("was replaced while being fingerprinted"),
        "{err}"
    );
    Ok(())
}

/// A symlink cannot be pinned by a descriptor, so `readlinkat` resolves the
/// name each time. The replacement is therefore detected rather than
/// prevented, and the swap is performed directly against a stale
/// classification because the race cannot be run deterministically.
#[test]
fn fingerprint_refuses_a_symlink_replaced_after_classification() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().canonicalize()?;
    std::os::unix::fs::symlink("original", root.join("s"))?;

    let parent = nix::dir::Dir::open(
        root.as_path(),
        nix::fcntl::OFlag::O_RDONLY | nix::fcntl::OFlag::O_DIRECTORY,
        nix::sys::stat::Mode::empty(),
    )?;
    let name = std::ffi::OsStr::new("s");
    let classified =
        nix::sys::stat::fstatat(&parent, name, nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW)?;

    // Unchanged: the target is read and returned verbatim.
    assert_eq!(
        read_link_verified_at(&parent, name, &classified)?,
        b"original".to_vec()
    );

    // Repointed at something else. The link is still a link, so only the
    // identity recheck distinguishes it.
    //
    // The substitute is created before the original is unlinked, so it cannot
    // be handed the original's inode number by a filesystem that recycles
    // them — which would make the recheck pass and this test flake.
    std::os::unix::fs::symlink("attacker", root.join("t"))?;
    file::remove_all(root.join("s"))?;
    std::fs::rename(root.join("t"), root.join("s"))?;

    let replaced =
        nix::sys::stat::fstatat(&parent, name, nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW)?;
    assert_ne!(
        (replaced.st_dev, replaced.st_ino),
        (classified.st_dev, classified.st_ino),
        "the substitute reused the original identity, so the swap was not observable"
    );

    let err = read_link_verified_at(&parent, name, &classified)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("was replaced while being fingerprinted"),
        "{err}"
    );
    Ok(())
}

/// A same-version retarget must not be reported installed. The recorded
/// version still matches, but the declared app is not installed anywhere, so
/// skipping would silently do nothing and the unowned-target policy would
/// never run.
#[test]
fn macos_app_same_version_retarget_is_not_already_installed() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let appdir = tempfile::tempdir()?;
    let mut guard = EnvVarGuard::new();
    guard.set(APP_DIR_ENV, appdir.path());

    let spec = crate::options::AppSpec {
        url: "https://example.com/Nuvio.dmg".to_string(),
        sha256: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".to_string(),
        artifact: "Other.app".to_string(),
        version: "1.1.20".to_string(),
    };
    let cask = declared_app_cask("nuvio", &spec)?;
    let artifacts = cask_artifacts(&cask)?;

    // Built with the same resolver the installer records with, not by joining
    // the appdir by hand: `app_target_path` canonicalizes, and on macOS a
    // temporary directory under /var resolves to /private/var, so a
    // hand-built path would never match and the test would pass or fail for
    // the wrong reason.
    let owned_app = {
        let previous = crate::options::AppSpec {
            artifact: "Nuvio.app".to_string(),
            ..spec.clone()
        };
        let previous_cask = declared_app_cask("nuvio", &previous)?;
        let previous_artifacts = cask_artifacts(&previous_cask)?;
        app_target_path(previous_artifacts.apps[0].target_name()?)?
    };

    // The receipt owns the previously declared app, at the same version.
    let receipt = CaskReceipt {
        schema_version: 3,
        version: "1.1.20".to_string(),
        auto_updates: false,
        metadata_only_apps: Vec::new(),
        apps: vec![owned_app],
        binaries: Vec::new(),
        fonts: Vec::new(),
        completions: Vec::new(),
        flight_directories: Vec::new(),
        generic: Vec::new(),
        pkg_ids: Vec::new(),
        targets: Vec::new(),
        prune_safe: true,
        prune_blocker: None,
        zap: None,
        official_tap: None,
    };

    // The declaration now names Other.app, which that receipt does not cover.
    assert!(!declared_apps_are_owned(&cask, &artifacts, Some(&receipt))?);
    assert_eq!(
        installed_skip_reason(
            &cask,
            &artifacts,
            Some(&receipt),
            Some("1.1.20"),
            InstallMode::Install
        )?,
        None,
        "a retarget must not be skipped as already installed"
    );

    // Back to the recorded app: ordinary already-installed skip applies again.
    let same = crate::options::AppSpec {
        artifact: "Nuvio.app".to_string(),
        ..spec
    };
    let same_cask = declared_app_cask("nuvio", &same)?;
    let same_artifacts = cask_artifacts(&same_cask)?;
    assert!(declared_apps_are_owned(
        &same_cask,
        &same_artifacts,
        Some(&receipt)
    )?);
    assert_eq!(
        installed_skip_reason(
            &same_cask,
            &same_artifacts,
            Some(&receipt),
            Some("1.1.20"),
            InstallMode::Install
        )?,
        Some("already installed")
    );
    Ok(())
}

/// An app that appears after the ownership check but before activation must
/// survive. The bundle copies take long enough for Homebrew or a person to
/// create one, and the ordinary swap would move it aside and then delete it.
#[test]
fn activation_refuses_an_app_that_appeared_during_staging() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = trusted_tempdir()?;
    let root = tmp.path().canonicalize()?;
    let parent = open_trusted_directory(&root, Path::new(""), true, false)?;

    // mise's staged replacement, ready to activate.
    let staged = root.join(".mise-tmp-test/Example.app");
    file::create_dir_all(staged.join("Contents"))?;
    mise_util::file::write(staged.join("Contents/marker"), "ours")?;

    // Someone else's app lands at the target while the copies were running.
    let target = root.join("Example.app");
    file::create_dir_all(target.join("Contents"))?;
    mise_util::file::write(target.join("Contents/marker"), "theirs")?;
    let before = target.symlink_metadata()?;

    let stage = open_dir_nofollow_at(&parent.fd, ".mise-tmp-test")?;
    let err = swap_app_at(
        &parent,
        std::ffi::OsStr::new("Example.app"),
        &stage,
        std::ffi::OsStr::new("Example.mise-old-test"),
        false,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("appeared at the destination"), "{err}");

    // Untouched: same contents, same inode, not moved aside.
    assert_eq!(
        mise_util::file::read_to_string(target.join("Contents/marker"))?,
        "theirs"
    );
    assert_eq!(
        std::os::unix::fs::MetadataExt::ino(&target.symlink_metadata()?),
        std::os::unix::fs::MetadataExt::ino(&before),
        "the foreign app was replaced rather than left alone"
    );
    assert!(!root.join("Example.mise-old-test").exists());

    // A rename failure must not leave the placeholder behind: a later apply
    // would read that empty bundle as a foreign app and refuse forever.
    file::remove_all(&target)?;
    let empty_stage = create_stage_dir_at(&parent.fd, std::ffi::OsStr::new(".mise-empty"))?;
    assert!(
        swap_app_at(
            &parent,
            std::ffi::OsStr::new("Example.app"),
            &empty_stage,
            std::ffi::OsStr::new("Example.mise-old-test"),
            false,
        )
        .is_err()
    );
    assert!(
        !target.exists(),
        "an empty placeholder was left at the target"
    );

    // With ownership, replacement is still what happens, and the swap reports
    // it so the caller warns about the lost Privacy & Security grants.
    file::create_dir_all(target.join("Contents"))?;
    mise_util::file::write(target.join("Contents/marker"), "theirs")?;
    assert!(swap_app_at(
        &parent,
        std::ffi::OsStr::new("Example.app"),
        &stage,
        std::ffi::OsStr::new("Example.mise-old-test"),
        true,
    )?);
    assert_eq!(
        mise_util::file::read_to_string(target.join("Contents/marker"))?,
        "ours"
    );
    assert!(
        !staged.exists(),
        "the staged bundle was copied rather than moved out of the stage"
    );
    Ok(())
}

#[test]
fn homebrew_receipt_needs_a_release_that_verifies_uninstall_recovery() {
    let min = MIN_SAFE_HOMEBREW;
    assert!(homebrew_version_at_least("Homebrew 6.0.22\n", min));
    assert!(homebrew_version_at_least(
        "Homebrew 7.0.11-24-g2833c25\nHomebrew/homebrew-core",
        min
    ));
    assert!(!homebrew_version_at_least("Homebrew 6.0.21\n", min));
    assert!(!homebrew_version_at_least("Homebrew 5.9.99\n", min));
    assert!(!homebrew_version_at_least("Homebrew\n", min));
    assert!(!homebrew_version_at_least("", min));
}

#[test]
fn requested_tokens_use_the_last_segment_of_a_tapped_name() {
    let requests = ["foo", "homebrew/cask/bar"].map(|name| PackageRequest {
        name: name.to_string(),
        version: None,
        tap_url: None,
        desired: crate::PackageDesiredState::Present,
    });
    let tokens = requested_tokens(&requests);
    assert!(tokens.contains("foo") && tokens.contains("bar"));
    assert_eq!(tokens.len(), 2);
}

#[test]
fn parses_tap_cask_installer_object() -> Result<()> {
    let mut cask = test_cask("flux-markdown", "1.0.0");
    cask.artifacts = vec![serde_json::json!({
        "installer": {"script": {
            "executable": "install-flux-markdown.sh",
            "args": ["--appdir", "/Applications"],
            "sudo": false
        }}
    })];

    assert_eq!(
        cask_artifacts(&cask)?.installers,
        [InstallerArtifact {
            executable: "install-flux-markdown.sh".to_string(),
            args: vec!["--appdir".to_string(), "/Applications".to_string()],
            sudo: false,
        }]
    );

    cask.artifacts = vec![serde_json::json!({"installer": "oops"})];
    let err = cask_artifacts(&cask).unwrap_err().to_string();
    assert_eq!(
        err,
        "brew-cask:flux-markdown: installer metadata must be an array or object"
    );
    Ok(())
}

/// Extracted entries lose group and other write bits, so a vendor archive
/// with 777 directories is not installed writable by everyone. Symlinks are
/// left alone.
#[cfg(unix)]
#[test]
fn extracted_cask_entries_lose_shared_write_bits() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("cask-extract");
    let contents = root.join("WhatsApp.app/Contents");
    file::create_dir_all(contents.join("MacOS"))?;
    std::fs::write(contents.join("MacOS/WhatsApp"), "")?;
    std::fs::write(contents.join("Info.plist"), "")?;
    std::os::unix::fs::symlink("MacOS/WhatsApp", contents.join("link"))?;
    // A link out of the tree must not carry the chmod to its target.
    let outside = tmp.path().join("outside");
    std::fs::write(&outside, "")?;
    std::os::unix::fs::symlink(&outside, contents.join("escape"))?;
    let set = |path: &Path, mode: u32| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
    };
    for dir in [
        &root,
        &root.join("WhatsApp.app"),
        &contents,
        &contents.join("MacOS"),
    ] {
        set(dir, 0o777)?;
    }
    set(&contents.join("MacOS/WhatsApp"), 0o777)?;
    set(&contents.join("Info.plist"), 0o664)?;
    set(&outside, 0o666)?;

    clear_shared_write_bits(&root)?;

    for entry in walkdir::WalkDir::new(&root) {
        let entry = entry?;
        let metadata = entry.path().symlink_metadata()?;
        if metadata.file_type().is_symlink() {
            continue;
        }
        assert_eq!(
            metadata.permissions().mode() & 0o022,
            0,
            "{}",
            entry.path().display()
        );
    }
    let mode =
        |path: &Path| -> Result<u32> { Ok(path.symlink_metadata()?.permissions().mode() & 0o777) };
    assert_eq!(mode(&contents)?, 0o755);
    assert_eq!(mode(&contents.join("MacOS/WhatsApp"))?, 0o755);
    assert_eq!(mode(&contents.join("Info.plist"))?, 0o644);
    assert_eq!(mode(&outside)?, 0o666);
    Ok(())
}

/// A bundle anyone can write to cannot be read, and the skip reason says so.
#[cfg(unix)]
#[test]
fn unreadable_app_version_reason_names_a_world_writable_bundle() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir()?;
    let app = tmp.path().join("WhatsApp.app");
    file::create_dir_all(app.join("Contents"))?;
    // Fixed modes, so the result does not depend on the process umask.
    std::fs::set_permissions(&app, std::fs::Permissions::from_mode(0o755))?;
    std::fs::set_permissions(app.join("Contents"), std::fs::Permissions::from_mode(0o755))?;
    assert_eq!(
        unreadable_app_version_reason(&app),
        "skipped: installed app version is unreadable"
    );
    // A group the current user is in may write, as `open_trusted_directory`
    // allows; a file is not a directory the reader walks through.
    std::fs::set_permissions(app.join("Contents"), std::fs::Permissions::from_mode(0o775))?;
    assert_eq!(
        unreadable_app_version_reason(&app),
        "skipped: installed app version is unreadable"
    );
    let file_app = tmp.path().join("File.app");
    std::fs::write(&file_app, "")?;
    std::fs::set_permissions(&file_app, std::fs::Permissions::from_mode(0o666))?;
    assert_eq!(
        unreadable_app_version_reason(&file_app),
        "skipped: installed app version is unreadable"
    );
    std::fs::set_permissions(app.join("Contents"), std::fs::Permissions::from_mode(0o777))?;
    assert_eq!(
        unreadable_app_version_reason(&app),
        "skipped: installed app is writable by other users; run `chmod -R go-w` on it to allow upgrades"
    );
    Ok(())
}

/// The replacement warning only suggests `adopt` when it would have kept the
/// existing bundle: never for an upgrade, an owned app, or an opt-in already on.
#[cfg(unix)]
#[test]
fn replacing_app_warning_suggests_adopt_only_when_it_helps() {
    let target = Path::new("/Applications/WhatsApp.app");
    let plain = replacing_app_warning(target, false);
    assert!(plain.starts_with("brew-cask: replacing /Applications/WhatsApp.app"));
    assert!(plain.ends_with("re-grant them in System Settings if prompted."));
    assert!(!plain.contains("adopt"));
    let hinted = replacing_app_warning(target, true);
    assert!(hinted.starts_with(&plain));
    assert!(hinted.ends_with("set adopt = true or [bootstrap.brew] adopt = true"));
}

/// The decision behind the hint: only a first brew-cask install over an app
/// mise does not own, with `adopt` off, would have kept the app with `adopt`.
#[test]
fn adopt_is_suggested_only_for_a_first_install_over_an_unowned_app() -> Result<()> {
    // Ownership is checked against the filesystem, so use a real bundle in a
    // temporary directory rather than whatever the host has installed.
    let tmp = trusted_tempdir()?;
    let target_buf = tmp.path().join("WhatsApp.app");
    file::create_dir_all(&target_buf)?;
    let target = target_buf.as_path();
    let receipt = |apps: Vec<PathBuf>| CaskReceipt {
        schema_version: 3,
        version: "26.43.27".to_string(),
        auto_updates: true,
        metadata_only_apps: Vec::new(),
        apps,
        binaries: Vec::new(),
        fonts: Vec::new(),
        completions: Vec::new(),
        flight_directories: Vec::new(),
        generic: Vec::new(),
        pkg_ids: Vec::new(),
        targets: Vec::new(),
        prune_safe: false,
        prune_blocker: None,
        zap: None,
        official_tap: None,
    };
    let owned = receipt(vec![target.to_path_buf()]);
    let elsewhere = receipt(vec![tmp.path().join("Other.app")]);
    let brew = CaskManager::BrewCask;

    // First install over an app mise does not own, adopt off: the hint helps.
    assert!(adopt_would_keep_app(brew, false, false, None, target));
    assert!(adopt_would_keep_app(
        brew,
        false,
        false,
        Some(&elsewhere),
        target
    ));
    // Upgrade of an installed cask (#16206), with adopt off or on.
    assert!(!adopt_would_keep_app(
        brew,
        false,
        true,
        Some(&owned),
        target
    ));
    assert!(!adopt_would_keep_app(
        brew,
        true,
        true,
        Some(&owned),
        target
    ));
    // A target mise already owns, even with no installed version recorded.
    assert!(!adopt_would_keep_app(
        brew,
        false,
        false,
        Some(&owned),
        target
    ));
    // adopt already on.
    assert!(!adopt_would_keep_app(brew, true, false, None, target));
    // macos-app refuses an unowned target before the swap.
    assert!(!adopt_would_keep_app(
        CaskManager::MacosApp,
        false,
        false,
        None,
        target
    ));
    Ok(())
}

#[test]
fn cask_zap_record_keeps_file_directives_and_names_the_rest() {
    let mut cask = test_cask("example", "1.0.0");
    cask.artifacts = vec![
        serde_json::json!({"uninstall": [{"trash": "~/not-zap"}]}),
        serde_json::json!({"zap": [{
            "trash": ["~/Library/Caches/example", "~/.example"],
            "delete": "~/Library/Logs/example",
            "rmdir": "~/Library/Application Support/Example",
            "pkgutil": "com.example.pkg",
            "script": {"executable": "cleanup"},
        }]}),
    ];

    let record = CaskZapRecord::from_cask(&cask);

    assert_eq!(record.trash, ["~/Library/Caches/example", "~/.example"]);
    assert_eq!(record.delete, ["~/Library/Logs/example"]);
    assert_eq!(record.rmdir, ["~/Library/Application Support/Example"]);
    assert_eq!(record.unsupported, ["pkgutil", "script"]);
}

#[test]
fn cask_zap_overlap_ignores_case_and_goes_both_ways() {
    let dir = Path::new("/Users/me/Library/Caches/Example");
    let inside = Path::new("/Users/me/library/caches/example/db");
    assert!(paths_overlap(dir, inside));
    assert!(paths_overlap(inside, dir));
    assert!(!paths_overlap(
        dir,
        Path::new("/Users/me/Library/Caches/Example2")
    ));
}

#[test]
fn cask_zap_wildcards_must_name_one_app() {
    for specific in [
        "com.example.*",
        "*.com.example.app",
        "com.example.app.sfl*",
        "com.example*.plist",
        "*.com.microsoft.office",
        ".example*",
    ] {
        assert!(wildcard_is_specific(specific), "{specific}");
    }
    for broad in [
        "*",
        "com.*",
        "com.*.plist",
        "*.plist",
        "*.savedState",
        "*.com.apple",
        "*.com.apple.plist",
        "*a*.*b*.*c*.plist",
        "a*",
    ] {
        assert!(!wildcard_is_specific(broad), "{broad}");
    }
}

#[cfg(unix)]
#[test]
fn cask_zap_checks_the_listed_path_behind_a_symlinked_parent() -> Result<()> {
    let _lock = ENV_LOCK.lock().unwrap();
    let tmp = trusted_tempdir()?;
    let root = tmp.path().canonicalize()?;
    let prefix = root.join("prefix");
    let home = root.join("home");
    let _guard = BrewPrefixGuard::set(&prefix);
    file::create_dir_all(home.join("real/Preferences"))?;
    std::os::unix::fs::symlink(home.join("real"), home.join("Library"))?;
    write_zap_test_cask(
        &prefix.join("Caskroom"),
        "example",
        Some(CaskZapRecord {
            trash: vec!["~/Library/Preferences".to_string()],
            ..Default::default()
        }),
    )?;
    let state_dir = root.join("state");
    let mut plan = cask_prune_plan_from_tokens(&BTreeSet::new(), &state_dir, false)?;

    plan_cask_zap_in(&mut plan, &home, &state_dir, &[])?;

    let zap = plan.remove[0].zap.as_ref().unwrap();
    assert!(zap.actions.is_empty());
    assert!(zap.notes[0].contains("it is shared by many apps"));
    Ok(())
}

#[cfg(unix)]
fn write_zap_test_cask(caskroom: &Path, token: &str, zap: Option<CaskZapRecord>) -> Result<()> {
    let mut cask = test_cask(token, "1.0.0");
    cask.artifacts = Vec::new();
    let version_dir = caskroom.join(token).join("1.0.0");
    file::create_dir_all(&version_dir)?;
    let target = caskroom.parent().unwrap().join("bin").join(token);
    file::create_dir_all(target.parent().unwrap())?;
    let staged = version_dir.join(token);
    file::write(&staged, token)?;
    std::os::unix::fs::symlink(&staged, &target)?;
    let receipt = CaskReceipt {
        schema_version: 3,
        version: cask.version.clone(),
        auto_updates: false,
        metadata_only_apps: Vec::new(),
        apps: Vec::new(),
        binaries: vec![target.clone()],
        fonts: Vec::new(),
        completions: Vec::new(),
        flight_directories: Vec::new(),
        generic: Vec::new(),
        pkg_ids: Vec::new(),
        targets: vec![CaskTargetRecord {
            fingerprint: cask_target_fingerprint(&target)?,
            path: target,
            uninstall: None,
        }],
        prune_safe: true,
        prune_blocker: None,
        zap,
        official_tap: None,
    };
    file::write(
        version_dir.join(".mise-cask.toml"),
        toml::to_string_pretty(&receipt)?,
    )?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn cask_zap_removes_only_what_is_safely_the_casks_own() -> Result<()> {
    let _lock = ENV_LOCK.lock().unwrap();
    let tmp = trusted_tempdir()?;
    let root = tmp.path().canonicalize()?;
    let prefix = root.join("prefix");
    let home = root.join("home");
    let outside = root.join("outside");
    let _guard = BrewPrefixGuard::set(&prefix);
    for dir in [
        "Library/Caches/example",
        "Library/Caches/shared",
        "Library/Application Support/Example",
        "Library/Preferences",
        "Documents",
        ".ssh",
    ] {
        file::create_dir_all(home.join(dir))?;
    }
    file::create_dir_all(outside.join("victim"))?;
    std::os::unix::fs::symlink(&outside, home.join("escape"))?;
    file::write(home.join("Library/Preferences/com.example.app.plist"), "a")?;
    file::write(home.join("Library/Preferences/com.other.app.plist"), "b")?;
    file::write(
        home.join("Library/Application Support/Example/.DS_Store"),
        "",
    )?;
    file::write(home.join(".ssh/id"), "key")?;
    let strings = |values: &[&str]| values.iter().map(ToString::to_string).collect::<Vec<_>>();
    write_zap_test_cask(
        &prefix.join("Caskroom"),
        "example",
        Some(CaskZapRecord {
            delete: strings(&["~/Library/Preferences/com.example.*"]),
            trash: strings(&[
                "~/Library/Caches/example",
                "~/Library/Caches/shared",
                "~/Library/Caches/missing",
                "~/Library/Preferences/*.plist",
                "~/Documents",
                "~/.ssh/id",
                "~/escape/victim",
                "/Library/Caches/system",
                "~/../outside/victim",
            ]),
            rmdir: strings(&["~/Library/Application Support/Example"]),
            unsupported: strings(&["launchctl"]),
        }),
    )?;
    write_zap_test_cask(
        &prefix.join("Caskroom"),
        "keeper",
        Some(CaskZapRecord {
            trash: strings(&["~/Library/Caches/shared"]),
            ..Default::default()
        }),
    )?;
    let state_dir = root.join("state");
    let keep = BTreeSet::from(["keeper".to_string()]);
    let mut plan = cask_prune_plan_from_tokens(&keep, &state_dir, false)?;

    plan_cask_zap_in(&mut plan, &home, &state_dir, std::slice::from_ref(&prefix))?;

    let zap = plan.remove[0].zap.clone().unwrap();
    let described = zap.describe().collect::<Vec<_>>();
    assert_eq!(
        described,
        [
            format!(
                "trash {}",
                home.join("Library/Preferences/com.example.app.plist")
                    .display()
            ),
            format!("trash {}", home.join("Library/Caches/example").display()),
            format!(
                "rmdir if empty {}",
                home.join("Library/Application Support/Example").display()
            ),
        ]
    );
    let notes = zap.notes.join("\n");
    for expected in [
        "launchctl",
        "the installed cask keeper also lists it",
        "its wildcard could match unrelated files",
        "it is shared by many apps",
        "it holds keys or credentials",
        "it leads outside your home directory",
        "it is not inside your home directory",
        "it is not a plain path",
    ] {
        assert!(notes.contains(expected), "missing {expected:?} in {notes}");
    }

    assert_eq!(apply_cask_prune_plan_in(&plan, false, &state_dir)?, 1);

    assert!(
        !home
            .join("Library/Preferences/com.example.app.plist")
            .exists()
    );
    assert!(
        home.join("Library/Preferences/com.other.app.plist")
            .exists()
    );
    assert!(!home.join("Library/Caches/example").exists());
    assert!(home.join("Library/Caches/shared").exists());
    assert!(!home.join("Library/Application Support/Example").exists());
    assert!(home.join(".ssh/id").exists());
    assert!(outside.join("victim").exists());
    let trashed = std::fs::read_dir(home.join(".Trash"))?
        .next()
        .unwrap()?
        .path();
    assert!(trashed.join("example").is_dir());
    Ok(())
}

#[cfg(unix)]
#[test]
fn cask_zap_reports_receipts_without_a_recorded_stanza() -> Result<()> {
    let _lock = ENV_LOCK.lock().unwrap();
    let tmp = trusted_tempdir()?;
    let root = tmp.path().canonicalize()?;
    let prefix = root.join("prefix");
    let _guard = BrewPrefixGuard::set(&prefix);
    write_zap_test_cask(&prefix.join("Caskroom"), "example", None)?;
    let state_dir = root.join("state");
    let mut plan = cask_prune_plan_from_tokens(&BTreeSet::new(), &state_dir, false)?;

    plan_cask_zap_in(&mut plan, &root, &state_dir, &[])?;

    let zap = plan.remove[0].zap.as_ref().unwrap();
    assert!(zap.actions.is_empty());
    assert!(zap.notes[0].contains("before mise recorded zap steps"));
    Ok(())
}

#[cfg(unix)]
#[test]
fn cask_zap_keeps_what_a_cask_that_was_not_removed_shares() -> Result<()> {
    let _lock = ENV_LOCK.lock().unwrap();
    let tmp = trusted_tempdir()?;
    let root = tmp.path().canonicalize()?;
    let prefix = root.join("prefix");
    let home = root.join("home");
    let _guard = BrewPrefixGuard::set(&prefix);
    file::create_dir_all(home.join("Library/Caches/shared"))?;
    file::create_dir_all(home.join("Library/Caches/first"))?;
    for (token, paths) in [
        (
            "first",
            vec!["~/Library/Caches/first", "~/Library/Caches/shared"],
        ),
        ("second", vec!["~/Library/Caches/shared"]),
    ] {
        write_zap_test_cask(
            &prefix.join("Caskroom"),
            token,
            Some(CaskZapRecord {
                trash: paths.into_iter().map(str::to_string).collect(),
                ..Default::default()
            }),
        )?;
    }
    let state_dir = root.join("state");
    let mut plan = cask_prune_plan_from_tokens(&BTreeSet::new(), &state_dir, false)?;
    plan_cask_zap_in(&mut plan, &home, &state_dir, &[])?;
    assert_eq!(plan.remove[0].zap.as_ref().unwrap().actions.len(), 2);
    // `second` changes after planning, so only `first` is removed.
    let target = prefix.join("bin/second");
    std::fs::remove_file(&target)?;
    file::write(&target, "replaced")?;

    assert_eq!(apply_cask_prune_plan_in(&plan, false, &state_dir)?, 1);

    assert!(!home.join("Library/Caches/first").exists());
    assert!(home.join("Library/Caches/shared").exists());
    Ok(())
}

#[cfg(unix)]
#[test]
fn cask_zap_keeps_files_inside_another_casks_app() -> Result<()> {
    let _lock = ENV_LOCK.lock().unwrap();
    let tmp = trusted_tempdir()?;
    let root = tmp.path().canonicalize()?;
    let prefix = root.join("prefix");
    let home = root.join("home");
    let _guard = BrewPrefixGuard::set(&prefix);
    let app = home.join("Applications/Keeper.app");
    file::create_dir_all(app.join("Contents"))?;
    file::write(app.join("Contents/settings"), "keep")?;
    write_zap_test_cask(
        &prefix.join("Caskroom"),
        "example",
        Some(CaskZapRecord {
            delete: vec!["~/Applications/Keeper.app/Contents/settings".to_string()],
            ..Default::default()
        }),
    )?;
    write_zap_test_cask(&prefix.join("Caskroom"), "keeper", None)?;
    let receipt_dir = prefix.join("Caskroom/keeper/1.0.0");
    let mut receipt = read_receipt(&receipt_dir)?.unwrap();
    receipt.apps = vec![app.clone()];
    file::write(
        receipt_dir.join(".mise-cask.toml"),
        toml::to_string_pretty(&receipt)?,
    )?;
    let state_dir = root.join("state");
    let keep = BTreeSet::from(["keeper".to_string()]);
    let mut plan = cask_prune_plan_from_tokens(&keep, &state_dir, false)?;

    plan_cask_zap_in(&mut plan, &home, &state_dir, &[])?;

    let zap = plan.remove[0].zap.as_ref().unwrap();
    assert!(zap.actions.is_empty());
    assert!(zap.notes[0].contains("another installed cask's files"));
    Ok(())
}

#[cfg(unix)]
#[test]
fn cask_zap_keeps_what_a_forced_prune_keeps() -> Result<()> {
    let _lock = ENV_LOCK.lock().unwrap();
    let tmp = trusted_tempdir()?;
    let root = tmp.path().canonicalize()?;
    let prefix = root.join("prefix");
    let home = root.join("home");
    let _guard = BrewPrefixGuard::set(&prefix);
    file::create_dir_all(home.join("tool"))?;
    // The receipt reaches the kept file through a symlinked parent.
    std::os::unix::fs::symlink(home.join("tool"), home.join("link"))?;
    write_zap_test_cask(
        &prefix.join("Caskroom"),
        "example",
        Some(CaskZapRecord {
            trash: vec!["~/tool".to_string()],
            ..Default::default()
        }),
    )?;
    // A target in no allowed root, which a forced prune leaves in place
    let kept = home.join("link/kept");
    file::write(&kept, "mine")?;
    let receipt_dir = prefix.join("Caskroom/example/1.0.0");
    let mut receipt = read_receipt(&receipt_dir)?.unwrap();
    receipt.targets[0] = CaskTargetRecord {
        fingerprint: cask_target_fingerprint(&kept)?,
        path: kept.clone(),
        uninstall: None,
    };
    receipt.binaries = Vec::new();
    receipt.prune_safe = false;
    file::write(
        receipt_dir.join(".mise-cask.toml"),
        toml::to_string_pretty(&receipt)?,
    )?;
    let state_dir = root.join("state");
    let mut plan = cask_prune_plan_from_tokens(&BTreeSet::new(), &state_dir, true)?;

    plan_cask_zap_in(&mut plan, &home, &state_dir, &[])?;

    let zap = plan.remove[0].zap.as_ref().unwrap();
    assert!(zap.actions.is_empty());
    assert!(zap.notes[0].contains("the forced prune keeps"));
    assert_eq!(apply_cask_prune_plan_in(&plan, false, &state_dir)?, 1);
    assert!(kept.exists());
    Ok(())
}

#[cfg(unix)]
#[test]
fn cask_zap_trash_stays_in_home_and_never_overwrites() -> Result<()> {
    let tmp = trusted_tempdir()?;
    let root = tmp.path().canonicalize()?;
    let home = root.join("home");
    let outside = root.join("outside");
    file::create_dir_all(&home)?;
    file::create_dir_all(&outside)?;
    for (path, body) in [("a/2", "two"), ("a/name", "first"), ("b/name", "second")] {
        file::create_dir_all(home.join(path).parent().unwrap())?;
        file::write(home.join(path), body)?;
    }
    let mut folder = None;
    for path in ["a/2", "a/name", "b/name"] {
        move_to_trash(&home, "example", &mut folder, &home.join(path))?;
    }
    let folder = folder.unwrap();
    assert_eq!(file::read_to_string(folder.join("name"))?, "first");
    assert_eq!(file::read_to_string(folder.join("3/name"))?, "second");

    std::fs::remove_dir_all(home.join(".Trash"))?;
    std::os::unix::fs::symlink(&outside, home.join(".Trash"))?;
    file::write(home.join("file"), "stay")?;
    assert!(move_to_trash(&home, "example", &mut None, &home.join("file")).is_err());
    assert!(home.join("file").exists());
    assert!(std::fs::read_dir(&outside)?.next().is_none());
    Ok(())
}

#[cfg(unix)]
#[test]
fn cask_zap_sees_a_recorded_link_through_a_symlinked_parent() -> Result<()> {
    let tmp = trusted_tempdir()?;
    let root = tmp.path().canonicalize()?;
    file::create_dir_all(root.join("real"))?;
    file::create_dir_all(root.join("elsewhere"))?;
    std::os::unix::fs::symlink(root.join("real"), root.join("link"))?;
    // The recorded file is itself a symlink, so resolving it fully would lead
    // away from the directory that holds it.
    std::os::unix::fs::symlink(root.join("elsewhere"), root.join("real/tool"))?;

    assert!(overlaps_file(&root.join("real"), &root.join("link/tool")));
    assert!(overlaps_file(
        &root.join("elsewhere"),
        &root.join("link/tool")
    ));
    assert!(!overlaps_file(&root.join("other"), &root.join("link/tool")));
    Ok(())
}

#[cfg(unix)]
#[test]
fn cask_zap_apply_keeps_a_replaced_target_and_changed_types() -> Result<()> {
    let _lock = ENV_LOCK.lock().unwrap();
    let tmp = trusted_tempdir()?;
    let home = tmp.path().canonicalize()?;
    let prefix = home.join("prefix");
    let _guard = BrewPrefixGuard::set(&prefix);
    file::create_dir_all(home.join("Library/Caches/example"))?;
    file::write(home.join("Library/Caches/log"), "file")?;
    file::write(home.join(".example-cache"), "hidden")?;
    file::create_dir_all(home.join("dir"))?;
    file::write(home.join("dir/x.com.example.app"), "visible")?;
    file::write(home.join("dir/.x.com.example.app"), "hidden")?;
    write_zap_test_cask(
        &prefix.join("Caskroom"),
        "example",
        Some(CaskZapRecord {
            delete: vec!["~/Library/Caches/log".to_string()],
            trash: vec![
                "~/prefix/bin/example".to_string(),
                "~/Library/Caches/example".to_string(),
                "~/.example*".to_string(),
                // The `.` segment must not shift the hidden-name check.
                "~/dir/./*.com.example.app".to_string(),
            ],
            ..Default::default()
        }),
    )?;
    let receipt_dir = prefix.join("Caskroom/example/1.0.0");
    let mut receipt = read_receipt(&receipt_dir)?.unwrap();
    receipt.prune_safe = false;
    file::write(
        receipt_dir.join(".mise-cask.toml"),
        toml::to_string_pretty(&receipt)?,
    )?;
    let state_dir = home.join("state");
    let mut plan = cask_prune_plan_from_tokens(&BTreeSet::new(), &state_dir, true)?;
    plan_cask_zap_in(&mut plan, &home, &state_dir, &[])?;
    assert_eq!(plan.remove[0].zap.as_ref().unwrap().actions.len(), 5);

    // After the preview, the binary is replaced and a file becomes a directory.
    let target = prefix.join("bin/example");
    std::fs::remove_file(&target)?;
    file::write(&target, "replaced")?;
    std::fs::remove_file(home.join("Library/Caches/log"))?;
    file::create_dir_all(home.join("Library/Caches/log/data"))?;

    assert_eq!(apply_cask_prune_plan_in(&plan, false, &state_dir)?, 1);

    assert!(target.exists());
    assert!(home.join("Library/Caches/log/data").exists());
    assert!(!home.join("Library/Caches/example").exists());
    assert!(!home.join(".example-cache").exists());
    assert!(!home.join("dir/x.com.example.app").exists());
    assert!(home.join("dir/.x.com.example.app").exists());
    Ok(())
}

#[cfg(unix)]
#[test]
fn cask_zap_keeps_what_a_retained_cask_may_reach() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let _lock = ENV_LOCK.lock().unwrap();
    let tmp = trusted_tempdir()?;
    let root = tmp.path().canonicalize()?;
    let prefix = root.join("prefix");
    let home = root.join("home");
    let _guard = BrewPrefixGuard::set(&prefix);
    file::create_dir_all(home.join("real/cache"))?;
    std::os::unix::fs::symlink(home.join("real"), home.join("alias"))?;
    let caches = home.join("Library/Caches");
    file::create_dir_all(caches.join("com.example.a/cache"))?;
    let locked = caches.join("com.example.b");
    file::create_dir_all(&locked)?;
    write_zap_test_cask(
        &prefix.join("Caskroom"),
        "example",
        Some(CaskZapRecord {
            trash: vec![
                "~/alias".to_string(),
                "~/Library/Caches/com.example.a/cache".to_string(),
            ],
            ..Default::default()
        }),
    )?;
    write_zap_test_cask(
        &prefix.join("Caskroom"),
        "keeper",
        Some(CaskZapRecord {
            trash: vec![
                "~/alias/cache".to_string(),
                "~/Library/Caches/com.example.*/cache*".to_string(),
            ],
            ..Default::default()
        }),
    )?;
    let state_dir = root.join("state");
    let keep = BTreeSet::from(["keeper".to_string()]);
    let mut plan = cask_prune_plan_from_tokens(&keep, &state_dir, false)?;
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000))?;

    let planned = plan_cask_zap_in(&mut plan, &home, &state_dir, &[]);

    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755))?;
    planned?;
    let zap = plan.remove[0].zap.as_ref().unwrap();
    assert!(zap.actions.is_empty(), "{:?}", zap.actions);
    Ok(())
}

#[cfg(unix)]
#[test]
fn cask_zap_honors_broad_patterns_of_a_retained_cask() -> Result<()> {
    let _lock = ENV_LOCK.lock().unwrap();
    let tmp = trusted_tempdir()?;
    let root = tmp.path().canonicalize()?;
    let prefix = root.join("prefix");
    let home = root.join("home");
    let _guard = BrewPrefixGuard::set(&prefix);
    file::create_dir_all(home.join("Library/Preferences"))?;
    file::create_dir_all(home.join("Library/Logs/example"))?;
    file::write(home.join("Library/Preferences/com.example.app.plist"), "a")?;
    write_zap_test_cask(
        &prefix.join("Caskroom"),
        "example",
        Some(CaskZapRecord {
            delete: vec![
                "~/Library/Preferences/com.example.app.plist".to_string(),
                "~/Library/Logs/example".to_string(),
            ],
            ..Default::default()
        }),
    )?;
    write_zap_test_cask(
        &prefix.join("Caskroom"),
        "keeper",
        Some(CaskZapRecord {
            trash: vec![
                "~/Library/Preferences/*com.*example.*app.plist".to_string(),
                "~/Library/Logs/{example,other}".to_string(),
            ],
            ..Default::default()
        }),
    )?;
    let state_dir = root.join("state");
    let keep = BTreeSet::from(["keeper".to_string()]);
    let mut plan = cask_prune_plan_from_tokens(&keep, &state_dir, false)?;

    plan_cask_zap_in(&mut plan, &home, &state_dir, &[])?;

    let zap = plan.remove[0].zap.as_ref().unwrap();
    assert!(zap.actions.is_empty(), "{:?}", zap.actions);
    Ok(())
}

#[cfg(unix)]
#[test]
fn cask_zap_protects_an_unsearchable_directory_behind_a_symlink() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let _lock = ENV_LOCK.lock().unwrap();
    let tmp = trusted_tempdir()?;
    let root = tmp.path().canonicalize()?;
    let prefix = root.join("prefix");
    let home = root.join("home");
    let _guard = BrewPrefixGuard::set(&prefix);
    let locked = home.join("real/locked");
    file::create_dir_all(&locked)?;
    file::write(locked.join("cache.db"), "keep")?;
    std::os::unix::fs::symlink(home.join("real"), home.join("alias"))?;
    for (token, pattern) in [
        ("example", "~/real/locked/cache.db"),
        ("keeper", "~/alias/locked/cache*"),
    ] {
        write_zap_test_cask(
            &prefix.join("Caskroom"),
            token,
            Some(CaskZapRecord {
                delete: vec![pattern.to_string()],
                ..Default::default()
            }),
        )?;
    }
    let state_dir = root.join("state");
    let keep = BTreeSet::from(["keeper".to_string()]);
    let mut plan = cask_prune_plan_from_tokens(&keep, &state_dir, false)?;
    // Entries can be reached by name, but the directory cannot be listed.
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o300))?;

    let planned = plan_cask_zap_in(&mut plan, &home, &state_dir, &[]);

    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755))?;
    planned?;
    let zap = plan.remove[0].zap.as_ref().unwrap();
    assert!(zap.actions.is_empty(), "{:?}", zap.actions);
    Ok(())
}

#[cfg(unix)]
#[test]
fn cask_zap_resolves_reserved_directories_again_when_applying() -> Result<()> {
    let _lock = ENV_LOCK.lock().unwrap();
    let tmp = trusted_tempdir()?;
    let root = tmp.path().canonicalize()?;
    let prefix = root.join("prefix");
    let home = root.join("home");
    let _guard = BrewPrefixGuard::set(&prefix);
    file::create_dir_all(home.join("old-data"))?;
    file::create_dir_all(home.join("new-data"))?;
    let data = home.join("data");
    std::os::unix::fs::symlink(home.join("old-data"), &data)?;
    write_zap_test_cask(
        &prefix.join("Caskroom"),
        "example",
        Some(CaskZapRecord {
            delete: vec!["~/new-data".to_string()],
            ..Default::default()
        }),
    )?;
    let state_dir = root.join("state");
    let mut plan = cask_prune_plan_from_tokens(&BTreeSet::new(), &state_dir, false)?;
    plan_cask_zap_in(&mut plan, &home, &state_dir, std::slice::from_ref(&data))?;
    assert_eq!(plan.remove[0].zap.as_ref().unwrap().actions.len(), 1);

    std::fs::remove_file(&data)?;
    std::os::unix::fs::symlink(home.join("new-data"), &data)?;
    assert_eq!(apply_cask_prune_plan_in(&plan, false, &state_dir)?, 1);

    assert!(home.join("new-data").exists());
    Ok(())
}

#[test]
fn cask_zap_expands_brace_alternatives() {
    assert_eq!(expand_braces("~/a/{b,c}/d"), ["~/a/b/d", "~/a/c/d"]);
    assert_eq!(expand_braces("~/{a,b{1,2}}"), ["~/a", "~/b1", "~/b2"]);
    assert_eq!(expand_braces("~/x{,-beta}"), ["~/x", "~/x-beta"]);
    assert_eq!(expand_braces("~/{open"), ["~/{open"]);
}

#[cfg(unix)]
#[test]
fn cask_zap_protects_each_brace_alternative_like_a_listed_path() -> Result<()> {
    let _lock = ENV_LOCK.lock().unwrap();
    let tmp = trusted_tempdir()?;
    let root = tmp.path().canonicalize()?;
    let prefix = root.join("prefix");
    let home = root.join("home");
    let _guard = BrewPrefixGuard::set(&prefix);
    file::create_dir_all(home.join("real/example"))?;
    file::create_dir_all(home.join("Library/Logs/example"))?;
    file::create_dir_all(home.join("Library/Logs/unrelated"))?;
    std::os::unix::fs::symlink(home.join("real"), home.join("alias"))?;
    write_zap_test_cask(
        &prefix.join("Caskroom"),
        "example",
        Some(CaskZapRecord {
            delete: [
                "~/real/example",
                "~/Library/Logs/example",
                "~/Library/Logs/unrelated",
            ]
            .map(str::to_string)
            .to_vec(),
            ..Default::default()
        }),
    )?;
    write_zap_test_cask(
        &prefix.join("Caskroom"),
        "keeper",
        Some(CaskZapRecord {
            trash: vec!["~/alias/{example,other}".to_string()],
            rmdir: vec!["~/Library/Logs/{example,other}".to_string()],
            ..Default::default()
        }),
    )?;
    let state_dir = root.join("state");
    let keep = BTreeSet::from(["keeper".to_string()]);
    let mut plan = cask_prune_plan_from_tokens(&keep, &state_dir, false)?;

    plan_cask_zap_in(&mut plan, &home, &state_dir, &[])?;

    let zap = plan.remove[0].zap.as_ref().unwrap();
    assert_eq!(
        zap.describe().collect::<Vec<_>>(),
        [format!(
            "trash {}",
            home.join("Library/Logs/unrelated").display()
        )]
    );
    Ok(())
}

#[test]
fn input_methods_install_outside_the_app_directory() -> Result<()> {
    let appdir = Path::new("/custom/Applications");
    assert_eq!(
        app_target_path_in(appdir, "$HOME/Library/Input Methods/Example.app")?,
        input_method_dir().join("Example.app")
    );
    assert!(app_target_path_in(appdir, "$HOME/Library/Input Methods/../Example.app").is_err());
    assert!(allowed_app_target_roots()?.contains(&input_method_dir()));
    Ok(())
}

/// A `.tar.gz` cask whose archive is already in the download cache, so staging
/// it ahead needs no network.
#[cfg(unix)]
fn cached_tarball_cask(token: &str, body: &[u8]) -> Result<Cask> {
    let mut cask = test_cask(token, "1.0.0");
    cask.url = format!("https://example.invalid/{token}.tar.gz");
    let cache_dir = mise_util::dirs::CACHE.join("system-brew").join("casks");
    file::create_dir_all(&cache_dir)?;
    let url_hash = &mise_util::hash::hash_sha256_to_str(&cask.url)[..12];
    let archive = cache_dir.join(format!("{token}-1.0.0-{url_hash}-{token}.tar.gz"));
    let source = tempfile::tempdir()?;
    std::fs::write(source.path().join("payload"), body)?;
    let status = std::process::Command::new("tar")
        .arg("-czf")
        .arg(&archive)
        .arg("-C")
        .arg(source.path())
        .arg("payload")
        .status()?;
    assert!(status.success());
    Ok(cask)
}

#[cfg(unix)]
fn test_report() -> std::sync::Arc<dyn SingleReport> {
    std::sync::Arc::from(MultiProgressReport::get().add("test"))
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn prestaged_cask_is_extracted_and_handed_over_once() -> Result<()> {
    let cask = cached_tarball_cask("mise-test-prestage-take", b"payload")?;
    let prestaged = Prestaged::default();
    let stage = prestage(&cask, test_report())
        .await?
        .expect("stage is free");
    let path = stage.path().to_path_buf();
    assert_ne!(path, cask_staging_dir(&cask, "cask-extract"));
    assert_eq!(std::fs::read(path.join("payload"))?, b"payload");
    prestaged.insert(&cask, stage);

    // Metadata that changed between the two resolutions is extracted afresh.
    let mut changed = cask.clone();
    changed.url.push_str("?changed");
    assert!(prestaged.take(&changed).is_none());

    let taken = prestaged.take(&cask).expect("stage for the same cask");
    assert!(prestaged.take(&cask).is_none());
    // A taken stage belongs to the install: dropping the rest leaves it alone,
    // and its lock keeps others from extracting over it. Letting go of it, as a
    // failed install does, removes the tree.
    drop(prestaged);
    assert!(path.join("payload").exists());
    assert!(prestage(&cask, test_report()).await?.is_none());
    drop(taken);
    assert!(!path.exists());
    assert!(prestage(&cask, test_report()).await?.is_some());
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn unused_and_failed_prestages_leave_nothing_behind() -> Result<()> {
    let cask = cached_tarball_cask("mise-test-prestage-unused", b"payload")?;
    let prestaged = Prestaged::default();
    let stage = prestage(&cask, test_report())
        .await?
        .expect("stage is free");
    let path = stage.path().to_path_buf();
    prestaged.insert(&cask, stage);
    drop(prestaged);
    assert!(!path.exists());

    let mut broken = cached_tarball_cask("mise-test-prestage-broken", b"payload")?;
    broken.sha256 = Some("0".repeat(64));
    assert!(prestage(&broken, test_report()).await.is_err());
    assert!(!cask_staging_dir(&broken, "cask-prestage").exists());
    Ok(())
}

#[test]
fn run_steps_that_read_homebrew_library_get_the_tap() {
    let step = |arg: &str| FlightStep::Run {
        must_succeed: true,
        command: FlightPath {
            base: FlightPathBase::Literal,
            path: "/bin/bash".to_string(),
        },
        args: vec!["-c".to_string(), arg.to_string()],
        env: Default::default(),
        sudo: false,
        guards: vec![],
    };
    let mut cask = test_cask("widget", "1.0");
    cask.raw_base = Some("https://raw.githubusercontent.com/Acme/homebrew-tools".to_string());
    cask.tap_git_head = Some("0".repeat(40));
    let reads = step("\"${HOMEBREW_LIBRARY:-/x}/Taps/acme/homebrew-tools/run\"");

    assert!(step_tap_library(&cask, &reads).is_some());
    assert!(step_tap_library(&cask, &step("true")).is_none());
    let mut other_os = reads.clone();
    if let FlightStep::Run { guards, .. } = &mut other_os {
        guards.push(if cfg!(target_os = "macos") {
            FlightGuard::OnLinux
        } else {
            FlightGuard::OnMacos
        });
    }
    assert!(step_tap_library(&cask, &other_os).is_none());
    let (mut as_root, mut own_library) = (reads.clone(), reads.clone());
    if let FlightStep::Run { sudo, .. } = &mut as_root {
        *sudo = true;
    }
    if let FlightStep::Run { env, .. } = &mut own_library {
        env.insert("HOMEBREW_LIBRARY".to_string(), "/opt/library".to_string());
    }
    assert!(step_tap_library(&cask, &as_root).is_none());
    assert!(step_tap_library(&cask, &own_library).is_none());
    // The official tap is never checked out for this.
    cask.raw_base = Some(HOMEBREW_CASK_RAW.to_string());
    assert!(step_tap_library(&cask, &reads).is_none());
}

#[test]
fn expanding_home_keeps_longer_variable_names() {
    let home = mise_util::dirs::HOME.to_string_lossy().into_owned();
    let value = super::flight::expand_cask_template(
        "$HOME/a $HOMEBREW_LIBRARY/Taps $HOME",
        Path::new("/staged"),
        Path::new("/Applications"),
        None,
    );
    assert_eq!(value, format!("{home}/a $HOMEBREW_LIBRARY/Taps {home}"));
}

#[test]
fn an_update_is_what_upgrade_would_do() -> Result<()> {
    let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
    let tmp = trusted_tempdir()?;
    let _guard = BrewPrefixGuard::set(tmp.path());
    write_test_app_receipt(&test_cask("example", "1.0.0"), "Example.app")?;
    let update = |version: &str, auto_updates: bool| -> Result<UpdateState> {
        let mut cask = test_cask("example", version);
        cask.auto_updates = auto_updates;
        cask.artifacts = vec![serde_json::json!({
            "app": ["Example.app", {"target": "$HOMEBREW_PREFIX/Applications/Example.app"}]
        })];
        let update = cask_update(&cask, None)?;
        let available = (version != "latest").then_some(version);
        assert_eq!(update.available.as_deref(), available);
        Ok(update.state)
    };
    assert_eq!(update("1.0.0", false)?, UpdateState::Current);
    assert_eq!(update("2.0.0", false)?, UpdateState::Outdated);
    assert!(matches!(update("latest", false)?, UpdateState::Unknown(_)));

    // the app has no Info.plist, so nobody can say what it updated itself to
    assert!(matches!(update("2.0.0", true)?, UpdateState::Unknown(_)));
    let contents = tmp.path().join("Applications/Example.app/Contents");
    file::create_dir_all(&contents)?;
    let live = |version: &str| -> Result<()> {
        let mut info = plist::Dictionary::new();
        info.insert(
            "CFBundleShortVersionString".into(),
            plist::Value::String(version.into()),
        );
        plist::Value::Dictionary(info).to_file_xml(contents.join("Info.plist"))?;
        Ok(())
    };
    live("1.0.0")?;
    assert_eq!(update("2.0.0", true)?, UpdateState::Outdated);
    for updated_itself in ["2.0.0", "2.1.0"] {
        live(updated_itself)?;
        assert_eq!(update("2.0.0", true)?, UpdateState::Current);
    }

    // Homebrew's own casks are left to it
    let token_dir = caskroom_token_dir(CaskManager::BrewCask, "example");
    file::create_dir_all(token_dir.join(".metadata/1.0.0"))?;
    assert_eq!(update("1.0.0", false)?, UpdateState::Current);
    assert!(matches!(update("2.0.0", false)?, UpdateState::Held(_)));
    Ok(())
}
