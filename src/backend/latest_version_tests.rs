use super::release_age::{
    OnDemandReleaseDates, evict_oldest_release_dates, unchecked_release, unchecked_release_cutoff,
};
use super::*;
use crate::args::BackendResolution;
use crate::config::settings::SettingsPartial;
use crate::duration::parse_into_timestamp;
use crate::toolset::{ResolvedToolOptions, ToolSource};
use confique::Layer;
use pretty_assertions::assert_eq;
use std::fs;

/// These tests exercise the latest-stable fast path, which a release-age
/// cutoff bypasses; every backend now gets the 24h default, so switch it off.
fn without_default_release_age() {
    let mut partial = SettingsPartial::empty();
    partial.minimum_release_age = Some("0s".to_string());
    Settings::reset(Some(partial));
}
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Debug)]
struct LatestBackend {
    ba: Arc<BackendArg>,
    stable_result: Option<String>,
    stable_info: Option<VersionInfo>,
    remote_versions: Vec<VersionInfo>,
    listing_keys: &'static [&'static str],
    /// Dates this backend will only hand over one version at a time, the
    /// way `go:` does for a module it has to reach over VCS.
    lazy_dates: BTreeMap<String, String>,
    /// Make every date lookup fail, the way an unreachable proxy or VCS host does.
    lazy_dates_fail: bool,
    /// Lazy dates are only lower bounds.
    lazy_dates_partial: bool,
    /// Listed dates may precede publication by this much, the way Node.js's do.
    publish_delay: Option<SignedDuration>,
    stable_calls: AtomicUsize,
    stable_info_calls: AtomicUsize,
    list_calls: AtomicUsize,
    lazy_date_calls: AtomicUsize,
}

impl LatestBackend {
    fn new(name: &str) -> Self {
        Self {
            ba: Arc::new(name.into()),
            stable_result: Some("9.9.9".to_string()),
            stable_info: None,
            remote_versions: vec![
                VersionInfo {
                    version: "1.0.0".to_string(),
                    created_at: Some("2024-01-01".to_string()),
                    ..Default::default()
                },
                VersionInfo {
                    version: "2.0.0".to_string(),
                    created_at: Some("2025-01-01".to_string()),
                    ..Default::default()
                },
            ],
            listing_keys: &[],
            lazy_dates: BTreeMap::new(),
            lazy_dates_fail: false,
            lazy_dates_partial: false,
            publish_delay: None,
            stable_calls: AtomicUsize::new(0),
            stable_info_calls: AtomicUsize::new(0),
            list_calls: AtomicUsize::new(0),
            lazy_date_calls: AtomicUsize::new(0),
        }
    }

    fn with_lazy_dates(mut self, lazy_dates: &[(&str, &str)]) -> Self {
        self.lazy_dates = lazy_dates
            .iter()
            .map(|(version, date)| (version.to_string(), date.to_string()))
            .collect();
        self
    }

    fn with_partial_lazy_dates(mut self, lazy_dates: &[(&str, &str)]) -> Self {
        self.lazy_dates_partial = true;
        self.with_lazy_dates(lazy_dates)
    }

    fn with_failing_lazy_dates(mut self) -> Self {
        self.lazy_dates_fail = true;
        self
    }

    fn with_publish_delay(mut self, days: i64) -> Self {
        self.publish_delay = Some(SignedDuration::from_hours(days * 24));
        self
    }

    fn lazy_date_calls(&self) -> usize {
        self.lazy_date_calls.load(Ordering::SeqCst)
    }

    fn with_stable_result(mut self, stable_result: Option<&str>) -> Self {
        self.stable_result = stable_result.map(str::to_string);
        self
    }

    fn with_stable_info(mut self, stable_info: VersionInfo) -> Self {
        self.stable_info = Some(stable_info);
        self
    }

    fn with_remote_versions(mut self, remote_versions: Vec<VersionInfo>) -> Self {
        self.remote_versions = remote_versions;
        self
    }

    /// Declare tool options that shape this backend's version listing, the way the real
    /// github/spm/http/s3 backends do.
    fn with_listing_keys(mut self, listing_keys: &'static [&'static str]) -> Self {
        self.listing_keys = listing_keys;
        self
    }

    fn stable_calls(&self) -> usize {
        self.stable_calls.load(Ordering::SeqCst)
    }

    fn stable_info_calls(&self) -> usize {
        self.stable_info_calls.load(Ordering::SeqCst)
    }

    fn list_calls(&self) -> usize {
        self.list_calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl Backend for LatestBackend {
    fn version_order(&self, opts: &ToolVersionOptions) -> jdx_err::Result<VersionOrder> {
        VersionOrder::from_options(opts)
    }

    fn ba(&self) -> &Arc<BackendArg> {
        &self.ba
    }

    fn remote_version_listing_tool_option_keys(&self) -> &'static [&'static str] {
        self.listing_keys
    }

    async fn _list_remote_versions(
        &self,
        _config: &Arc<Config>,
    ) -> jdx_err::Result<Vec<VersionInfo>> {
        self.list_calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.remote_versions.clone())
    }

    fn max_publish_delay(&self) -> Option<SignedDuration> {
        self.publish_delay
    }

    async fn fetch_version_created_at(
        &self,
        _config: &Arc<Config>,
        version: &str,
    ) -> jdx_err::Result<Option<String>> {
        self.lazy_date_calls.fetch_add(1, Ordering::SeqCst);
        if self.lazy_dates_fail {
            bail!("simulated release-date lookup failure");
        }
        if self.lazy_dates_partial
            && let Some(at_least) = self.lazy_dates.get(version)
        {
            return Err(PartialReleaseDate {
                at_least: at_least.clone(),
                reason: "simulated unread tag".into(),
            }
            .into());
        }
        Ok(self.lazy_dates.get(version).cloned())
    }

    async fn latest_stable_version(
        &self,
        _config: &Arc<Config>,
    ) -> jdx_err::Result<Option<String>> {
        self.stable_calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.stable_result.clone())
    }

    async fn latest_stable_version_info(
        &self,
        _config: &Arc<Config>,
    ) -> jdx_err::Result<Option<VersionInfo>> {
        self.stable_info_calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.stable_info.clone())
    }

    async fn install_version_(
        &self,
        _ctx: &InstallContext,
        _tv: ToolVersion,
    ) -> Result<ToolVersion> {
        unreachable!()
    }
}

/// A listing that dates only part of what it returns, the shape `go:`
/// produces for a module it has to reach over VCS.
fn partially_dated_backend(name: &str) -> LatestBackend {
    LatestBackend::new(name)
        .with_stable_result(None)
        .with_remote_versions(vec![
            VersionInfo {
                version: "1.0.0".to_string(),
                created_at: Some("2024-01-01".to_string()),
                ..Default::default()
            },
            VersionInfo {
                version: "2.0.0".to_string(),
                ..Default::default()
            },
            VersionInfo {
                version: "3.0.0".to_string(),
                ..Default::default()
            },
        ])
}

/// A listing that dates releases by when they were built, the shape Node.js
/// produces for a security release: 1.1.0 is listed before the cutoff.
fn early_dated_backend(name: &str) -> LatestBackend {
    let listed = |version: &str, date: &str| VersionInfo {
        version: version.to_string(),
        created_at: Some(date.to_string()),
        ..Default::default()
    };
    LatestBackend::new(name)
        .with_stable_result(None)
        .with_publish_delay(30)
        .with_remote_versions(vec![
            listed("0.9.0", "2025-01-01"),
            listed("1.0.0", "2025-05-20"),
            listed("1.1.0", "2025-05-28"),
        ])
}

#[tokio::test]
async fn test_cutoff_drops_a_version_published_after_its_listed_date() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let backend = early_dated_backend("test-late-publish").with_lazy_dates(&[
        ("1.1.0", "2025-06-02T08:00:00Z"),
        ("1.0.0", "2025-05-20T23:00:00Z"),
    ]);
    let before = parse_into_timestamp("2025-06-01").unwrap();

    for query in ["latest", "1"] {
        assert_eq!(
            backend
                .latest_version(&config, Some(query.to_string()), Some(before))
                .await
                .unwrap()
                .as_deref(),
            Some("1.0.0"),
            "{query}"
        );
    }
    // Each publish time is read once.
    assert_eq!(backend.lazy_date_calls(), 2);
    // The message about what the cutoff hid names it, with its publish time.
    let hidden = backend
        .versions_hidden_by_before_date(&config, "1", before, None)
        .await
        .unwrap();
    assert_eq!(hidden.len(), 1);
    assert_eq!(hidden[0].version, "1.1.0");
    assert_eq!(
        hidden[0].created_at.as_deref(),
        Some("2025-06-02T08:00:00Z")
    );
}

#[tokio::test]
async fn test_release_timestamp_of_an_old_listing_is_the_publish_time() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let backend = early_dated_backend("test-old-release-timestamp")
        .with_lazy_dates(&[("1.1.0", "2025-06-02T08:00:00Z")]);

    assert_eq!(
        backend
            .release_timestamp(&config, &backend.remote_versions[2])
            .await,
        Some(parse_into_timestamp("2025-06-02T08:00:00Z").unwrap())
    );
}

