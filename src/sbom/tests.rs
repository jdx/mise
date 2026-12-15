use std::path::PathBuf;
use std::sync::Arc;

use pretty_assertions::assert_eq;

use super::*;
use crate::backend::backend_type::BackendType;
use crate::lockfile::ArtifactInfo;

const SHA256: &str = "sha256:449b83c35ac3a460f80a4c9a41ad99430add8cf6caa6ceadc27e810feac3647d";

/// The official schema, with the two it refers to.
fn assert_valid_cyclonedx(bom: &Value) {
    let schema = |json: &str| serde_json::from_str::<Value>(json).unwrap();
    let bom_schema = schema(include_str!(
        "../../test/fixtures/cyclonedx/bom-1.6.schema.json"
    ));
    let registry = jsonschema::Registry::new()
        .add(
            "http://cyclonedx.org/schema/spdx.schema.json",
            schema(include_str!(
                "../../test/fixtures/cyclonedx/spdx.schema.json"
            )),
        )
        .unwrap()
        .add(
            "http://cyclonedx.org/schema/jsf-0.82.schema.json",
            schema(include_str!(
                "../../test/fixtures/cyclonedx/jsf-0.82.schema.json"
            )),
        )
        .unwrap()
        .prepare()
        .unwrap();
    let validator = jsonschema::options()
        .with_registry(&registry)
        .should_validate_formats(true)
        .build(&bom_schema)
        .unwrap();
    let errors = validator
        .iter_errors(bom)
        .map(|e| format!("{}: {e}", e.instance_path()))
        .collect::<Vec<_>>();
    assert_eq!(errors, Vec::<String>::new(), "{bom:#}");
}

fn add(
    bom: &mut Bom,
    tool: &str,
    version: Option<&str>,
    queries: Vec<AdvisoryQuery>,
    platforms: &[(&str, PlatformInfo)],
) {
    let ba: Arc<BackendArg> = Arc::new(tool.into());
    let root = PathBuf::from("/project");
    let request = ToolRequest::new(
        ba.clone(),
        version.unwrap_or("latest"),
        ToolSource::MiseToml(root.join("mise.toml")),
    )
    .unwrap();
    let platforms = platforms
        .iter()
        .map(|(k, v)| (k.to_string(), v.clone()))
        .collect::<std::collections::BTreeMap<_, _>>();
    let unsupported = ["windows-arm64".to_string()];
    let release_tag = repository(&queries).and_then(|(repo, version)| {
        let urls = platforms.values().filter_map(|i| i.url.as_deref());
        known_tag(ba.backend_type(), repo, version, urls)
    });
    bom.insert(Entry {
        ba: &ba,
        version: version.map(String::from),
        request: &request,
        locked: !platforms.is_empty(),
        queries,
        release_tag,
        options: Default::default(),
        platforms: platforms.iter(),
        unsupported_platforms: unsupported.iter(),
        root: &root,
    });
}

fn download(url: &str, checksum: &str) -> PlatformInfo {
    PlatformInfo {
        url: Some(url.to_string()),
        checksum: Some(checksum.to_string()),
        ..Default::default()
    }
}

fn queries(backend: BackendType, name: &str, version: &str) -> Vec<AdvisoryQuery> {
    audit::queries_for(&backend, name, version)
}

fn sample() -> Bom {
    let mut bom = Bom::new("demo");
    let mut linux = download(
        "https://github.com/jdx/hk/releases/download/hk-v2.5.0/hk-linux.tar.gz",
        SHA256,
    );
    linux.provenance = Some(ProvenanceType::Slsa {
        url: Some("https://example.com/hk.intoto.jsonl".into()),
    });
    linux.signer = Some("sigstore-key:abc".into());
    linux.additional_artifacts = vec![ArtifactInfo {
        url: "https://example.com/extra.tar.gz".into(),
        checksum: Some(format!("sha512:{}", "a".repeat(128))),
        ..serde_json::from_value(json!({"url": ""})).unwrap()
    }];
    let macos = download(
        "https://user:secret@example.com/hk-macos.tar.gz?id=2&token=secret",
        "crc32:deadbeef",
    );
    let unlinked = PlatformInfo {
        checksum: Some(format!("blake3:{}", "b".repeat(64))),
        ..Default::default()
    };
    add(
        &mut bom,
        "github:jdx/hk",
        Some("2.5.0"),
        queries(BackendType::Github, "jdx/hk", "2.5.0"),
        &[
            ("linux-x64", linux),
            ("macos-arm64", macos),
            ("windows-x64", unlinked),
        ],
    );
    add(
        &mut bom,
        "npm:@sigstore/bundle",
        Some("3.1.0"),
        queries(BackendType::Npm, "@sigstore/bundle", "3.1.0"),
        &[],
    );
    add(&mut bom, "zig", Some("0.13.0"), vec![], &[]);
    add(&mut bom, "go:example.com/x", None, vec![], &[]);
    bom
}

