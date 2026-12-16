//! What safe mode leaves out of the tool options it writes back.

use super::*;
use test_log::test;

/// The options the http backend checks a download against.
const HTTP: &[&str] = &crate::backend::http::CHECKSUM_SOURCES;

#[test]
fn flat_platform_options_are_read_as_the_http_backend_reads_them() {
    use super::flat_platform_option as parse;
    let some = |p: &str, f| Some((p.to_string(), f));
    assert_eq!(parse("platforms_linux_x64_url"), some("linux-x64", "url"));
    assert_eq!(
        parse("platform_linux_arm64_checksum"),
        some("linux-arm64", "checksum")
    );
    assert_eq!(
        parse("platforms_macos_x86_64_checksum_url"),
        some("macos-x86_64", "checksum_url")
    );
    assert_eq!(parse("platforms_url"), None);
    assert_eq!(parse("platforms_linux_url"), None);
    assert_eq!(parse("platforms_linux_x64_bin"), None);
    assert_eq!(parse("checksum_url"), None);
}

#[test]
fn an_s3_url_is_not_kept_by_a_checksum_url_its_backend_does_not_read() {
    // Safe mode drops the templated checksum, and leaves a checksum_url beside the url. The
    // http backend checks the download against it; the s3 backend reads no checksum_url, so
    // there it would download the file unchecked, and the url goes.
    let saved = |backend: &str, options: &str| -> Vec<String> {
        let opts: IndexMap<String, toml::Value> = toml::from_str::<toml::Table>(options)
            .unwrap()
            .into_iter()
            .collect();
        let options = ToolVersionOptions {
            opts: opts.into(),
            ..Default::default()
        };
        let mut request = ToolRequest::new_with_options(
            Arc::new(backend.into()),
            "1.0.0",
            options,
            crate::toolset::ToolSource::Unknown,
        )
        .unwrap();
        super::drop_unlent_templates(&mut request, &[], &Default::default());
        let options = request.options();
        let mut saved: Vec<String> = options.opts.keys().cloned().collect();
        for table in super::PLATFORM_TABLES {
            if let Some(platforms) = options.opts.get(table).and_then(|t| t.as_table()) {
                for (platform, entry) in platforms {
                    for key in entry.as_table().into_iter().flat_map(|e| e.keys()) {
                        saved.push(format!("{table}.{platform}.{key}"));
                    }
                }
            }
        }
        saved
    };
    let top = indoc! {r#"
            url = "s3://bucket/tool.tar.gz"
            checksum = "{{ vars.sum }}"
            checksum_url = "https://example.com/SHA256SUMS"
        "#};
    assert_eq!(saved("http:tool", top), ["url", "checksum_url"]);
    assert_eq!(saved("s3:tool", top), ["checksum_url"]);

    let platform = indoc! {r#"
            platforms = { linux-x64 = { url = "s3://bucket/linux.tar.gz", checksum = "{{ vars.sum }}", checksum_url = "https://example.com/SHA256SUMS" } }
        "#};
    assert_eq!(
        saved("http:tool", platform),
        [
            "platforms",
            "platforms.linux-x64.url",
            "platforms.linux-x64.checksum_url"
        ]
    );
    assert_eq!(
        saved("s3:tool", platform),
        ["platforms", "platforms.linux-x64.checksum_url"]
    );

    // A pinned checksum is one the s3 backend reads, so it keeps the url.
    let pinned = indoc! {r#"
            url = "s3://bucket/tool.tar.gz"
            checksum = "sha256:0000000000000000000000000000000000000000000000000000000000000000"
            platforms = { linux-x64 = { checksum = "{{ vars.sum }}" } }
        "#};
    assert_eq!(saved("s3:tool", pinned), ["url", "checksum"]);
}

#[test]
fn a_checksum_expr_is_no_checksum_without_its_checksum_url() {
    let keys = |keys: &[&str]| keys.iter().map(|k| k.to_string()).collect::<Vec<_>>();
    let kept = |keys: &[&str]| -> toml::Table {
        keys.iter()
            .map(|k| (k.to_string(), toml::Value::from("x")))
            .collect()
    };
    // The expression reads the file at `checksum_url`: with that dropped, the url is unchecked.
    let left = kept(&["url", "checksum_expr"]);
    assert!(super::drops_unverified_url(
        &keys(&["checksum_url"]),
        left.iter(),
        HTTP
    ));
    // Dropping only the expression leaves the checksum file to check the download against.
    let left = kept(&["url", "checksum_url"]);
    assert!(!super::drops_unverified_url(
        &keys(&["checksum_expr"]),
        left.iter(),
        HTTP
    ));

    // A platform whose only checksum option left is an expression loses its url.
    let mut o: indexmap::IndexMap<String, toml::Value> = toml::from_str::<toml::Table>(
        r#"platforms = { linux-x64 = { url = "l", checksum_expr = "e" }, macos-arm64 = { url = "m", checksum_url = "c" } }"#,
    )
    .unwrap()
    .into_iter()
    .collect();
    let removed =
        super::drop_unverified_platform_urls(&mut o, &Default::default(), &[], vec![], true, HTTP);
    assert_eq!(removed, ["platforms.linux-x64.url"]);
    assert!(o["platforms"]["macos-arm64"].get("url").is_some());
}

#[test]
fn a_platform_url_left_without_a_checksum_is_dropped_in_every_spelling() {
    let opts = |toml: &str| -> indexmap::IndexMap<String, toml::Value> {
        toml::from_str::<toml::Table>(toml)
            .unwrap()
            .into_iter()
            .collect()
    };
    // The top-level checksum is gone: each platform with no checksum of its own loses its
    // url, nested or flat, and one with its own checksum keeps it.
    let mut o = opts(indoc! {r#"
            platforms_linux_x64_url = "l"
            platform_linux_arm64_url = "la"
            platforms_macos_arm64_url = "m"
            platforms_macos_arm64_checksum = "sha256:1"
            platforms = { windows-x64 = { url = "w" }, freebsd-x64 = { url = "f", checksum = "sha256:2" } }
        "#});
    let removed =
        super::drop_unverified_platform_urls(&mut o, &Default::default(), &[], vec![], true, HTTP);
    assert_eq!(
        removed,
        [
            "platforms.windows-x64.url",
            "platforms_linux_x64_url",
            "platform_linux_arm64_url"
        ]
    );
    assert_eq!(
        o.keys().collect::<Vec<_>>(),
        [
            "platforms_macos_arm64_url",
            "platforms_macos_arm64_checksum",
            "platforms"
        ]
    );
    assert!(o["platforms"].get("freebsd-x64").is_some());
    assert!(o["platforms"].get("windows-x64").is_none());

    // A platform that lost its own flat checksum loses its url; the others keep theirs.
    let mut o = opts(indoc! {r#"
            platforms_linux_x64_url = "l"
            platforms_macos_arm64_url = "m"
            platforms = { windows-x64 = { url = "w" } }
        "#});
    let dropped = ["platforms_linux_x64_checksum_url".to_string()];
    let removed = super::drop_unverified_platform_urls(
        &mut o,
        &Default::default(),
        &dropped,
        vec![],
        false,
        HTTP,
    );
    assert_eq!(removed, ["platforms_linux_x64_url"]);
    assert!(o.contains_key("platforms_macos_arm64_url"));
    assert!(o["platforms"]["windows-x64"].get("url").is_some());

    // A table that lost its checksum keeps its url while a flat checksum covers it.
    let mut o = opts(indoc! {r#"
            platforms_linux_x64_checksum = "sha256:3"
            platforms = { linux-x64 = { url = "l" }, macos-arm64 = { url = "m" } }
        "#});
    let unverified = vec![
        vec!["platforms".to_string(), "linux-x64".to_string()],
        vec!["platforms".to_string(), "macos-arm64".to_string()],
    ];
    let removed = super::drop_unverified_platform_urls(
        &mut o,
        &Default::default(),
        &[],
        unverified,
        false,
        HTTP,
    );
    assert_eq!(removed, ["platforms.macos-arm64.url"]);
    assert!(o["platforms"]["linux-x64"].get("url").is_some());
}

#[test]
fn a_platform_is_one_platform_under_each_of_its_spellings() {
    let opts = |toml: &str| -> indexmap::IndexMap<String, toml::Value> {
        toml::from_str::<toml::Table>(toml)
            .unwrap()
            .into_iter()
            .collect()
    };
    // The http backend checks a `darwin-arm64` url against the `macos-arm64` checksum, so
    // when that checksum is dropped the url goes too, in each spelling it is written in.
    let mut o = opts(indoc! {r#"
            platforms_darwin_aarch64_url = "f"
            platforms = { darwin-arm64 = { url = "m" }, linux-amd64 = { url = "l" } }
        "#});
    let unverified = vec![vec!["platforms".to_string(), "macos-arm64".to_string()]];
    let dropped = ["platforms_linux_x64_checksum".to_string()];
    let removed = super::drop_unverified_platform_urls(
        &mut o,
        &Default::default(),
        &dropped,
        unverified,
        false,
        HTTP,
    );
    assert_eq!(
        removed,
        [
            "platforms.darwin-arm64.url",
            "platforms.linux-amd64.url",
            "platforms_darwin_aarch64_url"
        ]
    );

    // A checksum kept under another spelling still checks the url.
    let mut o = opts(indoc! {r#"
            platforms_macos_x86_64_checksum = "sha256:1"
            platforms = { darwin-x64 = { url = "m" } }
        "#});
    let removed =
        super::drop_unverified_platform_urls(&mut o, &Default::default(), &[], vec![], true, HTTP);
    assert!(removed.is_empty(), "{removed:?}");
    assert!(o["platforms"]["darwin-x64"].get("url").is_some());
}

#[test]
fn a_checksum_the_http_backend_does_not_read_checks_no_url() {
    let opts = |toml: &str| -> indexmap::IndexMap<String, toml::Value> {
        toml::from_str::<toml::Table>(toml)
            .unwrap()
            .into_iter()
            .collect()
    };
    // The backend passes over a `checksum` or `checksum_url` that is an array or a table, so
    // one under another spelling of the platform leaves the url unchecked.
    let mut o = opts(indoc! {r#"
            platforms_macos_aarch64_checksum_url = { a = "c" }
            platforms = { darwin-arm64 = { url = "m" }, linux-amd64 = { url = "l" }, linux-x64 = { checksum = ["sha256:1"] } }
        "#});
    let removed =
        super::drop_unverified_platform_urls(&mut o, &Default::default(), &[], vec![], true, HTTP);
    assert_eq!(
        removed,
        ["platforms.darwin-arm64.url", "platforms.linux-amd64.url"]
    );

    // A table whose checksum was dropped is not checked by one left that is an array.
    let left: toml::Table = toml::from_str(
        r#"url = "u"
checksum_url = ["c"]"#,
    )
    .unwrap();
    assert!(super::drops_unverified_url(
        &["checksum".to_string()],
        left.iter(),
        HTTP
    ));
    let mut o = opts(indoc! {r#"
            platforms = { darwin-arm64 = { url = "m", checksum_url = ["c"] } }
        "#});
    let unverified = vec![vec!["platforms".to_string(), "darwin-arm64".to_string()]];
    let removed = super::drop_unverified_platform_urls(
        &mut o,
        &Default::default(),
        &[],
        unverified,
        false,
        HTTP,
    );
    assert_eq!(removed, ["platforms.darwin-arm64.url"]);
}

#[test]
fn a_platform_table_that_loses_its_checksum_takes_the_flat_url_with_it() {
    // The table holds only the checksum; its url is a flat key beside it.
    let mut platforms: toml::Value =
        toml::from_str::<toml::Table>(r#"linux-x64 = { checksum_url = "{{ vars.sums }}" }"#)
            .unwrap()
            .into();
    let mut unverified = vec![];
    let keep = super::keep_lent_parts(
        &mut platforms,
        &[],
        &["platforms".to_string()],
        HTTP,
        &mut unverified,
    );
    assert!(!keep);
    assert_eq!(unverified, [vec!["platforms", "linux-x64"]]);
    let mut o: indexmap::IndexMap<String, toml::Value> =
        [("platforms_linux_x64_url".to_string(), "l".into())]
            .into_iter()
            .collect();
    let removed = super::drop_unverified_platform_urls(
        &mut o,
        &Default::default(),
        &[],
        unverified,
        false,
        HTTP,
    );
    assert_eq!(removed, ["platforms_linux_x64_url"]);
}

#[test]
fn a_platform_that_lost_its_checksum_takes_the_top_level_url_it_downloads_from() {
    // linux-x64 has no url of its own, so it downloads from the top-level one, which its
    // dropped checksum checked.
    let lost = || vec![vec!["platforms".to_string(), "linux-x64".to_string()]];
    let top: indexmap::IndexMap<String, toml::Value> =
        [("url".to_string(), "u".into())].into_iter().collect();
    let mut o = top.clone();
    let removed =
        super::drop_unverified_platform_urls(&mut o, &Default::default(), &[], lost(), false, HTTP);
    assert_eq!(removed, ["url"]);
    assert!(!o.contains_key("url"));

    // A url given on the command line is kept.
    let mut o = top.clone();
    let removed = super::drop_unverified_platform_urls(&mut o, &top, &[], lost(), false, HTTP);
    assert!(removed.is_empty(), "{removed:?}");

    // So is one the platform is still checked against.
    let mut o = top.clone();
    o.insert(
        "platforms_linux_x64_checksum".to_string(),
        "sha256:x".into(),
    );
    let removed =
        super::drop_unverified_platform_urls(&mut o, &Default::default(), &[], lost(), false, HTTP);
    assert!(removed.is_empty(), "{removed:?}");
    assert!(o.contains_key("url"));
}

#[test]
fn a_platform_url_the_http_backend_does_not_read_leaves_the_top_level_url_in_use() {
    // linux-x64's own url, given on the command line, is an array, which the backend passes
    // over for the top-level url. Its checksum went, so the top-level url goes too.
    let given: indexmap::IndexMap<String, toml::Value> =
        toml::from_str::<toml::Table>(r#"platforms = { linux-x64 = { url = ["l"] } }"#)
            .unwrap()
            .into_iter()
            .collect();
    let mut o = given.clone();
    o.insert("url".to_string(), "u".into());
    let lost = vec![vec!["platforms".to_string(), "linux-x64".to_string()]];
    let removed = super::drop_unverified_platform_urls(&mut o, &given, &[], lost, false, HTTP);
    assert_eq!(removed, ["url"]);
    assert!(!o.contains_key("url"));
}

#[test]
fn a_platform_whose_own_url_goes_takes_the_top_level_url_it_falls_back_to() {
    // linux-x64 lost its checksum, so its own url goes. Without that url it would download
    // from the top-level one, which nothing checks either.
    let lost = vec![vec!["platforms".to_string(), "linux-x64".to_string()]];
    let mut o: indexmap::IndexMap<String, toml::Value> = [
        ("url".to_string(), "u".into()),
        ("platforms_linux_x64_url".to_string(), "l".into()),
    ]
    .into_iter()
    .collect();
    let removed =
        super::drop_unverified_platform_urls(&mut o, &Default::default(), &[], lost, false, HTTP);
    assert!(removed.contains(&"platforms_linux_x64_url".to_string()));
    assert!(removed.contains(&"url".to_string()), "{removed:?}");
    assert!(o.is_empty(), "{o:?}");
}

#[test]
fn a_platform_url_given_on_the_command_line_is_kept() {
    let given: indexmap::IndexMap<String, toml::Value> = toml::from_str::<toml::Table>(
        r#"
            platforms_linux_x64_url = "l"
            platforms = { macos-arm64 = { url = "m" } }
            "#,
    )
    .unwrap()
    .into_iter()
    .collect();
    let mut o = given.clone();
    o.insert("platforms_linux_arm64_url".to_string(), "a".into());
    let removed = super::drop_unverified_platform_urls(&mut o, &given, &[], vec![], true, HTTP);
    assert_eq!(removed, ["platforms_linux_arm64_url"]);
    assert!(o.contains_key("platforms_linux_x64_url"));
    assert!(o["platforms"]["macos-arm64"].get("url").is_some());
}