#[tokio::test]
async fn test_cutoff_checks_the_publish_time_of_a_short_age() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let now = Timestamp::now();
    let ago = |secs| (now - SignedDuration::from_secs(secs)).to_string();
    let listed = |version: &str, secs| VersionInfo {
        version: version.to_string(),
        created_at: Some(ago(secs)),
        ..Default::default()
    };
    let backend = LatestBackend::new("test-short-age")
        .with_stable_result(None)
        .with_publish_delay(30)
        .with_remote_versions(vec![listed("1.0.0", 86_400), listed("1.1.0", 86_400)])
        .with_lazy_dates(&[("1.1.0", &ago(10)), ("1.0.0", &ago(86_400))]);

    assert_eq!(
        backend
            .latest_version(
                &config,
                Some("latest".to_string()),
                Some(now - SignedDuration::from_secs(30)),
            )
            .await
            .unwrap()
            .as_deref(),
        Some("1.0.0")
    );
}

#[tokio::test]
async fn test_cutoff_trusts_a_listed_date_far_older_than_the_cutoff() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let backend = early_dated_backend("test-old-listed-date");
    let before = parse_into_timestamp("2025-09-01").unwrap();

    assert_eq!(
        backend
            .latest_version(&config, Some("latest".to_string()), Some(before))
            .await
            .unwrap()
            .as_deref(),
        Some("1.1.0")
    );
    assert_eq!(backend.lazy_date_calls(), 0);
}

#[tokio::test]
async fn test_cutoff_keeps_the_listed_date_when_publish_time_is_unusable() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let before = parse_into_timestamp("2025-06-01").unwrap();
    // A lookup that fails, and a file uploaded again months later.
    for backend in [
        early_dated_backend("test-publish-lookup-fails").with_failing_lazy_dates(),
        early_dated_backend("test-publish-reuploaded")
            .with_lazy_dates(&[("1.1.0", "2025-11-01T00:00:00Z")]),
    ] {
        assert_eq!(
            backend
                .latest_version(&config, Some("latest".to_string()), Some(before))
                .await
                .unwrap()
                .as_deref(),
            Some("1.1.0"),
            "{}",
            backend.id()
        );
        assert_eq!(backend.lazy_date_calls(), 1);
    }
}

#[tokio::test]
async fn test_cutoff_resolves_dates_the_listing_left_out() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let backend = partially_dated_backend("test-lazy-dates")
        .with_lazy_dates(&[("3.0.0", "2025-12-01"), ("2.0.0", "2025-01-01")]);
    let before = parse_into_timestamp("2025-06-01").unwrap();

    // 3.0.0 is undated in the listing, so the shared filter keeps it; asking
    // for its date shows it is past the cutoff and 2.0.0 is not.
    assert_eq!(
        backend
            .latest_version(&config, Some("latest".to_string()), Some(before))
            .await
            .unwrap()
            .as_deref(),
        Some("2.0.0")
    );
    // One query per version the cutoff hid, and the walk stops at 2.0.0
    // rather than dating 1.0.0, which the listing already dated.
    assert_eq!(backend.lazy_date_calls(), 2);
}

#[tokio::test]
async fn test_cutoff_dates_an_undated_stable_pick_on_demand() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    // The stable fast path names 3.0.0, which the listing left undated; a
    // lookup shows it is too new, so resolution falls back to 2.0.0.
    let backend = partially_dated_backend("test-stable-lazy-date")
        .with_stable_result(Some("3.0.0"))
        .with_lazy_dates(&[("3.0.0", "2025-12-01"), ("2.0.0", "2025-01-01")]);
    let before = parse_into_timestamp("2025-06-01").unwrap();

    assert_eq!(
        backend
            .latest_version(&config, Some("latest".to_string()), Some(before))
            .await
            .unwrap()
            .as_deref(),
        Some("2.0.0")
    );
}

#[tokio::test]
async fn test_cutoff_keeps_latest_on_non_numeric_releases() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let dated = |version: &str, created_at: &str| VersionInfo {
        version: version.to_string(),
        created_at: Some(created_at.to_string()),
        ..Default::default()
    };
    // Odin numbered its releases until 2020 and names them `dev-*` since.
    // Its own latest release is too new, and the only numeric one is years
    // old; `latest` must stay on the newest `dev-*` the cutoff allows.
    let backend = LatestBackend::new("test-cutoff-non-numeric-latest-rolling-edge")
        .with_stable_info(dated("dev-2026-11a", "2026-11-03"))
        .with_remote_versions(vec![
            dated("0.12.0", "2020-01-18"),
            dated("dev-2026-09", "2026-09-01"),
            dated("dev-2026-10", "2026-10-01"),
            // A pre-release by its name, but the listing says it is not.
            VersionInfo {
                prerelease: Some(false),
                ..dated("dev-2026-10-rc", "2026-10-10")
            },
            // Unflagged, and a pre-release by its name.
            dated("1.0.0-rc.1", "2026-10-15"),
            // A moving channel whose current build the cutoff allows.
            VersionInfo {
                rolling: true,
                ..dated("edge", "2026-10-20")
            },
            dated("dev-2026-11a", "2026-11-03"),
        ]);
    let before = parse_into_timestamp("2026-11-02").unwrap();

    assert_eq!(
        backend
            .latest_version(&config, None, Some(before))
            .await
            .unwrap()
            .as_deref(),
        Some("dev-2026-10-rc")
    );
}

#[tokio::test]
async fn test_cutoff_keeps_latest_off_sibling_channels_of_a_rolling_stable() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let dated = |version: &str, created_at: &str, rolling: bool| VersionInfo {
        version: version.to_string(),
        created_at: Some(created_at.to_string()),
        rolling,
        ..Default::default()
    };
    // Rust behind a mirror: `latest` is the `stable` channel, which the
    // cutoff hides. `beta` must not take its place.
    let backend = LatestBackend::new("test-cutoff-rolling-stable-channel")
        .with_stable_info(dated("stable", "2026-11-03", true))
        .with_remote_versions(vec![
            dated("1.90.0", "2026-09-18", false),
            dated("nightly", "2026-11-03", true),
            dated("beta", "2026-10-30", true),
            dated("stable", "2026-11-03", true),
        ]);
    let before = parse_into_timestamp("2026-11-02").unwrap();

    assert_eq!(
        backend
            .latest_version(&config, None, Some(before))
            .await
            .unwrap()
            .as_deref(),
        Some("1.90.0")
    );
}

#[tokio::test]
async fn test_cutoff_resolves_dates_for_a_prefix_request() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let backend = LatestBackend::new("test-cutoff-prefix-path")
        .with_stable_result(None)
        .with_remote_versions(vec![
            VersionInfo {
                version: "1.0.0".to_string(),
                created_at: Some("2024-01-01".to_string()),
                ..Default::default()
            },
            VersionInfo {
                version: "1.0.1".to_string(),
                ..Default::default()
            },
            VersionInfo {
                version: "1.0.2".to_string(),
                ..Default::default()
            },
        ])
        .with_lazy_dates(&[("1.0.2", "2025-12-01"), ("1.0.1", "2025-01-01")]);
    let before = parse_into_timestamp("2025-06-01").unwrap();

    // A prefix request resolves through `list_versions_matching_with_opts`
    // and takes the last match, so the cutoff has to be exact there too.
    assert_eq!(
        backend
            .list_versions_matching_with_opts(&config, "1.0", Some(before), false)
            .await
            .unwrap(),
        vec!["1.0.0".to_string(), "1.0.1".to_string()]
    );
}

#[tokio::test]
async fn test_cutoff_reads_each_release_date_once() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let backend = partially_dated_backend("test-lazy-dates-memo")
        .with_lazy_dates(&[("3.0.0", "2025-12-01"), ("2.0.0", "2025-01-01")]);
    let before = parse_into_timestamp("2025-06-01").unwrap();

    for _ in 0..2 {
        assert_eq!(
            backend
                .latest_version(&config, Some("latest".to_string()), Some(before))
                .await
                .unwrap()
                .as_deref(),
            Some("2.0.0")
        );
    }
    // Each date costs a network round trip, and the second resolution — or
    // the error message explaining the cutoff — must not pay for it again.
    assert_eq!(backend.lazy_date_calls(), 2);
}

/// `count` versions the listing left undated, the newest `hidden` of them
/// released after a 2025-06-01 cutoff.
fn undated_backend(name: &str, count: usize, hidden: usize) -> LatestBackend {
    let versions: Vec<String> = (0..count).map(|i| format!("1.0.{i}")).collect();
    let dates: Vec<(&str, &str)> = versions
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let date = if i + hidden < count {
                "2025-01-01"
            } else {
                "2025-12-01"
            };
            (v.as_str(), date)
        })
        .collect();
    LatestBackend::new(name)
        .with_stable_result(None)
        .with_remote_versions(
            versions
                .iter()
                .map(|version| VersionInfo {
                    version: version.clone(),
                    ..Default::default()
                })
                .collect(),
        )
        .with_lazy_dates(&dates)
}