fn component<'a>(document: &'a Value, name: &str) -> &'a Value {
    document["components"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == name)
        .unwrap_or_else(|| panic!("no component {name} in {document:#}"))
}

#[test]
fn document_matches_the_cyclonedx_schema() {
    let document = sample().document();
    assert_valid_cyclonedx(&document);
    assert_valid_cyclonedx(&Bom::new("empty").document());
}

#[test]
fn downloads_of_every_platform_are_listed() {
    let document = sample().document();
    let hk = component(&document, "github:jdx/hk");
    assert_eq!(hk["purl"], "pkg:github/jdx/hk@hk-v2.5.0");
    let references = hk["externalReferences"].as_array().unwrap();
    let distributions = references
        .iter()
        .filter(|r| r["type"] == "distribution")
        .map(|r| (r["comment"].as_str().unwrap(), r["url"].as_str().unwrap()))
        .collect::<Vec<_>>();
    assert_eq!(
        distributions,
        vec![
            (
                "linux-x64",
                "https://github.com/jdx/hk/releases/download/hk-v2.5.0/hk-linux.tar.gz"
            ),
            ("linux-x64", "https://example.com/extra.tar.gz"),
            ("macos-arm64", "https://example.com/hk-macos.tar.gz?id=2"),
        ]
    );
    let properties = hk["properties"].to_string();
    for property in [
        "mise:provenance:linux-x64",
        "mise:signer:linux-x64",
        "mise:checksum:macos-arm64",
        "mise:checksum:windows-x64",
        "mise:unsupported_platform",
    ] {
        assert!(properties.contains(property), "{property}: {properties}");
    }
    assert!(!document.to_string().contains("secret"));
}

#[test]
fn a_tool_without_an_identity_or_a_version_is_listed() {
    let bom = sample();
    assert_eq!(bom.without_purl(), vec!["zig@0.13.0"]);
    let document = bom.document();
    let zig = component(&document, "zig");
    assert_eq!(zig["version"], "0.13.0");
    assert_eq!(zig.get("purl"), None);
    let unresolved = component(&document, "go:example.com/x");
    assert_eq!(unresolved.get("version"), None);
}

#[test]
fn the_same_tool_twice_is_one_component() {
    let mut bom = Bom::new("demo");
    for _ in 0..2 {
        add(&mut bom, "zig", Some("0.13.0"), vec![], &[]);
    }
    let document = bom.document();
    assert_eq!(document["components"].as_array().unwrap().len(), 1);
    assert_valid_cyclonedx(&document);
}

#[test]
fn package_urls() {
    // With nothing locked, only a core tool's release tag is known.
    let purl = |backend: BackendType, name, version| {
        let queries = queries(backend.clone(), name, version);
        let tag = repository(&queries)
            .and_then(|(repo, version)| known_tag(backend, repo, version, std::iter::empty()));
        identity(&queries, tag.as_deref()).map(|i| i.purl)
    };
    for (backend, name, version, expected) in [
        (
            BackendType::Npm,
            "@sigstore/bundle",
            "3.1.0",
            "pkg:npm/%40sigstore/bundle@3.1.0",
        ),
        (
            BackendType::Pipx,
            "Black_Formatter",
            "1.0.0",
            "pkg:pypi/black-formatter@1.0.0",
        ),
        (
            BackendType::Cargo,
            "ripgrep",
            "14.0.0",
            "pkg:cargo/ripgrep@14.0.0",
        ),
        (BackendType::Gem, "rails", "7.0.0", "pkg:gem/rails@7.0.0"),
        (
            BackendType::Dotnet,
            "GitVersion.Tool",
            "5.0.0",
            "pkg:nuget/GitVersion.Tool@5.0.0",
        ),
        (
            BackendType::Go,
            "golang.org/x/tools/cmd/goimports",
            "0.30.0",
            "pkg:golang/golang.org/x/tools@v0.30.0",
        ),
        (
            BackendType::Go,
            "github.com/golangci/golangci-lint/v2/cmd/golangci-lint",
            "2.1.0",
            "pkg:golang/github.com/golangci/golangci-lint/v2@v2.1.0",
        ),
        (
            BackendType::Core,
            "go",
            "1.22.0",
            "pkg:golang/stdlib@1.22.0",
        ),
        (
            BackendType::Core,
            "node",
            "24.1.0",
            "pkg:github/nodejs/node@v24.1.0",
        ),
        (
            BackendType::Core,
            "bun",
            "1.2.0",
            "pkg:github/oven-sh/bun@bun-v1.2.0",
        ),
        (
            BackendType::Aqua,
            "BurntSushi/ripgrep",
            "14.1.0",
            "pkg:github/burntsushi/ripgrep",
        ),
        (
            BackendType::Gitlab,
            "Gitlab-Org/cli",
            "1.0.0+1",
            "pkg:generic/cli@1.0.0%2B1?vcs_url=git%2Bhttps:/\
             /gitlab.com/gitlab-org/cli",
        ),
    ] {
        assert_eq!(
            purl(backend, name, version).as_deref(),
            Some(expected),
            "{name}"
        );
    }
    assert_eq!(purl(BackendType::Core, "zig", "0.13.0"), None);
}

