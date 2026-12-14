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
    bom.insert(Entry {
        ba: &ba,
        version: version.map(String::from),
        request: &request,
        locked: !platforms.is_empty(),
        queries,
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
        "https://user:secret@example.com/hk-macos.tar.gz",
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
            ("macos-arm64", "https://example.com/hk-macos.tar.gz"),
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
    let purl = |backend, name, version| {
        identity(&queries(backend, name, version), std::iter::empty()).map(|i| i.purl)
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
            "pkg:github/burntsushi/ripgrep@14.1.0",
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