#[tokio::test]
async fn test_cutoff_does_not_date_every_version_it_hides() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let before = parse_into_timestamp("2025-06-01").unwrap();

    // Whoever publishes the versions decides how many are past the
    // cutoff, so a round trip for each would let them stall resolution.
    let backend = undated_backend("test-lazy-dates-all-hidden", 1000, 1000);
    assert_eq!(
        backend
            .latest_version(&config, Some("latest".to_string()), Some(before))
            .await
            .unwrap(),
        None
    );
    assert!(
        backend.lazy_date_calls() <= 20,
        "{} lookups",
        backend.lazy_date_calls()
    );

    // A deep cutoff still lands on the newest version it allows.
    for hidden in [1, 2, 3, 300, 999] {
        let backend = undated_backend(&format!("test-lazy-dates-{hidden}-hidden"), 1000, hidden);
        assert_eq!(
            backend
                .latest_version(&config, Some("latest".to_string()), Some(before))
                .await
                .unwrap(),
            Some(format!("1.0.{}", 999 - hidden))
        );
        assert!(
            backend.lazy_date_calls() <= 40,
            "{hidden} hidden: {} lookups",
            backend.lazy_date_calls()
        );
    }
}

#[tokio::test]
async fn test_cutoff_stops_at_a_version_it_cannot_date() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let backend = undated_backend("test-lazy-dates-run-out", 100, 0)
        .with_lazy_dates(&[("1.0.99", "2025-12-01"), ("1.0.97", "2025-12-01")]);
    let before = parse_into_timestamp("2025-06-01").unwrap();

    // A lookup that fails can take the whole fetch timeout to do so, so
    // the first undatable one ends the search, as it ended the walk.
    assert_eq!(
        backend
            .latest_version(&config, Some("latest".to_string()), Some(before))
            .await
            .unwrap()
            .as_deref(),
        Some("1.0.93")
    );
    assert_eq!(backend.lazy_date_calls(), 3);
}

#[test]
fn remembered_release_dates_evict_oldest_first() {
    let _settings = crate::test::SettingsGuard::lock();
    let mut dates: OnDemandReleaseDates = (0..5)
        .map(|i| {
            (
                ("go:tool".to_string(), format!("1.0.{i}")),
                "2025-01-01".to_string(),
            )
        })
        .collect();

    evict_oldest_release_dates(&mut dates, 3);

    // Room for one more, and what went is the oldest — a resolution still
    // explaining its cutoff keeps the dates it just stored.
    assert_eq!(dates.len(), 2);
    assert!(dates.contains_key(&("go:tool".to_string(), "1.0.4".to_string())));
    assert!(!dates.contains_key(&("go:tool".to_string(), "1.0.0".to_string())));
}

#[tokio::test]
async fn test_cutoff_retries_a_version_it_could_not_date() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    // No date for 3.0.0: offline, an unreachable source and unparseable
    // metadata all look like this. Holding onto that answer would leave the
    // version unchecked for the rest of the process.
    let backend = partially_dated_backend("test-lazy-dates-inconclusive");
    let before = parse_into_timestamp("2025-06-01").unwrap();

    for _ in 0..2 {
        assert_eq!(
            backend
                .latest_version(&config, Some("latest".to_string()), Some(before))
                .await
                .unwrap()
                .as_deref(),
            Some("3.0.0")
        );
    }
    assert_eq!(backend.lazy_date_calls(), 2);
}

#[tokio::test]
async fn test_cutoff_allows_a_version_whose_date_lookup_fails() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    // An unreachable proxy or VCS host must not turn into a resolution
    // error for a request that resolved before the cutoff was checkable.
    let backend = partially_dated_backend("test-lazy-dates-unreachable")
        .with_lazy_dates(&[("3.0.0", "2025-12-01")])
        .with_failing_lazy_dates();
    let before = parse_into_timestamp("2025-06-01").unwrap();

    assert_eq!(
        backend
            .latest_version(&config, Some("latest".to_string()), Some(before))
            .await
            .unwrap()
            .as_deref(),
        Some("3.0.0")
    );
    assert_eq!(backend.lazy_date_calls(), 1);
    // The failure is recorded for the install-time warning, not logged at
    // resolution, and it keeps the reason apart from "no date".
    let (recorded, err) = unchecked_release(&backend.ba().short, "3.0.0").unwrap();
    assert_eq!(recorded, before);
    assert!(err.is_some());
}

#[tokio::test]
async fn test_an_exactly_named_undated_version_is_not_recorded() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let backend = partially_dated_backend("test-exact-pin-unrecorded");
    let before = parse_into_timestamp("2025-06-01").unwrap();

    // 3.0.0 is undated, but the request names it in full: the user chose
    // it, so there is nothing to warn about at install.
    assert_eq!(
        backend
            .latest_version(&config, Some("3.0.0".to_string()), Some(before))
            .await
            .unwrap()
            .as_deref(),
        Some("3.0.0")
    );
    assert_eq!(unchecked_release(&backend.ba().short, "3.0.0"), None);
}

#[tokio::test]
async fn test_a_version_literally_named_latest_is_still_recorded() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    // The listing ends on a version actually called `latest`; the request
    // `latest` is a moving pointer, not a pin on it.
    let backend = LatestBackend::new("test-literal-latest")
        .with_stable_result(None)
        .with_remote_versions(vec![
            VersionInfo {
                version: "1.0.0".to_string(),
                created_at: Some("2024-01-01".to_string()),
                ..Default::default()
            },
            VersionInfo {
                version: "latest".to_string(),
                ..Default::default()
            },
        ]);
    let before = parse_into_timestamp("2025-06-01").unwrap();

    let picked = backend
        .latest_version(&config, Some("latest".to_string()), Some(before))
        .await
        .unwrap();
    assert_eq!(picked.as_deref(), Some("latest"));
    assert_eq!(
        unchecked_release_cutoff(&backend.ba().short, "latest"),
        Some(before)
    );
}

#[tokio::test]
async fn test_a_successful_date_lookup_clears_an_earlier_failure_record() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let backend =
        partially_dated_backend("test-lookup-retry").with_lazy_dates(&[("3.0.0", "2025-01-01")]);
    let before = parse_into_timestamp("2025-06-01").unwrap();
    // An earlier resolution failed to read 3.0.0's date.
    note_undated_release(
        &backend.ba().short,
        "3.0.0",
        before,
        Some("timed out".to_string()),
    );

    assert_eq!(
        backend
            .latest_version(&config, Some("latest".to_string()), Some(before))
            .await
            .unwrap()
            .as_deref(),
        Some("3.0.0")
    );
    // This lookup read a date, so the install has nothing to warn about.
    assert_eq!(unchecked_release(&backend.ba().short, "3.0.0"), None);
}

#[test]
fn test_a_partial_release_date_only_moves_a_version_past_the_cutoff() {
    let before = parse_into_timestamp("2025-06-01").unwrap();
    for (listed, floor, expected) in [
        (None, "2025-12-01", Some("2025-12-01")),
        (Some("2025-01-01"), "2025-12-01", Some("2025-12-01")),
        (Some("2026-01-01"), "2025-12-01", Some("2026-01-01")),
        (Some("2025-07-01"), "2025-01-01", Some("2025-07-01")),
        (None, "2025-01-01", None),
    ] {
        let mut v = VersionInfo {
            created_at: listed.map(String::from),
            ..Default::default()
        };
        apply_release_date(&mut v, None, Some(floor.to_string()), before);
        assert_eq!(v.created_at.as_deref(), expected, "{listed:?} {floor}");
    }
}

#[tokio::test]
async fn test_a_partial_release_date_holds_back_but_never_passes() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let backend = partially_dated_backend("test-partial-date")
        .with_partial_lazy_dates(&[("3.0.0", "2025-12-01"), ("2.0.0", "2025-01-01")]);
    let before = parse_into_timestamp("2025-06-01").unwrap();

    assert_eq!(
        backend
            .latest_version(&config, Some("latest".to_string()), Some(before))
            .await
            .unwrap()
            .as_deref(),
        Some("2.0.0")
    );
    // 2.0.0 may be newer than the part that was read, so install says so
    assert!(unchecked_release(&backend.ba().short, "2.0.0").is_some());

    // A later lookup that reads nothing still holds 3.0.0 back, but not under a cutoff
    // the part that was read is older than.
    let failing = partially_dated_backend("test-partial-date").with_failing_lazy_dates();
    for (before, expected) in [("2025-06-01", "2.0.0"), ("2026-06-01", "3.0.0")] {
        let picked = failing
            .latest_version(
                &config,
                Some("latest".to_string()),
                Some(parse_into_timestamp(before).unwrap()),
            )
            .await
            .unwrap();
        assert_eq!(picked.as_deref(), Some(expected), "{before}");
    }
    assert!(unchecked_release(&failing.ba().short, "3.0.0").is_some());
}

#[tokio::test]
async fn test_undated_version_picked_under_a_cutoff_is_recorded_for_install() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let backend = partially_dated_backend("test-undated-recorded");
    let before = parse_into_timestamp("2025-06-01").unwrap();

    // Resolving only records the gap; the warning belongs to install.
    assert_eq!(
        backend
            .latest_version(&config, Some("latest".to_string()), Some(before))
            .await
            .unwrap()
            .as_deref(),
        Some("3.0.0")
    );
    let id = backend.ba().short.clone();
    assert_eq!(unchecked_release_cutoff(&id, "3.0.0"), Some(before));
    assert_eq!(unchecked_release_cutoff(&id, "2.0.0"), None);
}