#[test]
fn paths_do_not_name_the_home_directory() {
    let home = crate::dirs::HOME.join("tools/node");
    let version = portable_version(&format!("path:{}", home.display()));
    assert_eq!(version, "path:~/tools/node");
    assert_eq!(
        source_label(
            &ToolSource::MiseToml(crate::dirs::HOME.join(".config/mise/config.toml")),
            &PathBuf::from("/project"),
        ),
        "~/.config/mise/config.toml"
    );
}

#[test]
fn the_release_tag_comes_from_the_locked_download() {
    let repo = "https://github.com/jqlang/jq";
    let tag = |url| known_tag(BackendType::Aqua, repo, "1.7", std::iter::once(url));
    assert_eq!(
        tag("https://github.com/JQLang/jq/releases/download/jq-1.7/jq-linux-amd64").as_deref(),
        Some("jq-1.7")
    );
    assert_eq!(
        tag("https://github.com/jqlang/jq/archive/refs/tags/jq-1.7.tar.gz").as_deref(),
        Some("jq-1.7")
    );
    assert_eq!(tag("https://example.com/jq-1.7.tar.gz"), None);
    // Only a core tool's version is given the prefix its tags have: another
    // backend's version can be the tag already.
    let bun = |backend, version| {
        known_tag(
            backend,
            "https://github.com/oven-sh/bun",
            version,
            std::iter::empty(),
        )
    };
    assert_eq!(
        bun(BackendType::Core, "1.2.0").as_deref(),
        Some("bun-v1.2.0")
    );
    assert_eq!(bun(BackendType::Github, "bun-v1.2.0"), None);
}

#[test]
fn a_component_does_not_take_the_reference_of_the_project() {
    let mut bom = Bom::new("demo");
    add(&mut bom, "project", None, vec![], &[]);
    let document = bom.document();
    assert_eq!(document["metadata"]["component"]["bom-ref"], "project");
    assert_eq!(document["components"][0]["bom-ref"], "project#2");
    assert_valid_cyclonedx(&document);
}

#[test]
fn the_same_version_from_two_sources_is_two_components() {
    let mut bom = Bom::new("demo");
    let ba: Arc<BackendArg> = Arc::new("npm:private".into());
    let root = PathBuf::from("/project");
    let request = ToolRequest::new(ba.clone(), "1.0.0", ToolSource::Argument).unwrap();
    for registry in ["https://a.example.com", "https://user:secret@b.example.com"] {
        bom.insert(Entry {
            ba: &ba,
            version: Some("1.0.0".into()),
            request: &request,
            locked: false,
            queries: vec![],
            release_tag: None,
            options: [
                ("registry_url".to_string(), registry.to_string()),
                ("headers".to_string(), "Authorization: hidden".to_string()),
            ]
            .into(),
            platforms: std::iter::empty(),
            unsupported_platforms: std::iter::empty(),
            root: &root,
        });
    }
    let document = bom.document();
    assert_eq!(document["components"].as_array().unwrap().len(), 2);
    let text = document.to_string();
    assert!(text.contains("https://b.example.com"), "{text}");
    assert!(!text.contains("secret"), "{text}");
    assert!(!text.contains("hidden"), "{text}");
    assert_valid_cyclonedx(&document);
}

#[test]
fn an_artifact_of_a_custom_forge_is_downloaded_from_its_api() {
    let api = "https://github.example.com/api/v3/repos/o/r/releases/assets/1";
    let browser = "https://github.example.com/o/r/releases/download/v1/r.tar.gz";
    assert_eq!(download_url(Some(browser), Some(api)), Some(api));
    let public = "https://api.github.com/repos/o/r/releases/assets/1";
    assert_eq!(download_url(Some(browser), Some(public)), Some(browser));
    assert_eq!(download_url(Some(browser), None), Some(browser));
}

#[test]
fn a_core_version_written_as_its_tag_is_looked_up_by_number() {
    assert_eq!(plain_core_version("node", "v24.1.0"), "24.1.0");
    assert_eq!(plain_core_version("bun", "bun-v1.2.0"), "1.2.0");
    assert_eq!(plain_core_version("bun", "v1.2.0"), "1.2.0");
    assert_eq!(plain_core_version("erlang", "OTP-27.0"), "27.0");
    assert_eq!(plain_core_version("node", "24.1.0"), "24.1.0");
    // Not a release number, so it stays unidentified.
    assert_eq!(plain_core_version("python", "pypy3.10"), "pypy3.10");
    assert_eq!(plain_core_version("node", "vnext"), "vnext");
    assert_eq!(plain_core_version("zig", "v0.13.0"), "v0.13.0");
}