#[tokio::test]
async fn test_cutoff_keeps_a_plugins_undated_stable_choice() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    // Neither version has a date, and the plugin deliberately calls the
    // older one stable (the way an asdf `bin/latest-stable` can).
    let backend = LatestBackend::new("test-undated-stable")
        .with_stable_result(Some("1.0.0"))
        .with_remote_versions(vec![
            VersionInfo {
                version: "1.0.0".to_string(),
                ..Default::default()
            },
            VersionInfo {
                version: "2.0.0".to_string(),
                ..Default::default()
            },
        ]);
    let before = parse_into_timestamp("2025-06-01").unwrap();

    assert_eq!(
        backend
            .latest_version(&config, Some("latest".to_string()), Some(before))
            .await
            .unwrap()
            .as_deref(),
        Some("1.0.0")
    );
    assert_eq!(
        unchecked_release_cutoff(&backend.ba().short, "1.0.0"),
        Some(before)
    );
}

#[tokio::test]
async fn test_cutoff_keeps_versions_a_backend_cannot_date() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    // No lazy dates: the default `fetch_version_created_at` returns None,
    // which has to leave the "undated versions are eligible" rule alone.
    let backend = partially_dated_backend("test-undatable");
    let before = parse_into_timestamp("2025-06-01").unwrap();

    assert_eq!(
        backend
            .latest_version(&config, Some("latest".to_string()), Some(before))
            .await
            .unwrap()
            .as_deref(),
        Some("3.0.0")
    );
}

#[tokio::test]
async fn test_cutoff_does_not_redate_versions_the_listing_dated() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let backend = LatestBackend::new("test-already-dated").with_stable_result(None);
    let before = parse_into_timestamp("2025-06-01").unwrap();

    // 2.0.0 (2025-01-01) is dated and older than the cutoff, so nothing
    // needs a second look.
    assert_eq!(
        backend
            .latest_version(&config, Some("latest".to_string()), Some(before))
            .await
            .unwrap()
            .as_deref(),
        Some("2.0.0")
    );
    assert_eq!(backend.lazy_date_calls(), 0);
}

#[tokio::test]
async fn test_explicit_latest_uses_latest_stable_version() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let backend = LatestBackend::new("test-latest-stable");
    without_default_release_age();

    assert_eq!(
        backend
            .latest_version(&config, Some("latest".to_string()), None)
            .await
            .unwrap()
            .as_deref(),
        Some("9.9.9")
    );
    assert_eq!(backend.stable_calls(), 1);
    assert_eq!(backend.list_calls(), 0);

    assert_eq!(
        backend
            .latest_version(&config, None, None)
            .await
            .unwrap()
            .as_deref(),
        Some("9.9.9")
    );
    assert_eq!(backend.stable_calls(), 2);
    assert_eq!(backend.list_calls(), 0);
}

#[tokio::test]
async fn test_semver_order_preserves_latest_fast_path() {
    let _settings = crate::test::SettingsGuard::lock();
    without_default_release_age();
    let config = Config::get().await.unwrap();
    let backend = LatestBackend::new("test-semver-order[version_order=semver]")
        .with_remote_versions(vec![
            VersionInfo {
                version: "11.11.0".to_string(),
                ..Default::default()
            },
            VersionInfo {
                version: "10.34.5".to_string(),
                ..Default::default()
            },
        ]);
    backend
        .get_remote_version_cache()
        .lock()
        .await
        .clear()
        .unwrap();

    assert_eq!(
        backend
            .latest_version(&config, Some("latest".to_string()), None)
            .await
            .unwrap()
            .as_deref(),
        Some("9.9.9")
    );
    assert_eq!(backend.stable_info_calls(), 1);
    assert_eq!(backend.stable_calls(), 1);
    assert_eq!(backend.list_calls(), 0);
}

#[tokio::test]
async fn test_semver_order_applies_to_latest_fallback() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let backend = LatestBackend::new("test-semver-fallback")
        .with_stable_result(None)
        .with_remote_versions(vec![
            VersionInfo {
                version: "V11.11.0".to_string(),
                ..Default::default()
            },
            VersionInfo {
                version: "V10.34.5".to_string(),
                ..Default::default()
            },
        ]);
    backend
        .get_remote_version_cache()
        .lock()
        .await
        .clear()
        .unwrap();
    let mut selection_opts = ToolVersionOptions::default();
    selection_opts.opts.insert(
        "version_order".to_string(),
        toml::Value::String("semver".to_string()),
    );

    assert_eq!(
        backend
            .latest_version_with_selection_options(
                &config,
                Some("latest".to_string()),
                &selection_opts,
                None,
                false,
            )
            .await
            .unwrap()
            .as_deref(),
        Some("V11.11.0")
    );
    assert_eq!(backend.stable_info_calls(), 1);
    assert_eq!(backend.stable_calls(), 1);
    assert_eq!(backend.list_calls(), 1);
}

#[tokio::test]
async fn test_prerelease_selection_skips_latest_stable_fast_path() {
    let _settings = crate::test::SettingsGuard::lock();
    without_default_release_age();
    let config = Config::get().await.unwrap();
    let mut backend =
        LatestBackend::new("test-prerelease-latest").with_stable_result(Some("1.0.0"));
    backend.remote_versions = vec![
        VersionInfo {
            version: "1.0.0".to_string(),
            ..Default::default()
        },
        VersionInfo {
            version: "1.1.0-rc.1".to_string(),
            prerelease: Some(true),
            ..Default::default()
        },
    ];
    backend
        .get_remote_version_cache()
        .lock()
        .await
        .clear()
        .unwrap();

    assert_eq!(
        backend
            .latest_version_with_selection_options(
                &config,
                None,
                &ToolVersionOptions::default(),
                None,
                false,
            )
            .await
            .unwrap()
            .as_deref(),
        Some("1.0.0")
    );
    assert_eq!(backend.stable_calls(), 1);
    assert_eq!(backend.list_calls(), 0);

    let mut prerelease_opts = ToolVersionOptions::default();
    prerelease_opts
        .opts
        .insert("prerelease".to_string(), toml::Value::Boolean(true));
    assert_eq!(
        backend
            .latest_version_with_selection_options(&config, None, &prerelease_opts, None, false,)
            .await
            .unwrap()
            .as_deref(),
        Some("1.1.0-rc.1")
    );
    assert_eq!(backend.stable_calls(), 1);
    assert_eq!(backend.list_calls(), 1);
}

#[tokio::test]
async fn test_date_filtered_latest_uses_stable_when_not_newer() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let backend =
        LatestBackend::new("test-latest-before-date-allowed").with_stable_result(Some("1.0.0"));
    backend
        .get_remote_version_cache()
        .lock()
        .await
        .clear()
        .unwrap();
    let before = crate::duration::parse_into_timestamp("2024-06-01").unwrap();

    assert_eq!(
        backend
            .latest_version(&config, Some("latest".to_string()), Some(before))
            .await
            .unwrap()
            .as_deref(),
        Some("1.0.0")
    );
    assert_eq!(backend.stable_calls(), 1);
    assert_eq!(backend.list_calls(), 1);
}

#[tokio::test]
async fn test_date_filtered_latest_falls_back_when_stable_is_newer() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let backend =
        LatestBackend::new("test-latest-before-date-newer").with_stable_result(Some("2.0.0"));
    backend
        .get_remote_version_cache()
        .lock()
        .await
        .clear()
        .unwrap();
    let before = crate::duration::parse_into_timestamp("2024-06-01").unwrap();

    assert_eq!(
        backend
            .latest_version(&config, Some("latest".to_string()), Some(before))
            .await
            .unwrap()
            .as_deref(),
        Some("1.0.0")
    );
    assert_eq!(backend.stable_calls(), 1);
    assert_eq!(backend.list_calls(), 1);
}

#[tokio::test]
async fn test_date_filtered_latest_falls_back_when_stable_metadata_is_missing() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let backend = LatestBackend::new("test-latest-before-date-missing-metadata")
        .with_stable_result(Some("3.0.0"));
    backend
        .get_remote_version_cache()
        .lock()
        .await
        .clear()
        .unwrap();
    let before = crate::duration::parse_into_timestamp("2024-06-01").unwrap();

    assert_eq!(
        backend
            .latest_version(&config, Some("latest".to_string()), Some(before))
            .await
            .unwrap()
            .as_deref(),
        Some("1.0.0")
    );
    assert_eq!(backend.stable_calls(), 1);
    assert_eq!(backend.list_calls(), 1);
}

#[tokio::test]
async fn test_date_filtered_latest_uses_stable_info_when_version_list_is_stale() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let backend = LatestBackend::new("test-latest-before-date-stale-metadata").with_stable_info(
        VersionInfo {
            version: "3.0.0".to_string(),
            created_at: Some("2026-01-01".to_string()),
            ..Default::default()
        },
    );
    backend
        .get_remote_version_cache()
        .lock()
        .await
        .clear()
        .unwrap();
    let before = crate::duration::parse_into_timestamp("2099-01-01").unwrap();

    assert_eq!(
        backend
            .latest_version(&config, Some("latest".to_string()), Some(before))
            .await
            .unwrap()
            .as_deref(),
        Some("3.0.0")
    );
    assert_eq!(backend.stable_calls(), 0);
    assert_eq!(backend.list_calls(), 0);
}

#[tokio::test]
async fn test_unfiltered_latest_uses_stable_info_when_version_list_is_stale() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let backend =
        LatestBackend::new("test-unfiltered-latest-stale-metadata").with_stable_info(VersionInfo {
            version: "3.0.0".to_string(),
            created_at: Some("2026-01-01".to_string()),
            ..Default::default()
        });
    backend
        .get_remote_version_cache()
        .lock()
        .await
        .clear()
        .unwrap();

    assert_eq!(
        backend
            .latest_version_unfiltered(&config, Some("latest".to_string()))
            .await
            .unwrap()
            .as_deref(),
        Some("3.0.0")
    );
    assert_eq!(backend.stable_info_calls(), 1);
    assert_eq!(backend.stable_calls(), 0);
    assert_eq!(backend.list_calls(), 0);
}

#[tokio::test]
async fn test_permissive_cutoff_keeps_canonical_latest_missing_from_metadata() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let backend =
        LatestBackend::new("test-latest-before-date-permissive").with_stable_result(Some("3.0.0"));
    backend
        .get_remote_version_cache()
        .lock()
        .await
        .clear()
        .unwrap();
    let before = crate::duration::parse_into_timestamp("2099-01-01").unwrap();

    assert_eq!(
        backend
            .latest_version(&config, Some("latest".to_string()), Some(before))
            .await
            .unwrap()
            .as_deref(),
        Some("3.0.0")
    );
    assert_eq!(backend.stable_calls(), 1);
    assert_eq!(backend.list_calls(), 1);
}

#[test]
fn test_latest_stable_candidate_allows_undated_but_rejects_unverifiable_metadata() {
    let _settings = crate::test::SettingsGuard::lock();
    let before = crate::duration::parse_into_timestamp("2024-06-01").unwrap();

    assert!(!latest_stable_candidate_allowed_by_before_date(
        "1.0.0", None, before
    ));
    // The listing itself has no date for it: allowed, like every other
    // undated version, so a plugin's own stable choice survives the cutoff.
    assert!(latest_stable_candidate_allowed_by_before_date(
        "1.0.0",
        Some(&VersionInfo {
            version: "1.0.0".to_string(),
            created_at: None,
            ..Default::default()
        }),
        before
    ));
    assert!(!latest_stable_candidate_allowed_by_before_date(
        "1.0.0",
        Some(&VersionInfo {
            version: "1.0.0".to_string(),
            created_at: Some("not-a-date".to_string()),
            ..Default::default()
        }),
        before
    ));
}

#[tokio::test]
async fn test_offline_remote_versions_use_cache_without_fetching() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let backend = LatestBackend::new("test-offline-cache");
    let cache = backend.get_remote_version_cache();
    {
        let cache = cache.lock().await;
        cache
            .write(&vec![
                VersionInfo {
                    version: "1.0.0".to_string(),
                    ..Default::default()
                },
                VersionInfo {
                    version: "2.0.0".to_string(),
                    ..Default::default()
                },
            ])
            .unwrap();
    }

    let mut partial = SettingsPartial::empty();
    partial.offline = Some(true);
    Settings::reset(Some(partial));
    let versions = backend.list_remote_versions(&config).await.unwrap();
    Settings::reset(None);

    assert_eq!(versions, vec!["1.0.0".to_string(), "2.0.0".to_string()]);
    assert_eq!(backend.list_calls(), 0);
}

#[tokio::test]
async fn test_offline_rolling_check_does_not_fetch_missing_checksum() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let backend = LatestBackend::new("test-offline-rolling-check");
    backend
        .get_remote_version_cache()
        .lock()
        .await
        .write(&vec![VersionInfo {
            version: "nightly".to_string(),
            rolling: true,
            ..Default::default()
        }])
        .unwrap();
    let request = ToolRequest::Version {
        backend: backend.ba.clone(),
        version: "nightly".to_string(),
        options: ResolvedToolOptions::default(),
        source: ToolSource::Argument,
        lockfile_scope: Default::default(),
    };
    let tv = ToolVersion::new(request, "nightly".to_string());

    let mut partial = SettingsPartial::empty();
    partial.offline = Some(true);
    Settings::reset(Some(partial));
    let outdated = backend.is_rolling_version_outdated(&config, &tv).await;
    Settings::reset(None);

    assert!(!outdated);
    assert_eq!(backend.list_calls(), 0);
}

fn release_url(version: &str) -> Option<String> {
    Some(format!("https://example.com/releases/tag/v{version}"))
}

/// `outdated` reports where to read about a plain `latest`. The shortcut
/// that resolved it already says, so the listing is not fetched for it.
#[tokio::test]
async fn test_release_url_for_latest_comes_from_the_shortcut() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let backend = LatestBackend::new("test-release-url-shortcut").with_stable_info(VersionInfo {
        version: "3.0.0".to_string(),
        release_url: release_url("3.0.0"),
        ..Default::default()
    });
    backend
        .get_remote_version_cache()
        .lock()
        .await
        .clear()
        .unwrap();

    assert_eq!(
        backend
            .resolved_release_url(&config, "3.0.0", "latest", &Default::default())
            .await,
        release_url("3.0.0")
    );
    assert_eq!(backend.list_calls(), 0);
}

/// A shortcut that names some other version (the cutoff hid it, so the
/// listing picked an older one) does not answer, and the listing does.
#[tokio::test]
async fn test_release_url_for_latest_falls_back_to_the_listing() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let backend = LatestBackend::new("test-release-url-shortcut-miss")
        .with_stable_info(VersionInfo {
            version: "3.0.0".to_string(),
            release_url: release_url("3.0.0"),
            ..Default::default()
        })
        .with_remote_versions(vec![VersionInfo {
            version: "2.0.0".to_string(),
            release_url: release_url("2.0.0"),
            ..Default::default()
        }]);
    backend
        .get_remote_version_cache()
        .lock()
        .await
        .clear()
        .unwrap();

    assert_eq!(
        backend
            .resolved_release_url(&config, "2.0.0", "latest", &Default::default())
            .await,
        release_url("2.0.0")
    );
    assert_eq!(backend.list_calls(), 1);
}

/// A listing an earlier command cached answers for free, so the shortcut
/// (which `go:` does not cache) is not asked again.
#[tokio::test]
async fn test_release_url_for_latest_prefers_a_cached_listing() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let backend =
        LatestBackend::new("test-release-url-cached-listing").with_stable_info(VersionInfo {
            version: "3.0.0".to_string(),
            release_url: release_url("3.0.0"),
            ..Default::default()
        });
    backend
        .get_remote_version_cache()
        .lock()
        .await
        .write(&vec![VersionInfo {
            version: "3.0.0".to_string(),
            release_url: release_url("3.0.0"),
            ..Default::default()
        }])
        .unwrap();

    assert_eq!(
        backend
            .resolved_release_url(&config, "3.0.0", "latest", &Default::default())
            .await,
        release_url("3.0.0")
    );
    assert_eq!(backend.stable_info_calls(), 0);
    assert_eq!(backend.list_calls(), 0);
}

/// A cached entry without a URL does not hide the one the shortcut has.
#[tokio::test]
async fn test_release_url_for_latest_skips_a_cached_entry_without_one() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let backend =
        LatestBackend::new("test-release-url-cached-without-url").with_stable_info(VersionInfo {
            version: "3.0.0".to_string(),
            release_url: release_url("3.0.0"),
            ..Default::default()
        });
    backend
        .get_remote_version_cache()
        .lock()
        .await
        .write(&vec![VersionInfo {
            version: "3.0.0".to_string(),
            ..Default::default()
        }])
        .unwrap();

    assert_eq!(
        backend
            .resolved_release_url(&config, "3.0.0", "latest", &Default::default())
            .await,
        release_url("3.0.0")
    );
    assert_eq!(backend.stable_info_calls(), 1);
    assert_eq!(backend.list_calls(), 0);
}

/// Any other query was resolved from the listing, so that is read first
/// and the shortcut is not asked.
#[tokio::test]
async fn test_release_url_for_a_prefix_comes_from_the_listing() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let backend =
        LatestBackend::new("test-release-url-prefix").with_remote_versions(vec![VersionInfo {
            version: "2.0.0".to_string(),
            release_url: release_url("2.0.0"),
            ..Default::default()
        }]);
    backend
        .get_remote_version_cache()
        .lock()
        .await
        .clear()
        .unwrap();

    assert_eq!(
        backend
            .resolved_release_url(&config, "2.0.0", "2", &Default::default())
            .await,
        release_url("2.0.0")
    );
    assert_eq!(backend.list_calls(), 1);
    assert_eq!(backend.stable_info_calls(), 0);
}

fn tool_version_for(backend: &LatestBackend, request: &str, version: &str) -> ToolVersion {
    let request = ToolRequest::Version {
        backend: backend.ba.clone(),
        version: request.to_string(),
        options: ResolvedToolOptions::default(),
        source: ToolSource::Argument,
        lockfile_scope: Default::default(),
    };
    ToolVersion::new(request, version.to_string())
}

/// `latest` resolved to `2.0.0` is not a rolling release, so checking
/// whether one changed does not list versions to find out.
#[tokio::test]
async fn test_rolling_check_skips_a_resolved_request() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let backend = LatestBackend::new("test-rolling-check-resolved");
    backend
        .get_remote_version_cache()
        .lock()
        .await
        .clear()
        .unwrap();

    let tv = tool_version_for(&backend, "latest", "2.0.0");
    assert!(!backend.is_rolling_version_outdated(&config, &tv).await);
    assert_eq!(backend.list_calls(), 0);
}

/// A rolling release resolves to its own name and is still checked.
#[tokio::test]
async fn test_rolling_check_reads_a_rolling_release() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let backend =
        LatestBackend::new("test-rolling-check-nightly").with_remote_versions(vec![VersionInfo {
            version: "nightly".to_string(),
            rolling: true,
            checksum: Some("sha256:new".to_string()),
            ..Default::default()
        }]);
    backend
        .get_remote_version_cache()
        .lock()
        .await
        .clear()
        .unwrap();

    let tv = tool_version_for(&backend, "nightly", "nightly");
    // Nothing records a checksum for this install, so it counts as changed.
    assert!(backend.is_rolling_version_outdated(&config, &tv).await);
    assert_eq!(backend.list_calls(), 1);
}

/// A channel named `master` is listed as a pre-release, which requests leave
/// out by default. It is still a rolling release.
#[tokio::test]
async fn test_a_prerelease_channel_is_a_rolling_version() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let backend =
        LatestBackend::new("test-rolling-prerelease").with_remote_versions(vec![VersionInfo {
            version: "master".to_string(),
            rolling: true,
            prerelease: Some(true),
            checksum: Some("sha256:new".to_string()),
            ..Default::default()
        }]);
    backend
        .get_remote_version_cache()
        .lock()
        .await
        .clear()
        .unwrap();

    assert!(backend.is_rolling_version(&config, "master").await.unwrap());
    let tv = tool_version_for(&backend, "master", "master");
    assert!(backend.is_rolling_version_outdated(&config, &tv).await);
}

#[tokio::test]
async fn test_remote_version_cache_contexts_are_isolated() {
    let _settings = crate::test::SettingsGuard::lock();
    let _config = Config::get().await.unwrap();
    let backend = LatestBackend::new("test-context-cache");
    let first = backend.get_remote_version_cache_with_context(Some("first"));
    let second = backend.get_remote_version_cache_with_context(Some("second"));

    first
        .lock()
        .await
        .write(&vec![VersionInfo {
            version: "1.0.0".to_string(),
            ..Default::default()
        }])
        .unwrap();
    second
        .lock()
        .await
        .write(&vec![VersionInfo {
            version: "2.0.0".to_string(),
            ..Default::default()
        }])
        .unwrap();

    assert_eq!(first.lock().await.get_cached().unwrap()[0].version, "1.0.0");
    assert_eq!(
        second.lock().await.get_cached().unwrap()[0].version,
        "2.0.0"
    );
}

/// An install-time refresh of `latest` reuses a list written moments ago
/// (by this command's own first resolution, or by `mise outdated` just
/// before) instead of fetching it again.
#[tokio::test]
async fn test_refresh_reuses_a_list_written_moments_ago() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let backend = LatestBackend::new("test-refresh-reuses-recent-list");
    backend
        .get_remote_version_cache()
        .lock()
        .await
        .clear()
        .unwrap();

    backend.list_remote_versions(&config).await.unwrap();
    backend
        .list_remote_versions_with_refresh(&config, true)
        .await
        .unwrap();
    assert_eq!(backend.list_calls(), 1);
}

/// The refresh still fetches a list that is older than that, even while it
/// is within `fetch_remote_versions_cache`.
#[tokio::test]
async fn test_refresh_refetches_an_older_list() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let backend = LatestBackend::new("test-refresh-refetches-older-list");
    let cache = backend.get_remote_version_cache();
    {
        let mut cache = cache.lock().await;
        cache.clear().unwrap();
        cache
            .write(&vec![VersionInfo {
                version: "1.0.0".to_string(),
                ..Default::default()
            }])
            .unwrap();
    }
    let ten_minutes_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(600);
    for entry in fs::read_dir(backend.ba().cache_path()).unwrap() {
        let path = entry.unwrap().path();
        if path.to_string_lossy().contains("remote_versions-") {
            crate::file::set_times(&path, None, Some(ten_minutes_ago)).unwrap();
        }
    }
    // A separate backend, as in a later command, so nothing is in memory.
    let backend = LatestBackend::new("test-refresh-refetches-older-list");

    assert_eq!(
        backend
            .list_remote_versions_with_refresh(&config, true)
            .await
            .unwrap(),
        vec!["1.0.0".to_string(), "2.0.0".to_string()]
    );
    assert_eq!(backend.list_calls(), 1);
}

/// Set the modified time of `backend`'s cached remote-version lists to
/// `secs` ago.
fn backdate_remote_versions(backend: &LatestBackend, secs: u64) {
    let then = std::time::SystemTime::now() - std::time::Duration::from_secs(secs);
    for entry in fs::read_dir(backend.ba().cache_path()).unwrap() {
        let path = entry.unwrap().path();
        if path.to_string_lossy().contains("remote_versions-") {
            crate::file::set_times(&path, None, Some(then)).unwrap();
        }
    }
}

/// A cached list that dates every version and was written 2h ago, read by
/// a later command, as `name`.
async fn backend_with_two_hour_old_list(name: &str, dated: bool) -> LatestBackend {
    let backend = LatestBackend::new(name);
    let cache = backend.get_remote_version_cache();
    {
        let mut cache = cache.lock().await;
        cache.clear().unwrap();
        cache
            .write(&vec![VersionInfo {
                version: "1.0.0".to_string(),
                created_at: dated.then(|| "2024-01-01".to_string()),
                ..Default::default()
            }])
            .unwrap();
    }
    backdate_remote_versions(&backend, 2 * 60 * 60);
    LatestBackend::new(name)
}

/// Past `fetch_remote_versions_cache`, a command that only needs a matching
/// version keeps a dated list for the tool's release-age window.
#[tokio::test]
async fn test_list_within_release_age_window_is_reused() {
    let _settings = crate::test::SettingsGuard::lock();
    let mut partial = SettingsPartial::empty();
    partial.minimum_release_age = Some("24h".to_string());
    Settings::reset(Some(partial.clone()));
    let config = Config::get().await.unwrap();

    let backend = backend_with_two_hour_old_list("test-release-age-window", true).await;
    assert_eq!(
        backend.list_remote_versions(&config).await.unwrap(),
        vec!["1.0.0".to_string()]
    );
    assert_eq!(backend.list_calls(), 0);

    // A later request with a shorter cutoff does not reuse the list
    // adopted for the longer one.
    let no_cutoff = crate::toolset::parse_tool_options("minimum_release_age=0s");
    assert_eq!(
        backend
            .list_remote_versions_with_selection_options(&config, &no_cutoff, false)
            .await
            .unwrap(),
        vec!["1.0.0".to_string(), "2.0.0".to_string()]
    );
    assert_eq!(backend.list_calls(), 1);

    // A version without a date passes the cutoff the moment it is listed.
    let backend = backend_with_two_hour_old_list("test-release-age-window-undated", false).await;
    assert_eq!(
        backend.list_remote_versions(&config).await.unwrap(),
        vec!["1.0.0".to_string(), "2.0.0".to_string()]
    );
    assert_eq!(backend.list_calls(), 1);

    // A shorter cutoff, a shorter window.
    let mut short = partial.clone();
    short.minimum_release_age = Some("90m".to_string());
    Settings::reset(Some(short));
    let backend = backend_with_two_hour_old_list("test-release-age-window-short", true).await;
    backend.list_remote_versions(&config).await.unwrap();
    assert_eq!(backend.list_calls(), 1);

    // `fetch_remote_versions_cache` applies as set when the user sets it.
    partial.fetch_remote_versions_cache = Some("1h".to_string());
    Settings::reset(Some(partial));
    let backend = backend_with_two_hour_old_list("test-release-age-window-explicit", true).await;
    backend.list_remote_versions(&config).await.unwrap();
    assert_eq!(backend.list_calls(), 1);
}

/// A release-age cutoff can stand in for an install-time refresh only when
/// the cached list is younger than the cutoff by the snapshot lag and
/// dates every version: an undated (or unparseable) one passes any cutoff.
#[tokio::test]
async fn test_adopt_cached_remote_versions_for_cutoff() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let backend = LatestBackend::new("test-adopt-cached-remote-versions");
    let cache = backend.get_remote_version_cache();
    let now = Timestamp::now();
    let ago = |secs: i64| now.checked_sub(SignedDuration::from_secs(secs)).unwrap();
    let day_ago = ago(24 * 60 * 60);
    cache.lock().await.clear().unwrap();
    assert!(
        !backend
            .adopt_cached_remote_versions_for_cutoff(&config, day_ago)
            .await
    );

    let dated = |version: &str, created_at: Option<&str>| VersionInfo {
        version: version.to_string(),
        created_at: created_at.map(str::to_string),
        ..Default::default()
    };
    let write = async |versions: Vec<VersionInfo>| {
        cache.lock().await.write(&versions).unwrap();
    };

    write(vec![
        dated("1.0.0", Some("2024-01-01")),
        dated("2.0.0", Some("2025-01-01")),
    ])
    .await;
    assert!(
        backend
            .adopt_cached_remote_versions_for_cutoff(&config, day_ago)
            .await
    );
    // A just-written list can still hold a snapshot too old for a short
    // cutoff.
    assert!(
        !backend
            .adopt_cached_remote_versions_for_cutoff(&config, ago(10 * 60))
            .await
    );

    // Past `fetch_remote_versions_cache`, a list is still used within the
    // cutoff's release-age window, but not past a value the user set.
    backdate_remote_versions(&backend, 2 * 60 * 60);
    assert!(
        backend
            .adopt_cached_remote_versions_for_cutoff(&config, day_ago)
            .await
    );
    let mut partial = SettingsPartial::empty();
    partial.fetch_remote_versions_cache = Some("1h".to_string());
    Settings::reset(Some(partial));
    assert!(
        !backend
            .adopt_cached_remote_versions_for_cutoff(&config, day_ago)
            .await
    );
    Settings::reset(None);

    write(vec![
        dated("1.0.0", Some("2024-01-01")),
        dated("2.0.0", None),
    ])
    .await;
    assert!(
        !backend
            .adopt_cached_remote_versions_for_cutoff(&config, day_ago)
            .await
    );

    write(vec![
        dated("1.0.0", Some("2024-01-01")),
        dated("2.0.0", Some("not-a-date")),
    ])
    .await;
    assert!(
        !backend
            .adopt_cached_remote_versions_for_cutoff(&config, day_ago)
            .await
    );

    cache.lock().await.clear().unwrap();
    assert_eq!(backend.list_calls(), 0);
}

/// Installing a registry tool looks up its release tag in the versions
/// host's list. Resolution has usually just cached that list, so the tag
/// is read from there instead of downloading the list again. The version
/// is one the versions host does not list, so only the cache can answer.
#[tokio::test]
async fn test_listed_release_url_reads_the_cached_list() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let backend = aqua::AquaBackend::from_arg(BackendArg::new(
        "act".to_string(),
        Some("aqua:nektos/act".to_string()),
    ));
    let url = "https://github.com/nektos/act/releases/tag/v0.0.0-cached";
    let cache = backend.get_remote_version_cache();
    cache
        .lock()
        .await
        .write(&vec![VersionInfo {
            version: "0.0.0-cached".to_string(),
            release_url: Some(url.to_string()),
            ..Default::default()
        }])
        .unwrap();

    let listed = backend.listed_release_url(&config, "0.0.0-cached").await;
    cache.lock().await.clear().unwrap();
    assert_eq!(listed.as_deref(), Some(url));
}

#[tokio::test]
async fn registry_min_version_partitions_persisted_backend_lists() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let make_backend = |full: &str, version: &str| {
        let mut backend = LatestBackend::new("test-registry-min-version-cache")
            .with_remote_versions(vec![VersionInfo {
                version: version.to_string(),
                ..Default::default()
            }]);
        backend.ba = Arc::new(BackendArg::new(
            "test-registry-min-version-cache".to_string(),
            Some(full.to_string()),
        ));
        backend
    };
    let older = make_backend("aqua:example/tool", "1.0.0");
    let newer = make_backend("packslip:github.com/example/tool", "2.0.0");
    assert_eq!(older.ba().cache_path(), newer.ba().cache_path());
    let _ = fs::remove_dir_all(older.ba().cache_path());
    assert_eq!(
        older.list_remote_versions(&config).await.unwrap(),
        ["1.0.0"]
    );
    // Separate in-memory entries must also have separate files on disk.
    assert_eq!(
        newer.list_remote_versions(&config).await.unwrap(),
        ["2.0.0"]
    );
    assert_eq!(newer.list_calls(), 1);
}

/// Two option values that produce different listings must not share a cache
/// entry, even though inline options are stripped from the cache directory.
#[tokio::test]
async fn test_remote_versions_cache_is_partitioned_by_listing_options() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let version = |v: &str| VersionInfo {
        version: v.to_string(),
        ..Default::default()
    };

    let alpha = LatestBackend::new("test-listing-opts-partition[version_prefix=a-]")
        .with_listing_keys(&["version_prefix"])
        .with_remote_versions(vec![version("1.0.0")]);
    let beta = LatestBackend::new("test-listing-opts-partition[version_prefix=b-]")
        .with_listing_keys(&["version_prefix"])
        .with_remote_versions(vec![version("2.0.0")]);
    // Same value as `alpha`, different canned list: it must never be asked for it.
    let alpha_again = LatestBackend::new("test-listing-opts-partition[version_prefix=a-]")
        .with_listing_keys(&["version_prefix"])
        .with_remote_versions(vec![version("3.0.0")]);
    assert_eq!(alpha.ba().cache_path(), beta.ba().cache_path());
    let _ = fs::remove_dir_all(alpha.ba().cache_path());

    assert_eq!(
        alpha.list_remote_versions(&config).await.unwrap(),
        vec!["1.0.0".to_string()]
    );
    // The defect: this read back the list `alpha` had cached under the shared key.
    assert_eq!(
        beta.list_remote_versions(&config).await.unwrap(),
        vec!["2.0.0".to_string()]
    );
    // Same option value, same entry — which is what shows the key follows the value rather
    // than the instance, and that the fix did not trade staleness for a refetch every time.
    assert_eq!(
        alpha_again.list_remote_versions(&config).await.unwrap(),
        vec!["1.0.0".to_string()]
    );
    assert_eq!(alpha_again.list_calls(), 0);
}

/// The other half of it: declaring listing options must not partition anything on its own.
/// With no local override there is no context, so the list has to land on the contextless
/// entry — that is the state in which the shared versions host stays available, and a
/// context here would take it away from every default installation of the tool.
#[tokio::test]
async fn test_declared_listing_keys_without_override_use_the_default_cache_entry() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let backend = LatestBackend::new("test-listing-opts-shared")
        .with_listing_keys(&["api_url", "version_prefix"])
        .with_remote_versions(vec![VersionInfo {
            version: "1.0.0".to_string(),
            ..Default::default()
        }]);
    backend
        .get_remote_version_cache()
        .lock()
        .await
        .clear()
        .unwrap();

    assert_eq!(
        backend.list_remote_versions(&config).await.unwrap(),
        vec!["1.0.0".to_string()]
    );

    // `get_remote_version_cache()` is the `context: None` handle. Had a context been
    // produced, the list would have been written somewhere else and this would be empty.
    let cached = backend
        .get_remote_version_cache()
        .lock()
        .await
        .get_cached()
        .unwrap();
    assert_eq!(cached.len(), 1);
    assert_eq!(cached[0].version, "1.0.0");
}

#[tokio::test]
async fn test_offline_latest_uses_fast_path_when_available() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let backend = LatestBackend::new("test-offline-latest-cache");

    let mut partial = SettingsPartial::empty();
    partial.offline = Some(true);
    partial.minimum_release_age = Some("0s".to_string());
    Settings::reset(Some(partial));
    let latest = backend.latest_version(&config, None, None).await.unwrap();
    Settings::reset(None);

    assert_eq!(latest.as_deref(), Some("9.9.9"));
    assert_eq!(backend.stable_calls(), 1);
    assert_eq!(backend.list_calls(), 0);
}

#[tokio::test]
async fn test_offline_latest_falls_back_to_cached_versions_when_fast_path_has_no_result() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let backend = LatestBackend::new("test-offline-latest-cache-fallback").with_stable_result(None);
    let cache = backend.get_remote_version_cache();
    {
        let cache = cache.lock().await;
        cache
            .write(&vec![
                VersionInfo {
                    version: "1.0.0".to_string(),
                    ..Default::default()
                },
                VersionInfo {
                    version: "2.0.0".to_string(),
                    ..Default::default()
                },
            ])
            .unwrap();
    }

    let mut partial = SettingsPartial::empty();
    partial.offline = Some(true);
    Settings::reset(Some(partial));
    let latest = backend.latest_version(&config, None, None).await.unwrap();
    Settings::reset(None);

    assert_eq!(latest.as_deref(), Some("2.0.0"));
    assert_eq!(backend.stable_calls(), 1);
    assert_eq!(backend.list_calls(), 0);
}

#[tokio::test]
async fn test_latest_falls_back_to_cached_versions_when_fast_path_has_no_result() {
    let _settings = crate::test::SettingsGuard::lock();
    Settings::reset(None);
    let config = Config::get().await.unwrap();
    let backend = LatestBackend::new("test-latest-fast-path-none").with_stable_result(None);
    let cache = backend.get_remote_version_cache();
    {
        let cache = cache.lock().await;
        cache
            .write(&vec![
                VersionInfo {
                    version: "1.0.0".to_string(),
                    ..Default::default()
                },
                VersionInfo {
                    version: "2.0.0".to_string(),
                    ..Default::default()
                },
            ])
            .unwrap();
    }

    let latest = backend.latest_version(&config, None, None).await.unwrap();

    assert_eq!(latest.as_deref(), Some("2.0.0"));
    assert_eq!(backend.stable_calls(), 1);
    assert_eq!(backend.list_calls(), 0);
}

#[test]
fn test_latest_installed_version_ignores_real_latest_dir() {
    let _settings = crate::test::SettingsGuard::lock();
    let temp_dir = tempfile::tempdir().unwrap();
    let mut ba = BackendArg::new_raw(
        "latest-real-dir".into(),
        None,
        "latest-real-dir".into(),
        None,
        BackendResolution::new(false),
    );
    ba.set_installs_path(temp_dir.path().join("installs").join("latest-real-dir"));
    fs::create_dir_all(ba.installs_path().join("2.0.0")).unwrap();
    fs::create_dir_all(ba.installs_path().join("latest")).unwrap();

    let backend = LatestBackend {
        ba: Arc::new(ba),
        stable_result: Some("9.9.9".to_string()),
        stable_info: None,
        remote_versions: vec![],
        listing_keys: &[],
        lazy_dates: BTreeMap::new(),
        lazy_dates_fail: false,
        lazy_dates_partial: false,
        publish_delay: None,
        stable_calls: AtomicUsize::new(0),
        stable_info_calls: AtomicUsize::new(0),
        list_calls: AtomicUsize::new(0),
        lazy_date_calls: AtomicUsize::new(0),
    };

    assert_eq!(
        backend.latest_installed_version(None).unwrap(),
        Some("2.0.0".into())
    );
}

#[test]
fn test_latest_installed_version_orders_build_metadata_numerically() {
    let _settings = crate::test::SettingsGuard::lock();
    let temp_dir = tempfile::tempdir().unwrap();
    let mut ba = BackendArg::new_raw(
        "latest-build-meta".into(),
        None,
        "latest-build-meta".into(),
        None,
        BackendResolution::new(false),
    );
    ba.set_installs_path(temp_dir.path().join("installs").join("latest-build-meta"));
    fs::create_dir_all(ba.installs_path().join("temurin-25.0.4+101.0.LTS")).unwrap();
    fs::create_dir_all(ba.installs_path().join("temurin-25.0.4+7.0.LTS")).unwrap();

    let backend = LatestBackend {
        ba: Arc::new(ba),
        stable_result: None,
        stable_info: None,
        remote_versions: vec![],
        listing_keys: &[],
        lazy_dates: BTreeMap::new(),
        lazy_dates_fail: false,
        lazy_dates_partial: false,
        publish_delay: None,
        stable_calls: AtomicUsize::new(0),
        stable_info_calls: AtomicUsize::new(0),
        list_calls: AtomicUsize::new(0),
        lazy_date_calls: AtomicUsize::new(0),
    };

    assert_eq!(
        backend.latest_installed_version(None).unwrap(),
        Some("temurin-25.0.4+101.0.LTS".into())
    );
}

#[tokio::test]
async fn test_inline_install_before_wins_over_config_entry() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    // The test fixture has a `tiny` config entry without install_before.
    // Inline backend opts must still win when a config entry exists.
    let backend =
        LatestBackend::new("tiny[install_before=2024-06-01]").with_stable_result(Some("2.0.0"));
    backend
        .get_remote_version_cache()
        .lock()
        .await
        .clear()
        .unwrap();

    assert_eq!(
        backend
            .latest_version(&config, Some("latest".to_string()), None)
            .await
            .unwrap()
            .as_deref(),
        Some("1.0.0")
    );
    assert_eq!(backend.stable_calls(), 1);
    assert_eq!(backend.list_calls(), 1);
}

/// The registry's `jactionlint` entry caps every backend below 3.0.0, the
/// release that became arbitre and is signed by another repository. Drop these
/// tests with the entry; `registry.rs` tests the bounds themselves.
#[tokio::test]
async fn test_registry_max_version_caps_latest_and_the_listing() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let listed = |version: &str| VersionInfo {
        version: version.to_string(),
        ..Default::default()
    };
    // The upstream's own latest release is the one the registry caps.
    let backend = LatestBackend::new("jactionlint")
        .with_stable_result(Some("3.0.0"))
        .with_remote_versions(vec![listed("2.7.1"), listed("2.7.2"), listed("3.0.0")]);

    assert_eq!(
        backend
            .latest_version(&config, None, None)
            .await
            .unwrap()
            .as_deref(),
        Some("2.7.2")
    );
    assert_eq!(
        backend
            .latest_version_unfiltered(&config, None)
            .await
            .unwrap()
            .as_deref(),
        Some("2.7.2")
    );
    let versions = backend
        .list_remote_versions_with_info(&config)
        .await
        .unwrap()
        .into_iter()
        .map(|v| v.version)
        .collect::<Vec<_>>();
    // The listing may come from the versions host rather than the backend.
    assert!(versions.iter().any(|v| v == "2.7.2"), "{versions:?}");
    assert!(!versions.iter().any(|v| v == "3.0.0"), "{versions:?}");

    // The fast path still answers when its release is inside the range.
    let backend = LatestBackend::new("jactionlint")
        .with_stable_result(Some("2.7.2"))
        .with_remote_versions(vec![listed("2.7.2"), listed("3.0.0")]);
    assert_eq!(
        backend
            .latest_version(&config, None, None)
            .await
            .unwrap()
            .as_deref(),
        Some("2.7.2")
    );
}

#[tokio::test]
async fn test_registry_max_version_does_not_cap_an_explicit_backend() {
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    let backend = LatestBackend::new("github:jdx/jactionlint")
        .with_stable_result(Some("3.0.0"))
        .with_remote_versions(vec![VersionInfo {
            version: "3.0.0".to_string(),
            ..Default::default()
        }]);
    assert_eq!(
        backend
            .latest_version(&config, None, None)
            .await
            .unwrap()
            .as_deref(),
        Some("3.0.0")
    );
}

#[tokio::test]
async fn test_registry_max_version_caps_a_shorthand_restored_from_install_state() {
    use crate::toolset::install_state::InstallStateTool;
    let _settings = crate::test::SettingsGuard::lock();
    let config = Config::get().await.unwrap();
    // An install manifest records the backend a bare shorthand resolved to as
    // explicit; that is still the registry's choice, not an identifier the
    // user wrote, so the cap applies.
    let ba = BackendArg::from(InstallStateTool {
        short: "jactionlint".to_string(),
        full: Some("github:jdx/jactionlint".to_string()),
        versions: vec![],
        explicit_backend: true,
        opts: Default::default(),
        installs_path: None,
    });
    assert!(ba.has_explicit_backend());
    let mut backend = LatestBackend::new("jactionlint")
        .with_stable_result(Some("3.0.0"))
        .with_remote_versions(vec![
            VersionInfo {
                version: "2.7.2".to_string(),
                ..Default::default()
            },
            VersionInfo {
                version: "3.0.0".to_string(),
                ..Default::default()
            },
        ]);
    backend.ba = Arc::new(ba);
    assert_eq!(
        backend
            .latest_version(&config, None, None)
            .await
            .unwrap()
            .as_deref(),
        Some("2.7.2")
    );
}

#[tokio::test]
async fn test_registry_bounds_do_not_shrink_the_published_catalog() {
    let _settings = crate::test::SettingsGuard::lock();
    let mut partial = SettingsPartial::empty();
    partial.use_versions_host = Some(false);
    Settings::reset(Some(partial));
    let config = Config::get().await.unwrap();
    let listed = |version: &str| VersionInfo {
        version: version.to_string(),
        ..Default::default()
    };
    let backend = LatestBackend::new("jactionlint")
        .with_stable_result(None)
        .with_remote_versions(vec![listed("2.7.2"), listed("3.0.0")]);
    async fn versions(backend: &LatestBackend, config: &Arc<Config>) -> Vec<String> {
        let listed = backend
            .list_remote_versions_with_info(config)
            .await
            .unwrap();
        listed.into_iter().map(|v| v.version).collect()
    }
    // What `mise ls-remote --strict-metadata` prints is what mise-versions
    // publishes, and clients of an explicit backend read it as the backend's
    // own list: nothing the registry bounds is left out of it.
    set_strict_metadata(true);
    let published = versions(&backend, &config).await;
    set_strict_metadata(false);
    assert_eq!(published, ["2.7.2", "3.0.0"]);
    // The shorthand's own view is bounded, and so is `latest` from that list.
    assert_eq!(versions(&backend, &config).await, ["2.7.2"]);
    assert_eq!(
        backend
            .latest_version(&config, None, None)
            .await
            .unwrap()
            .as_deref(),
        Some("2.7.2")
    );
    Settings::reset(None);
}
