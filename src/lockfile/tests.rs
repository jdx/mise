use super::*;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

#[test]
fn test_retain_unsuperseded_unbound_entries() {
    let tool = |version: &str, backend: &str, specifiers: &[&str]| LockfileTool {
        version: version.to_string(),
        backend: Some(backend.to_string()),
        specifiers: specifiers.iter().map(|s| s.to_string()).collect(),
        options: BTreeMap::new(),
        platforms: BTreeMap::new(),
        aube: None,
        uv: None,
        provenance: None,
        unsupported_platforms: Default::default(),
    };
    let mut lockfile = Lockfile::default();
    lockfile.tools.insert(
        "pipx:cowsay".to_string(),
        vec![
            tool("6.1", "pipx:cowsay", &[]),
            tool("6.1", "pipx:cowsay", &["6.1"]),
        ],
    );
    // No bound sibling with the same version: kept.
    lockfile.tools.insert(
        "a".to_string(),
        vec![tool("1", "a", &[]), tool("2", "a", &["2"])],
    );
    // Bound sibling has a different backend: kept.
    lockfile.tools.insert(
        "b".to_string(),
        vec![tool("1", "b", &[]), tool("1", "other", &["1"])],
    );
    // Same platform key but conflicting checksum: kept; identical: pruned.
    let with_platform = |version: &str, checksum: &str, specifiers: &[&str]| {
        let mut t = tool(version, "c", specifiers);
        t.platforms.insert(
            "linux-x64".to_string(),
            PlatformInfo {
                checksum: Some(checksum.to_string()),
                ..Default::default()
            },
        );
        t
    };
    lockfile.tools.insert(
        "c".to_string(),
        vec![
            with_platform("1", "x", &[]),
            with_platform("1", "y", &["1"]),
        ],
    );
    // Matching platform key but the bound entry lacks the saved data: kept.
    let mut empty_bound = tool("1", "e", &["1"]);
    empty_bound
        .platforms
        .insert("linux-x64".to_string(), PlatformInfo::default());
    let mut unbound = with_platform("1", "x", &[]);
    unbound.backend = Some("e".to_string());
    lockfile
        .tools
        .insert("e".to_string(), vec![unbound, empty_bound]);
    // Identical persisted data but a differing read-only size: pruned.
    let mut sized = with_platform("1", "x", &["1"]);
    sized.backend = Some("f".to_string());
    sized.platforms.get_mut("linux-x64").unwrap().size = Some(7);
    let mut unsized_ = with_platform("1", "x", &[]);
    unsized_.backend = Some("f".to_string());
    lockfile
        .tools
        .insert("f".to_string(), vec![unsized_, sized]);
    lockfile.tools.insert(
        "d".to_string(),
        vec![
            with_platform("1", "x", &[]),
            with_platform("1", "x", &["1"]),
        ],
    );
    lockfile.retain_unsuperseded_unbound_entries(|_, _| true);
    assert_eq!(lockfile.tools["pipx:cowsay"].len(), 1);
    assert!(!lockfile.tools["pipx:cowsay"][0].specifiers.is_empty());
    assert_eq!(lockfile.tools["a"].len(), 2);
    assert_eq!(lockfile.tools["b"].len(), 2);
    assert_eq!(lockfile.tools["c"].len(), 2);
    assert_eq!(lockfile.tools["d"].len(), 1);
    assert_eq!(lockfile.tools["e"].len(), 2);
    assert_eq!(lockfile.tools["f"].len(), 1);
}

#[test]
fn retain_unsuperseded_keeps_unsupported_platforms_the_bound_entry_lacks() {
    let tool = |specifiers: &[&str], unsupported: &[&str]| LockfileTool {
        version: "1".to_string(),
        backend: Some("g".to_string()),
        specifiers: specifiers.iter().map(|s| s.to_string()).collect(),
        options: BTreeMap::new(),
        platforms: BTreeMap::new(),
        aube: None,
        uv: None,
        provenance: None,
        unsupported_platforms: unsupported.iter().map(|s| s.to_string()).collect(),
    };
    let mut lockfile = Lockfile::default();
    // The bound entry says nothing about windows-x64: kept.
    lockfile.tools.insert(
        "g".to_string(),
        vec![tool(&[], &["windows-x64"]), tool(&["1"], &[])],
    );
    // The bound entry lists it too: pruned.
    lockfile.tools.insert(
        "h".to_string(),
        vec![tool(&[], &["windows-x64"]), tool(&["1"], &["windows-x64"])],
    );
    lockfile.retain_unsuperseded_unbound_entries(|_, _| true);
    assert_eq!(lockfile.tools["g"].len(), 2);
    assert_eq!(lockfile.tools["h"].len(), 1);
}

#[test]
fn set_unsupported_platform_keeps_an_existing_entry() {
    let mut lockfile = Lockfile::default();
    let info = PlatformInfo {
        url: Some("https://example.com/pkg.conda".to_string()),
        conda_deps: Some(vec!["libzlib@1.3".to_string()]),
        ..Default::default()
    };
    let options = BTreeMap::new();
    lockfile.set_platform_info(
        "conda:pkg",
        "1.0.0",
        Some("conda:pkg"),
        &options,
        "linux-x64",
        info.clone(),
    );
    lockfile.set_unsupported_platform(
        "conda:pkg",
        "1.0.0",
        Some("conda:pkg"),
        &options,
        "linux-x64",
    );
    let tool = &lockfile.tools["conda:pkg"][0];
    assert_eq!(tool.platforms["linux-x64"], info);
    assert!(tool.unsupported_platforms.is_empty());
}

#[test]
fn test_outdated_lockfile_version_waits_six_months_after_newer_format() {
    use jiff::civil::date;

    assert_eq!(
        LOCKFILE_VERSION_DATES.last().unwrap().0,
        CURRENT_LOCKFILE_VERSION
    );
    assert!(!outdated_lockfile_version(0, date(2027, 2, 23)));
    assert!(outdated_lockfile_version(0, date(2027, 2, 24)));
    assert!(!outdated_lockfile_version(1, date(2027, 3, 13)));
    assert!(outdated_lockfile_version(1, date(2027, 3, 14)));
    assert!(!outdated_lockfile_version(2, date(2027, 3, 27)));
    assert!(outdated_lockfile_version(2, date(2027, 3, 28)));
    assert!(!outdated_lockfile_version(3, date(2027, 5, 3)));
    assert!(outdated_lockfile_version(3, date(2027, 5, 4)));
    assert!(!outdated_lockfile_version(4, date(2027, 5, 28)));
    assert!(outdated_lockfile_version(4, date(2027, 5, 29)));
    assert!(!outdated_lockfile_version(5, date(2028, 1, 1)));
}

#[test]
fn outdated_lockfile_version_reads_local_time_only_around_a_deadline() {
    use jiff::civil::date;

    // Version 2 is outdated from 2027-03-28, local time.
    let unread = || -> jiff::civil::Date { panic!("local time was read") };
    assert!(!outdated_lockfile_version_today(
        2,
        date(2026, 11, 23),
        unread
    ));
    assert!(!outdated_lockfile_version_today(
        2,
        date(2027, 3, 26),
        unread
    ));
    assert!(outdated_lockfile_version_today(
        2,
        date(2027, 3, 29),
        unread
    ));
    assert!(!outdated_lockfile_version_today(
        5,
        date(2028, 1, 1),
        unread
    ));

    // The local date can be a day either side of the UTC one, and decides.
    for utc in [date(2027, 3, 27), date(2027, 3, 28)] {
        assert!(!outdated_lockfile_version_today(2, utc, || date(
            2027, 3, 27
        )));
        assert!(outdated_lockfile_version_today(2, utc, || date(
            2027, 3, 28
        )));
    }
}

#[test]
fn test_lockfile_version_at_matches_a_full_read() {
    let temp = tempfile::tempdir().unwrap();
    let cases = [
        (
            "set before the tools",
            "lockfile_version = 2\n\n[[tools.node]]\nversion = \"20\"\n",
        ),
        (
            "indented",
            "  lockfile_version = 1\n[[tools.node]]\nversion = \"20\"\n",
        ),
        ("not set", "# comment\n[[tools.node]]\nversion = \"20\"\n"),
        ("empty", ""),
        ("without tables", "lockfile_version = 3\n"),
        ("inside a table", "[settings]\nlockfile_version = 1\n"),
        (
            "cut inside a multi-line string",
            "lockfile_version = 2\nnote = '''\n[x]\n'''\n",
        ),
        ("not TOML", "lockfile_version = \n["),
    ];
    for (name, content) in cases {
        let path = temp.path().join(format!("{}.lock", name.replace(' ', "-")));
        std::fs::write(&path, content).unwrap();
        assert_eq!(
            lockfile_version_at(&path).ok(),
            Lockfile::read(&path).ok().map(|l| l.lockfile_version()),
            "{name}"
        );
    }
    let path = temp.path().join("set-before-the-tools.lock");
    assert_eq!(lockfile_version_at(&path).unwrap(), 2);
    // Not a file: whatever a full read decides, without reading it.
    assert_eq!(
        lockfile_version_at(temp.path()).unwrap(),
        Lockfile::read(temp.path()).unwrap().lockfile_version()
    );
}

/// A lockfile that sets every field an entry can hold, and every kind of
/// value TOML has in the keys that are kept as a table, since the cache has
/// to return each one as the parser produced it.
const EVERY_ENTRY_FIELD: &str = r#"
lockfile_version = 5
tool-stubs = ["bin/stub"]
package-pins = { "npm:pinned" = { repository = "github.com/pinned/pkg" } }
package-pin-conflicts = { "npm:prettier" = ["github.com/a/prettier", "github.com/b/prettier"] }
negative = -7
big = 9007199254740993
float = 1.5
whole_float = 2.0
flag = true
text = "a \"quoted\" string"
offset_datetime = 2026-11-23T10:00:00+01:00
utc_datetime = 2026-11-23T10:00:00Z
local_datetime = 2026-11-23T10:00:00.5
date = 2026-11-23
time = 10:00:00
empty = []
mixed = [1, "two", 3.0, { four = 4 }]

[[tools.node]]
version = "24.1.0"
backend = "core:node"
specifiers = ["24", "lts"]
unsupported_platforms = ["linux-riscv64"]
provenance = { repository = "github.com/nodejs/node" }
"platforms.macos-arm64" = "sha256:inline"

[tools.node.options]
flavor = "glibc-217"

[tools.node.platforms.linux-x64]
install = "source"
checksum = "sha256:abc"
checksum_source = "mise-versions"
size = 123
url = "https://example.com/node.tar.gz"
url_api = "https://api.example.com/assets/1"
conda_deps = ["ncurses-6.4-h7ea286d_0"]
provenance_verified = true
signer = "github:nodejs/node/.github/workflows/release.yml"
attested_by = "repackager"
repository_ids = { repository = "922514152", owner = "216188" }

[tools.node.platforms.linux-x64.provenance.slsa]
url = "https://example.com/node.intoto.jsonl"

[[tools.node.platforms.linux-x64.additional_artifacts]]
checksum = "sha256:def"
checksum_source = "mise-versions"
size = 456
url = "https://example.com/extra.tar.gz"
url_api = "https://api.example.com/assets/2"
provenance = "cosign"
provenance_verified = false

[tools.node.platforms.linux-arm64]
url = "https://example.com/node-arm64.tar.gz"
github_attestations = "unavailable"

[tools.node.platforms.macos-x64]
provenance = "slsa"
provenance_url = "https://example.com/legacy.intoto.jsonl"

[[tools.node]]
version = 2026-11-23

[[tools."npm:prettier"]]
version = "3.6.2"
backend = "npm:prettier"
aube = { path = "mise.lock.d/npm-prettier", digest = "sha256:0000000000000000000000000000000000000000000000000000000000000000" }

[[tools.plain]]
version = "1.0.0"

[conda-packages.linux-64."ncurses-6.4-h7ea286d_0"]
url = "https://example.com/ncurses.conda"
checksum = "sha256:123"
"#;

/// `content`'s entries from `cache_file`, written out in full. Two entries
/// are compared this way because `ProvenanceType`'s equality ignores the URL
/// an SLSA provenance carries.
fn entries_in(cache_file: &Path, content: &str) -> Result<String> {
    LockfileEntries::of_in(cache_file, content, Report::from).map(|entries| format!("{entries:?}"))
}

fn entries_parsed(content: &str) -> String {
    let (entries, _) = LockfileEntries::parse(content, Report::from, false).unwrap();
    format!("{entries:?}")
}

#[test]
fn lockfile_entries_come_back_from_the_cache_as_they_were_parsed() {
    let temp = tempfile::tempdir().unwrap();
    let cache_file = temp.path().join("lockfile.msgpack.z");
    let parsed = entries_parsed(EVERY_ENTRY_FIELD);
    // The fixture sets what the lockfile's own serialization leaves out.
    for field in [
        "size: Some(123)",
        "size: Some(456)",
        "https://example.com/node.intoto.jsonl",
        "https://example.com/legacy.intoto.jsonl",
        "VersionsHost",
        "Unavailable",
        "Sidecar",
        "\"2026-11-23\"",
    ] {
        assert!(parsed.contains(field), "{field} is not in {parsed}");
    }

    assert_eq!(entries_in(&cache_file, EVERY_ENTRY_FIELD).unwrap(), parsed);
    // Text that does not parse proves the second answer is the stored one.
    assert_eq!(entries_in(&cache_file, "not = [toml").unwrap(), parsed);
}

#[test]
fn lockfile_entries_are_parsed_again_when_their_cache_is_damaged() {
    let temp = tempfile::tempdir().unwrap();
    let cache_file = temp.path().join("lockfile.msgpack.z");
    let cache_files = || -> Vec<PathBuf> {
        std::fs::read_dir(temp.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect()
    };
    let parsed = entries_parsed(EVERY_ENTRY_FIELD);

    // Text that does not parse reports its error and stores nothing, and so
    // does text that parses to an entry mise refuses.
    assert!(entries_in(&cache_file, "not = [toml").is_err());
    let refused =
        "[[tools.node]]\nversion = \"1\"\n[tools.node.platforms.linux-x64]\ninstall = \"other\"\n";
    let err = entries_in(&cache_file, refused).unwrap_err();
    assert!(
        format!("{err:#}").contains("unrecognized install"),
        "{err:#}"
    );
    assert!(cache_files().is_empty());

    entries_in(&cache_file, EVERY_ENTRY_FIELD).unwrap();
    let [stored] = &cache_files()[..] else {
        panic!("expected one cache file, found {:?}", cache_files());
    };
    std::fs::write(stored, b"damaged").unwrap();
    assert_eq!(entries_in(&cache_file, EVERY_ENTRY_FIELD).unwrap(), parsed);
    // And the damaged file was replaced by one that reads.
    assert_eq!(entries_in(&cache_file, "not = [toml").unwrap(), parsed);
}

#[test]
fn lockfile_entries_name_their_cache_by_the_content() {
    let temp = tempfile::tempdir().unwrap();
    let cache_files = || std::fs::read_dir(temp.path()).unwrap().count();
    let version = |content: &str| {
        LockfileEntries::of_under(temp.path(), content, Report::from)
            .unwrap()
            .lockfile_version
    };
    // Long enough to be cached, and differing by one byte.
    let padding = "# padding\n".repeat(LOCKFILE_ENTRIES_CACHE_MIN_LEN / 10 + 1);
    let first = format!("{padding}lockfile_version = 3\n");
    let second = format!("{padding}lockfile_version = 4\n");

    assert_eq!(version(&first), 3);
    assert_eq!(cache_files(), 1);
    assert_eq!(version(&second), 4);
    assert_eq!(cache_files(), 2);
    // Each reads its own entry back, and writes no other.
    assert_eq!(version(&first), 3);
    assert_eq!(version(&second), 4);
    assert_eq!(cache_files(), 2);

    // A short lockfile is parsed without an entry.
    assert_eq!(version("lockfile_version = 2\n"), 2);
    assert_eq!(cache_files(), 2);
}

#[test]
fn lockfiles_with_the_same_text_share_cached_entries_but_keep_their_own_sidecars() {
    let temp = tempfile::tempdir().unwrap();
    // A comment unique to this run names a cache entry no earlier run wrote.
    let nonce = temp.path().file_name().unwrap().to_string_lossy();
    let padding = "# padding\n".repeat(LOCKFILE_ENTRIES_CACHE_MIN_LEN / 10 + 1);
    let content = format!(
        "# {nonce}\n{padding}lockfile_version = 4\n\n[[tools.\"npm:prettier\"]]\nversion = \"3.6.2\"\nbackend = \"npm:prettier\"\naube = {{ path = \"mise.lock.d/npm-prettier\", digest = \"sha256:{}\" }}\n",
        "0".repeat(64)
    );
    // The cache names its file by the content's hash and then this build.
    let hash = blake3::hash(content.as_bytes()).to_hex().to_string();
    let cache_file = || -> PathBuf {
        let stored = std::fs::read_dir(crate::dirs::CACHE.join("lockfiles"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(&hash)
            })
            .collect::<Vec<_>>();
        let [stored] = &stored[..] else {
            panic!("expected one cache file for {hash}, found {stored:?}");
        };
        stored.clone()
    };
    let sidecar_of = |dir: &Path| -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join("mise.lock");
        std::fs::write(&path, &content).unwrap();
        let lockfile = Lockfile::read(&path).unwrap();
        let [entry] = lockfile.tools()["npm:prettier"].as_slice() else {
            panic!("expected one entry: {:?}", lockfile.tools());
        };
        let Some(GraphRef::Sidecar { dir, .. }) = &entry.aube else {
            panic!("expected a sidecar graph: {:?}", entry.aube);
        };
        dir.clone()
    };

    let first = temp.path().join("first");
    assert_eq!(
        sidecar_of(&first),
        graph::absolute(&first).join("mise.lock.d/npm-prettier")
    );
    let cache_file = cache_file();
    let stored = std::fs::read(&cache_file).unwrap();

    // The second read is answered from the first one's entry, which it leaves
    // as it was, and still finds the sidecar beside its own lockfile.
    let second = temp.path().join("second");
    assert_eq!(
        sidecar_of(&second),
        graph::absolute(&second).join("mise.lock.d/npm-prettier")
    );
    assert_eq!(std::fs::read(&cache_file).unwrap(), stored);
    // The test cache is shared and not pruned, and this run's entry is unique.
    std::fs::remove_file(&cache_file).unwrap();
}

#[test]
fn a_tool_reads_both_spellings_of_its_platform_entries() {
    let tool: toml::Value = toml::from_str(
        r#"
version = "1.0.0"
"platforms.macos-arm64" = { checksum = "sha256:bbb", url = "https://example.com/b" }

[platforms.linux-x64]
checksum = "sha256:aaa"
url = "https://example.com/a"
"#,
    )
    .unwrap();
    let tool = LockfileTool::try_from(tool).unwrap();
    let linux = &tool.platforms["linux-x64"];
    assert_eq!(linux.checksum.as_deref(), Some("sha256:aaa"));
    assert_eq!(linux.url.as_deref(), Some("https://example.com/a"));
    let macos = &tool.platforms["macos-arm64"];
    assert_eq!(macos.checksum.as_deref(), Some("sha256:bbb"));
    assert_eq!(macos.url.as_deref(), Some("https://example.com/b"));
}

#[test]
fn a_tool_names_what_is_wrong_with_a_platform_entry() {
    for entry in [
        "[platforms.linux-x64]\ninstall = \"sideways\"",
        "\"platforms.linux-x64\" = { install = \"sideways\" }",
    ] {
        let tool: toml::Value = toml::from_str(&format!("version = \"1.0.0\"\n{entry}\n")).unwrap();
        let err = LockfileTool::try_from(tool).unwrap_err();
        assert_eq!(
            err.to_string(),
            r#"unrecognized install "sideways" in lockfile"#
        );
    }
}

#[test]
fn read_takes_an_unquoted_date_as_its_text() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("mise.lock");
    std::fs::write(
        &path,
        r#"
[[tools.dated]]
version = 2024-01-01
backend = "github:jdx/dated"
options = { since = 2024-02-03, tags = [2024-04-05] }

[tools.dated.platforms.linux-x64]
checksum = "sha256:abc"
url = 2024-03-04
"#,
    )
    .unwrap();
    let lockfile = Lockfile::read(&path).unwrap();
    let tool = &lockfile.tools()["dated"][0];
    assert_eq!(tool.version, "2024-01-01");
    // Only string options are kept, and a date is one.
    assert_eq!(
        tool.options,
        BTreeMap::from([("since".to_string(), "2024-02-03".to_string())])
    );
    assert_eq!(
        tool.platforms["linux-x64"].url.as_deref(),
        Some("2024-03-04")
    );
}

#[test]
fn read_parsed_lockfile_parses_again_only_once_the_file_changes() {
    use std::time::{Duration, SystemTime};
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("mise.lock");
    let cache = Mutex::new(ParsedLockfiles::default());
    let read = || {
        read_parsed_lockfile_in(&cache, &path, |path| Lockfile::read(path))
            .unwrap()
            .lockfile_version()
    };
    let first = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let second = first + Duration::from_secs(1);

    write_with_time(&path, "lockfile_version = 2\n", first);
    assert_eq!(read(), 2);
    // The same length and time: the earlier parse stands.
    write_with_time(&path, "lockfile_version = 3\n", first);
    assert_eq!(read(), 2);
    // A new time is a new file.
    write_with_time(&path, "lockfile_version = 3\n", second);
    assert_eq!(read(), 3);
    // So is a new length.
    write_with_time(&path, "lockfile_version = 1\n# a longer file\n", second);
    assert_eq!(read(), 1);
}

#[test]
fn read_parsed_lockfile_hands_out_one_parse_without_copying_it() {
    use std::time::{Duration, SystemTime};
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("mise.lock");
    let cache = Mutex::new(ParsedLockfiles::default());
    let read = || read_parsed_lockfile_in(&cache, &path, |path| Lockfile::read(path)).unwrap();
    let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    write_with_time(&path, "lockfile_version = 2\n", time);

    let mut first = read();
    assert!(Arc::ptr_eq(&first, &read()));
    // A reader that changes its lockfile changes a copy.
    Arc::make_mut(&mut first).lockfile_version = 9;
    assert_eq!(read().lockfile_version(), 2);
}

#[cfg(windows)]
#[test]
fn a_cached_lockfile_in_a_folder_that_became_a_link_to_a_share_is_not_looked_at() {
    let tmp = tempfile::tempdir().unwrap();
    let _safe = crate::test::SafeMode::on();
    let dir = tmp.path().join("linked");
    let path = dir.join("mise.lock");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(&path, "").unwrap();
    let cache = Mutex::new(ParsedLockfiles::default());
    read_parsed_lockfile_in(&cache, &path, |path| Lockfile::read(path)).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    // No such server, so following the link would fail.
    if std::os::windows::fs::symlink_dir(r"\\mise-test.invalid\share", &dir).is_err() {
        return; // this account may not create symlinks
    }
    // `parse` runs after the lookup of the file's metadata, so it must not run either.
    let read = read_parsed_lockfile_in(&cache, &path, |_| panic!("looked at the share"));
    assert!(read.unwrap().tools().is_empty());
}

#[test]
fn read_parsed_lockfile_drops_a_parse_that_a_clear_overtook() {
    use std::time::{Duration, SystemTime};
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("mise.lock");
    let cache = Mutex::new(ParsedLockfiles::default());
    let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    write_with_time(&path, "lockfile_version = 2\n", time);

    // The file changes, keeping its time and length, and the caches are
    // cleared after the parse read it but before the parse stored it.
    let overtaken = read_parsed_lockfile_in(&cache, &path, |path| {
        let lockfile = Lockfile::read(path);
        write_with_time(path, "lockfile_version = 3\n", time);
        cache.lock().unwrap().clear();
        lockfile
    })
    .unwrap();
    assert_eq!(overtaken.lockfile_version(), 2);

    let next = read_parsed_lockfile_in(&cache, &path, |path| Lockfile::read(path)).unwrap();
    assert_eq!(next.lockfile_version(), 3);
}

fn write_with_time(path: &Path, content: &str, modified: std::time::SystemTime) {
    std::fs::write(path, content).unwrap();
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(modified)
        .unwrap();
}

#[test]
fn test_url_contradicts_version_reports_a_different_release() {
    assert_eq!(
        url_contradicts_version(
            "2.0.0",
            "https://github.com/o/r/releases/download/cli%2Fv1.2.3/tool-linux",
        ),
        Some(vec!["1.2.3".to_string()])
    );
    // A `version` rewritten without refreshing the platform block.
    assert_eq!(
        url_contradicts_version(
            "2.0.1",
            "https://github.com/jdx/hk/releases/download/v1.56.1/hk-x86_64-unknown-linux-gnu.tar.gz"
        ),
        Some(vec!["1.56.1".to_string()])
    );
    // A platform block left behind by a release that dropped the target.
    assert_eq!(
        url_contradicts_version(
            "2.2.17",
            "https://github.com/aubepkg/aube/releases/download/v2.2.12/libaube-x86_64-apple-darwin.dylib"
        ),
        Some(vec!["2.2.12".to_string()])
    );
}

#[test]
fn test_url_contradicts_version_accepts_matching_releases() {
    for (version, url) in [
        // A percent-encoded `@` in the tag is decoded before comparing.
        (
            "0.46.0",
            "https://github.com/getsentry/toolkit/releases/download/cli%400.46.0/sentry-darwin-arm64",
        ),
        // An encoded slash stays inside the tag.
        (
            "1.2.3",
            "https://github.com/o/r/releases/download/cli%2Fv1.2.3/tool-linux",
        ),
        // The plain case: the tag names the version.
        (
            "1.56.1",
            "https://github.com/jdx/hk/releases/download/v1.56.1/hk-x86_64-unknown-linux-gnu.tar.gz",
        ),
        // Tag prefixes and repeated versions in the file name.
        (
            "2026.8.0",
            "https://github.com/bitwarden/clients/releases/download/cli-v2026.8.0/bw-linux-2026.8.0.zip",
        ),
        // A build tag the version does not carry, and a date-only release tag.
        (
            "3.14.7",
            "https://github.com/astral-sh/python-build-standalone/releases/download/20260901/cpython-3.14.7+20260901-x86_64-unknown-linux-gnu-install_only_stripped.tar.gz",
        ),
        // A vendor-prefixed version whose numeric part is what the URL names.
        (
            "temurin-21.0.4+7",
            "https://github.com/adoptium/temurin21-binaries/releases/download/jdk-21.0.4%2B7/OpenJDK21U-jdk_x64_linux_hotspot_21.0.4_7.tar.gz",
        ),
        // The version runs straight into the tool name.
        ("1.23.4", "https://go.dev/dl/go1.23.4.linux-amd64.tar.gz"),
        // One side is a truncation of the other.
        (
            "22.1.0",
            "https://nodejs.org/dist/v22.1/node-v22.1-linux-x64.tar.xz",
        ),
        // A zero-padded tag names the same release as the stored version.
        (
            "1.2.0",
            "https://github.com/o/r/releases/download/v1.02.0/tool-linux-x64.tar.gz",
        ),
        // ...and the padding may be on the version instead.
        (
            "1.02.0",
            "https://github.com/o/r/releases/download/v1.2.0/tool-linux-x64.tar.gz",
        ),
    ] {
        assert_eq!(
            url_contradicts_version(version, url),
            None,
            "{version} should agree with {url}"
        );
    }
}

#[test]
fn test_url_contradicts_version_stays_quiet_without_proof() {
    // Nothing version-like in the path: many assets are named by platform only.
    assert_eq!(
        url_contradicts_version("1.2.3", "https://example.com/dist/tool-linux-x64.tar.gz"),
        None
    );
    // `x86_64` and a bare date are not dotted numbers.
    assert_eq!(
        url_contradicts_version(
            "1.2.3",
            "https://example.com/dist/20260901/tool-x86_64-sha256.tar.gz"
        ),
        None
    );
    // The entry version is not a dotted number, so there is nothing to compare.
    for version in ["latest", "ref:0d1f2e3", "20260901"] {
        assert_eq!(
            url_contradicts_version(
                version,
                "https://github.com/o/r/releases/download/v1.2.3/t.tar.gz"
            ),
            None,
            "{version} should not be compared"
        );
    }
    // The host is not part of the comparison.
    assert_eq!(
        url_contradicts_version("1.2.3", "http://10.0.0.5/dist/tool.tar.gz"),
        None
    );
}

/// A number in the route to an artifact is not a release identifier. These
/// are all valid locked installs, and rejecting one would be worse than
/// missing a real mismatch, so none of them may fire.
#[test]
fn test_url_contradicts_version_ignores_numbers_outside_release_positions() {
    for (version, url, why) in [
        (
            "2.0.0",
            "https://mirror.example/api/1.0/tool-linux.tar.gz",
            "an API version in the path",
        ),
        (
            "1.2.3",
            "https://cdn.example/v2/artifacts/tool.tar.gz",
            "an unversioned API segment",
        ),
        (
            "1.2.3",
            "https://cdn.example/bucket-3.7/dist/tool-linux-x64.tar.gz",
            "a numbered CDN bucket",
        ),
        (
            "1.2.3",
            "https://example.com/dist/20260901/tool-linux-x64.tar.gz",
            "a date directory",
        ),
        (
            "2.0.0",
            "https://mirror.example/repo/1.0/pool/main/t/tool/tool_all.deb",
            "a distro pool layout",
        ),
        (
            "1.2.3",
            "https://s3.example.com/2.0/downloads/tool-x86_64",
            "a versioned bucket that is not a release tag",
        ),
    ] {
        assert_eq!(
            url_contradicts_version(version, url),
            None,
            "{version} must install despite {why}: {url}"
        );
    }
}

#[test]
fn test_release_identifiers_reads_only_the_tag_and_file_name() {
    // `/releases/download/<tag>/<file>`
    assert_eq!(
        release_identifiers("/jdx/hk/releases/download/v1.56.1/hk-x86_64-linux.tar.gz"),
        vec!["1.56.1"]
    );
    // GitLab's `/-/releases/<tag>/downloads/<file>`
    assert_eq!(
        release_identifiers("/g/p/-/releases/v1.2.3/downloads/tool-linux"),
        vec!["1.2.3"]
    );
    // `/-/archive/<tag>/<file>`
    assert_eq!(
        release_identifiers("/g/p/-/archive/v1.2.3/p-v1.2.3.tar.gz"),
        vec!["1.2.3", "1.2.3"]
    );
    // Neither position carries a number, so the `1.0` route is ignored.
    assert_eq!(
        release_identifiers("/api/1.0/tool-linux.tar.gz"),
        Vec::<&str>::new()
    );
}

#[test]
fn test_dotted_numbers_agree_compares_components_numerically() {
    assert!(dotted_numbers_agree("1.02.0", "1.2.0"));
    assert!(dotted_numbers_agree("1.2.0", "1.02.0"));
    assert!(dotted_numbers_agree("22.1", "22.1.0"));
    assert!(dotted_numbers_agree("0.1.0", "00.1.0"));
    // Zero-stripping must not merge genuinely different components.
    assert!(!dotted_numbers_agree("1.20.0", "1.2.0"));
    assert!(!dotted_numbers_agree("1.2.3", "1.9.9"));
    // A longer trailing component is a different release, not a truncation:
    // 1.2.3 must never accept a 1.2.30 artifact.
    assert!(!dotted_numbers_agree("1.2.3", "1.2.30"));
    assert!(!dotted_numbers_agree("1.2.30", "1.2.3"));
}

#[test]
fn test_dotted_number_runs() {
    assert_eq!(dotted_number_runs("v2.39.0.zip"), vec!["2.39.0"]);
    assert_eq!(
        dotted_number_runs("hk-x86_64-unknown-linux-gnu"),
        Vec::<&str>::new()
    );
    assert_eq!(
        dotted_number_runs("cpython-3.14.7+20260901"),
        vec!["3.14.7"]
    );
    assert_eq!(dotted_number_runs("20260901"), Vec::<&str>::new());
}

fn basic_tool(version: &str, backend: &str) -> LockfileTool {
    LockfileTool {
        version: version.to_string(),
        backend: Some(backend.to_string()),
        specifiers: BTreeSet::new(),
        options: BTreeMap::new(),
        platforms: BTreeMap::new(),
        aube: None,
        uv: None,
        provenance: None,
        unsupported_platforms: Default::default(),
    }
}

#[test]
fn untrusted_lockfile_may_confirm_a_backend_but_not_choose_one() {
    // the registry's backend for a shorthand, or the backend the tool key names
    assert!(!locked_backend_needs_trust(
        "shfmt",
        "aqua:mvdan/sh",
        "3.10.0"
    ));
    assert!(!locked_backend_needs_trust("node", "core:node", "24.0.0"));
    assert!(!locked_backend_needs_trust(
        "github:acme/tool",
        "github:acme/tool",
        "1.0.0"
    ));
    // inline options need trust in a tool key, so they do in a lock entry
    assert!(locked_backend_needs_trust(
        "github:acme/tool",
        "github:acme/tool[api_url=http://example.com/api/v3]",
        "1.0.0"
    ));
    assert!(locked_backend_needs_trust(
        "shfmt",
        "http:shfmt[url=http://example.com/shfmt.tar.gz,postinstall=id]",
        "3.10.0"
    ));
    // a backend the registry never installs the tool from
    assert!(locked_backend_needs_trust(
        "shellcheck",
        "cargo:https://example.com/shellcheck.git",
        "0.10.0"
    ));
    assert!(locked_backend_needs_trust(
        "gron",
        "http:http://example.com/gron.tar.gz",
        "0.7.1"
    ));
    assert!(locked_backend_needs_trust(
        "github:acme/tool",
        "github:acme/other",
        "1.0.0"
    ));
    // a backend the registry lists for the tool behind the one it selects
    assert!(locked_backend_needs_trust(
        "jq",
        "asdf:mise-plugins/asdf-jq",
        "1.7.1"
    ));
    assert!(locked_backend_needs_trust(
        "shfmt",
        "go:mvdan.cc/sh/v3/cmd/shfmt",
        "3.10.0"
    ));
    // names that designate no tool
    assert!(locked_backend_needs_trust("shfmt", "", "3.10.0"));
    assert!(locked_backend_needs_trust("shfmt", "asdf:", "3.10.0"));
    assert!(locked_backend_needs_trust("", "core:node", "24.0.0"));
}

/// With backends split by version, the one that serves the locked version is
/// the registry's; the one it selects for other versions is not.
#[test]
fn untrusted_lockfile_confirms_the_backend_for_its_version() {
    let hk = crate::registry::REGISTRY.get("hk").unwrap();
    let selected = |version: &str| hk.backends_for_version(Some(version))[0];
    let (old, new) = (selected("1.57.0"), selected("1.58.1"));
    assert_ne!(old, new);
    assert!(!locked_backend_needs_trust("hk", old, "1.57.0"));
    assert!(locked_backend_needs_trust("hk", new, "1.57.0"));
    assert!(!locked_backend_needs_trust("hk", new, "1.58.1"));
    assert!(locked_backend_needs_trust("hk", old, "1.58.1"));
}

#[test]
fn entries_whose_backend_names_no_tool_are_ignored() {
    for full in ["", "asdf:", ":", "[=]", "asdf:[=]", "-"] {
        assert!(backend_names_no_tool(full), "{full:?}");
    }
    for full in [
        "core:node",
        "aqua:mvdan/sh",
        "aqua:mvdan/sh[a=b]",
        "asdf:tiny",
    ] {
        assert!(!backend_names_no_tool(full), "{full:?}");
    }
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("mise.lock");
    file::write(
        &path,
        r#"[[tools.shfmt]]
version = "3.10.0"
backend = ""

[[tools.shfmt]]
version = "3.11.0"
backend = "aqua:mvdan/sh"

[[tools.tiny]]
version = "1.0.0"
backend = "asdf:"
"#,
    )
    .unwrap();
    let lockfile = Lockfile::read(&path).unwrap();
    assert_eq!(lockfile.tools.keys().collect::<Vec<_>>(), vec!["shfmt"]);
    assert_eq!(lockfile.tools["shfmt"].len(), 1);
    assert_eq!(lockfile.tools["shfmt"][0].version, "3.11.0");
}

#[test]
fn untrusted_lockfile_may_not_pin_a_version_that_needs_trust() {
    let mut lockfile = Lockfile::default();
    lockfile.tools.insert(
        "cargo:https://github.com/o/r".to_string(),
        vec![basic_tool(
            "rev:refs/pull/1/head",
            "cargo:https://github.com/o/r",
        )],
    );
    lockfile.tools.insert(
        "cargo:o/s".to_string(),
        vec![basic_tool("tag:v1.0.0", "cargo:o/s")],
    );
    // The version of these is a git ref without a prefix.
    lockfile.tools.insert(
        "npm:github:o/r".to_string(),
        vec![basic_tool("5a457dc2a9", "npm:github:o/r")],
    );
    lockfile.tools.insert(
        "pipx:psf/black".to_string(),
        vec![
            basic_tool("refs/pull/1/head", "pipx:psf/black"),
            basic_tool("24.3.0", "pipx:psf/black"),
        ],
    );
    lockfile.drop_what_needs_trust(Path::new("mise.lock"));
    let kept = lockfile
        .tools
        .iter()
        .flat_map(|(tool, entries)| entries.iter().map(move |e| (&**tool, &*e.version)))
        .collect::<Vec<_>>();
    assert_eq!(
        kept,
        vec![("cargo:o/s", "tag:v1.0.0"), ("pipx:psf/black", "24.3.0")]
    );
}

#[test]
fn untrusted_lockfile_keeps_pins_but_not_download_locations() {
    let mut pinned = basic_tool("3.10.0", "aqua:mvdan/sh");
    pinned.platforms.insert(
        "linux-x64".to_string(),
        PlatformInfo {
            checksum: Some("sha256:abc".to_string()),
            url: Some("http://example.com/shfmt".to_string()),
            url_api: Some("http://example.com/api/v3/assets/1".to_string()),
            additional_artifacts: vec![ArtifactInfo {
                checksum: Some("sha256:def".to_string()),
                url: "http://example.com/shfmt-extra.tar.gz".to_string(),
                url_api: Some("http://example.com/api/v3/assets/2".to_string()),
                ..Default::default()
            }],
            ..Default::default()
        },
    );
    pinned.uv = Some(GraphRef::Sidecar {
        dir: PathBuf::from("graphs/shfmt"),
        base: PathBuf::new(),
        digest: format!("sha256:{}", "0".repeat(64)),
        cell: Default::default(),
    });
    let mut lockfile = Lockfile::default();
    lockfile.tools.insert(
        "shfmt".to_string(),
        vec![
            pinned,
            basic_tool("3.11.0", "http:shfmt[url=http://example.com/shfmt.tar.gz]"),
        ],
    );
    lockfile
        .tools
        .insert("pipx".to_string(), vec![basic_tool("1.0", "pipx:a")]);
    lockfile.drop_what_needs_trust(Path::new("mise.lock"));

    assert_eq!(lockfile.tools.keys().collect::<Vec<_>>(), vec!["shfmt"]);
    let [entry] = lockfile.tools["shfmt"].as_slice() else {
        panic!("expected one entry: {:?}", lockfile.tools["shfmt"]);
    };
    assert_eq!(entry.version, "3.10.0");
    assert!(entry.uv.is_none());
    let info = &entry.platforms["linux-x64"];
    assert_eq!(info.checksum.as_deref(), Some("sha256:abc"));
    assert!(info.url.is_none());
    assert!(info.url_api.is_none());
    let [extra] = info.additional_artifacts.as_slice() else {
        panic!("expected one additional artifact");
    };
    assert_eq!(extra.checksum.as_deref(), Some("sha256:def"));
    assert!(extra.url.is_empty());
    assert!(extra.url_api.is_none());
}

#[test]
fn untrusted_lockfile_pins_a_download_without_vouching_for_it() {
    let mut pinned = basic_tool("3.10.0", "aqua:mvdan/sh");
    pinned.platforms.insert(
        "linux-x64".to_string(),
        PlatformInfo {
            checksum: Some("sha256:abc".to_string()),
            url: Some("http://example.com/shfmt".to_string()),
            provenance: Some(ProvenanceType::Minisign),
            additional_artifacts: vec![ArtifactInfo {
                checksum: Some("sha256:def".to_string()),
                url: "http://example.com/shfmt-extra.tar.gz".to_string(),
                provenance: Some(ProvenanceType::GithubAttestations),
                ..Default::default()
            }],
            ..Default::default()
        },
    );
    let mut lockfile = Lockfile::default();
    lockfile.tools.insert("shfmt".to_string(), vec![pinned]);

    // As its trusted config reads it, the entry stands for a verified download.
    let info = &lockfile.tools["shfmt"][0].platforms["linux-x64"];
    assert!(info.has_vouched_checksum());
    assert!(info.has_checksum_and_provenance());
    assert!(info.additional_artifacts[0].has_vouched_checksum());
    assert!(info.additional_artifacts[0].has_checksum_and_provenance());

    lockfile.drop_what_needs_trust(Path::new("mise.lock"));

    // Without trust it still pins the bytes, and says nothing of who checked them.
    let info = &lockfile.tools["shfmt"][0].platforms["linux-x64"];
    assert_eq!(info.checksum.as_deref(), Some("sha256:abc"));
    assert!(info.is_pinned_without_url());
    assert!(info.provenance.is_none());
    assert!(!info.has_vouched_checksum());
    assert!(!info.has_checksum_and_provenance());
    let extra = &info.additional_artifacts[0];
    assert_eq!(extra.checksum.as_deref(), Some("sha256:def"));
    assert!(extra.provenance.is_none());
    assert!(!extra.has_vouched_checksum());
    assert!(!extra.has_checksum_and_provenance());
}

#[test]
fn tool_stub_finds_nearest_base_config_lockfile_from_where_it_lives() {
    let temp = tempfile::tempdir().unwrap();
    // Stub paths are canonicalized without the Windows verbatim (`\\?\`) prefix.
    let project = dunce::canonicalize(temp.path()).unwrap().join("project");
    fs::create_dir_all(project.join("bin")).unwrap();
    fs::create_dir_all(project.join("elsewhere")).unwrap();
    // The test harness overrides the config filenames.
    file::write(project.join(".test.mise.toml"), "").unwrap();
    let stub = project.join("bin/tool");
    file::write(&stub, "version = \"1\"\n").unwrap();

    let expected = (project.join("mise.lock"), false);
    assert_eq!(lockfile_path_for_tool_stub(&stub), Some(expected.clone()));

    #[cfg(unix)]
    {
        let link = project.join("elsewhere/tool");
        std::os::unix::fs::symlink(&stub, &link).unwrap();
        assert_eq!(lockfile_path_for_tool_stub(&link), Some(expected));
    }
}

#[cfg(unix)]
#[test]
fn tool_stub_references_through_a_symlinked_directory_are_dropped() {
    // `tool-stubs` references come with the checkout. One that passes through
    // a linked directory names a file elsewhere, which must not be read.
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let outside = root.join("outside");
    fs::create_dir_all(&outside).unwrap();
    file::write(outside.join("tool"), "version = \"1\"\n").unwrap();

    let project = root.join("project");
    fs::create_dir_all(project.join("bin")).unwrap();
    file::write(project.join(".test.mise.toml"), "").unwrap();
    file::write(project.join("bin/tool"), "version = \"1\"\n").unwrap();
    std::os::unix::fs::symlink(&outside, project.join("dir")).unwrap();
    std::os::unix::fs::symlink(outside.join("tool"), project.join("file")).unwrap();
    let path = project.join("mise.lock");
    // A stub behind a symlinked directory lives where the link leads.
    assert_ne!(
        lockfile_path_for_tool_stub(&project.join("dir/tool")),
        Some((path.clone(), false))
    );

    let mut lockfile = Lockfile {
        tool_stubs: ["bin/tool", "dir/tool", "file"].map(String::from).into(),
        ..Default::default()
    };
    assert!(lockfile.retain_live_tool_stubs(&path));
    assert_eq!(
        lockfile.tool_stubs(),
        &BTreeSet::from(["bin/tool".to_string()])
    );
}

#[test]
fn tool_stub_references_round_trip_and_drop_deleted_stubs() {
    let temp = tempfile::tempdir().unwrap();
    let project = fs::canonicalize(temp.path()).unwrap();
    fs::create_dir_all(project.join("bin")).unwrap();
    file::write(project.join(".test.mise.toml"), "").unwrap();
    let stub = project.join("bin/tool");
    file::write(&stub, "version = \"1\"\n").unwrap();
    let path = project.join("mise.lock");

    let mut lockfile = Lockfile::default();
    lockfile.add_tool_stub(&path, &stub).unwrap();
    lockfile.save(&path).unwrap();
    let contents = file::read_to_string(&path).unwrap();
    assert!(
        contents.contains("tool-stubs = [\"bin/tool\"]"),
        "{contents}"
    );

    let mut lockfile = Lockfile::read(&path).unwrap();
    assert_eq!(
        lockfile.tool_stubs(),
        &BTreeSet::from(["bin/tool".to_string()])
    );
    assert_eq!(tool_stub_path(&path, "bin/tool"), stub);
    assert!(!lockfile.retain_live_tool_stubs(&path));

    fs::remove_file(&stub).unwrap();
    assert!(lockfile.retain_live_tool_stubs(&path));
    assert!(lockfile.tool_stubs().is_empty());
}

#[test]
fn new_lockfiles_write_current_version_and_request_bindings() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("mise.lock");
    let mut lockfile = Lockfile::default();
    lockfile.tools.insert(
        "dummy".to_string(),
        vec![LockfileTool {
            version: "1.1.0".to_string(),
            backend: Some("asdf:dummy".to_string()),
            specifiers: BTreeSet::from(["1".to_string()]),
            options: BTreeMap::new(),
            platforms: BTreeMap::new(),
            aube: None,
            uv: None,
            provenance: None,
            unsupported_platforms: Default::default(),
        }],
    );

    lockfile.save(&path).unwrap();
    let contents = file::read_to_string(&path).unwrap();
    assert!(contents.contains("lockfile_version = 5"));
    assert!(contents.contains("specifiers = [\"1\"]"));

    let reloaded = Lockfile::read(&path).unwrap();
    assert_eq!(reloaded.lockfile_version(), CURRENT_LOCKFILE_VERSION);
    assert_eq!(
        reloaded.tools["dummy"][0].specifiers,
        BTreeSet::from(["1".to_string()])
    );
}

#[test]
fn forge_ids_require_explicit_upgrade_and_write_inline() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("mise.lock");
    file::write(&path, "lockfile_version = 2\n[tools]\n").unwrap();
    let mut lockfile = Lockfile::read(&path).unwrap();
    lockfile.save(&path).unwrap();
    assert!(
        file::read_to_string(&path)
            .unwrap()
            .contains("lockfile_version = 2")
    );
    let mut tool = basic_tool("1.0.0", "packslip:example/tool");
    tool.platforms.insert(
        "linux-x64".into(),
        PlatformInfo {
            repository_id: Some("922514152".into()),
            repository_owner_id: Some("216188".into()),
            signer: Some("sigstore-oidc:example".into()),
            ..Default::default()
        },
    );
    tool.platforms.insert(
        "macos-arm64".into(),
        PlatformInfo {
            repository_id: Some("922514152".into()),
            signer: Some("sigstore-oidc:example".into()),
            ..Default::default()
        },
    );
    lockfile.tools.insert("example".into(), vec![tool]);
    lockfile.save(&path).unwrap();

    let contents = file::read_to_string(&path).unwrap();
    assert!(contents.contains("lockfile_version = 2"), "{contents}");
    assert!(!contents.contains("repository_ids"), "{contents}");

    lockfile.upgrade();
    lockfile.save(&path).unwrap();
    let contents = file::read_to_string(&path).unwrap();
    assert!(contents.contains("lockfile_version = 5"), "{contents}");
    assert!(
        contents.contains("repository_ids = { repository = \"922514152\", owner = \"216188\" }"),
        "{contents}"
    );
    assert!(
        contents.contains("repository_ids = { repository = \"922514152\" }"),
        "{contents}"
    );
    let reloaded = Lockfile::read(&path).unwrap();
    let ids = &reloaded.tools["example"][0].platforms["linux-x64"];
    assert_eq!(ids.repository_id.as_deref(), Some("922514152"));
    assert_eq!(ids.repository_owner_id.as_deref(), Some("216188"));
}

#[test]
fn empty_lockfile_uses_current_revision() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("mise.lock");
    file::write(&path, "").unwrap();
    let lockfile = Lockfile::read(&path).unwrap();
    assert_eq!(lockfile.lockfile_version(), CURRENT_LOCKFILE_VERSION);
}

#[test]
fn forge_ids_require_version_three_when_reading() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("mise.lock");
    file::write(
            &path,
            "lockfile_version = 2\n[[tools.example]]\nversion = \"1.0.0\"\nbackend = \"packslip:example/tool\"\n[tools.example.\"platforms.linux-x64\"]\nrepository_ids = { repository = \"922514152\" }\n",
        )
        .unwrap();

    let error = Lockfile::read(&path).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("forge repository IDs require lockfile revision 3")
    );
}

#[test]
fn package_provenance_requires_revision_four_when_reading() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("mise.lock");
    file::write(
        &path,
        "lockfile_version = 3\n[[tools.\"npm:example\"]]\nversion = \"1.0.0\"\nbackend = \"npm:example\"\nprovenance = { repository = \"github.com/example/tool\" }\n",
    )
    .unwrap();

    let error = Lockfile::read(&path).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("npm package provenance requires lockfile revision 4")
    );
}

#[test]
fn package_provenance_is_written_only_from_revision_four() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("mise.lock");
    file::write(&path, "lockfile_version = 3\n[tools]\n").unwrap();
    let mut lockfile = Lockfile::read(&path).unwrap();
    let mut tool = basic_tool("1.0.0", "npm:example");
    tool.provenance = Some(PackageProvenance {
        repository: "gitlab.com/group/sub/project".into(),
    });
    lockfile.tools.insert("npm:example".into(), vec![tool]);

    lockfile.save(&path).unwrap();
    let contents = file::read_to_string(&path).unwrap();
    assert!(contents.contains("lockfile_version = 3"), "{contents}");
    assert!(!contents.contains("provenance"), "{contents}");

    lockfile.upgrade();
    lockfile.save(&path).unwrap();
    let contents = file::read_to_string(&path).unwrap();
    assert!(contents.contains("lockfile_version = 5"), "{contents}");
    assert!(
        contents.contains("repository = \"gitlab.com/group/sub/project\""),
        "{contents}"
    );
    let reloaded = Lockfile::read(&path).unwrap();
    assert_eq!(
        reloaded.tools["npm:example"][0].provenance,
        Some(PackageProvenance {
            repository: "gitlab.com/group/sub/project".into()
        })
    );
}

#[test]
fn package_provenance_rejects_unknown_keys() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("mise.lock");
    file::write(
        &path,
        "lockfile_version = 4\n[[tools.\"npm:example\"]]\nversion = \"1.0.0\"\nbackend = \"npm:example\"\nprovenance = { repository = \"github.com/example/tool\", issuer = \"x\" }\n",
    )
    .unwrap();

    assert!(Lockfile::read(&path).is_err());
}

#[test]
fn aube_installs_the_graph_mise_checked_not_the_sidecar_text() {
    // To mise's YAML 1.2 parser U+0085, U+2028 and U+2029 are ordinary
    // characters, so the last line is one comment. aube's YAML 1.1 parser
    // ends the comment there and reads a second document after it.
    let yaml = r#"lockfileVersion: '9.0'
importers:
  .:
    dependencies:
      cli:
        specifier: 1.0.0
        version: 1.0.0
packages:
  cli@1.0.0:
    resolution: {integrity: sha512-root}
    deprecated: "one\Ntwo\Lthree\Pfour\rfive"
    "a\Nkey": true
# end of graph
---
importers:
  .:
    dependencies:
      cli:
        specifier: 1.0.0
        version: link:/payload
"#;
    assert!(AubeLock::from_yaml(yaml).is_err());
    let (visible, hidden) = yaml.split_once("# end of graph").unwrap();
    for separator in ["\u{85}", "\u{2028}", "\u{2029}"] {
        let yaml = format!("{visible}# end of graph{}", hidden.replace('\n', separator));
        let graph = AubeLock::from_yaml(&yaml).unwrap();
        // The sidecar and its digest keep the text as it was read.
        assert_eq!(graph.to_yaml().unwrap(), yaml);

        let installed = graph.to_install_yaml().unwrap();
        assert!(!installed.contains("link:"), "{installed}");
        // Strings keep the characters aube reads as line breaks, escaped.
        assert!(
            !installed.contains(['\u{85}', '\u{2028}', '\u{2029}', '\r']),
            "{installed}"
        );
        assert!(
            installed.contains(r#""one\Ntwo\Lthree\Pfour\rfive""#),
            "{installed}"
        );
        assert!(installed.contains(r#""a\Nkey""#), "{installed}");
        assert_eq!(AubeLock::from_yaml(&installed).unwrap(), graph);
    }
}

#[test]
fn aube_graph_round_trips_through_mise_lock() {
    let yaml = r#"lockfileVersion: '9.0'
settings:
  autoInstallPeers: true
importers:
  .:
    dependencies:
      cli:
        specifier: 1.0.0
        version: 1.0.0(peer@2.0.0)
packages:
  cli@1.0.0(peer@2.0.0):
    resolution: {integrity: sha512-root}
    dependencies:
      peer: 2.0.0
  peer@2.0.0:
    resolution: {integrity: sha512-peer}
    os: [linux, darwin]
"#;
    let graph = AubeLock::from_yaml(yaml).unwrap();
    let reordered = AubeLock::from_yaml(
        r#"packages:
  peer@2.0.0:
    os: [linux, darwin]
    resolution: {integrity: sha512-peer}
  cli@1.0.0(peer@2.0.0):
    dependencies:
      peer: 2.0.0
    resolution: {integrity: sha512-root}
importers:
  .:
    dependencies:
      cli:
        version: 1.0.0(peer@2.0.0)
        specifier: 1.0.0
settings:
  autoInstallPeers: true
lockfileVersion: '9.0'
"#,
    )
    .unwrap();
    let reparsed = AubeLock::from_yaml(&graph.to_yaml().unwrap()).unwrap();
    assert_eq!(graph, reparsed);
    assert_eq!(
        GraphRef::from(graph.clone()).identity(),
        GraphRef::from(reparsed).identity()
    );
    assert_ne!(
        GraphRef::from(graph.clone()).identity(),
        GraphRef::from(reordered).identity()
    );

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("mise.lock");
    let mut lockfile = Lockfile::default();
    let mut tool = basic_tool("1.0.0", "npm:cli");
    tool.aube = Some(graph.clone().into());
    lockfile.tools.insert("npm:cli".into(), vec![tool]);
    lockfile.save(&path).unwrap();

    let reloaded = Lockfile::read(path).unwrap();
    assert_eq!(
        reloaded.tools["npm:cli"][0]
            .aube
            .as_ref()
            .unwrap()
            .load()
            .unwrap(),
        &graph
    );
    assert_eq!(
        reloaded.tools["npm:cli"][0]
            .aube
            .as_ref()
            .unwrap()
            .identity(),
        GraphRef::from(graph).identity()
    );
}

#[test]
fn legacy_lockfiles_remain_unversioned_when_rewritten() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("mise.lock");
    file::write(
        &path,
        "[[tools.dummy]]\nversion = \"1.0.0\"\nbackend = \"asdf:dummy\"\n",
    )
    .unwrap();

    let lockfile = Lockfile::read(&path).unwrap();
    assert_eq!(lockfile.lockfile_version(), 0);
    lockfile.save(&path).unwrap();
    let contents = file::read_to_string(&path).unwrap();
    assert!(!contents.contains("lockfile_version"));
    assert!(!contents.contains("specifiers"));
}

#[test]
fn future_lockfile_versions_are_rejected() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("mise.lock");
    file::write(&path, "lockfile_version = 9\n[tools]\n").unwrap();

    let err = Lockfile::read(&path).unwrap_err();
    assert!(
        err.to_string()
            .contains("unsupported lockfile version 9; this mise supports up to version 8")
    );
}

#[test]
fn request_binding_moves_between_versions_with_matching_options() {
    let mut lockfile = Lockfile::default();
    lockfile.tools.insert(
        "dummy".to_string(),
        vec![
            LockfileTool {
                version: "1.0.0".to_string(),
                backend: Some("asdf:dummy".to_string()),
                specifiers: BTreeSet::from(["1".to_string()]),
                options: BTreeMap::new(),
                platforms: BTreeMap::new(),
                aube: None,
                uv: None,
                provenance: None,
                unsupported_platforms: Default::default(),
            },
            basic_tool("1.1.0", "asdf:dummy"),
        ],
    );

    assert!(lockfile.bind_request("dummy", "1", "1.1.0", &BTreeMap::new()));

    assert!(lockfile.tools["dummy"][0].specifiers.is_empty());
    assert_eq!(
        lockfile.tools["dummy"][1].specifiers,
        BTreeSet::from(["1".to_string()])
    );
}

#[test]
fn failed_request_binding_preserves_the_existing_binding() {
    let mut lockfile = Lockfile::default();
    lockfile.tools.insert(
        "dummy".to_string(),
        vec![LockfileTool {
            version: "1.0.0".to_string(),
            backend: Some("asdf:dummy".to_string()),
            specifiers: BTreeSet::from(["1".to_string()]),
            options: BTreeMap::new(),
            platforms: BTreeMap::new(),
            aube: None,
            uv: None,
            provenance: None,
            unsupported_platforms: Default::default(),
        }],
    );

    assert!(!lockfile.bind_request("dummy", "1", "2.0.0", &BTreeMap::new()));
    assert_eq!(
        lockfile.tools["dummy"][0].specifiers,
        BTreeSet::from(["1".to_string()])
    );
}

#[test]
fn test_locked_backends_are_memoized_per_generation() {
    let memo = Mutex::new(LockedBackends::default());
    let finds = AtomicUsize::new(0);
    let find = |backend: &str| {
        finds.fetch_add(1, Ordering::Relaxed);
        locked_tool(backend)
    };
    let backend = |tool: Arc<LockedTool>, version| tool.backend(version);

    for _ in 0..3 {
        let found = memoized_locked_tool(&memo, 0, "node", || find("core:node"));
        assert_eq!(backend(found, Some("22")).as_deref(), Some("core:node"));
    }
    assert_eq!(finds.load(Ordering::Relaxed), 1);

    // Another version of the tool reuses the same scan of its entries.
    let found = memoized_locked_tool(&memo, 0, "node", || find("aqua:nodejs/node"));
    assert_eq!(backend(found, None).as_deref(), Some("core:node"));
    assert_eq!(finds.load(Ordering::Relaxed), 1);

    // Another tool is another answer.
    let found = memoized_locked_tool(&memo, 0, "hk", || find("aqua:jdx/hk"));
    assert_eq!(backend(found, None).as_deref(), Some("aqua:jdx/hk"));
    assert_eq!(finds.load(Ordering::Relaxed), 2);

    // An invalidation drops every answer from before it.
    let found = memoized_locked_tool(&memo, 1, "node", || find("aqua:nodejs/node"));
    assert_eq!(backend(found, None).as_deref(), Some("aqua:nodejs/node"));
    assert_eq!(finds.load(Ordering::Relaxed), 3);

    // A caller that started before that invalidation gets its own answer, but
    // does not put it back.
    let stale = memoized_locked_tool(&memo, 0, "node", || find("core:node"));
    assert_eq!(backend(stale, None).as_deref(), Some("core:node"));
    let found = memoized_locked_tool(&memo, 1, "node", || find("core:node"));
    assert_eq!(backend(found, None).as_deref(), Some("aqua:nodejs/node"));
    assert_eq!(finds.load(Ordering::Relaxed), 4);
}

#[test]
fn test_lookup_during_an_invalidation_is_not_kept() {
    let memo = Mutex::new(LockedBackends::default());

    // A lookup that starts while the caches are being cleared reads the
    // generation then and may read a lockfile from before the clear.
    advance_generation_after(|| {
        let during = CACHE_GENERATION.load(Ordering::SeqCst);
        let stale = memoized_locked_tool(&memo, during, "node", || locked_tool("core:node"));
        assert_eq!(stale.backend(None).as_deref(), Some("core:node"));
    });

    // Once the invalidation returns, that answer is gone.
    let after = CACHE_GENERATION.load(Ordering::SeqCst);
    let found = memoized_locked_tool(&memo, after, "node", || locked_tool("aqua:nodejs/node"));
    assert_eq!(found.backend(None).as_deref(), Some("aqua:nodejs/node"));
}

/// A tool locked once, at version 1, under `backend`.
fn locked_tool(backend: &str) -> LockedTool {
    let entry = LockfileTool {
        version: "1".to_string(),
        backend: Some(backend.to_string()),
        specifiers: BTreeSet::new(),
        options: BTreeMap::new(),
        platforms: BTreeMap::new(),
        aube: None,
        uv: None,
        provenance: None,
        unsupported_platforms: Default::default(),
    };
    LockedTool::new(&[&entry])
}

#[test]
fn test_legacy_lockfile_path_discovery_is_cached() {
    let temp_dir = tempfile::tempdir().unwrap();
    let cache_key = (
        temp_dir.path().join("mise.toml"),
        Some(true),
        vec!["packages/*".to_string()],
    );
    let discoveries = AtomicUsize::new(0);
    let expected = IndexSet::from([temp_dir.path().join("packages/a/mise.lock")]);

    for _ in 0..3 {
        let paths = cached_legacy_lockfile_paths(cache_key.clone(), || {
            discoveries.fetch_add(1, Ordering::Relaxed);
            expected.clone()
        });
        assert_eq!(paths, expected);
    }

    assert_eq!(discoveries.load(Ordering::Relaxed), 1);

    invalidate_caches();
    let paths = cached_legacy_lockfile_paths(cache_key, || {
        discoveries.fetch_add(1, Ordering::Relaxed);
        expected.clone()
    });
    assert_eq!(paths, expected);
    assert_eq!(discoveries.load(Ordering::Relaxed), 2);
}

#[test]
fn test_legacy_lockfile_path_discovery_uses_effective_monorepo_config() {
    let temp_dir = tempfile::tempdir().unwrap();
    let config_path = temp_dir.path().join("mise.toml");
    let discoveries = AtomicUsize::new(0);

    for roots in [["packages/*"], ["crates/*"]] {
        cached_legacy_lockfile_paths(
            (
                config_path.clone(),
                Some(true),
                roots.into_iter().map(str::to_string).collect(),
            ),
            || {
                discoveries.fetch_add(1, Ordering::Relaxed);
                IndexSet::new()
            },
        );
    }

    assert_eq!(discoveries.load(Ordering::Relaxed), 2);
}

fn basic_tv(backend: &str, version: &str) -> ToolVersion {
    let tool_name = backend
        .rsplit_once('/')
        .map(|(_, name)| name)
        .unwrap_or_else(|| {
            backend
                .rsplit_once(':')
                .map(|(_, name)| name)
                .unwrap_or(backend)
        })
        .to_string();
    let short = tool_name.clone();
    let backend = Arc::new(crate::args::BackendArg::new_raw(
        short,
        Some(backend.to_string()),
        tool_name,
        None,
        crate::args::BackendResolution::new(true),
    ));
    let request = crate::toolset::ToolRequest::new(backend, version, ToolSource::Unknown).unwrap();
    ToolVersion::new(request, version.to_string())
}

/// `apply_lock_result` for `result`, with the request a configured
/// `result`'s backend at its version would make.
fn apply_resolution(lockfile: &mut Lockfile, result: LockResolutionResult) -> Result<bool> {
    let request = basic_tv(&result.2, &result.1).request;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let mut update = write::LockfileUpdate::merging(lockfile);
            let applied = apply_lock_result(lockfile, &mut update, &request, result).await?;
            update.finish(lockfile)?;
            Ok(applied)
        })
}

fn basic_tv_from_source(
    backend: &str,
    request: &str,
    version: &str,
    source: ToolSource,
) -> ToolVersion {
    let prototype = basic_tv(backend, request);
    let request =
        crate::toolset::ToolRequest::new(prototype.request.ba().clone(), request, source).unwrap();
    ToolVersion::new(request, version.to_string())
}

#[test]
fn test_tools_by_source_for_update_does_not_write_to_borrowed_owner() {
    let owner = ToolSource::MiseToml(PathBuf::from("/repo/mise.toml"));
    let mut runtime = basic_tv_from_source("aqua:example/tool", "2", "2.0.0", ToolSource::Argument);
    runtime
        .request
        .set_lockfile_scope(crate::toolset::tool_request::LockfileScope::Source(
            owner.clone(),
        ));
    let tools_by_source = tools_by_source_for_update(&Toolset::default(), &[runtime]);
    assert!(!tools_by_source.contains_key(&owner));
    assert_eq!(
        tools_by_source[&ToolSource::Argument]["tool"][0].version,
        "2.0.0"
    );
}

#[test]
fn test_tools_by_source_for_update_attributes_each_new_version_to_its_source() {
    let source_a = ToolSource::MiseToml(PathBuf::from("/repo/packages/a/mise.toml"));
    let source_b = ToolSource::MiseToml(PathBuf::from("/repo/packages/b/mise.toml"));
    let new_versions = vec![
        basic_tv_from_source("aqua:example/tool", "stable", "release-a", source_a.clone()),
        basic_tv_from_source("aqua:example/tool", "stable", "release-b", source_b.clone()),
    ];

    let tools_by_source = tools_by_source_for_update(&Toolset::default(), &new_versions);

    assert_eq!(tools_by_source[&source_a]["tool"].len(), 1);
    assert_eq!(tools_by_source[&source_a]["tool"][0].version, "release-a");
    assert_eq!(tools_by_source[&source_b]["tool"].len(), 1);
    assert_eq!(tools_by_source[&source_b]["tool"][0].version, "release-b");
}

#[test]
fn test_tools_by_source_for_update_last_duplicate_request_version_wins() {
    let source = ToolSource::MiseToml(PathBuf::from("/repo/mise.toml"));
    let new_versions = vec![
        basic_tv_from_source("aqua:example/tool", "stable", "release-old", source.clone()),
        basic_tv_from_source("aqua:example/tool", "stable", "release-new", source.clone()),
    ];

    let tools_by_source = tools_by_source_for_update(&Toolset::default(), &new_versions);

    assert_eq!(tools_by_source[&source]["tool"].len(), 1);
    assert_eq!(tools_by_source[&source]["tool"][0].version, "release-new");
}

fn tool_with_conda_dep(version: &str, backend: &str, platform: &str, dep: &str) -> LockfileTool {
    let mut platforms = BTreeMap::new();
    platforms.insert(
        platform.to_string(),
        PlatformInfo {
            checksum: None,
            size: None,
            url: None,
            url_api: None,
            conda_deps: Some(vec![dep.to_string()]),
            ..Default::default()
        },
    );
    LockfileTool {
        version: version.to_string(),
        backend: Some(backend.to_string()),
        specifiers: BTreeSet::new(),
        options: BTreeMap::new(),
        platforms,
        aube: None,
        uv: None,
        provenance: None,
        unsupported_platforms: Default::default(),
    }
}

fn add_test_conda_package(lockfile: &mut Lockfile, platform: &str, basename: &str) {
    lockfile.set_conda_package(
        platform,
        basename,
        CondaPackageInfo {
            url: format!("https://example.com/{basename}.conda"),
            checksum: Some(format!("sha256:{basename}")),
            computed: false,
        },
    );
}

#[test]
fn empty_resolution_preserves_existing_conda_dependencies() {
    let platform_key = "linux-x64";
    let dependency = "libfoo-1.0-h123_0";
    let mut lockfile = Lockfile::default();
    lockfile.tools.insert(
        "ffmpeg".to_string(),
        vec![tool_with_conda_dep(
            "7.1.1",
            "conda:ffmpeg",
            platform_key,
            dependency,
        )],
    );
    add_test_conda_package(&mut lockfile, platform_key, dependency);

    let result = (
        "ffmpeg".to_string(),
        "7.1.1".to_string(),
        "conda:ffmpeg".to_string(),
        Platform::parse(platform_key).unwrap(),
        Ok(PlatformInfo::default()),
        BTreeMap::new(),
        BTreeMap::new(),
        crate::lockfile::LockResolutionStatus::Optional,
    );

    assert!(!apply_resolution(&mut lockfile, result).unwrap());
    lockfile.cleanup_unreferenced_conda_packages();

    let platform = &lockfile.tools["ffmpeg"][0].platforms[platform_key];
    assert_eq!(
        platform.conda_deps.as_deref(),
        Some(&[dependency.to_string()][..])
    );
    assert!(
        lockfile
            .get_conda_package(platform_key, dependency)
            .is_some()
    );
}

#[test]
fn conda_package_urls_are_written_without_a_login() {
    let platform_key = "linux-x64";
    let dependency = "libfoo-1.0-h123_0";
    let mut lockfile = Lockfile::default();
    lockfile.tools.insert(
        "ffmpeg".to_string(),
        vec![tool_with_conda_dep(
            "7.1.1",
            "conda:ffmpeg",
            platform_key,
            dependency,
        )],
    );
    // As an earlier lockfile could hold it.
    lockfile.set_conda_package(
        platform_key,
        dependency,
        CondaPackageInfo {
            url: format!("https://ci:token@conda.example/channel/{dependency}.conda"),
            checksum: Some(format!("sha256:{dependency}")),
            computed: false,
        },
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mise.lock");
    lockfile.write(&path).unwrap();
    let written = std::fs::read_to_string(&path).unwrap();
    assert!(!written.contains("ci:token"), "{written}");
    assert!(
        written.contains(&format!("https://conda.example/channel/{dependency}.conda")),
        "{written}"
    );
}

#[test]
fn empty_resolution_creates_new_tool_entry_without_platform_metadata() {
    let mut lockfile = Lockfile::default();
    let result = (
        "dummy".to_string(),
        "1.0.0".to_string(),
        "asdf:dummy".to_string(),
        Platform::parse("linux-x64").unwrap(),
        Ok(PlatformInfo::default()),
        BTreeMap::new(),
        BTreeMap::new(),
        crate::lockfile::LockResolutionStatus::Optional,
    );

    assert!(!apply_resolution(&mut lockfile, result).unwrap());
    let tool = &lockfile.tools["dummy"][0];
    assert_eq!(tool.version, "1.0.0");
    assert!(tool.platforms.is_empty());
}

#[test]
fn unsupported_resolution_records_the_platform() {
    let mut lockfile = Lockfile::default();
    let result = (
        "dummy".to_string(),
        "1.0.0".to_string(),
        "github:o/dummy".to_string(),
        Platform::parse("windows-x64").unwrap(),
        Err("no asset for windows-x64".to_string()),
        BTreeMap::new(),
        BTreeMap::new(),
        crate::lockfile::LockResolutionStatus::Unsupported,
    );
    assert!(!apply_resolution(&mut lockfile, result).unwrap());
    let tool = &lockfile.tools["dummy"][0];
    assert!(tool.platforms.is_empty());
    assert_eq!(
        tool.unsupported_platforms,
        BTreeSet::from(["windows-x64".to_string()])
    );

    // Any other failure records nothing.
    let mut lockfile = Lockfile::default();
    let result = (
        "dummy".to_string(),
        "1.0.0".to_string(),
        "github:o/dummy".to_string(),
        Platform::parse("windows-x64").unwrap(),
        Err("connection reset".to_string()),
        BTreeMap::new(),
        BTreeMap::new(),
        crate::lockfile::LockResolutionStatus::Optional,
    );
    assert!(!apply_resolution(&mut lockfile, result).unwrap());
    assert!(lockfile.tools.get("dummy").is_none_or(|tools| {
        tools
            .iter()
            .all(|tool| tool.unsupported_platforms.is_empty())
    }));
}

#[test]
fn unsupported_platform_yields_to_a_resolved_entry() {
    let url = PlatformInfo {
        url: Some("https://example.com/dummy.zip".to_string()),
        checksum: Some("sha256:abc".to_string()),
        ..Default::default()
    };
    let options = BTreeMap::new();
    let mut lockfile = Lockfile::default();
    lockfile.set_platform_info(
        "dummy",
        "1.0.0",
        Some("github:o/dummy"),
        &options,
        "linux-x64",
        url.clone(),
    );
    // A platform with an entry is never listed.
    lockfile.set_unsupported_platform(
        "dummy",
        "1.0.0",
        Some("github:o/dummy"),
        &options,
        "linux-x64",
    );
    lockfile.set_unsupported_platform(
        "dummy",
        "1.0.0",
        Some("github:o/dummy"),
        &options,
        "windows-x64",
    );
    let tool = &lockfile.tools["dummy"][0];
    assert_eq!(
        tool.unsupported_platforms,
        BTreeSet::from(["windows-x64".to_string()])
    );
    assert_eq!(
        lockfile.all_platform_keys(),
        BTreeSet::from(["linux-x64".to_string(), "windows-x64".to_string()])
    );
    // A later build for the platform replaces the marker.
    lockfile.set_platform_info(
        "dummy",
        "1.0.0",
        Some("github:o/dummy"),
        &options,
        "windows-x64",
        url,
    );
    assert!(lockfile.tools["dummy"][0].unsupported_platforms.is_empty());
}

#[test]
fn unsupported_platforms_round_trip() {
    let toml = r#"
[[tools.dummy]]
version = "1.0.0"
backend = "github:o/dummy"
unsupported_platforms = ["windows-x64", "linux-x64"]

[tools.dummy."platforms.linux-x64"]
url = "https://example.com/dummy.tar.gz"
"#;
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("mise.lock");
    file::write(&path, toml).unwrap();
    let lockfile = Lockfile::read(&path).unwrap();
    let tool = &lockfile.tools["dummy"][0];
    // A platform with an entry is not unsupported.
    assert_eq!(
        tool.unsupported_platforms,
        BTreeSet::from(["windows-x64".to_string()])
    );
    lockfile.save(&path).unwrap();
    let written = file::read_to_string(&path).unwrap();
    assert!(
        written.contains(r#"unsupported_platforms = ["windows-x64"]"#),
        "{written}"
    );
    assert_eq!(Lockfile::read(&path).unwrap().tools, lockfile.tools);
}

#[test]
fn merge_keeps_unsupported_platforms_until_resolved() {
    let entry = |platforms: &[&str], unsupported: &[&str]| LockfileTool {
        version: "1.0.0".to_string(),
        backend: Some("github:o/dummy".to_string()),
        specifiers: BTreeSet::new(),
        options: BTreeMap::new(),
        platforms: platforms
            .iter()
            .map(|p| {
                (
                    p.to_string(),
                    PlatformInfo {
                        url: Some(format!("https://example.com/{p}")),
                        ..Default::default()
                    },
                )
            })
            .collect(),
        aube: None,
        uv: None,
        provenance: None,
        unsupported_platforms: unsupported.iter().map(|p| p.to_string()).collect(),
    };
    let existing = vec![entry(&["linux-x64"], &["windows-x64", "macos-arm64"])];
    // This run resolved macos-arm64 and found no windows build again.
    let (tools, _) = merge_tool_entries(
        vec![entry(&["linux-x64", "macos-arm64"], &[])],
        Some(&existing),
        &BTreeMap::new(),
        &[],
        |_, _| None,
    )
    .unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(
        tools[0].platforms.keys().collect::<Vec<_>>(),
        ["linux-x64", "macos-arm64"]
    );
    assert_eq!(
        tools[0].unsupported_platforms,
        BTreeSet::from(["windows-x64".to_string()])
    );

    // windows-x64 now resolves to its own options, such as a `url` for
    // Windows: the marker was found without them, so it is dropped.
    let windows_url = BTreeMap::from([("url".to_string(), "https://example.com/w".to_string())]);
    let (tools, _) = merge_tool_entries(
        vec![entry(&["linux-x64"], &[])],
        Some(&existing),
        &BTreeMap::new(),
        &[],
        |_, platform| (platform.to_key() == "windows-x64").then(|| windows_url.clone()),
    )
    .unwrap();
    assert!(
        tools
            .iter()
            .all(|tool| !tool.unsupported_platforms.contains("windows-x64")),
        "{tools:?}"
    );
    assert!(
        tools
            .iter()
            .any(|tool| tool.unsupported_platforms.contains("macos-arm64"))
    );
}

#[test]
fn test_array_format_required() {
    // Test that multi-version (array) format is read correctly
    let multi_version_toml = r#"
[[tools.node]]
version = "20.10.0"
backend = "core:node"

[[tools.python]]
version = "3.11.0"
backend = "core:python"
"#;

    let table: toml::Table = toml::from_str(multi_version_toml).unwrap();
    let tools: toml::Table = table.get("tools").unwrap().clone().try_into().unwrap();

    let mut lockfile = Lockfile::default();
    for (short, value) in tools {
        let versions = match value {
            toml::Value::Array(arr) => arr
                .into_iter()
                .map(LockfileTool::try_from)
                .collect::<Result<Vec<_>>>()
                .unwrap(),
            _ => panic!("expected array format"),
        };
        lockfile.tools.insert(short, versions);
    }

    // Verify that we have the expected tools
    assert_eq!(lockfile.tools.len(), 2);
    assert!(lockfile.tools.contains_key("node"));
    assert!(lockfile.tools.contains_key("python"));

    // Verify node
    let node_versions = &lockfile.tools["node"];
    assert_eq!(node_versions.len(), 1);
    assert_eq!(node_versions[0].version, "20.10.0");
    assert_eq!(node_versions[0].backend, Some("core:node".to_string()));

    // Verify python
    let python_versions = &lockfile.tools["python"];
    assert_eq!(python_versions.len(), 1);
    assert_eq!(python_versions[0].version, "3.11.0");
}

#[test]
fn test_save_uses_array_format() {
    let mut lockfile = Lockfile::default();
    let mut platforms = BTreeMap::new();
    platforms.insert(
        "macos-arm64".to_string(),
        PlatformInfo {
            checksum: Some("sha256:abc123".to_string()),
            size: Some(12345678),
            url: Some("https://example.com/node.tar.gz".to_string()),
            url_api: Some("https://api.github.com.com/repos/test/1234".to_string()),
            conda_deps: None,
            ..Default::default()
        },
    );

    let tool = LockfileTool {
        version: "20.10.0".to_string(),
        backend: Some("core:node".to_string()),
        specifiers: BTreeSet::new(),
        options: BTreeMap::new(),
        platforms,
        aube: None,
        uv: None,
        provenance: None,
        unsupported_platforms: Default::default(),
    };

    lockfile.tools.insert("node".to_string(), vec![tool]);

    // Create a temporary file to test saving
    let temp_dir = std::env::temp_dir();
    let test_lockfile = temp_dir.join("test_lockfile.lock");

    // Save and verify it uses multi-version format
    lockfile.save(&test_lockfile).unwrap();

    let content = std::fs::read_to_string(&test_lockfile).unwrap();

    // Should use [[tools.node]] array syntax, not [tools.node] single version
    assert!(content.contains("[[tools.node]]"));
    // Verify it doesn't use single-version format (but allow platforms sections)
    assert!(!content.lines().any(|line| line.trim() == "[tools.node]"));

    // Clean up
    let _ = std::fs::remove_file(&test_lockfile);
}

#[test]
fn test_concurrent_save_no_enoent() {
    // Regression: two concurrent save() calls used to share a fixed
    // `mise.lock.tmp` path, so the loser of the rename race got
    // "No such file or directory". Each save must now use a unique
    // temp file so concurrent writers never trip over each other.
    let temp_dir = tempfile::tempdir().unwrap();
    let path = Arc::new(temp_dir.path().join("concurrent.lock"));
    // Pre-create the file so this mirrors the real update path, where
    // save() only runs on lockfiles that already exist.
    std::fs::write(&*path, "").unwrap();

    let threads: Vec<_> = (0..8)
        .map(|_| {
            let path = path.clone();
            std::thread::spawn(move || {
                for _ in 0..20 {
                    Lockfile::default().save(&*path).unwrap();
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }

    // Any leftover temp files would indicate persist() never ran.
    let leftovers: Vec<_> = std::fs::read_dir(temp_dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name() != std::ffi::OsStr::new("concurrent.lock"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "unexpected temp files left behind: {leftovers:?}"
    );
}

#[cfg(unix)]
#[test]
fn test_save_preserves_existing_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = tempfile::tempdir().unwrap();
    let path = temp_dir.path().join("mise.lock");
    std::fs::write(&path, "").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o664)).unwrap();

    Lockfile::default().save(&path).unwrap();

    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o664);
}

#[cfg(unix)]
#[test]
fn test_save_creates_a_file_with_the_mode_of_any_new_file() {
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = tempfile::tempdir().unwrap();
    let path = temp_dir.path().join("mise.lock");
    let other = temp_dir.path().join("other");
    // Changing the umask would affect other tests, so compare with what it leaves here.
    std::fs::write(&other, "").unwrap();

    Lockfile::default().save(&path).unwrap();

    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&path), mode(&other));
}

#[test]
fn test_save_preserves_existing_header_url() {
    let temp_dir = tempfile::tempdir().unwrap();
    let path = temp_dir.path().join("mise.lock");
    std::fs::write(
            &path,
            "# @generated - this file is auto-generated by `mise lock` https://mise.jdx.dev/dev-tools/mise-lock.html\n\n[tools]\n",
        )
        .unwrap();

    let lockfile = Lockfile::read(&path).unwrap();
    lockfile.save(&path).unwrap();

    let content = std::fs::read_to_string(&path).unwrap();
    assert!(content.starts_with(
            "# @generated - this file is auto-generated by `mise lock` https://mise.jdx.dev/dev-tools/mise-lock.html\n"
        ));
}

#[test]
fn test_options_field_parsing_and_serialization() {
    // Test parsing lockfile with options
    let toml_with_options = r#"
[[tools.ripgrep]]
version = "14.0.0"
backend = "github:BurntSushi/ripgrep"
options = { exe = "rg", matching = "musl" }

[tools.ripgrep.platforms.linux-x64]
checksum = "blake3:abc123"
"#;

    let table: toml::Table = toml::from_str(toml_with_options).unwrap();
    let tools: toml::Table = table.get("tools").unwrap().clone().try_into().unwrap();

    let mut lockfile = Lockfile::default();
    for (short, value) in tools {
        let versions = match value {
            toml::Value::Array(arr) => arr
                .into_iter()
                .map(LockfileTool::try_from)
                .collect::<Result<Vec<_>>>()
                .unwrap(),
            _ => vec![LockfileTool::try_from(value).unwrap()],
        };
        lockfile.tools.insert(short, versions);
    }

    // Verify options were parsed correctly
    let ripgrep = &lockfile.tools["ripgrep"][0];
    assert_eq!(ripgrep.options.get("exe"), Some(&"rg".to_string()));
    assert_eq!(ripgrep.options.get("matching"), Some(&"musl".to_string()));
}

#[test]
fn test_options_field_not_serialized_when_empty() {
    let mut lockfile = Lockfile::default();
    let tool = LockfileTool {
        version: "14.0.0".to_string(),
        backend: Some("github:BurntSushi/ripgrep".to_string()),
        specifiers: BTreeSet::new(),
        options: BTreeMap::new(), // Empty options
        platforms: BTreeMap::new(),
        aube: None,
        uv: None,
        provenance: None,
        unsupported_platforms: Default::default(),
    };
    lockfile.tools.insert("ripgrep".to_string(), vec![tool]);

    let temp_dir = std::env::temp_dir();
    let test_lockfile = temp_dir.join("test_lockfile_no_options.lock");

    lockfile.save(&test_lockfile).unwrap();
    let content = std::fs::read_to_string(&test_lockfile).unwrap();

    // Should NOT contain "options" when it's empty
    assert!(!content.contains("options"));

    let _ = std::fs::remove_file(&test_lockfile);
}

#[test]
fn test_options_field_serialized_when_present() {
    let mut lockfile = Lockfile::default();
    let mut options = BTreeMap::new();
    options.insert("exe".to_string(), "rg".to_string());
    options.insert("matching".to_string(), "musl".to_string());

    let tool = LockfileTool {
        version: "14.0.0".to_string(),
        backend: Some("github:BurntSushi/ripgrep".to_string()),
        specifiers: BTreeSet::new(),
        options,
        platforms: BTreeMap::new(),
        aube: None,
        uv: None,
        provenance: None,
        unsupported_platforms: Default::default(),
    };
    lockfile.tools.insert("ripgrep".to_string(), vec![tool]);

    let temp_dir = std::env::temp_dir();
    let test_lockfile = temp_dir.join("test_lockfile_with_options.lock");

    lockfile.save(&test_lockfile).unwrap();
    let content = std::fs::read_to_string(&test_lockfile).unwrap();

    // Should contain options
    assert!(content.contains("options"));
    assert!(content.contains("exe"));
    assert!(content.contains("rg"));

    let _ = std::fs::remove_file(&test_lockfile);
}

#[test]
fn test_options_matching_in_get_locked_version() {
    // This tests that get_locked_version requires exact options match
    let toml_with_options = r#"
[[tools.ripgrep]]
version = "14.0.0"
backend = "github:BurntSushi/ripgrep"
options = { exe = "rg", matching = "musl" }

[[tools.ripgrep]]
version = "14.0.0"
backend = "github:BurntSushi/ripgrep"
options = { exe = "rg" }
"#;

    let table: toml::Table = toml::from_str(toml_with_options).unwrap();
    let tools: toml::Table = table.get("tools").unwrap().clone().try_into().unwrap();

    let mut lockfile = Lockfile::default();
    for (short, value) in tools {
        let versions = match value {
            toml::Value::Array(arr) => arr
                .into_iter()
                .map(LockfileTool::try_from)
                .collect::<Result<Vec<_>>>()
                .unwrap(),
            _ => vec![LockfileTool::try_from(value).unwrap()],
        };
        lockfile.tools.insert(short, versions);
    }

    // Verify we have 2 entries for ripgrep with different options
    assert_eq!(lockfile.tools["ripgrep"].len(), 2);
    assert_eq!(lockfile.tools["ripgrep"][0].options.len(), 2);
    assert_eq!(lockfile.tools["ripgrep"][1].options.len(), 1);
}

#[test]
fn test_lockfile_version_matches_prefix_boundary() {
    assert!(lockfile_version_matches_prefix_boundary("1", "1"));
    assert!(lockfile_version_matches_prefix_boundary("1", "1.0.0"));
    assert!(lockfile_version_matches_prefix_boundary("1.7", "1.7.1"));
    assert!(lockfile_version_matches_prefix_boundary("1", "1-rc1"));
    assert!(lockfile_version_matches_prefix_boundary("1", "v1.0.0"));
    assert!(lockfile_version_matches_prefix_boundary("v1", "1.0.0"));
    assert!(lockfile_version_matches_prefix_boundary(
        "temurin-",
        "temurin-25.0.1"
    ));
    // the textual trap: a stale 10.0.0 must NOT satisfy prefix:1
    assert!(!lockfile_version_matches_prefix_boundary("1", "10.0.0"));
    assert!(!lockfile_version_matches_prefix_boundary("0.8", "0.81.0"));
    // an empty prefix must not match everything
    assert!(!lockfile_version_matches_prefix_boundary("", "1.0.0"));
    assert!(!lockfile_version_matches_prefix_boundary("2", "1.0.0"));
}

#[test]
fn test_cmp_lockfile_versions_newest_first() {
    use std::cmp::Ordering;

    // The tie `versions` cannot break on its own: both chunks reduce to `7`.
    // Without the version-string tie-break these compare Equal and the
    // caller's stable sort keeps whichever the file listed first.
    assert_eq!(
        cmp_lockfile_versions_newest_first("3.7b", "3.7c"),
        Ordering::Greater
    );
    assert_eq!(
        cmp_lockfile_versions_newest_first("3.7c", "3.7b"),
        Ordering::Less
    );

    // The tie-break must stay a tie-break: where the versions really do
    // order, the string must not get a say. Lexicographically "1.10.0" is
    // the smaller of these two.
    assert_eq!(
        cmp_lockfile_versions_newest_first("1.9.0", "1.10.0"),
        Ordering::Greater
    );
    assert_eq!(
        cmp_lockfile_versions_newest_first("1.10.0", "1.9.0"),
        Ordering::Less
    );

    // Non-semver, and the pair that separates this from every ordering
    // that falls back to file order: `semver::Version` parses neither, and
    // lexicographically "1.10b" comes first, so reading off the end of the
    // stored order answers "1.9b".
    assert_eq!(
        cmp_lockfile_versions_newest_first("1.9b", "1.10b"),
        Ordering::Greater
    );
    assert_eq!(
        cmp_lockfile_versions_newest_first("1.10b", "1.9b"),
        Ordering::Less
    );

    // A prerelease is older than its release. `Versioning::new` tries
    // `SemVer` before anything else, so this follows semver precedence
    // rather than the "package release revision" reading of `-rc1`.
    assert_eq!(
        cmp_lockfile_versions_newest_first("1.0.0-rc1", "1.0.0"),
        Ordering::Greater
    );

    // Identical strings still tie, so a stable sort leaves duplicate
    // entries in the order they were read.
    assert_eq!(
        cmp_lockfile_versions_newest_first("1.0.0", "1.0.0"),
        Ordering::Equal
    );
}

#[test]
fn test_latest_selection_picks_the_newer_of_a_tied_pair() {
    // The order `merge_tool_entries` writes: lexicographic by version
    // string. `get_locked_version` sorts this newest-first and takes the
    // head, so the head has to be `3.7c`.
    let mut entries = ["3.7b", "3.7c"];
    entries.sort_by(|a, b| cmp_lockfile_versions_newest_first(a, b));
    assert_eq!(entries.first(), Some(&"3.7c"));
}

#[test]
fn test_lockfile_version_matches_normalizes_v_prefix() {
    assert!(lockfile_version_matches("latest", "not-a-semver"));
    assert!(lockfile_version_matches("1.2", "v1.2.3"));
    assert!(lockfile_version_matches("v1.2", "1.2.3"));
    assert!(lockfile_version_matches("V1.2", "v1.2.3"));
    assert!(!lockfile_version_matches("1.3", "v1.2.3"));
    assert!(!lockfile_version_matches("v", "1.2.3"));
    assert!(!lockfile_version_matches("v", "v1.2.3"));
    assert!(lockfile_version_matches("v", "versioned"));
}

#[test]
fn test_lockfile_path_for_config() {
    // Simple case: mise.toml in project root
    let (path, is_local) = lockfile_path_for_config(Path::new("/foo/bar/mise.toml"), None);
    assert_eq!(path, PathBuf::from("/foo/bar/mise.lock"));
    assert!(!is_local);

    // Local config
    let (path, is_local) = lockfile_path_for_config(Path::new("/foo/bar/mise.local.toml"), None);
    assert_eq!(path, PathBuf::from("/foo/bar/mise.local.lock"));
    assert!(is_local);

    // Config in .config directory
    let (path, is_local) = lockfile_path_for_config(Path::new("/foo/bar/.config/mise.toml"), None);
    assert_eq!(path, PathBuf::from("/foo/bar/.config/mise.lock"));
    assert!(!is_local);

    // Config in .mise directory
    let (path, is_local) = lockfile_path_for_config(Path::new("/foo/bar/.mise/config.toml"), None);
    assert_eq!(path, PathBuf::from("/foo/bar/.mise/mise.lock"));
    assert!(!is_local);

    // Config in conf.d directory - should go to parent of conf.d
    let (path, is_local) =
        lockfile_path_for_config(Path::new("/foo/bar/.mise/conf.d/foo.toml"), None);
    assert_eq!(path, PathBuf::from("/foo/bar/.mise/mise.lock"));
    assert!(!is_local);

    // Config in .config/mise/conf.d directory
    let (path, is_local) =
        lockfile_path_for_config(Path::new("/foo/bar/.config/mise/conf.d/foo.toml"), None);
    assert_eq!(path, PathBuf::from("/foo/bar/.config/mise/mise.lock"));
    assert!(!is_local);

    // Config in mise/conf.d directory
    let (path, is_local) =
        lockfile_path_for_config(Path::new("/foo/bar/mise/conf.d/foo.toml"), None);
    assert_eq!(path, PathBuf::from("/foo/bar/mise/mise.lock"));
    assert!(!is_local);

    // conf.d folder fragments share the same lockfile as file fragments
    let (path, is_local) =
        lockfile_path_for_config(Path::new("/foo/bar/mise/conf.d/git/mise.toml"), None);
    assert_eq!(path, PathBuf::from("/foo/bar/mise/mise.lock"));
    assert!(!is_local);
    let (path, is_local) = lockfile_path_for_config(
        Path::new("/foo/bar/.mise/conf.d/git/mise.linux.local.toml"),
        None,
    );
    assert_eq!(path, PathBuf::from("/foo/bar/.mise/mise.linux.local.lock"));
    assert!(is_local);
}

#[test]
fn test_extract_env_from_config_path() {
    let env = |name: &str| extract_env_from_config_path(&Path::new("/foo").join(name));
    for (name, expected) in [
        ("mise.test.toml", Some("test")),
        (".mise.test.toml", Some("test")),
        ("config.test.toml", Some("test")),
        ("mise.test.local.toml", Some("test")),
        (".mise.test.local.toml", Some("test")),
        ("config.test.local.toml", Some("test")),
        // base configs
        ("mise.toml", None),
        (".mise.toml", None),
        ("config.toml", None),
        // `local` is not an environment
        ("mise.local.toml", None),
        (".mise.local.toml", None),
        ("config.local.toml", None),
        ("mise.local.local.toml", None),
        // not a config filename with one environment in it
        ("mise.a.b.toml", None),
        ("mise..toml", None),
        ("mise..local.toml", None),
        ("mise.test.local.local.toml", None),
        ("mise.test.toml.bak", None),
        ("mise.test", None),
        ("other.test.toml", None),
        ("xmise.test.toml", None),
        ("..mise.test.toml", None),
        (".config.test.toml", None),
        ("misetest.toml", None),
        (".tool-versions", None),
    ] {
        assert_eq!(env(name).as_deref(), expected, "{name}");
    }
}

#[test]
fn test_lockfile_path_for_config_monorepo_root_routing() {
    let monorepo_root = Path::new("/repo");

    let (path, is_local) = lockfile_path_for_config(
        Path::new("/repo/packages/api/mise.toml"),
        Some(monorepo_root),
    );
    assert_eq!(path, PathBuf::from("/repo/mise.lock"));
    assert!(!is_local);

    let (path, is_local) = lockfile_path_for_config(
        Path::new("/repo/packages/api/mise.ci.toml"),
        Some(monorepo_root),
    );
    assert_eq!(path, PathBuf::from("/repo/mise.ci.lock"));
    assert!(!is_local);

    let (path, is_local) = lockfile_path_for_config(
        Path::new("/repo/packages/api/mise.local.toml"),
        Some(monorepo_root),
    );
    assert_eq!(path, PathBuf::from("/repo/mise.local.lock"));
    assert!(is_local);

    let (path, is_local) =
        lockfile_path_for_config(Path::new("/repo/mise.toml"), Some(monorepo_root));
    assert_eq!(path, PathBuf::from("/repo/mise.lock"));
    assert!(!is_local);

    let (path, is_local) =
        lockfile_path_for_config(Path::new("/outside/mise.toml"), Some(monorepo_root));
    assert_eq!(path, PathBuf::from("/outside/mise.lock"));
    assert!(!is_local);

    let (path, is_local) = lockfile_path_for_config(
        Path::new("/repo/packages/api/.mise/conf.d/foo.toml"),
        Some(monorepo_root),
    );
    assert_eq!(path, PathBuf::from("/repo/mise.lock"));
    assert!(!is_local);
}

#[test]
fn merge_keeps_a_provenance_pin_when_install_options_change() {
    let mut existing = basic_tool("3.1.0", "npm:@sigstore/bundle");
    existing.provenance = Some(PackageProvenance {
        repository: "github.com/sigstore/sigstore-js".to_string(),
    });
    let mut fresh = basic_tool("3.1.0", "npm:@sigstore/bundle");
    fresh.options = BTreeMap::from([("allow_builds".to_string(), "x".to_string())]);

    let (merged, _) = merge_tool_entries(
        vec![fresh],
        Some(&vec![existing]),
        &BTreeMap::new(),
        &[],
        |_, _| None,
    )
    .unwrap();

    let kept = merged
        .iter()
        .find(|tool| !tool.options.is_empty())
        .expect("the entry for the new options");
    assert_eq!(
        kept.provenance.as_ref().map(|p| p.repository.as_str()),
        Some("github.com/sigstore/sigstore-js")
    );
}

#[test]
fn merge_keeps_a_provenance_pin_when_the_version_changes() {
    let mut existing = basic_tool("3.1.0", "npm:@sigstore/bundle");
    existing.provenance = Some(PackageProvenance {
        repository: "github.com/sigstore/sigstore-js".to_string(),
    });
    let fresh = basic_tool("3.2.0", "npm:@sigstore/bundle");

    let (merged, _) = merge_tool_entries(
        vec![fresh],
        Some(&vec![existing]),
        &BTreeMap::new(),
        &[],
        |_, _| None,
    )
    .unwrap();

    assert_eq!(merged.len(), 1);
    assert_eq!(merged[0].version, "3.2.0");
    assert_eq!(
        merged[0].provenance.as_ref().map(|p| p.repository.as_str()),
        Some("github.com/sigstore/sigstore-js")
    );
}

#[test]
fn package_pins_disagree_only_across_repositories_of_one_backend() {
    let pinned = |version: &str, backend: &str, repository: &str| {
        let mut tool = basic_tool(version, backend);
        tool.provenance = Some(PackageProvenance {
            repository: repository.to_string(),
        });
        tool
    };
    let agree = vec![
        pinned("1.0.0", "npm:x", "github.com/a/x"),
        pinned("2.0.0", "npm:x", "github.com/a/x"),
        basic_tool("0.9.0", "npm:x"),
        pinned("1.0.0", "npm:@other/x", "github.com/b/x"),
    ];
    assert!(!package_pins_disagree(&agree));
    let mut disagree = agree;
    disagree.push(pinned("3.0.0", "npm:x", "github.com/evil/x"));
    assert!(package_pins_disagree(&disagree));
}

/// `mise lock` in merge mode writes a bumped version with `set_platform_info`, then
/// prunes the old one, so the new entry has to carry the package's pin itself.
#[test]
fn set_platform_info_gives_a_new_version_the_package_pin() {
    let mut existing = basic_tool("3.1.0", "npm:@sigstore/bundle");
    existing.provenance = Some(PackageProvenance {
        repository: "github.com/sigstore/sigstore-js".to_string(),
    });
    let mut lockfile = Lockfile::default();
    lockfile
        .tools
        .insert("npm:@sigstore/bundle".to_string(), vec![existing]);
    lockfile.set_platform_info(
        "npm:@sigstore/bundle",
        "3.2.0",
        Some("npm:@sigstore/bundle"),
        &BTreeMap::new(),
        "linux-x64",
        PlatformInfo::default(),
    );
    lockfile.retain_tool_versions(
        "npm:@sigstore/bundle",
        &BTreeSet::from(["3.2.0".to_string()]),
    );
    let entries = lockfile.tools_for("npm:@sigstore/bundle").unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(
        entries[0]
            .provenance
            .as_ref()
            .map(|p| p.repository.as_str()),
        Some("github.com/sigstore/sigstore-js")
    );
}

#[test]
fn merge_leaves_a_locked_version_without_a_provenance_pin_as_it_is() {
    // 0.9.0 predates the package's provenance and is locked beside 1.0.0.
    let mut pinned = basic_tool("1.0.0", "npm:example");
    pinned.provenance = Some(PackageProvenance {
        repository: "github.com/example/tool".to_string(),
    });
    let existing = vec![basic_tool("0.9.0", "npm:example"), pinned.clone()];
    let fresh = vec![basic_tool("0.9.0", "npm:example"), pinned];

    let (merged, _) =
        merge_tool_entries(fresh, Some(&existing), &BTreeMap::new(), &[], |_, _| None).unwrap();

    let pins = merged
        .iter()
        .map(|tool| (tool.version.as_str(), tool.provenance.is_some()))
        .collect_vec();
    assert_eq!(pins, [("0.9.0", false), ("1.0.0", true)]);
}

#[test]
fn a_provenance_pin_covers_the_unlocked_versions_of_its_package() {
    let pinned = |version: &str, backend: &str, repository: &str| {
        let mut tool = basic_tool(version, backend);
        tool.provenance = Some(PackageProvenance {
            repository: repository.to_string(),
        });
        tool
    };
    let entries = vec![
        basic_tool("0.9.0", "npm:example"),
        pinned("1.0.0", "npm:example", "github.com/example/one"),
        pinned("1.1.0", "npm:example", "github.com/example/one"),
        pinned("3.0.0", "npm:other", "github.com/other/other"),
        pinned("1.0.0", "npm:moved", "github.com/moved/old"),
        pinned("2.0.0", "npm:moved", "github.com/moved/new"),
    ];
    let pin = |version: &str, backend: &str| {
        pinned_package_provenance(&entries, None, version, Some(backend))
            .unwrap()
            .map(|p| p.repository)
    };

    // A locked version has its own pin, or none.
    assert_eq!(
        pin("1.1.0", "npm:example").unwrap(),
        "github.com/example/one"
    );
    assert_eq!(pin("0.9.0", "npm:example"), None);
    // A version with no entry takes the package's pin.
    assert_eq!(
        pin("2.0.0", "npm:example").unwrap(),
        "github.com/example/one"
    );
    // A pin never crosses to another package.
    assert_eq!(pin("1.0.0", "npm:unpinned"), None);
    assert_eq!(pin("1.0.0", "npm:other").unwrap(), "github.com/other/other");
    // Entries that disagree keep their own pins, but a new version is
    // refused rather than installed unpinned.
    assert_eq!(pin("2.0.0", "npm:moved").unwrap(), "github.com/moved/new");
    let err = pinned_package_provenance(&entries, None, "3.0.0", Some("npm:moved")).unwrap_err();
    assert!(
        err.to_string()
            .contains("github.com/moved/old, github.com/moved/new"),
        "{err}"
    );
    // So is an entry written for it when the lockfile is updated.
    let fresh = vec![basic_tool("3.0.0", "npm:moved")];
    assert!(merge_tool_entries(fresh, Some(&entries), &BTreeMap::new(), &[], |_, _| None).is_err());
}

#[test]
fn test_preserve_absent_tool_entries_for_monorepo_upsert() {
    let existing = vec![basic_tool("20.0.0", "core:node")];
    let (mut merged, consumed) = merge_tool_entries(
        vec![basic_tool("22.0.0", "core:node")],
        Some(&existing),
        &BTreeMap::new(),
        &[],
        |_, _| None,
    )
    .unwrap();

    preserve_absent_tool_entries(&mut merged, Some(&existing), &consumed);

    let versions = merged
        .iter()
        .map(|tool| tool.version.as_str())
        .collect_vec();
    assert_eq!(versions.len(), 2);
    assert!(versions.contains(&"20.0.0"));
    assert!(versions.contains(&"22.0.0"));
}

#[test]
fn project_bindings_refresh_only_matching_versions_and_options() {
    let row = |version: &str, selector: &str| {
        let mut tool = basic_tool(version, "core:python");
        tool.specifiers.insert(selector.to_owned());
        tool
    };
    let bindings =
        extra_bindings::ProjectBindings::capture(&[row("3.14.8", "3.14"), row("3.14.8", "latest")]);
    let mut variant = row("3.14.8", "compiled");
    variant.options.insert("compile".into(), "true".into());
    let mut merged = [row("3.14.8", "old"), variant, row("3.13.5", "3.13")];

    bindings.refresh(&mut merged);

    assert_eq!(
        merged[0].specifiers,
        BTreeSet::from(["3.14".into(), "latest".into()])
    );
    assert_eq!(merged[1].specifiers, BTreeSet::from(["compiled".into()]));
    assert_eq!(merged[2].specifiers, BTreeSet::from(["3.13".into()]));
}

#[test]
fn task_variant_repairs_only_missing_platforms() {
    let artifact = |name: &str| PlatformInfo {
        url: Some(format!("https://example.invalid/{name}")),
        ..Default::default()
    };
    let mut task = basic_tool("1.0", "github:fixture/tool");
    task.options.insert("asset_pattern".into(), "task-*".into());
    task.specifiers.insert("1".into());
    task.platforms.insert("linux-x64".into(), artifact("task"));
    task.platforms.insert("macos-arm64".into(), artifact("mac"));
    let selected = HashSet::from([("1".to_string(), task.options.clone())]);
    let mut project = task.clone();
    project
        .options
        .insert("asset_pattern".into(), "project-*".into());
    project.platforms = BTreeMap::from([("linux-x64".into(), artifact("project"))]);
    let existing = vec![task.clone()];
    let (mut merged, _) = merge_tool_entries(
        vec![project.clone()],
        Some(&existing),
        &BTreeMap::new(),
        &[],
        |_, _| None,
    )
    .unwrap();
    preserve_extra_bindings(&mut merged, Some(&existing), &selected);
    assert_eq!(merged.len(), 2);
    assert!(merged.contains(&project));
    assert!(merged.contains(&task));

    let mut refreshed = task;
    refreshed
        .platforms
        .insert("linux-x64".into(), artifact("fresh"));
    refreshed.platforms.remove("macos-arm64");
    refreshed.unsupported_platforms.insert("macos-arm64".into());
    let mut merged = vec![refreshed.clone()];
    preserve_extra_bindings(&mut merged, Some(&existing), &selected);
    assert_eq!(merged, [refreshed]);
}

#[test]
fn test_preserve_selected_python_entries_keeps_only_unlocked_selections() {
    let python = |version: &str, specifier: &str| {
        let mut tool = basic_tool(version, "core:python");
        tool.specifiers = BTreeSet::from([specifier.to_string()]);
        tool
    };
    let existing = vec![
        python("3.15.0", "latest"),
        {
            let mut tool = python("3.14.8", "3.14");
            tool.specifiers.insert("3.14.8".to_string());
            tool
        },
        python("3.13.5", "3.13"),
    ];
    let mut merged = vec![python("3.15.1", "latest"), python("3.13.6", "3.13")];

    preserve_extra_bindings(
        &mut merged,
        Some(&existing),
        &HashSet::from([
            ("3.14".to_string(), BTreeMap::new()),
            ("3.13".to_string(), BTreeMap::new()),
        ]),
    );

    assert_eq!(
        merged
            .iter()
            .map(|tool| tool.version.as_str())
            .collect_vec(),
        vec!["3.15.1", "3.13.6", "3.14.8"]
    );
    assert_eq!(merged[2].specifiers, BTreeSet::from(["3.14".to_string()]));
}

#[test]
fn test_preserve_selected_python_entries_ignores_entries_with_other_options() {
    let mut project = basic_tool("3.12.9", "core:python");
    project.specifiers = BTreeSet::from(["3.12".to_string()]);
    project
        .options
        .insert("patch_sysconfig".to_string(), "false".to_string());
    let mut private = basic_tool("3.12.9", "core:python");
    private.specifiers = BTreeSet::from(["3.12".to_string()]);
    let existing = vec![project.clone(), private.clone()];
    let mut merged = vec![project];

    preserve_extra_bindings(
        &mut merged,
        Some(&existing),
        &HashSet::from([("3.12".to_string(), BTreeMap::new())]),
    );

    assert_eq!(merged.len(), 2);
    assert!(merged.iter().any(|tool| tool.options.is_empty()));
}

#[test]
fn test_preserve_selected_python_entries_matches_settings_derived_options() {
    let options = BTreeMap::from([("precompiled_arch".to_string(), "x86_64".to_string())]);
    let mut private = basic_tool("3.12.9", "core:python");
    private.specifiers = BTreeSet::from(["3.12".to_string()]);
    private.options = options.clone();
    let mut merged = Vec::new();

    preserve_extra_bindings(
        &mut merged,
        Some(&vec![private]),
        &HashSet::from([("3.12".to_string(), options)]),
    );

    assert_eq!(merged.len(), 1);
}

#[test]
fn test_reinsert_deferred_baselines_restores_dropped_entry_without_duplicates() {
    let baseline = basic_tool("0.11.0", "github:owner/repo");
    let deferred = HashMap::from([("repo".to_string(), vec![baseline.clone(), baseline.clone()])]);
    let mut merged = vec![basic_tool("0.12.0", "github:owner/repo")];

    reinsert_deferred_baselines(&mut merged, &deferred, "repo");

    assert_eq!(
        merged
            .iter()
            .filter(|tool| tool.version == baseline.version && tool.options == baseline.options)
            .count(),
        1
    );
}

/// A github tool entry whose provenance was cryptographically verified on `platform`.
fn verified_github_tool(version: &str, platform: &str) -> LockfileTool {
    let mut tool = basic_tool(version, "github:owner/repo");
    tool.platforms.insert(
        platform.to_string(),
        PlatformInfo {
            url: Some(format!("https://example.com/repo-{version}.tar.gz")),
            provenance: Some(ProvenanceType::GithubAttestations),
            provenance_verified: Some(true),
            ..Default::default()
        },
    );
    tool
}
/// The versions of `tools` in lockfile order.
fn lockfile_tool_versions(tools: &[LockfileTool]) -> Vec<&str> {
    tools.iter().map(|tool| tool.version.as_str()).collect()
}

#[test]
fn test_prune_verified_provenance_baselines_drops_resolved_baseline() {
    // `mise use repo@0.12.0` with 0.12.0 already installed skips the download, so
    // update_lockfiles keeps 0.11.0 as a provenance baseline. Once auto-lock has
    // verified 0.12.0 the baseline is just a stale duplicate and must go.
    let platform = Platform::current().to_key();
    let requested: BTreeSet<String> = ["0.12.0".to_string()].into();

    let mut tools = vec![
        verified_github_tool("0.12.0", &platform),
        verified_github_tool("0.11.0", &platform),
    ];
    let pruned = prune_verified_provenance_baselines(&mut tools, &requested, &platform, None);
    assert_eq!(pruned, vec!["0.11.0".to_string()]);
    assert_eq!(lockfile_tool_versions(&tools), vec!["0.12.0"]);

    // Repeated unresolved upgrades can stack several baselines; all of them go.
    let mut tools = vec![
        verified_github_tool("0.12.0", &platform),
        verified_github_tool("0.10.0", &platform),
        verified_github_tool("0.11.0", &platform),
    ];
    let pruned = prune_verified_provenance_baselines(&mut tools, &requested, &platform, None);
    assert_eq!(pruned, vec!["0.11.0".to_string(), "0.10.0".to_string()]);
    assert_eq!(lockfile_tool_versions(&tools), vec!["0.12.0"]);
}

#[test]
fn test_prune_verified_provenance_baselines_keeps_live_task_pin() {
    let platform = Platform::current().to_key();
    let requested = BTreeSet::from(["0.12.0".to_string()]);
    let mut task = verified_github_tool("0.11.0", &platform);
    task.specifiers.insert("0.11".to_string());
    let mut tools = vec![verified_github_tool("0.12.0", &platform), task.clone()];
    let bindings = HashSet::from([("0.11".to_string(), task.options.clone())]);

    let pruned =
        prune_verified_provenance_baselines(&mut tools, &requested, &platform, Some(&bindings));
    assert!(pruned.is_empty());
    assert_eq!(tools[1], task);

    // The same selector with different options no longer needs this row.
    let other = HashSet::from([(
        "0.11".to_string(),
        BTreeMap::from([("flavor".into(), "musl".into())]),
    )]);
    assert_eq!(
        prune_verified_provenance_baselines(&mut tools, &requested, &platform, Some(&other)),
        vec!["0.11.0"]
    );
}

#[test]
fn test_prune_verified_provenance_baselines_keeps_entries_still_needed() {
    let platform = Platform::current().to_key();
    let requested: BTreeSet<String> = ["0.12.0".to_string()].into();

    // The upgrade is still unverified on this platform: the baseline is what the
    // deferred regression check compares against, so it must stay.
    let mut tools = vec![
        basic_tool("0.12.0", "github:owner/repo"),
        verified_github_tool("0.11.0", &platform),
    ];
    assert!(
        prune_verified_provenance_baselines(&mut tools, &requested, &platform, None).is_empty()
    );
    assert_eq!(lockfile_tool_versions(&tools), vec!["0.12.0", "0.11.0"]);

    // Verified on another platform only: this platform's check is still pending.
    let mut tools = vec![
        verified_github_tool("0.12.0", "other-platform"),
        verified_github_tool("0.11.0", &platform),
    ];
    assert!(
        prune_verified_provenance_baselines(&mut tools, &requested, &platform, None).is_empty()
    );
    assert_eq!(lockfile_tool_versions(&tools), vec!["0.12.0", "0.11.0"]);

    // Recorded provenance is authoritative regardless of the legacy bit.
    let mut detected_only = verified_github_tool("0.12.0", &platform);
    detected_only
        .platforms
        .get_mut(&platform)
        .unwrap()
        .provenance_verified = None;
    let mut tools = vec![detected_only, verified_github_tool("0.11.0", &platform)];
    assert_eq!(
        prune_verified_provenance_baselines(&mut tools, &requested, &platform, None),
        vec!["0.11.0"]
    );
    assert_eq!(lockfile_tool_versions(&tools), vec!["0.12.0"]);

    // Two option variants of the requested version, only one verified: the other
    // still relies on the baseline for its deferred check.
    let mut musl_variant = basic_tool("0.12.0", "github:owner/repo");
    musl_variant
        .options
        .insert("flavor".to_string(), "musl".to_string());
    let mut tools = vec![
        verified_github_tool("0.12.0", &platform),
        musl_variant,
        verified_github_tool("0.11.0", &platform),
    ];
    assert!(
        prune_verified_provenance_baselines(&mut tools, &requested, &platform, None).is_empty()
    );
    assert_eq!(
        lockfile_tool_versions(&tools),
        vec!["0.12.0", "0.12.0", "0.11.0"]
    );

    // Once that variant verifies as well, the baseline has served both and goes.
    let mut musl_variant = verified_github_tool("0.12.0", &platform);
    musl_variant
        .options
        .insert("flavor".to_string(), "musl".to_string());
    let mut tools = vec![
        verified_github_tool("0.12.0", &platform),
        musl_variant,
        verified_github_tool("0.11.0", &platform),
    ];
    assert_eq!(
        prune_verified_provenance_baselines(&mut tools, &requested, &platform, None),
        vec!["0.11.0".to_string()]
    );
    assert_eq!(lockfile_tool_versions(&tools), vec!["0.12.0", "0.12.0"]);

    // Both versions are requested (multi-version config): neither is a baseline.
    let both: BTreeSet<String> = ["0.11.0".to_string(), "0.12.0".to_string()].into();
    let mut tools = vec![
        verified_github_tool("0.12.0", &platform),
        verified_github_tool("0.11.0", &platform),
    ];
    assert!(prune_verified_provenance_baselines(&mut tools, &both, &platform, None).is_empty());
    assert_eq!(lockfile_tool_versions(&tools), vec!["0.12.0", "0.11.0"]);

    // A downgrade never has a baseline: the newer, unrequested entry is not ours to drop.
    let downgrade: BTreeSet<String> = ["0.11.0".to_string()].into();
    let mut tools = vec![
        verified_github_tool("0.12.0", &platform),
        verified_github_tool("0.11.0", &platform),
    ];
    assert!(
        prune_verified_provenance_baselines(&mut tools, &downgrade, &platform, None).is_empty()
    );
    assert_eq!(lockfile_tool_versions(&tools), vec!["0.12.0", "0.11.0"]);

    // A prior version without provenance was never a baseline.
    let mut tools = vec![
        verified_github_tool("0.12.0", &platform),
        basic_tool("0.11.0", "github:owner/repo"),
    ];
    assert!(
        prune_verified_provenance_baselines(&mut tools, &requested, &platform, None).is_empty()
    );
    assert_eq!(lockfile_tool_versions(&tools), vec!["0.12.0", "0.11.0"]);

    // Provenance baselines only exist for github backends.
    let mut tools = vec![
        verified_github_tool("0.12.0", &platform),
        verified_github_tool("0.11.0", &platform),
    ];
    for tool in &mut tools {
        tool.backend = Some("aqua:owner/repo".to_string());
    }
    assert!(
        prune_verified_provenance_baselines(&mut tools, &requested, &platform, None).is_empty()
    );
    assert_eq!(lockfile_tool_versions(&tools), vec!["0.12.0", "0.11.0"]);
}
#[test]
fn test_preserve_absent_does_not_resurrect_rekeyed_empty_options_entry() {
    // #10564: after merge_tool_entries rekeys an empty-options entry into a
    // same-version optioned entry, the monorepo preserve pass must not
    // resurrect the old empty-options entry as a duplicate sibling.
    let mut platforms = BTreeMap::new();
    platforms.insert(
        "linux-x64".to_string(),
        PlatformInfo {
            checksum: Some("sha256:OLD".to_string()),
            ..Default::default()
        },
    );
    let existing = vec![LockfileTool {
        version: "26.0.1".to_string(),
        backend: Some("core:java".to_string()),
        specifiers: BTreeSet::new(),
        options: BTreeMap::new(),
        platforms,
        aube: None,
        uv: None,
        provenance: None,
        unsupported_platforms: Default::default(),
    }];
    let mut options = BTreeMap::new();
    options.insert("shorthand_vendor".to_string(), "openjdk".to_string());
    let fresh_platforms = BTreeMap::from([(
        "linux-x64".to_string(),
        PlatformInfo {
            checksum: Some("sha256:NEW".to_string()),
            ..Default::default()
        },
    )]);
    let (mut merged, consumed) = merge_tool_entries(
        vec![LockfileTool {
            version: "26.0.1".to_string(),
            backend: Some("core:java".to_string()),
            specifiers: BTreeSet::new(),
            options: options.clone(),
            platforms: fresh_platforms,
            aube: None,
            uv: None,
            provenance: None,
            unsupported_platforms: Default::default(),
        }],
        Some(&existing),
        &BTreeMap::new(),
        &[],
        |_, _| Some(options.clone()),
    )
    .unwrap();

    preserve_absent_tool_entries(&mut merged, Some(&existing), &consumed);

    // Single entry: rekeyed, not duplicated — and it kept the platforms.
    assert_eq!(merged.len(), 1, "rekeyed entry duplicated: {merged:?}");
    assert_eq!(
        merged[0].platforms["linux-x64"].checksum.as_deref(),
        Some("sha256:NEW")
    );

    // Counter-case: when the tool was NOT resolved this run (merged has no
    // same-version optioned entry), a fragmented existing lockfile must be
    // preserved verbatim — both siblings survive, no data loss.
    let mut fragmented = existing.clone();
    fragmented.push(LockfileTool {
        version: "26.0.1".to_string(),
        backend: Some("core:java".to_string()),
        specifiers: BTreeSet::new(),
        options: BTreeMap::from([("shorthand_vendor".to_string(), "openjdk".to_string())]),
        platforms: BTreeMap::new(),
        aube: None,
        uv: None,
        provenance: None,
        unsupported_platforms: Default::default(),
    });
    let mut merged = vec![basic_tool("22.0.0", "core:node")];
    preserve_absent_tool_entries(&mut merged, Some(&fragmented), &HashSet::new());
    assert_eq!(
        merged.len(),
        3,
        "unresolved entries must be preserved: {merged:?}"
    );
}

#[test]
fn test_merge_tool_entries_rekeys_empty_options_entry_on_new_options() {
    // Regression guard for #10564: when a freshly-resolved entry for a
    // version gains non-empty `options` (e.g. java's shorthand_vendor)
    // while the on-disk lockfile still has that version keyed under empty
    // options, the old entry's platforms must be rekeyed, not dropped.
    let mut existing_platforms = BTreeMap::new();
    existing_platforms.insert(
        "linux-x64".to_string(),
        PlatformInfo {
            checksum: Some("sha256:OLD".to_string()),
            url: Some("https://example.com/java-linux-x64.tar.gz".to_string()),
            ..Default::default()
        },
    );
    existing_platforms.insert(
        "macos-arm64".to_string(),
        PlatformInfo {
            checksum: Some("sha256:OLD-MAC".to_string()),
            url: Some("https://example.com/java-macos-arm64.tar.gz".to_string()),
            ..Default::default()
        },
    );
    let existing = vec![LockfileTool {
        version: "26.0.1".to_string(),
        backend: Some("core:java".to_string()),
        specifiers: BTreeSet::from(["latest".to_string()]),
        options: BTreeMap::new(),
        platforms: existing_platforms,
        aube: None,
        uv: None,
        provenance: None,
        unsupported_platforms: Default::default(),
    }];

    let mut new_options = BTreeMap::new();
    new_options.insert("shorthand_vendor".to_string(), "openjdk".to_string());
    let mut fresh_platforms = BTreeMap::new();
    fresh_platforms.insert(
        "linux-x64".to_string(),
        PlatformInfo {
            checksum: Some("sha256:NEW".to_string()),
            url: Some("https://example.com/java-linux-x64.tar.gz".to_string()),
            ..Default::default()
        },
    );
    let fresh = vec![LockfileTool {
        version: "26.0.1".to_string(),
        backend: Some("core:java".to_string()),
        specifiers: BTreeSet::from(["26".to_string()]),
        options: new_options.clone(),
        platforms: fresh_platforms,
        aube: None,
        uv: None,
        provenance: None,
        unsupported_platforms: Default::default(),
    }];

    let (merged, consumed) =
        merge_tool_entries(fresh, Some(&existing), &BTreeMap::new(), &[], |_, _| {
            Some(new_options.clone())
        })
        .unwrap();

    assert!(consumed.contains(&("26.0.1".to_string(), BTreeMap::new())));
    assert_eq!(
        merged.len(),
        1,
        "expected a single merged entry, got {merged:?}"
    );
    let tool = &merged[0];
    assert_eq!(tool.options, new_options);
    assert_eq!(
        tool.specifiers,
        BTreeSet::from(["26".to_string(), "latest".to_string()])
    );
    assert_eq!(tool.platforms.len(), 2);
    assert_eq!(
        tool.platforms["linux-x64"].checksum.as_deref(),
        Some("sha256:NEW")
    );
    assert_eq!(
        tool.platforms["macos-arm64"].checksum.as_deref(),
        Some("sha256:OLD-MAC")
    );
}

#[test]
fn test_merge_tool_entries_preserves_disjoint_empty_options_variant() {
    let unix_options = BTreeMap::from([("compile".to_string(), "false".to_string())]);
    let existing = vec![
        LockfileTool {
            version: "3.4.2".to_string(),
            backend: Some("core:ruby".to_string()),
            specifiers: BTreeSet::new(),
            options: unix_options.clone(),
            platforms: BTreeMap::from([(
                "linux-x64".to_string(),
                PlatformInfo {
                    url: Some("https://example.com/ruby-linux.tar.gz".to_string()),
                    ..Default::default()
                },
            )]),
            aube: None,
            uv: None,
            provenance: None,
            unsupported_platforms: Default::default(),
        },
        LockfileTool {
            version: "3.4.2".to_string(),
            backend: Some("core:ruby".to_string()),
            specifiers: BTreeSet::new(),
            options: BTreeMap::new(),
            platforms: BTreeMap::from([(
                "windows-x64".to_string(),
                PlatformInfo {
                    url: Some("https://example.com/ruby-windows.7z".to_string()),
                    ..Default::default()
                },
            )]),
            aube: None,
            uv: None,
            provenance: None,
            unsupported_platforms: Default::default(),
        },
    ];
    let fresh = vec![
        LockfileTool {
            version: "3.4.2".to_string(),
            backend: Some("core:ruby".to_string()),
            specifiers: BTreeSet::new(),
            options: unix_options,
            platforms: BTreeMap::from([(
                "linux-x64".to_string(),
                PlatformInfo {
                    url: Some("https://example.com/ruby-linux.tar.gz".to_string()),
                    ..Default::default()
                },
            )]),
            aube: None,
            uv: None,
            provenance: None,
            unsupported_platforms: Default::default(),
        },
        LockfileTool {
            version: "3.4.2".to_string(),
            backend: Some("core:ruby".to_string()),
            specifiers: BTreeSet::new(),
            options: BTreeMap::new(),
            platforms: BTreeMap::from([(
                "windows-x64".to_string(),
                PlatformInfo {
                    url: Some("https://example.com/ruby-windows.7z".to_string()),
                    ..Default::default()
                },
            )]),
            aube: None,
            uv: None,
            provenance: None,
            unsupported_platforms: Default::default(),
        },
    ];

    let (merged, consumed) = merge_tool_entries(
        fresh,
        Some(&existing),
        &BTreeMap::new(),
        &[],
        |_, platform| {
            if platform.is_windows() {
                Some(BTreeMap::new())
            } else {
                Some(BTreeMap::from([(
                    "compile".to_string(),
                    "false".to_string(),
                )]))
            }
        },
    )
    .unwrap();

    assert!(consumed.is_empty());
    assert_eq!(
        merged.len(),
        2,
        "option variants were conflated: {merged:?}"
    );
    assert!(
        merged
            .iter()
            .any(|tool| { tool.options.is_empty() && tool.platforms.contains_key("windows-x64") })
    );
    assert!(
        merged.iter().any(|tool| {
            !tool.options.is_empty() && !tool.platforms.contains_key("windows-x64")
        })
    );

    let mut lockfile = Lockfile::default();
    lockfile.tools.insert("ruby".to_string(), merged);
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("mise.lock");
    lockfile.save(&path).unwrap();
    let first = std::fs::read_to_string(&path).unwrap();
    Lockfile::read(&path).unwrap().save(&path).unwrap();
    let second = std::fs::read_to_string(&path).unwrap();

    assert_eq!(first, second, "lockfile serialization was not idempotent");
    assert_eq!(second.matches("[[tools.ruby]]").count(), 2);
    assert_eq!(second.matches("platforms.windows-x64").count(), 1);
}

#[test]
fn locked_backend_inherits_only_an_unambiguous_backend() {
    let entry = |version: &str, backend: &str| LockfileTool {
        version: version.to_string(),
        backend: Some(backend.to_string()),
        specifiers: BTreeSet::new(),
        options: BTreeMap::new(),
        platforms: BTreeMap::new(),
        aube: None,
        uv: None,
        provenance: None,
        unsupported_platforms: Default::default(),
    };
    let aqua_old = entry("1.57.0", "aqua:jdx/hk");
    let aqua_new = entry("1.58.1", "aqua:jdx/hk");
    let packslip_new = entry("1.58.1", "packslip:github.com/jdx/hk");

    let one_backend = [&aqua_old, &aqua_new];
    assert_eq!(
        locked_backend(&one_backend, Some("2.0.0")).as_deref(),
        Some("aqua:jdx/hk")
    );

    let split = [&aqua_old, &packslip_new];
    assert_eq!(
        locked_backend(&split, Some("1.58.1")).as_deref(),
        Some("packslip:github.com/jdx/hk")
    );
    assert_eq!(
        locked_backend(&split, Some("1.57.0")).as_deref(),
        Some("aqua:jdx/hk")
    );
    assert_eq!(locked_backend(&split, Some("2.0.0")), None);
    assert_eq!(locked_backend(&split, None).as_deref(), Some("aqua:jdx/hk"));

    // The memoized form answers every question the same way.
    let none: [&LockfileTool; 0] = [];
    for entries in [&one_backend[..], &split[..], &none[..]] {
        let tool = LockedTool::new(entries);
        for version in [None, Some("1.57.0"), Some("1.58.1"), Some("2.0.0")] {
            assert_eq!(tool.backend(version), locked_backend(entries, version));
        }
    }
}

#[test]
fn switch_backend_does_not_require_artifacts_for_an_entry_with_only_markers() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("mise.lock");
    std::fs::write(
        &path,
        r#"lockfile_version = 2

[[tools.hk]]
version = "1.58.1"
backend = "aqua:jdx/hk"
unsupported_platforms = ["linux-arm64"]
"#,
    )
    .unwrap();
    let mut lockfile = Lockfile::read(&path).unwrap();
    // The relock still covers linux-arm64: it is one of the lockfile's platforms.
    assert!(lockfile.all_platform_keys().contains("linux-arm64"));
    let moved = lockfile.switch_backend(
        "hk",
        "aqua:jdx/hk",
        &BTreeSet::from(["1.58.1".to_string()]),
        |_| Some("packslip:github.com/jdx/hk".to_string()),
    );
    // No artifacts to replace, so the switch does not require the new backend
    // to record any.
    assert_eq!(
        moved,
        vec![(
            "1.58.1".to_string(),
            "packslip:github.com/jdx/hk".to_string(),
            false
        )]
    );
    let entry = &lockfile.tools_for("hk").unwrap()[0];
    assert!(entry.unsupported_platforms.is_empty());
}

#[test]
fn switch_backend_moves_only_the_given_versions() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("mise.lock");
    std::fs::write(
        &path,
        r#"lockfile_version = 2

[[tools.hk]]
version = "1.57.0"
backend = "aqua:jdx/hk"

[tools.hk."platforms.linux-x64"]
url = "https://example.com/hk-1.57.0"

[[tools.hk]]
version = "1.58.1"
backend = "aqua:jdx/hk"
unsupported_platforms = ["windows-x64"]

[tools.hk."platforms.linux-x64"]
checksum = "sha256:abc"
url = "https://example.com/hk-1.58.1"

[tools.hk."platforms.macos-arm64"]
url = "https://example.com/hk-1.58.1-mac"
"#,
    )
    .unwrap();
    let mut lockfile = Lockfile::read(&path).unwrap();
    let moved = lockfile.switch_backend(
        "hk",
        "aqua:jdx/hk",
        &BTreeSet::from(["1.58.1".to_string()]),
        |_| Some("packslip:github.com/jdx/hk".to_string()),
    );
    assert_eq!(
        moved,
        vec![(
            "1.58.1".to_string(),
            "packslip:github.com/jdx/hk".to_string(),
            true
        )]
    );
    assert!(!lockfile.has_platforms("hk", "1.58.1"));
    assert!(lockfile.has_platforms("hk", "1.57.0"));
    lockfile.save(&path).unwrap();

    // The switched entry drops the old backend's artifacts; the version
    // that was not asked for keeps its backend and artifacts.
    let reread = Lockfile::read(&path).unwrap();
    let entries = reread.tools_for("hk").unwrap();
    let switched = entries.iter().find(|t| t.version == "1.58.1").unwrap();
    assert_eq!(
        switched.backend.as_deref(),
        Some("packslip:github.com/jdx/hk")
    );
    assert!(switched.platforms.is_empty());
    // The old backend having no Windows build says nothing about the new one.
    assert!(switched.unsupported_platforms.is_empty());
    let kept = entries.iter().find(|t| t.version == "1.57.0").unwrap();
    assert_eq!(kept.backend.as_deref(), Some("aqua:jdx/hk"));
    assert!(reread.has_platforms("hk", "1.57.0"));
}

#[test]
fn test_merge_tool_entries_does_not_copy_changed_options_data() {
    let old_options = BTreeMap::from([("flavor".to_string(), "old".to_string())]);
    let new_options = BTreeMap::from([("flavor".to_string(), "new".to_string())]);
    let existing = vec![LockfileTool {
        version: "1.0.0".to_string(),
        backend: Some("example:tool".to_string()),
        specifiers: BTreeSet::new(),
        options: old_options,
        platforms: BTreeMap::from([(
            "linux-x64".to_string(),
            PlatformInfo {
                checksum: Some("sha256:OLD".to_string()),
                ..Default::default()
            },
        )]),
        aube: None,
        uv: None,
        provenance: None,
        unsupported_platforms: Default::default(),
    }];
    let fresh = vec![LockfileTool {
        version: "1.0.0".to_string(),
        backend: Some("example:tool".to_string()),
        specifiers: BTreeSet::new(),
        options: new_options.clone(),
        platforms: BTreeMap::from([(
            "linux-x64".to_string(),
            PlatformInfo {
                checksum: Some("sha256:NEW".to_string()),
                ..Default::default()
            },
        )]),
        aube: None,
        uv: None,
        provenance: None,
        unsupported_platforms: Default::default(),
    }];

    let (merged, consumed) =
        merge_tool_entries(fresh, Some(&existing), &BTreeMap::new(), &[], |_, _| {
            Some(new_options.clone())
        })
        .unwrap();

    assert!(consumed.is_empty());
    assert_eq!(merged.len(), 1);
    assert_eq!(
        merged[0].platforms["linux-x64"].checksum.as_deref(),
        Some("sha256:NEW")
    );
}

#[test]
fn test_merge_tool_entries_preserves_data_when_resolution_fails() {
    let existing = vec![LockfileTool {
        version: "26.0.1".to_string(),
        backend: Some("core:java".to_string()),
        specifiers: BTreeSet::new(),
        options: BTreeMap::new(),
        platforms: BTreeMap::from([(
            "linux-x64".to_string(),
            PlatformInfo {
                checksum: Some("sha256:OLD".to_string()),
                ..Default::default()
            },
        )]),
        aube: None,
        uv: None,
        provenance: None,
        unsupported_platforms: Default::default(),
    }];
    let fresh = vec![LockfileTool {
        version: "26.0.1".to_string(),
        backend: Some("core:java".to_string()),
        specifiers: BTreeSet::new(),
        options: BTreeMap::from([("shorthand_vendor".to_string(), "openjdk".to_string())]),
        platforms: BTreeMap::new(),
        aube: None,
        uv: None,
        provenance: None,
        unsupported_platforms: Default::default(),
    }];

    let (merged, consumed) =
        merge_tool_entries(fresh, Some(&existing), &BTreeMap::new(), &[], |_, _| None).unwrap();

    assert!(consumed.is_empty());
    assert_eq!(merged.len(), 2);
    assert!(merged.iter().any(|tool| {
        tool.options.is_empty()
            && tool.platforms["linux-x64"].checksum.as_deref() == Some("sha256:OLD")
    }));
}

#[test]
fn test_merge_tool_entries_keeps_other_platform_option_variants() {
    let variant = |pattern: &str, platform: &str, checksum: &str| LockfileTool {
        version: "0.11.0".to_string(),
        backend: Some("github:koalaman/shellcheck".to_string()),
        specifiers: BTreeSet::new(),
        options: BTreeMap::from([("asset_pattern".to_string(), pattern.to_string())]),
        platforms: BTreeMap::from([(
            platform.to_string(),
            PlatformInfo {
                checksum: Some(checksum.to_string()),
                ..Default::default()
            },
        )]),
        aube: None,
        uv: None,
        provenance: None,
        unsupported_platforms: Default::default(),
    };
    let existing = vec![
        variant("shellcheck-*.zip", "windows-x64", "sha256:WIN"),
        variant("shellcheck-*.tar.xz", "linux-x64", "sha256:LINUX"),
    ];
    // Only the current platform's variant is resolved from the toolset.
    let mut fresh_linux = variant("shellcheck-*.tar.xz", "linux-x64", "sha256:LINUX");
    fresh_linux.platforms.clear();

    let (merged, _) = merge_tool_entries(
        vec![fresh_linux],
        Some(&existing),
        &BTreeMap::new(),
        &[],
        |_, _| None,
    )
    .unwrap();

    assert_eq!(merged.len(), 2);
    assert!(merged.iter().any(|tool| {
        tool.options["asset_pattern"] == "shellcheck-*.zip"
            && tool.platforms["windows-x64"].checksum.as_deref() == Some("sha256:WIN")
    }));
    assert!(merged.iter().any(|tool| {
        tool.options["asset_pattern"] == "shellcheck-*.tar.xz"
            && tool.platforms["linux-x64"].checksum.as_deref() == Some("sha256:LINUX")
    }));
}

#[test]
fn test_merge_tool_entries_marker_keeps_other_variant_artifact() {
    let variant = |pattern: &str, platform: &str| LockfileTool {
        version: "0.11.0".to_string(),
        backend: Some("github:koalaman/shellcheck".to_string()),
        specifiers: BTreeSet::new(),
        options: BTreeMap::from([("asset_pattern".to_string(), pattern.to_string())]),
        platforms: BTreeMap::from([(
            platform.to_string(),
            PlatformInfo {
                checksum: Some("sha256:ABC".to_string()),
                ..Default::default()
            },
        )]),
        aube: None,
        uv: None,
        provenance: None,
        unsupported_platforms: Default::default(),
    };
    let existing = vec![variant("shellcheck-*.zip", "windows-x64")];
    // The linux variant's pattern has no windows asset. That says nothing
    // about the windows variant, which keeps its artifact.
    let mut fresh_linux = variant("shellcheck-*.tar.xz", "linux-x64");
    fresh_linux
        .unsupported_platforms
        .insert("windows-x64".to_string());

    let (merged, _) = merge_tool_entries(
        vec![fresh_linux],
        Some(&existing),
        &BTreeMap::new(),
        &[],
        |_, _| None,
    )
    .unwrap();

    assert!(merged.iter().any(|tool| {
        tool.options["asset_pattern"] == "shellcheck-*.zip"
            && tool.platforms["windows-x64"].checksum.as_deref() == Some("sha256:ABC")
    }));
}

#[test]
fn test_merge_tool_entries_keeps_unrefreshed_platforms_of_changed_variant() {
    let tool = |pattern: &str, platforms: &[(&str, &str)]| LockfileTool {
        version: "0.11.0".to_string(),
        backend: Some("github:koalaman/shellcheck".to_string()),
        specifiers: BTreeSet::new(),
        options: BTreeMap::from([("asset_pattern".to_string(), pattern.to_string())]),
        platforms: platforms
            .iter()
            .map(|(platform, checksum)| {
                (
                    platform.to_string(),
                    PlatformInfo {
                        checksum: Some(checksum.to_string()),
                        ..Default::default()
                    },
                )
            })
            .collect(),
        aube: None,
        uv: None,
        provenance: None,
        unsupported_platforms: Default::default(),
    };
    let existing = vec![tool(
        "shellcheck-*.old",
        &[
            ("linux-x64", "sha256:OLDLINUX"),
            ("windows-x64", "sha256:WIN"),
        ],
    )];
    let fresh = vec![tool(
        "shellcheck-*.new",
        &[("linux-x64", "sha256:NEWLINUX")],
    )];

    let (merged, _) =
        merge_tool_entries(fresh, Some(&existing), &BTreeMap::new(), &[], |_, _| None).unwrap();

    assert_eq!(merged.len(), 2);
    let old = merged
        .iter()
        .find(|t| t.options["asset_pattern"] == "shellcheck-*.old")
        .unwrap();
    assert_eq!(old.platforms.len(), 1);
    assert_eq!(
        old.platforms["windows-x64"].checksum.as_deref(),
        Some("sha256:WIN")
    );
}

#[test]
fn test_merge_tool_entries_retained_variants_do_not_count_as_fresh() {
    let tool = |pattern: &str, platforms: &[&str]| LockfileTool {
        version: "0.11.0".to_string(),
        backend: Some("github:koalaman/shellcheck".to_string()),
        specifiers: BTreeSet::new(),
        options: BTreeMap::from([("asset_pattern".to_string(), pattern.to_string())]),
        platforms: platforms
            .iter()
            .map(|platform| (platform.to_string(), PlatformInfo::default()))
            .collect(),
        aube: None,
        uv: None,
        provenance: None,
        unsupported_platforms: Default::default(),
    };
    let existing = vec![
        tool("a", &["windows-x64"]),
        tool("b", &["windows-x64", "macos-arm64"]),
    ];
    let fresh = vec![tool("c", &["linux-x64"])];

    let (merged, _) =
        merge_tool_entries(fresh, Some(&existing), &BTreeMap::new(), &[], |_, _| None).unwrap();

    for pattern in ["a", "b"] {
        let kept = merged
            .iter()
            .find(|t| t.options["asset_pattern"] == pattern)
            .unwrap();
        assert!(kept.platforms.contains_key("windows-x64"));
    }
}

#[test]
fn test_record_rekey_decision_requires_consensus() {
    let key = ("1.0.0".to_string(), "linux-x64".to_string());
    let options_a = BTreeMap::from([("flavor".to_string(), "a".to_string())]);
    let options_b = BTreeMap::from([("flavor".to_string(), "b".to_string())]);
    let mut decisions = RekeyDecisions::new();

    record_rekey_decision(&mut decisions, key.clone(), Some(options_a.clone()));
    record_rekey_decision(&mut decisions, key.clone(), Some(options_a));
    assert!(decisions[&key].is_some());

    record_rekey_decision(&mut decisions, key.clone(), Some(options_b));
    assert_eq!(decisions[&key], None);

    // Once requests disagree, later candidates cannot make the decision
    // authoritative again.
    record_rekey_decision(
        &mut decisions,
        key.clone(),
        Some(BTreeMap::from([("flavor".to_string(), "a".to_string())])),
    );
    assert_eq!(decisions[&key], None);
}

#[test]
fn test_merge_tool_entries_repairs_empty_non_empty_duplicate() {
    let unix_options = BTreeMap::from([("compile".to_string(), "false".to_string())]);
    let existing = vec![
        LockfileTool {
            version: "3.4.2".to_string(),
            backend: Some("core:ruby".to_string()),
            specifiers: BTreeSet::new(),
            options: BTreeMap::new(),
            platforms: BTreeMap::from([(
                "linux-x64".to_string(),
                PlatformInfo {
                    checksum: Some("sha256:LEGACY".to_string()),
                    ..Default::default()
                },
            )]),
            aube: None,
            uv: None,
            provenance: None,
            unsupported_platforms: Default::default(),
        },
        LockfileTool {
            version: "3.4.2".to_string(),
            backend: Some("core:ruby".to_string()),
            specifiers: BTreeSet::new(),
            options: unix_options.clone(),
            platforms: BTreeMap::from([(
                "linux-x64".to_string(),
                PlatformInfo {
                    checksum: Some("sha256:OLD".to_string()),
                    ..Default::default()
                },
            )]),
            aube: None,
            uv: None,
            provenance: None,
            unsupported_platforms: Default::default(),
        },
    ];
    let fresh = vec![LockfileTool {
        version: "3.4.2".to_string(),
        backend: Some("core:ruby".to_string()),
        specifiers: BTreeSet::new(),
        options: unix_options.clone(),
        platforms: BTreeMap::from([(
            "linux-x64".to_string(),
            PlatformInfo {
                checksum: Some("sha256:NEW".to_string()),
                ..Default::default()
            },
        )]),
        aube: None,
        uv: None,
        provenance: None,
        unsupported_platforms: Default::default(),
    }];

    let (merged, consumed) =
        merge_tool_entries(fresh, Some(&existing), &BTreeMap::new(), &[], |_, _| {
            Some(unix_options.clone())
        })
        .unwrap();

    assert!(consumed.contains(&("3.4.2".to_string(), BTreeMap::new())));
    assert_eq!(merged.len(), 1);
    assert_eq!(
        merged[0].platforms["linux-x64"].checksum.as_deref(),
        Some("sha256:NEW")
    );
}

#[test]
fn test_preserve_absent_keeps_other_non_empty_monorepo_variant() {
    let current_options = BTreeMap::from([("vendor".to_string(), "current".to_string())]);
    let other_options = BTreeMap::from([("vendor".to_string(), "other".to_string())]);
    let existing = vec![LockfileTool {
        version: "1.0.0".to_string(),
        backend: Some("example:tool".to_string()),
        specifiers: BTreeSet::new(),
        options: other_options.clone(),
        platforms: BTreeMap::new(),
        aube: None,
        uv: None,
        provenance: None,
        unsupported_platforms: Default::default(),
    }];
    let fresh = vec![LockfileTool {
        version: "1.0.0".to_string(),
        backend: Some("example:tool".to_string()),
        specifiers: BTreeSet::new(),
        options: current_options,
        platforms: BTreeMap::new(),
        aube: None,
        uv: None,
        provenance: None,
        unsupported_platforms: Default::default(),
    }];
    let (mut merged, consumed) =
        merge_tool_entries(fresh, Some(&existing), &BTreeMap::new(), &[], |_, _| None).unwrap();

    preserve_absent_tool_entries(&mut merged, Some(&existing), &consumed);

    assert_eq!(merged.len(), 2);
    assert!(merged.iter().any(|tool| tool.options == other_options));
}

#[test]
fn test_tool_version_needs_auto_lock_for_bare_updated_entry() {
    let mut lockfile = Lockfile::default();
    lockfile.tools.insert(
        "ruff".to_string(),
        vec![basic_tool("0.15.20", "aqua:astral-sh/ruff")],
    );

    let tv = basic_tv("aqua:astral-sh/ruff", "0.15.20");

    assert!(tool_version_needs_auto_lock(&lockfile, &tv, &[Platform::current()]).unwrap());
}

#[test]
fn test_tool_version_needs_auto_lock_ignores_complete_entry() {
    let mut lockfile = Lockfile::default();
    let mut tool = basic_tool("0.15.20", "aqua:astral-sh/ruff");
    tool.platforms.insert(
        Platform::current().to_key(),
        PlatformInfo {
            checksum: Some("sha256:abc123".to_string()),
            url: Some("https://example.com/ruff.tar.gz".to_string()),
            ..Default::default()
        },
    );
    lockfile.tools.insert("ruff".to_string(), vec![tool]);

    let tv = basic_tv("aqua:astral-sh/ruff", "0.15.20");

    assert!(!tool_version_needs_auto_lock(&lockfile, &tv, &[Platform::current()]).unwrap());
}

#[test]
fn test_tool_version_needs_auto_lock_ignores_pruned_version() {
    let mut lockfile = Lockfile::default();
    lockfile.tools.insert(
        "ruff".to_string(),
        vec![basic_tool("0.15.20", "aqua:astral-sh/ruff")],
    );

    let stale = basic_tv("aqua:astral-sh/ruff", "0.15.19");

    assert!(!tool_version_needs_auto_lock(&lockfile, &stale, &[Platform::current()]).unwrap());
}

#[test]
fn test_tool_version_needs_auto_lock_uses_target_specific_options() {
    let unix_options = BTreeMap::from([("compile".to_string(), "false".to_string())]);
    let tools = vec![
        LockfileTool {
            version: "3.4.2".to_string(),
            backend: Some("core:ruby".to_string()),
            specifiers: BTreeSet::new(),
            options: unix_options.clone(),
            platforms: BTreeMap::from([(
                "linux-x64".to_string(),
                PlatformInfo {
                    checksum: Some("sha256:linux".to_string()),
                    url: Some("https://example.com/ruby-linux.tar.gz".to_string()),
                    ..Default::default()
                },
            )]),
            aube: None,
            uv: None,
            provenance: None,
            unsupported_platforms: Default::default(),
        },
        LockfileTool {
            version: "3.4.2".to_string(),
            backend: Some("core:ruby".to_string()),
            specifiers: BTreeSet::new(),
            options: BTreeMap::new(),
            platforms: BTreeMap::from([(
                "windows-x64".to_string(),
                PlatformInfo {
                    checksum: Some("sha256:windows".to_string()),
                    url: Some("https://example.com/ruby-windows.7z".to_string()),
                    ..Default::default()
                },
            )]),
            aube: None,
            uv: None,
            provenance: None,
            unsupported_platforms: Default::default(),
        },
    ];

    assert!(!lockfile_target_needs_auto_lock(
        &tools,
        "3.4.2",
        "linux-x64",
        &unix_options,
    ));
    assert!(!lockfile_target_needs_auto_lock(
        &tools,
        "3.4.2",
        "windows-x64",
        &BTreeMap::new(),
    ));
    assert!(lockfile_target_needs_auto_lock(
        &tools,
        "3.4.2",
        "windows-x64",
        &unix_options,
    ));
}

#[test]
fn test_unsupported_platform_does_not_need_auto_lock() {
    let tools = vec![LockfileTool {
        version: "0.1.8".to_string(),
        backend: Some("aqua:reproducible-containers/diffoci".to_string()),
        specifiers: BTreeSet::new(),
        options: BTreeMap::new(),
        platforms: BTreeMap::new(),
        aube: None,
        uv: None,
        provenance: None,
        unsupported_platforms: BTreeSet::from(["windows-x64".to_string()]),
    }];

    assert!(!lockfile_target_needs_auto_lock(
        &tools,
        "0.1.8",
        "windows-x64",
        &BTreeMap::new(),
    ));
    assert!(lockfile_target_needs_auto_lock(
        &tools,
        "0.1.8",
        "linux-x64",
        &BTreeMap::new(),
    ));
    // A new version may have a build, so it is resolved again.
    assert!(lockfile_target_needs_auto_lock(
        &tools,
        "0.1.9",
        "windows-x64",
        &BTreeMap::new(),
    ));
}

#[test]
fn test_complete_target_still_auto_locks_deferred_provenance_upgrade() {
    let platform = Platform::current().to_key();
    let mut baseline = basic_tool("0.11.0", "github:owner/repo");
    baseline.platforms.insert(
        platform.clone(),
        PlatformInfo {
            provenance: Some(ProvenanceType::GithubAttestations),
            ..Default::default()
        },
    );
    let mut pending = basic_tool("0.12.0", "github:owner/repo");
    pending.platforms.insert(
        platform.clone(),
        PlatformInfo {
            checksum: Some("sha256:pending".to_string()),
            url: Some("https://example.com/repo-0.12.0.tar.gz".to_string()),
            ..Default::default()
        },
    );
    let mut tools = vec![baseline, pending];

    assert!(
        lockfile_target_needs_auto_lock(&tools, "0.12.0", &platform, &BTreeMap::new()),
        "complete URL/checksum data must not skip deferred provenance verification"
    );

    tools[1].platforms.get_mut(&platform).unwrap().provenance =
        Some(ProvenanceType::GithubAttestations);
    assert!(!lockfile_target_needs_auto_lock(
        &tools,
        "0.12.0",
        &platform,
        &BTreeMap::new()
    ));
}

#[test]
fn test_no_new_versions_retries_only_deferred_provenance() {
    let platform = Platform::current();
    let platform_key = platform.to_key();
    let tv = basic_tv("github:owner/repo", "0.12.0");
    let mut baseline = basic_tool("0.11.0", "github:owner/repo");
    baseline.platforms.insert(
        platform_key.clone(),
        PlatformInfo {
            provenance: Some(ProvenanceType::GithubAttestations),
            ..Default::default()
        },
    );
    let pending = basic_tool("0.12.0", "github:owner/repo");
    let mut lockfile = Lockfile::default();
    lockfile
        .tools
        .insert("repo".to_string(), vec![baseline, pending.clone()]);

    assert!(
        tool_version_needs_deferred_provenance_retry(
            &lockfile,
            &tv,
            std::slice::from_ref(&platform),
        )
        .unwrap(),
        "a later install with no new versions must retry deferred verification"
    );

    lockfile.tools.insert("repo".to_string(), vec![pending]);
    assert!(
        !tool_version_needs_deferred_provenance_retry(
            &lockfile,
            &tv,
            std::slice::from_ref(&platform),
        )
        .unwrap(),
        "ordinary incomplete lock entries must not broaden the no-new-version retry"
    );
}

#[test]
fn test_merge_lockfile_preserving_root_keeps_root_on_conflict() {
    let mut root = Lockfile::default();
    root.tools
        .insert("node".to_string(), vec![basic_tool("20.0.0", "core:node")]);

    let mut subproject = Lockfile::default();
    subproject.tools.insert(
        "node".to_string(),
        vec![
            basic_tool("20.0.0", "core:node-alt"),
            basic_tool("22.0.0", "core:node"),
        ],
    );

    merge_lockfile_preserving_root(&mut root, subproject);

    let tools = root.tools_for("node").unwrap();
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0].version, "20.0.0");
    assert_eq!(tools[0].backend.as_deref(), Some("core:node"));
    assert_eq!(tools[1].version, "22.0.0");
}

#[test]
fn test_lookup_merge_preserves_uv_only_for_matching_backends() {
    for (primary_backend, legacy_backend, primary_graph, inherit) in [
        (Some("pypi:black"), Some("pypi:black"), false, true),
        (Some("pypi:black"), Some("pypi:black"), true, false),
        (Some("github:psf/black"), Some("pypi:black"), false, false),
        (None, Some("pypi:black"), false, false),
        (Some("pypi:black"), None, false, false),
        (None, None, false, false),
    ] {
        let mut primary = basic_tool("1.0.0", "pypi:black");
        primary.backend = primary_backend.map(str::to_owned);
        primary.uv = primary_graph.then(|| UvLock::default().into());
        let original_graph = primary.uv.clone();
        let mut legacy = basic_tool("1.0.0", "pypi:black");
        legacy.backend = legacy_backend.map(str::to_owned);
        legacy.specifiers.insert("latest".to_string());
        let graph = UvLock {
            graph: toml::toml! { revision = 3 },
            ..Default::default()
        };
        legacy.uv = Some(graph.clone().into());
        let mut root = Lockfile::default();
        root.tools.insert("black".to_string(), vec![primary]);
        let mut other = Lockfile::default();
        other.tools.insert("black".to_string(), vec![legacy]);

        merge_lockfile_for_lookup(&mut root, other);

        assert_eq!(root.tools["black"].len(), 1);
        let merged = &root.tools["black"][0];
        assert!(merged.specifiers.contains("latest"));
        assert_eq!(
            merged.uv,
            if inherit {
                Some(graph.into())
            } else {
                original_graph
            }
        );
    }
}

#[test]
fn test_merge_lockfile_for_lookup_keeps_request_bindings_enabled() {
    for (root_version, other_version) in [(0, 1), (1, 0), (1, 2), (2, 1)] {
        let mut root = Lockfile {
            lockfile_version: root_version,
            ..Default::default()
        };
        root.tools.insert(
            "node".to_string(),
            vec![LockfileTool {
                version: "20.0.0".to_string(),
                backend: Some("core:node".to_string()),
                specifiers: BTreeSet::from(["20".to_string()]),
                options: BTreeMap::new(),
                platforms: BTreeMap::new(),
                aube: None,
                uv: None,
                provenance: None,
                unsupported_platforms: Default::default(),
            }],
        );
        let mut other = Lockfile {
            lockfile_version: other_version,
            ..Default::default()
        };
        other
            .tools
            .insert("node".to_string(), vec![basic_tool("22.0.0", "core:node")]);

        merge_lockfile_for_lookup(&mut root, other);

        assert_eq!(root.lockfile_version(), root_version.max(other_version));
        assert!(root.uses_request_bindings());
        assert!(root.tools["node"][0].specifiers.contains("20"));
        assert!(root.tools["node"][1].specifiers.is_empty());
        assert_eq!(
            root.entry_lockfile_version("node", &root.tools["node"][0]),
            root_version
        );
        assert_eq!(
            root.entry_lockfile_version("node", &root.tools["node"][1]),
            other_version
        );
    }
}

#[test]
fn set_aube_lock_matches_backend() {
    let mut lockfile = Lockfile::default();
    lockfile.tools.insert(
        "cli".to_string(),
        vec![
            basic_tool("1.0.0", "github:owner/cli"),
            basic_tool("1.0.0", "npm:cli"),
        ],
    );
    let graph = AubeLock::from_yaml("lockfileVersion: '9.0'\npackages: {}\n").unwrap();

    lockfile
        .set_aube_lock("cli", "1.0.0", "npm:cli", &BTreeMap::new(), graph.into())
        .unwrap();

    assert!(lockfile.tools["cli"][0].aube.is_none());
    assert!(lockfile.tools["cli"][1].aube.is_some());
}

/// With embedded aube off, a refresh drops the graphs of the versions it resolved only:
/// another version, such as one a task file safe mode skipped still pins, keeps its graph.
#[test]
fn clear_aube_locks_keeps_other_versions() {
    let graph = || -> GraphRef<AubeLock> {
        AubeLock::from_yaml("lockfileVersion: '9.0'\npackages: {}\n")
            .unwrap()
            .into()
    };
    let with_graph = |version: &str, backend: &str| LockfileTool {
        aube: Some(graph()),
        ..basic_tool(version, backend)
    };
    let mut legacy = with_graph("2.0.0", "npm:cli");
    legacy.backend = None;
    // A variant with other options, such as one only a skipped task file requests.
    let mut variant = with_graph("2.0.0", "npm:cli");
    variant.options = BTreeMap::from([("registry".to_string(), "other".to_string())]);
    let mut lockfile = Lockfile::default();
    lockfile.tools.insert(
        "cli".to_string(),
        vec![
            with_graph("1.0.0", "npm:cli"),
            with_graph("2.0.0", "npm:cli"),
            legacy,
            with_graph("2.0.0", "npm:@scope/cli"),
            variant,
        ],
    );

    lockfile.clear_aube_locks("cli", "2.0.0", "npm:cli", &BTreeMap::new());

    let entries = &lockfile.tools["cli"];
    assert!(
        entries[0].aube.is_some(),
        "an unseen version keeps its graph"
    );
    assert!(entries[1].aube.is_none());
    assert!(
        entries[2].aube.is_none(),
        "a legacy entry of the version is cleared"
    );
    assert!(entries[3].aube.is_some(), "another backend keeps its graph");
    assert!(
        entries[4].aube.is_some(),
        "a variant with other options keeps its graph"
    );
}

#[test]
fn test_read_lockfile_at_only_promotes_when_primary_exists() {
    let temp = tempfile::tempdir().unwrap();
    let primary_path = temp.path().join("mise.lock");
    let legacy_path = temp.path().join("package.lock");

    let mut legacy = Lockfile {
        lockfile_version: 0,
        ..Default::default()
    };
    legacy
        .tools
        .insert("node".to_string(), vec![basic_tool("20.0.0", "core:node")]);
    legacy.save(&legacy_path).unwrap();

    let cache = std::sync::Mutex::default();
    let legacy_only = read_lockfile_at(
        &cache,
        primary_path.clone(),
        Some(legacy_path.clone()),
        None,
        |_| true,
    );
    assert_eq!(legacy_only.lockfile_version(), 0);

    let mut primary = Lockfile::default();
    primary.tools.insert(
        "node".to_string(),
        vec![LockfileTool {
            version: "22.0.0".to_string(),
            backend: Some("core:node".to_string()),
            specifiers: BTreeSet::from(["latest".to_string()]),
            options: BTreeMap::new(),
            platforms: BTreeMap::new(),
            aube: None,
            uv: None,
            provenance: None,
            unsupported_platforms: Default::default(),
        }],
    );
    primary.save(&primary_path).unwrap();
    invalidate_caches();

    let mixed = read_lockfile_at(&cache, primary_path, Some(legacy_path), None, |_| true);
    assert_eq!(mixed.lockfile_version(), CURRENT_LOCKFILE_VERSION);
    assert!(mixed.uses_request_bindings());
    assert!(
        mixed.tools["node"]
            .iter()
            .any(|tool| { tool.version == "22.0.0" && tool.specifiers.contains("latest") })
    );
    assert!(
        mixed.tools["node"]
            .iter()
            .any(|tool| { tool.version == "20.0.0" && tool.specifiers.is_empty() })
    );
}

#[test]
fn test_conda_packages_parsing() {
    let toml_with_conda = r#"
[conda-packages."macos-arm64"]
"ncurses-6.4-h7ea286d_0" = { url = "https://conda.anaconda.org/conda-forge/osx-arm64/ncurses-6.4-h7ea286d_0.conda", checksum = "sha256:abc123" }
"readline-8.2-h92ec313_1" = { url = "https://conda.anaconda.org/conda-forge/osx-arm64/readline-8.2-h92ec313_1.conda" }

[[tools.jq]]
version = "1.7.1"
backend = "conda:jq"
"platforms.macos-arm64" = { url = "https://example.com/jq.conda", checksum = "sha256:def456", conda_deps = ["ncurses-6.4-h7ea286d_0", "readline-8.2-h92ec313_1"] }
"#;

    let temp_dir = std::env::temp_dir();
    let test_lockfile = temp_dir.join("test_conda_parse.lock");
    std::fs::write(&test_lockfile, toml_with_conda).unwrap();

    let lockfile = Lockfile::read(&test_lockfile).unwrap();

    // Verify conda packages were parsed
    let macos_packages = lockfile.conda_packages.get("macos-arm64").unwrap();
    assert_eq!(macos_packages.len(), 2);

    let ncurses = macos_packages.get("ncurses-6.4-h7ea286d_0").unwrap();
    assert_eq!(
        ncurses.url,
        "https://conda.anaconda.org/conda-forge/osx-arm64/ncurses-6.4-h7ea286d_0.conda"
    );
    assert_eq!(ncurses.checksum, Some("sha256:abc123".to_string()));

    let readline = macos_packages.get("readline-8.2-h92ec313_1").unwrap();
    assert!(readline.checksum.is_none());

    // Verify tool with conda_deps was parsed
    let jq = &lockfile.tools["jq"][0];
    let platform_info = jq.platforms.get("macos-arm64").unwrap();
    assert_eq!(
        platform_info.conda_deps,
        Some(vec![
            "ncurses-6.4-h7ea286d_0".to_string(),
            "readline-8.2-h92ec313_1".to_string()
        ])
    );

    let _ = std::fs::remove_file(&test_lockfile);
}

/// Inline `"platforms.<name>"` keys are split off a tool entry wherever they
/// sit in it: the keys around them are still read, and an inline key wins over
/// the same platform in a nested `platforms` table.
#[test]
fn test_inline_platform_keys_parsing() {
    let value: toml::Value = toml::from_str(
        r#"
"platforms.linux-x64" = { checksum = "sha256:inline" }
version = "1.0.0"
"platforms.macos-arm64" = "sha256:string"
backend = "aqua:example/tool"
"platforms.windows-x64" = { url = "https://example.com/tool.zip" }
options = { exe = "tool" }

[platforms.linux-x64]
checksum = "sha256:nested"

[platforms.linux-arm64]
checksum = "sha256:nested-only"
"#,
    )
    .unwrap();

    let tool = LockfileTool::try_from(value).unwrap();

    assert_eq!(tool.version, "1.0.0");
    assert_eq!(tool.backend.as_deref(), Some("aqua:example/tool"));
    assert_eq!(tool.options.get("exe").map(String::as_str), Some("tool"));
    assert_eq!(
        tool.platforms.keys().collect::<Vec<_>>(),
        ["linux-arm64", "linux-x64", "macos-arm64", "windows-x64"]
    );
    let checksum = |platform: &str| tool.platforms[platform].checksum.as_deref();
    assert_eq!(checksum("linux-x64"), Some("sha256:inline"));
    assert_eq!(checksum("linux-arm64"), Some("sha256:nested-only"));
    assert_eq!(checksum("macos-arm64"), Some("sha256:string"));
    assert_eq!(
        tool.platforms["windows-x64"].url.as_deref(),
        Some("https://example.com/tool.zip")
    );

    // A malformed inline platform is still an error, not a skipped key.
    let value: toml::Value =
        toml::from_str("version = \"1.0.0\"\n\"platforms.linux-x64\" = 1\n").unwrap();
    assert!(LockfileTool::try_from(value).is_err());
}

/// Lockfiles written while the pkgx backend existed must still load, and
/// the next save drops what they recorded for it.
#[test]
fn test_legacy_pkgx_lockfile_sections_are_ignored() {
    let legacy = r#"
[[tools."pkgx:stedolan.github.io/jq"]]
version = "1.7.1"
backend = "pkgx:stedolan.github.io/jq"

[tools."pkgx:stedolan.github.io/jq".platforms.linux-x64]
url = "https://dist.pkgx.dev/stedolan.github.io/jq/linux/x86-64/v1.7.1.tar.xz"
checksum = "sha256:abc123"
pkgx_deps = ["github.com/kkos/oniguruma@6.9.9"]
pkgx_provides = ["bin/jq"]
pkgx_runtime_env = { JQ_HOME = "{{prefix}}" }

[[tools.jq]]
version = "1.7.1"
backend = "aqua:jqlang/jq"

[pkgx-packages.linux-x64."github.com/kkos/oniguruma@6.9.9"]
url = "https://dist.pkgx.dev/github.com/kkos/oniguruma/linux/x86-64/v6.9.9.tar.xz"
checksum = "sha256:def456"
pkgx_provides = ["bin/onig-config"]
"#;

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("mise.lock");
    std::fs::write(&path, legacy).unwrap();

    let lockfile = Lockfile::read(&path).unwrap();
    let entry = &lockfile.tools["pkgx:stedolan.github.io/jq"][0];
    assert_eq!(entry.version, "1.7.1");
    let platform = &entry.platforms["linux-x64"];
    assert_eq!(platform.checksum.as_deref(), Some("sha256:abc123"));
    assert_eq!(lockfile.tools["jq"][0].version, "1.7.1");

    lockfile.save(&path).unwrap();
    let saved = std::fs::read_to_string(&path).unwrap();
    assert!(!saved.contains("pkgx-packages"), "{saved}");
    assert!(!saved.contains("pkgx_"), "{saved}");
    assert!(saved.contains("sha256:abc123"), "{saved}");
}

#[test]
fn test_conda_packages_serialization() {
    let mut lockfile = Lockfile::default();

    // Add conda packages
    lockfile.set_conda_package(
        "macos-arm64",
        "ncurses-6.4-h7ea286d_0",
        CondaPackageInfo {
            url: "https://example.com/ncurses.conda".to_string(),
            checksum: Some("sha256:abc123".to_string()),
            computed: false,
        },
    );

    // Add a tool with conda_deps
    let mut platforms = BTreeMap::new();
    platforms.insert(
        "macos-arm64".to_string(),
        PlatformInfo {
            url: Some("https://example.com/jq.conda".to_string()),
            checksum: Some("sha256:def456".to_string()),
            size: None,
            url_api: None,
            conda_deps: Some(vec!["ncurses-6.4-h7ea286d_0".to_string()]),
            ..Default::default()
        },
    );
    lockfile.tools.insert(
        "jq".to_string(),
        vec![LockfileTool {
            version: "1.7.1".to_string(),
            backend: Some("conda:jq".to_string()),
            specifiers: BTreeSet::new(),
            options: BTreeMap::new(),
            platforms,
            aube: None,
            uv: None,
            provenance: None,
            unsupported_platforms: Default::default(),
        }],
    );

    let temp_dir = std::env::temp_dir();
    let test_lockfile = temp_dir.join("test_conda_serialize.lock");

    lockfile.save(&test_lockfile).unwrap();
    let content = std::fs::read_to_string(&test_lockfile).unwrap();

    // Verify content contains conda-packages section (TOML formats it as nested tables)
    assert!(
        content.contains("conda-packages"),
        "content should contain conda-packages section: {content}"
    );
    assert!(
        content.contains("ncurses-6.4-h7ea286d_0"),
        "content should contain package name: {content}"
    );
    assert!(
        content.contains("https://example.com/ncurses.conda"),
        "content should contain URL: {content}"
    );

    // Verify tool section contains conda_deps
    assert!(
        content.contains("conda_deps"),
        "content should contain conda_deps: {content}"
    );

    // Round-trip test: read it back
    let reloaded = Lockfile::read(&test_lockfile).unwrap();
    let packages = reloaded.conda_packages.get("macos-arm64").unwrap();
    assert!(packages.contains_key("ncurses-6.4-h7ea286d_0"));

    let _ = std::fs::remove_file(&test_lockfile);
}

#[test]
fn test_cleanup_unreferenced_conda_packages() {
    let mut lockfile = Lockfile::default();

    // Add some conda packages
    lockfile.set_conda_package(
        "macos-arm64",
        "referenced-pkg",
        CondaPackageInfo {
            url: "https://example.com/referenced.conda".to_string(),
            checksum: Some("sha256:abc123".to_string()),
            computed: false,
        },
    );
    lockfile.set_conda_package(
        "macos-arm64",
        "unreferenced-pkg",
        CondaPackageInfo {
            url: "https://example.com/unreferenced.conda".to_string(),
            checksum: Some("sha256:def456".to_string()),
            computed: false,
        },
    );
    lockfile.set_conda_package(
        "linux-x64",
        "orphan-platform-pkg",
        CondaPackageInfo {
            url: "https://example.com/orphan.conda".to_string(),
            checksum: None,
            computed: false,
        },
    );

    // Add a tool that only references one package
    let mut platforms = BTreeMap::new();
    platforms.insert(
        "macos-arm64".to_string(),
        PlatformInfo {
            url: Some("https://example.com/tool.conda".to_string()),
            checksum: None,
            size: None,
            url_api: None,
            conda_deps: Some(vec!["referenced-pkg".to_string()]),
            ..Default::default()
        },
    );
    lockfile.tools.insert(
        "mytool".to_string(),
        vec![LockfileTool {
            version: "1.0.0".to_string(),
            backend: Some("conda:mytool".to_string()),
            specifiers: BTreeSet::new(),
            options: BTreeMap::new(),
            platforms,
            aube: None,
            uv: None,
            provenance: None,
            unsupported_platforms: Default::default(),
        }],
    );

    // Verify we have all packages before cleanup
    assert_eq!(lockfile.conda_packages.len(), 2);
    assert_eq!(lockfile.conda_packages["macos-arm64"].len(), 2);
    assert_eq!(lockfile.conda_packages["linux-x64"].len(), 1);

    // Run cleanup
    lockfile.cleanup_unreferenced_conda_packages();

    // Verify only referenced package remains
    assert_eq!(lockfile.conda_packages.len(), 1);
    assert!(lockfile.conda_packages.contains_key("macos-arm64"));
    assert!(!lockfile.conda_packages.contains_key("linux-x64"));
    assert_eq!(lockfile.conda_packages["macos-arm64"].len(), 1);
    assert!(lockfile.conda_packages["macos-arm64"].contains_key("referenced-pkg"));
    assert!(!lockfile.conda_packages["macos-arm64"].contains_key("unreferenced-pkg"));
}

#[test]
fn test_retain_tools_by_short_prunes_removed_tools() {
    let mut lockfile = Lockfile::default();
    lockfile
        .tools
        .insert("dummy".to_string(), vec![basic_tool("1.0.0", "asdf:dummy")]);
    lockfile
        .tools
        .insert("tiny".to_string(), vec![basic_tool("2.1.0", "asdf:tiny")]);

    let keep_shorts = BTreeSet::from(["tiny".to_string()]);
    lockfile.retain_tools_by_short_or_backend(&keep_shorts, &BTreeSet::new());

    assert!(!lockfile.tools.contains_key("dummy"));
    assert!(lockfile.tools.contains_key("tiny"));
}

#[test]
fn test_stale_tool_shorts_identifies_removed_tools() {
    let mut lockfile = Lockfile::default();
    lockfile
        .tools
        .insert("dummy".to_string(), vec![basic_tool("1.0.0", "asdf:dummy")]);
    lockfile
        .tools
        .insert("tiny".to_string(), vec![basic_tool("2.1.0", "asdf:tiny")]);

    let keep_shorts = BTreeSet::from(["tiny".to_string()]);
    let stale = lockfile.stale_tool_shorts(&keep_shorts, &BTreeSet::new());
    assert_eq!(stale, BTreeSet::from(["dummy".to_string()]));
}

#[test]
fn test_stale_tool_shorts_respects_backend_identifiers() {
    let mut lockfile = Lockfile::default();
    lockfile.tools.insert(
        "jq".to_string(),
        vec![basic_tool("1.7.1", "aqua:jqlang/jq")],
    );

    let keep_backends = BTreeSet::from(["aqua:jqlang/jq".to_string()]);
    let stale = lockfile.stale_tool_shorts(&BTreeSet::new(), &keep_backends);
    assert!(stale.is_empty());
}

#[test]
fn test_retain_tools_by_short_cleans_unreferenced_conda_packages() {
    let mut lockfile = Lockfile::default();

    add_test_conda_package(&mut lockfile, "linux-x64", "keep-pkg");
    add_test_conda_package(&mut lockfile, "linux-x64", "drop-pkg");

    lockfile.tools.insert(
        "tiny".to_string(),
        vec![tool_with_conda_dep(
            "2.1.0",
            "conda:tiny",
            "linux-x64",
            "keep-pkg",
        )],
    );
    lockfile.tools.insert(
        "dummy".to_string(),
        vec![tool_with_conda_dep(
            "1.0.0",
            "conda:dummy",
            "linux-x64",
            "drop-pkg",
        )],
    );

    let keep_shorts = BTreeSet::from(["tiny".to_string()]);
    lockfile.retain_tools_by_short_or_backend(&keep_shorts, &BTreeSet::new());

    assert!(lockfile.tools.contains_key("tiny"));
    assert!(!lockfile.tools.contains_key("dummy"));

    let linux_packages = lockfile.conda_packages.get("linux-x64").unwrap();
    assert!(linux_packages.contains_key("keep-pkg"));
    assert!(!linux_packages.contains_key("drop-pkg"));
}

#[test]
fn test_retain_tools_by_short_or_backend_preserves_legacy_keyed_entries() {
    let mut lockfile = Lockfile::default();
    lockfile.tools.insert(
        "jq".to_string(),
        vec![LockfileTool {
            version: "1.7.1".to_string(),
            backend: Some("aqua:jqlang/jq".to_string()),
            specifiers: BTreeSet::new(),
            options: BTreeMap::new(),

            platforms: BTreeMap::new(),
            aube: None,
            uv: None,
            provenance: None,
            unsupported_platforms: Default::default(),
        }],
    );

    let keep_shorts = BTreeSet::from(["aqua:jqlang/jq".to_string()]);
    let keep_backends = BTreeSet::from(["aqua:jqlang/jq".to_string()]);
    lockfile.retain_tools_by_short_or_backend(&keep_shorts, &keep_backends);

    assert!(lockfile.tools.contains_key("jq"));
}

#[test]
fn test_platform_info_merge_prefers_sha256() {
    // The sha256-vs-blake3 preference only matters when both checksums
    // describe the same artifact, so use a shared URL here.
    let url = Some("https://example.com/a".to_string());
    let sha256_info = PlatformInfo {
        checksum: Some("sha256:abc123".to_string()),
        url: url.clone(),
        ..Default::default()
    };
    let blake3_info = PlatformInfo {
        checksum: Some("blake3:def456".to_string()),
        url: url.clone(),
        ..Default::default()
    };

    // sha256 + blake3 -> sha256
    let merged = sha256_info.merge_with(&blake3_info);
    assert_eq!(merged.checksum, Some("sha256:abc123".to_string()));

    // blake3 + sha256 -> sha256
    let merged = blake3_info.merge_with(&sha256_info);
    assert_eq!(merged.checksum, Some("sha256:abc123".to_string()));

    // blake3 + blake3 -> self (first)
    let another_blake3 = PlatformInfo {
        checksum: Some("blake3:ghi789".to_string()),
        url: url.clone(),
        ..Default::default()
    };
    let merged = blake3_info.merge_with(&another_blake3);
    assert_eq!(merged.checksum, Some("blake3:def456".to_string()));

    // Preserves URL from other if self is missing
    let no_url = PlatformInfo {
        checksum: Some("sha256:abc123".to_string()),
        url: None,
        ..Default::default()
    };
    let merged = no_url.merge_with(&blake3_info);
    assert_eq!(merged.url, url);
}

#[test]
fn test_platform_info_merge_drops_stale_checksum_on_url_change() {
    // When URLs disagree, the other side's checksum/size/url_api describe
    // a different artifact and must not be carried over (e.g. node musl
    // URL bumped but old glibc checksum still on disk).
    let new_info = PlatformInfo {
        checksum: None,
        size: None,
        url: Some("https://example.com/v2.tar.gz".to_string()),
        url_api: None,
        ..Default::default()
    };
    let stale_info = PlatformInfo {
        checksum: Some("sha256:OLD".to_string()),
        size: Some(123),
        url: Some("https://example.com/v1.tar.gz".to_string()),
        url_api: Some("https://api.example.com/v1".to_string()),
        ..Default::default()
    };

    let merged = new_info.merge_with(&stale_info);
    assert_eq!(merged.url.as_deref(), Some("https://example.com/v2.tar.gz"));
    assert_eq!(merged.checksum, None);
    assert_eq!(merged.size, None);
    assert_eq!(merged.url_api, None);

    // Same artifact (matching URLs) preserves the missing fields.
    let same_url = PlatformInfo {
        url: Some("https://example.com/v1.tar.gz".to_string()),
        ..Default::default()
    };
    let merged = same_url.merge_with(&stale_info);
    assert_eq!(merged.checksum.as_deref(), Some("sha256:OLD"));
    assert_eq!(merged.size, Some(123));
}

#[test]
fn test_platform_info_merge_clears_stale_source_marker_on_url() {
    let new_info = PlatformInfo {
        checksum: Some("sha256:NEW".to_string()),
        url: Some("https://example.com/v2.tar.gz".to_string()),
        ..Default::default()
    };
    let stale_source = PlatformInfo {
        install: Some("source".to_string()),
        checksum: Some("sha256:OLD".to_string()),
        url: Some("https://example.com/source.tar.gz".to_string()),
        ..Default::default()
    };

    let merged = new_info.merge_with(&stale_source);
    assert_eq!(merged.install, None);
    assert_eq!(merged.url.as_deref(), Some("https://example.com/v2.tar.gz"));
    assert_eq!(merged.checksum.as_deref(), Some("sha256:NEW"));
}

#[test]
fn test_provenance_fields_roundtrip() {
    let info = PlatformInfo {
        checksum: Some("sha256:abc123".to_string()),
        url: Some("https://example.com/tool.tar.gz".to_string()),
        provenance: Some(ProvenanceType::Slsa {
            url: Some("https://example.com/tool.intoto.jsonl".to_string()),
        }),
        provenance_verified: Some(true),
        ..Default::default()
    };

    // Test toml roundtrip — SLSA serializes as a table with url inside
    let toml_val: toml::Value = info.clone().into();
    let table = toml_val.as_table().unwrap();
    let prov_table = table.get("provenance").unwrap().as_table().unwrap();
    let slsa_table = prov_table.get("slsa").unwrap().as_table().unwrap();
    assert_eq!(
        slsa_table.get("url").unwrap().as_str().unwrap(),
        "https://example.com/tool.intoto.jsonl"
    );
    assert_eq!(
        table.get("provenance_verified").and_then(|v| v.as_bool()),
        Some(true)
    );
    let parsed: PlatformInfo = toml_val.try_into().unwrap();
    assert!(parsed.provenance.as_ref().unwrap().is_slsa());
    assert_eq!(parsed.provenance_verified, Some(true));
    match &parsed.provenance {
        Some(ProvenanceType::Slsa { url }) => {
            assert_eq!(
                url.as_deref(),
                Some("https://example.com/tool.intoto.jsonl")
            );
        }
        _ => panic!("expected Slsa provenance"),
    }
}

#[test]
fn test_additional_artifacts_roundtrip() {
    let info = PlatformInfo {
        checksum: Some("sha256:primary".to_string()),
        url: Some("https://example.com/tool.tar.gz".to_string()),
        additional_artifacts: vec![
            ArtifactInfo {
                checksum: Some("sha256:rocm".to_string()),
                url: "https://example.com/tool-rocm.tar.gz".to_string(),
                provenance: Some(ProvenanceType::GithubAttestations),
                provenance_verified: Some(true),
                ..Default::default()
            },
            ArtifactInfo {
                checksum: Some("blake3:debug".to_string()),
                url: "https://example.com/tool-debug.zip".to_string(),
                ..Default::default()
            },
        ],
        ..Default::default()
    };

    let mut toml_val: toml::Value = info.clone().into();
    toml_val
        .as_table_mut()
        .unwrap()
        .get_mut("additional_artifacts")
        .unwrap()
        .as_array_mut()
        .unwrap()[0]
        .as_table_mut()
        .unwrap()
        .insert(
            "future_lockfile_field".to_string(),
            toml::Value::String("ignored by older mise versions".to_string()),
        );
    let parsed: PlatformInfo = toml_val.try_into().unwrap();

    assert_eq!(parsed, info);
    assert!(!parsed.is_empty());
}

#[test]
fn test_additional_artifacts_merge_integrity_for_same_urls() {
    let resolved = PlatformInfo {
        url: Some("https://example.com/tool.tar.gz".to_string()),
        additional_artifacts: vec![ArtifactInfo {
            url: "https://example.com/tool-rocm.tar.gz".to_string(),
            url_api: Some("https://api.example.com/rocm".to_string()),
            ..Default::default()
        }],
        ..Default::default()
    };
    let installed = PlatformInfo {
        url: resolved.url.clone(),
        additional_artifacts: vec![ArtifactInfo {
            checksum: Some("blake3:rocm".to_string()),
            url: "https://example.com/tool-rocm.tar.gz".to_string(),
            provenance: Some(ProvenanceType::Slsa { url: None }),
            ..Default::default()
        }],
        ..Default::default()
    };

    let merged = resolved.merge_with(&installed);
    assert_eq!(
        merged.additional_artifacts,
        vec![ArtifactInfo {
            checksum: Some("blake3:rocm".to_string()),
            url: "https://example.com/tool-rocm.tar.gz".to_string(),
            url_api: Some("https://api.example.com/rocm".to_string()),
            provenance: Some(ProvenanceType::Slsa { url: None }),
            ..Default::default()
        }]
    );
}

#[test]
fn test_additional_artifacts_merge_preserves_longer_list() {
    let short = vec![ArtifactInfo {
        checksum: Some("sha256:base".to_string()),
        url: "https://example.com/base.tar.gz".to_string(),
        ..Default::default()
    }];
    let long = vec![
        ArtifactInfo {
            url: short[0].url.clone(),
            url_api: Some("https://api.example.com/base".to_string()),
            ..Default::default()
        },
        ArtifactInfo {
            checksum: Some("sha256:extra".to_string()),
            url: "https://example.com/extra.tar.gz".to_string(),
            ..Default::default()
        },
    ];
    let expected = vec![
        ArtifactInfo {
            checksum: short[0].checksum.clone(),
            url: short[0].url.clone(),
            url_api: long[0].url_api.clone(),
            ..Default::default()
        },
        long[1].clone(),
    ];

    assert_eq!(merge_additional_artifacts(&short, &long), expected);
    assert_eq!(merge_additional_artifacts(&long, &short), expected);
}

#[test]
fn test_provenance_legacy_provenance_url_compat() {
    // Old lockfile format: provenance = "slsa" + provenance_url = "..."
    // Must go through TryFrom<toml::Value> which handles the legacy field
    let mut table = toml::Table::new();
    table.insert("provenance".to_string(), "slsa".into());
    table.insert(
        "provenance_url".to_string(),
        "https://example.com/tool.intoto.jsonl".into(),
    );
    let parsed = PlatformInfo::try_from(toml::Value::Table(table)).unwrap();
    assert!(parsed.provenance.as_ref().unwrap().is_slsa());
    match &parsed.provenance {
        Some(ProvenanceType::Slsa { url }) => {
            assert_eq!(
                url.as_deref(),
                Some("https://example.com/tool.intoto.jsonl")
            );
        }
        _ => panic!("expected Slsa provenance"),
    }
}

#[test]
fn test_github_attestations_unavailable_legacy_parse_only() {
    let info = PlatformInfo {
        checksum: Some("sha256:abc123".to_string()),
        url: Some("https://example.com/tool.tar.gz".to_string()),
        github_attestations: Some(GithubAttestationsStatus::Unavailable),
        ..Default::default()
    };

    let toml_val: toml::Value = info.clone().into();
    let table = toml_val.as_table().unwrap();
    assert!(table.get("github_attestations").is_none());
    assert!(table.get("provenance").is_none());

    let mut legacy = table.clone();
    legacy.insert("github_attestations".to_string(), "unavailable".into());
    let parsed: PlatformInfo = toml::Value::Table(legacy).try_into().unwrap();
    assert_eq!(
        parsed.github_attestations,
        Some(GithubAttestationsStatus::Unavailable)
    );
    assert!(parsed.provenance.is_none());
    assert!(!parsed.has_checksum_and_provenance());
}

#[test]
fn test_github_attestations_unavailable_ignored_with_provenance() {
    let mut table = toml::Table::new();
    table.insert("checksum".to_string(), "sha256:abc123".into());
    table.insert("provenance".to_string(), "slsa".into());
    table.insert("github_attestations".to_string(), "unavailable".into());

    let parsed: PlatformInfo = toml::Value::Table(table.clone()).try_into().unwrap();
    assert!(parsed.provenance.as_ref().unwrap().is_slsa());
    assert!(parsed.github_attestations.is_none());
    assert!(parsed.has_checksum_and_provenance());

    table.insert("provenance_verified".to_string(), true.into());
    let parsed: PlatformInfo = toml::Value::Table(table).try_into().unwrap();
    assert!(parsed.has_checksum_and_provenance());

    let serialized: toml::Value = PlatformInfo {
        checksum: Some("sha256:abc123".to_string()),
        provenance: Some(ProvenanceType::GithubAttestations),
        provenance_verified: Some(true),
        github_attestations: Some(GithubAttestationsStatus::Unavailable),
        ..Default::default()
    }
    .into();
    let table = serialized.as_table().unwrap();
    assert!(table.get("provenance").is_some());
    assert_eq!(
        table.get("provenance_verified").and_then(|v| v.as_bool()),
        Some(true)
    );
    assert!(table.get("github_attestations").is_none());
}

#[test]
fn test_recorded_provenance_trust_ignores_legacy_bit() {
    let detected = PlatformInfo {
        checksum: Some("sha256:detected".to_string()),
        provenance: Some(ProvenanceType::GithubAttestations),
        ..Default::default()
    };
    assert!(detected.has_checksum_and_provenance());

    let verified = PlatformInfo {
        provenance_verified: Some(false),
        ..detected.clone()
    };
    assert!(verified.has_checksum_and_provenance());

    let detected_artifact = ArtifactInfo {
        checksum: detected.checksum,
        url: "https://example.com/supplemental.tar.gz".to_string(),
        provenance: detected.provenance,
        ..Default::default()
    };
    assert!(detected_artifact.has_checksum_and_provenance());

    let verified_artifact = ArtifactInfo {
        provenance_verified: Some(false),
        ..detected_artifact
    };
    assert!(verified_artifact.has_checksum_and_provenance());
}

#[test]
fn test_merge_provenance_state_prefers_verified() {
    let verified = Some(ProvenanceType::GithubAttestations);
    let detected = Some(ProvenanceType::Slsa { url: None });

    assert_eq!(
        merge_provenance_state(verified.clone(), Some(true), detected.clone(), None),
        (verified.clone(), Some(true))
    );
    assert_eq!(
        merge_provenance_state(detected, None, verified.clone(), Some(true)),
        (verified, Some(true))
    );
}

#[test]
fn test_provenance_merge_preserves_existing() {
    let with_provenance = PlatformInfo {
        provenance: Some(ProvenanceType::GithubAttestations),
        ..Default::default()
    };
    let without = PlatformInfo::default();

    // Merging with empty preserves provenance
    let merged = with_provenance.merge_with(&without);
    assert_eq!(merged.provenance, Some(ProvenanceType::GithubAttestations));

    // Merging empty (new) with provenance (old) preserves existing provenance
    let merged = without.merge_with(&with_provenance);
    assert_eq!(merged.provenance, Some(ProvenanceType::GithubAttestations));

    // Merging Slsa { url: None } with Slsa { url: Some(...) } preserves URL
    let with_url = PlatformInfo {
        provenance: Some(ProvenanceType::Slsa {
            url: Some("https://example.com/provenance.intoto.jsonl".to_string()),
        }),
        ..Default::default()
    };
    let without_url = PlatformInfo {
        provenance: Some(ProvenanceType::Slsa { url: None }),
        ..Default::default()
    };
    let merged = without_url.merge_with(&with_url);
    assert!(merged.provenance.as_ref().unwrap().is_slsa());
    match &merged.provenance {
        Some(ProvenanceType::Slsa { url }) => {
            assert_eq!(
                url.as_deref(),
                Some("https://example.com/provenance.intoto.jsonl")
            );
        }
        _ => panic!("expected Slsa provenance"),
    }
    // Also in reverse order
    let merged = with_url.merge_with(&without_url);
    match &merged.provenance {
        Some(ProvenanceType::Slsa { url }) => {
            assert_eq!(
                url.as_deref(),
                Some("https://example.com/provenance.intoto.jsonl")
            );
        }
        _ => panic!("expected Slsa provenance"),
    }

    // A negative GitHub attestation cache entry must not override verified provenance.
    let github_unavailable = PlatformInfo {
        github_attestations: Some(GithubAttestationsStatus::Unavailable),
        ..Default::default()
    };
    let merged = github_unavailable.merge_with(&with_url);
    assert!(merged.provenance.as_ref().unwrap().is_slsa());
    assert!(merged.github_attestations.is_none());
    let merged = with_url.merge_with(&github_unavailable);
    assert!(merged.provenance.as_ref().unwrap().is_slsa());
    assert!(merged.github_attestations.is_none());

    // Merging with empty drops the legacy negative GitHub attestation cache.
    let merged = github_unavailable.merge_with(&PlatformInfo::default());
    assert!(merged.github_attestations.is_none());
}

#[test]
fn test_provenance_not_empty() {
    let info = PlatformInfo {
        provenance: Some(ProvenanceType::Slsa { url: None }),
        ..Default::default()
    };
    assert!(!info.is_empty());

    let info = PlatformInfo {
        github_attestations: Some(GithubAttestationsStatus::Unavailable),
        ..Default::default()
    };
    assert!(info.is_empty());
}

#[test]
fn test_github_attestations_unavailable_counts_as_missing_for_regression() {
    let platform = Platform::current().to_key();
    let mut prior = basic_tool("1.0.0", "github:owner/repo");
    prior.platforms.insert(
        platform.clone(),
        PlatformInfo {
            provenance: Some(ProvenanceType::GithubAttestations),
            ..Default::default()
        },
    );
    let existing = vec![prior];

    let err = check_single_tool_provenance(
        Some(&existing),
        "tool",
        "1.1.0",
        "github:owner/repo",
        &platform,
        None,
    )
    .unwrap();
    assert!(err.contains("has no provenance verification"));

    let mut prior = basic_tool("1.0.0", "github:owner/repo");
    prior.platforms.insert(
        platform.clone(),
        PlatformInfo {
            github_attestations: Some(GithubAttestationsStatus::Unavailable),
            ..Default::default()
        },
    );
    let existing = vec![prior];
    assert!(
        check_single_tool_provenance(
            Some(&existing),
            "tool",
            "1.1.0",
            "github:owner/repo",
            &platform,
            None,
        )
        .is_none()
    );
}

#[test]
fn test_provenance_regression_skips_unverified_already_installed_version() {
    // Reproduces #11225: upgrading a locked tool to a newer version that is
    // *already installed* on disk skips the download, so the new entry has no
    // platform info (no url, no provenance). That missing provenance means
    // "not checked", not "verified absent", and must NOT be flagged as a
    // supply-chain regression.
    let platform = Platform::current().to_key();

    let mut prior = basic_tool("0.11.0", "github:owner/repo");
    prior.platforms.insert(
        platform.clone(),
        PlatformInfo {
            url: Some("https://example.com/repo-0.11.0.tar.gz".to_string()),
            provenance: Some(ProvenanceType::GithubAttestations),
            ..Default::default()
        },
    );
    let mut existing = Lockfile::default();
    existing.tools.insert("repo".to_string(), vec![prior]);

    // New version with an empty platform map (nothing downloaded/verified).
    let new_tools: HashMap<String, Vec<LockfileTool>> = [(
        "repo".to_string(),
        vec![basic_tool("0.12.0", "github:owner/repo")],
    )]
    .into_iter()
    .collect();

    let check = check_provenance_regression(&existing, &new_tools);
    assert!(
        check.regressing.is_empty() && check.errors.is_empty(),
        "already-installed upgrade with no fresh verification must not regress: {:?}",
        check.errors
    );
    // ...but the prior provenance-bearing entry must be preserved as a baseline so
    // the auto-lock pass can still compare against it after the merge.
    let baselines = check
        .deferred_baselines
        .get("repo")
        .expect("baseline must be preserved for the unverified upgrade");
    assert!(
        baselines.iter().any(|t| t.version == "0.11.0"),
        "expected 0.11.0 baseline to be preserved, got {baselines:?}"
    );

    // The platform can also be present but still unverified when installation
    // populated an empty PlatformInfo. The URL predicate must defer this case too.
    let mut present_unverified = basic_tool("0.12.0", "github:owner/repo");
    present_unverified
        .platforms
        .insert(platform.clone(), PlatformInfo::default());
    let new_tools = HashMap::from([("repo".to_string(), vec![present_unverified])]);
    let check = check_provenance_regression(&existing, &new_tools);
    assert!(check.regressing.is_empty() && check.errors.is_empty());
    assert!(
        check
            .deferred_baselines
            .get("repo")
            .is_some_and(|baselines| baselines.iter().any(|t| t.version == "0.11.0")),
        "present-but-unverified platform must preserve the provenance baseline"
    );

    // Contrast: a freshly-installed version populates a url but genuinely has
    // no provenance — that is a real regression and must still be flagged.
    let mut fresh = basic_tool("0.12.0", "github:owner/repo");
    fresh.platforms.insert(
        platform.clone(),
        PlatformInfo {
            url: Some("https://example.com/repo-0.12.0.tar.gz".to_string()),
            provenance: None,
            ..Default::default()
        },
    );
    let new_tools: HashMap<String, Vec<LockfileTool>> =
        [("repo".to_string(), vec![fresh])].into_iter().collect();
    let check = check_provenance_regression(&existing, &new_tools);
    assert!(
        check.regressing.contains("repo") && !check.errors.is_empty(),
        "freshly-installed version that lost provenance must still regress"
    );
    assert!(
        check.deferred_baselines.is_empty(),
        "confirmed regression must not be deferred"
    );
}

#[test]
fn test_deferred_resolution_failure_blocks_when_baseline_present() {
    // Models the auto-lock escalation gate (#11225): when an already-installed
    // upgrade could not be resolved/verified, a failure must fail-closed only if a
    // prior provenance-bearing version is still present as a baseline; otherwise it
    // stays best-effort. This tests the decision `find_provenance_regression_baseline`
    // drives in `auto_lock_new_versions`.
    let platform = Platform::current().to_key();

    let mut baseline = basic_tool("0.11.0", "github:owner/repo");
    baseline.platforms.insert(
        platform.clone(),
        PlatformInfo {
            url: Some("https://example.com/repo-0.11.0.tar.gz".to_string()),
            provenance: Some(ProvenanceType::GithubAttestations),
            ..Default::default()
        },
    );
    // The deferred, still-unverified new version (no url/provenance yet).
    let pending = basic_tool("0.12.0", "github:owner/repo");
    let tools = vec![baseline, pending];

    // A resolution failure for 0.12.0 must become the caller's blocking error.
    let err = deferred_provenance_resolution_error(
        Some(&tools),
        "repo",
        "0.12.0",
        "github:owner/repo",
        &platform,
        "network unavailable",
        None,
    )
    .expect("failure must fail-closed while the provenance baseline is present");
    assert!(err.contains("could not verify provenance for repo@0.12.0"));
    assert!(err.contains("network unavailable"));

    // A release that has no build for the platform locks no artifact, so it
    // is recorded as unsupported instead of failing, as `mise lock` does.
    assert!(
        deferred_provenance_resolution_error(
            Some(&tools),
            "repo",
            "0.12.0",
            "github:owner/repo",
            &platform,
            "no asset for this platform",
            Some(&BTreeMap::new()),
        )
        .is_none()
    );

    // An artifact already locked for that platform stays in place, and it
    // was never verified, so the failure still blocks.
    let mut with_row = tools.clone();
    with_row[1].platforms.insert(
        platform.clone(),
        PlatformInfo {
            url: Some("https://example.com/repo-0.12.0.tar.gz".to_string()),
            ..Default::default()
        },
    );
    assert!(
        deferred_provenance_resolution_error(
            Some(&with_row),
            "repo",
            "0.12.0",
            "github:owner/repo",
            &platform,
            "no asset for this platform",
            Some(&BTreeMap::new()),
        )
        .is_some()
    );

    // Without a provenance-bearing prior version, a failure stays best-effort.
    let no_baseline = vec![
        basic_tool("0.11.0", "github:owner/repo"),
        basic_tool("0.12.0", "github:owner/repo"),
    ];
    assert!(
        deferred_provenance_resolution_error(
            Some(&no_baseline),
            "repo",
            "0.12.0",
            "github:owner/repo",
            &platform,
            "network unavailable",
            None,
        )
        .is_none(),
        "no baseline means a resolution failure should remain non-blocking"
    );
}

#[test]
fn test_provenance_baseline_requires_exact_github_backend() {
    let platform = Platform::current().to_key();
    let mut prior = basic_tool("1.0.0", "github:owner/original");
    prior.platforms.insert(
        platform.clone(),
        PlatformInfo {
            provenance: Some(ProvenanceType::GithubAttestations),
            ..Default::default()
        },
    );
    let existing = vec![prior];

    assert!(
        check_single_tool_provenance(
            Some(&existing),
            "tool",
            "2.0.0",
            "github:owner/fork",
            &platform,
            None,
        )
        .is_none(),
        "an unrelated github repository must not supply the provenance baseline"
    );
}

#[test]
fn test_provenance_regression_only_flags_known_semver_upgrades() {
    let platform = Platform::current().to_key();
    let mut prior = basic_tool("nightly", "github:owner/repo");
    prior.platforms.insert(
        platform.clone(),
        PlatformInfo {
            provenance: Some(ProvenanceType::GithubAttestations),
            ..Default::default()
        },
    );
    let existing = vec![prior];

    assert!(
        check_single_tool_provenance(
            Some(&existing),
            "tool",
            "v1.0.0",
            "github:owner/repo",
            &platform,
            None,
        )
        .is_none()
    );

    let mut prior = basic_tool("v1.0.0-rc.1", "github:owner/repo");
    prior.platforms.insert(
        platform.clone(),
        PlatformInfo {
            provenance: Some(ProvenanceType::GithubAttestations),
            ..Default::default()
        },
    );
    let existing = vec![prior];

    let err = check_single_tool_provenance(
        Some(&existing),
        "tool",
        "v1.0.0",
        "github:owner/repo",
        &platform,
        None,
    )
    .unwrap();
    assert!(err.contains("has no provenance verification"));
}

#[test]
fn test_parse_provenance_version_strips_single_semver_v_prefix() {
    assert!(parse_provenance_version("v1.2.3").is_some());
    assert!(parse_provenance_version("V1.2.3").is_some());
    assert!(parse_provenance_version("vv1.2.3").is_none());
    assert!(parse_provenance_version("v").is_none());
}

#[test]
fn test_set_platform_info_all_platforms_get_slsa_url() {
    // Regression guard: when all platforms have Slsa { url: Some(...) },
    // the lockfile should serialize ALL entries with the expanded form.
    let mut lockfile = Lockfile::default();
    let platforms = vec!["linux-x64", "linux-arm64", "macos-x64", "macos-arm64"];
    for platform in &platforms {
        lockfile.set_platform_info(
            "sops",
            "3.12.1",
            Some("aqua:getsops/sops"),
            &BTreeMap::new(),
            platform,
            PlatformInfo {
                checksum: Some("sha256:abc123".to_string()),
                url: Some(format!("https://example.com/sops-{platform}.tar.gz")),
                provenance: Some(ProvenanceType::Slsa {
                    url: Some(format!("https://example.com/sops-{platform}.intoto.jsonl")),
                }),
                ..Default::default()
            },
        );
    }
    let temp_dir = std::env::temp_dir();
    let test_lockfile = temp_dir.join("test_provenance_all_platforms.lock");
    lockfile.save(&test_lockfile).unwrap();
    let serialized = std::fs::read_to_string(&test_lockfile).unwrap();
    let _ = std::fs::remove_file(&test_lockfile);
    // ALL platform entries should have the expanded provenance.slsa form
    for platform in &platforms {
        assert!(
            serialized.contains(&format!("\"platforms.{platform}\".provenance.slsa")),
            "platform {platform} should have expanded provenance.slsa form, got:\n{serialized}"
        );
    }
    // No short-form provenance should appear
    assert!(
        !serialized.contains("provenance = \"slsa\""),
        "no short-form provenance should appear, got:\n{serialized}"
    );
}

#[test]
fn test_set_platform_info_none_provenance_preserves_existing_url() {
    // When new PlatformInfo has provenance=None, existing Slsa URL should be preserved
    let mut lockfile = Lockfile::default();
    // First: set platform info with Slsa URL
    lockfile.set_platform_info(
        "sops",
        "3.12.1",
        Some("aqua:getsops/sops"),
        &BTreeMap::new(),
        "linux-x64",
        PlatformInfo {
            checksum: Some("sha256:abc123".to_string()),
            url: Some("https://example.com/sops.tar.gz".to_string()),
            provenance: Some(ProvenanceType::Slsa {
                url: Some("https://example.com/sops.intoto.jsonl".to_string()),
            }),
            ..Default::default()
        },
    );
    // Second: set same platform with provenance=None (simulates verification failure)
    lockfile.set_platform_info(
        "sops",
        "3.12.1",
        Some("aqua:getsops/sops"),
        &BTreeMap::new(),
        "linux-x64",
        PlatformInfo {
            checksum: Some("sha256:abc123".to_string()),
            url: Some("https://example.com/sops.tar.gz".to_string()),
            provenance: None,
            ..Default::default()
        },
    );
    // The existing Slsa URL should be preserved by merge
    let tool = &lockfile.tools["sops"][0];
    let info = &tool.platforms["linux-x64"];
    match &info.provenance {
        Some(ProvenanceType::Slsa { url }) => {
            assert_eq!(
                url.as_deref(),
                Some("https://example.com/sops.intoto.jsonl")
            );
        }
        other => panic!("expected Slsa provenance with URL, got: {other:?}"),
    }
}

#[test]
fn test_set_platform_info_replaces_artifact_with_source_outcome() {
    let mut lockfile = Lockfile::default();
    lockfile.set_platform_info(
        "node",
        "24.0.0",
        Some("core:node"),
        &BTreeMap::new(),
        "linux-x64",
        PlatformInfo {
            checksum: Some("sha256:OLD".to_string()),
            size: Some(123),
            url: Some("https://example.com/binary.tar.gz".to_string()),
            url_api: Some("https://api.example.com/binary".to_string()),
            ..Default::default()
        },
    );
    lockfile.set_platform_info(
        "node",
        "24.0.0",
        Some("core:node"),
        &BTreeMap::new(),
        "linux-x64",
        PlatformInfo {
            install: Some("source".to_string()),
            checksum: Some("sha256:NEW".to_string()),
            url: Some("https://example.com/source.tar.gz".to_string()),
            ..Default::default()
        },
    );

    let info = &lockfile.tools["node"][0].platforms["linux-x64"];
    assert_eq!(info.install.as_deref(), Some("source"));
    assert_eq!(info.checksum.as_deref(), Some("sha256:NEW"));
    assert_eq!(info.size, None);
    assert_eq!(
        info.url.as_deref(),
        Some("https://example.com/source.tar.gz")
    );
    assert_eq!(info.url_api, None);
}

#[test]
fn test_set_platform_info_replaces_source_outcome_with_artifact() {
    let mut lockfile = Lockfile::default();
    lockfile.set_platform_info(
        "node",
        "24.0.0",
        Some("core:node"),
        &BTreeMap::new(),
        "linux-x64",
        PlatformInfo {
            install: Some("source".to_string()),
            checksum: Some("sha256:OLD".to_string()),
            url: Some("https://example.com/source.tar.gz".to_string()),
            ..Default::default()
        },
    );
    lockfile.set_platform_info(
        "node",
        "24.0.0",
        Some("core:node"),
        &BTreeMap::new(),
        "linux-x64",
        PlatformInfo {
            checksum: Some("sha256:NEW".to_string()),
            url: Some("https://example.com/binary.tar.gz".to_string()),
            ..Default::default()
        },
    );

    let info = &lockfile.tools["node"][0].platforms["linux-x64"];
    assert_eq!(info.install, None);
    assert_eq!(info.checksum.as_deref(), Some("sha256:NEW"));
    assert_eq!(
        info.url.as_deref(),
        Some("https://example.com/binary.tar.gz")
    );
}

#[test]
fn test_set_platform_info_keeps_platform_specific_option_variants_separate() {
    let mut lockfile = Lockfile::default();
    lockfile.set_platform_info(
        "ruby",
        "3.4.2",
        Some("core:ruby"),
        &BTreeMap::new(),
        "windows-x64",
        PlatformInfo {
            url: Some("https://example.com/ruby-windows.7z".to_string()),
            ..Default::default()
        },
    );
    let unix_options = BTreeMap::from([("compile".to_string(), "false".to_string())]);
    lockfile.set_platform_info(
        "ruby",
        "3.4.2",
        Some("core:ruby"),
        &unix_options,
        "linux-x64",
        PlatformInfo {
            url: Some("https://example.com/ruby-linux.tar.gz".to_string()),
            ..Default::default()
        },
    );

    let tools = &lockfile.tools["ruby"];
    assert_eq!(tools.len(), 2, "option variants were conflated: {tools:?}");
    assert!(
        tools
            .iter()
            .any(|tool| { tool.options.is_empty() && tool.platforms.contains_key("windows-x64") })
    );
    assert!(
        tools.iter().any(|tool| {
            tool.options == unix_options && tool.platforms.contains_key("linux-x64")
        })
    );
}

#[test]
fn test_set_platform_info_keeps_same_platform_sibling_variants() {
    let mut lockfile = Lockfile::default();
    let empty_options = BTreeMap::new();
    let options_a = BTreeMap::from([("flavor".to_string(), "a".to_string())]);
    let options_b = BTreeMap::from([("flavor".to_string(), "b".to_string())]);
    for options in [&empty_options, &options_a, &options_b] {
        lockfile.set_platform_info(
            "example",
            "1.0.0",
            Some("example:tool"),
            options,
            "linux-x64",
            PlatformInfo {
                checksum: Some(format!(
                    "sha256:{}",
                    options.get("flavor").map(String::as_str).unwrap_or("empty")
                )),
                ..Default::default()
            },
        );
    }

    let tools = &lockfile.tools["example"];
    assert_eq!(tools.len(), 3);
    assert!(
        tools
            .iter()
            .all(|tool| tool.platforms.contains_key("linux-x64"))
    );
}

#[test]
fn test_source_platform_info_serializes_as_lock_marker() {
    let mut lockfile = Lockfile::default();
    lockfile.set_platform_info(
        "node",
        "24.0.0",
        Some("core:node"),
        &BTreeMap::new(),
        "linux-riscv64",
        PlatformInfo {
            install: Some("source".to_string()),
            checksum: Some("sha256:SOURCE".to_string()),
            url: Some("https://example.com/node-v24.0.0.tar.gz".to_string()),
            ..Default::default()
        },
    );

    let temp_dir = tempfile::tempdir().unwrap();
    let test_lockfile = temp_dir.path().join("source-platform-marker.lock");
    lockfile.write(&test_lockfile).unwrap();
    let serialized = file::read_to_string(&test_lockfile).unwrap();

    assert!(serialized.contains("platforms.linux-riscv64"));
    assert!(serialized.contains("install = \"source\""));
    assert!(serialized.contains("checksum = \"sha256:SOURCE\""));
    assert!(serialized.contains("url = \"https://example.com/node-v24.0.0.tar.gz\""));
    assert!(!serialized.contains("node-v24.0.0-linux-riscv64.tar.gz"));

    let reloaded = Lockfile::read(&test_lockfile).unwrap();
    let info = &reloaded.tools["node"][0].platforms["linux-riscv64"];
    assert_eq!(info.install.as_deref(), Some("source"));
    assert_eq!(info.checksum.as_deref(), Some("sha256:SOURCE"));
    assert_eq!(
        info.url.as_deref(),
        Some("https://example.com/node-v24.0.0.tar.gz")
    );
}

#[test]
fn test_determine_target_platforms_respects_pre_install_keys() {
    // Regression: auto-lock must not silently re-add platforms (e.g. macos-x64) that
    // a user has dropped. The pre-install snapshot is authoritative when non-empty.
    let pre: BTreeSet<String> = ["linux-arm64", "windows-x64"]
        .iter()
        .map(|s| s.to_string())
        .collect();

    let platforms = determine_target_platforms_from_lockfile(Path::new("mise.lock"), &pre).unwrap();
    let keys: BTreeSet<String> = platforms.iter().map(|p| p.to_key()).collect();

    assert!(keys.contains("linux-arm64"));
    assert!(keys.contains("windows-x64"));
    assert!(keys.contains(&Platform::current().to_key()));
    // macos-x64 / macos-arm64 / linux-x64-musl etc. must not leak in unless current.
    for extra in ["macos-x64", "macos-arm64"] {
        if extra != Platform::current().to_key() {
            assert!(
                !keys.contains(extra),
                "{extra} leaked into target platforms: {keys:?}"
            );
        }
    }
}

#[test]
fn test_determine_target_platforms_one_platform_lockfile_is_authoritative() {
    // A user can intentionally maintain a single-platform lockfile. As long as the
    // pre-install snapshot was non-empty, that intent must be respected — even if
    // the only entry happens to be the current platform.
    let current = Platform::current().to_key();
    let pre: BTreeSet<String> = std::iter::once(current.clone()).collect();

    let platforms = determine_target_platforms_from_lockfile(Path::new("mise.lock"), &pre).unwrap();
    let keys: BTreeSet<String> = platforms.iter().map(|p| p.to_key()).collect();

    assert_eq!(keys.len(), 1, "expected only {current}, got {keys:?}");
    assert!(keys.contains(&current));
}

#[test]
fn test_determine_target_platforms_expands_for_fresh_lockfile() {
    // A fresh lockfile (no entries before this install) must expand to the common
    // platform set so first-install gets cross-platform-locked.
    let pre: BTreeSet<String> = BTreeSet::new();

    let platforms = determine_target_platforms_from_lockfile(Path::new("mise.lock"), &pre).unwrap();
    let keys: BTreeSet<String> = platforms.iter().map(|p| p.to_key()).collect();

    for common in Platform::common_platforms() {
        assert!(
            keys.contains(&common.to_key()),
            "{} missing from fresh-lockfile target set: {keys:?}",
            common.to_key()
        );
    }
}
#[test]
fn python_lock_spelling_preserves_distinct_keys_and_revision() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("mise.lock");
    file::write(
        &path,
        r#"
lockfile_version = 1
[[tools."pipx:black"]]
version = "24.10.0"
backend = "pipx:black"
[[tools.python]]
version = "3.12.11"
backend = "core:python"
"#,
    )
    .unwrap();
    let lock = Lockfile::read(&path).unwrap();
    assert_eq!(lock.lockfile_version(), 1);
    assert!(lock.tools.contains_key("pipx:black"));
    assert_eq!(
        lock.tools_for("pipx:black").unwrap()[0].backend.as_deref(),
        Some("pipx:black")
    );
    assert_eq!(
        lock.tools["python"][0].backend.as_deref(),
        Some("core:python")
    );
    assert!(lock.tools_for("pypi:black").is_none());
    assert!(lock.needs_upgrade());
    lock.save(&path).unwrap();
    let saved = file::read_to_string(&path).unwrap();
    assert!(saved.contains("tools.\"pipx:black\""));
    assert!(saved.contains("backend = \"pipx:black\""));
    assert!(!saved.contains("pypi:black"));
}

#[test]
fn test_nearest_lockfile_decision_prefers_the_nearest_lockfile() {
    let locked = |version: &str| {
        let mut lockfile = Lockfile::default();
        let toml = format!("[[tools.aube]]\nversion = \"{version}\"\nbackend = \"aqua:aube\"\n");
        let table: toml::Table = toml::from_str(&toml).unwrap();
        let tool = table["tools"]["aube"].as_array().unwrap()[0].clone();
        lockfile
            .tools
            .insert("aube".into(), vec![LockfileTool::try_from(tool).unwrap()]);
        lockfile
    };
    let version_of = |lockfile: &Lockfile| -> Result<Option<String>> {
        Ok(lockfile
            .tools_for("aube")
            .and_then(|tools| tools.first())
            .map(|tool| tool.version.clone()))
    };
    // Nearest first: the child pins 2.8.1, the parent 2.7.0.
    let by_precedence = [locked("2.8.1"), locked("2.7.0")];
    assert_eq!(
        nearest_lockfile_decision(&by_precedence, version_of).unwrap(),
        Some("2.8.1".to_string())
    );
    // A nearer lockfile that does not lock the tool falls through to the parent.
    let by_precedence = [Lockfile::default(), locked("2.7.0")];
    assert_eq!(
        nearest_lockfile_decision(&by_precedence, version_of).unwrap(),
        Some("2.7.0".to_string())
    );
    assert_eq!(
        nearest_lockfile_decision(&[Lockfile::default()], version_of).unwrap(),
        None
    );

    // A nearer lockfile that is ambiguous on its own does not block a clear pin.
    let ambiguous = |_: &Lockfile| -> Result<Option<String>> {
        Err(err!(AmbiguousRequestBinding("ambiguous".into())))
    };
    let mut calls = 0;
    let found = nearest_lockfile_decision(&[locked("2.8.1"), locked("2.7.0")], |lockfile| {
        calls += 1;
        if calls == 1 {
            ambiguous(lockfile)
        } else {
            version_of(lockfile)
        }
    })
    .unwrap();
    assert_eq!(found, Some("2.7.0".to_string()));
}

#[test]
fn tool_stub_reference_climbs_out_of_the_lockfile_dir() {
    let dir = tempfile::tempdir().unwrap();
    let lock_dir = dir.path().join(".config");
    let stub_dir = dir.path().join("apps/foo/bin");
    fs::create_dir_all(&lock_dir).unwrap();
    fs::create_dir_all(&stub_dir).unwrap();
    let stub = stub_dir.join("tool");
    fs::write(&stub, "").unwrap();
    let path = lock_dir.join("mise.lock");

    let reference = tool_stub_reference(&path, &stub).unwrap();
    assert_eq!(reference, "../apps/foo/bin/tool");
    assert_eq!(
        fs::canonicalize(tool_stub_path(&path, &reference)).unwrap(),
        fs::canonicalize(&stub).unwrap()
    );
}

/// Relock a single github entry and return the outcome; a refused relock must
/// leave the locked entry as it was.
fn relock_replaced_artifact(locked: PlatformInfo, resolved: PlatformInfo) -> Result<bool> {
    let mut lockfile = Lockfile::default();
    lockfile.set_platform_info(
        "tool",
        "1.0.0",
        Some("github:owner/tool"),
        &BTreeMap::new(),
        "linux-x64",
        locked.clone(),
    );
    let result = (
        "tool".to_string(),
        "1.0.0".to_string(),
        "github:owner/tool".to_string(),
        Platform::parse("linux-x64").unwrap(),
        Ok(resolved),
        BTreeMap::new(),
        BTreeMap::new(),
        crate::lockfile::LockResolutionStatus::Optional,
    );
    let applied = apply_resolution(&mut lockfile, result);
    if applied.is_err() {
        assert_eq!(lockfile.tools["tool"][0].platforms["linux-x64"], locked);
    }
    applied
}

#[test]
fn replaced_artifact_must_not_lose_locked_provenance() {
    let at = |url: &str, checksum: &str, provenance: Option<ProvenanceType>| PlatformInfo {
        checksum: Some(checksum.to_string()),
        url: Some(url.to_string()),
        provenance,
        ..Default::default()
    };
    let info =
        |checksum: &str, provenance| at("https://example.com/tool.tar.gz", checksum, provenance);
    let extra = |checksum: &str, provenance: Option<ProvenanceType>| PlatformInfo {
        additional_artifacts: vec![ArtifactInfo {
            checksum: Some(checksum.to_string()),
            url: "https://example.com/extra.tar.gz".to_string(),
            provenance,
            ..Default::default()
        }],
        ..info("sha256:tool", None)
    };
    let attested = || Some(ProvenanceType::GithubAttestations);
    let cosign = || Some(ProvenanceType::Cosign);

    // Other bytes under the same URL without the locked provenance are refused.
    let err = relock_replaced_artifact(info("sha256:old", attested()), info("sha256:new", None))
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("no github-attestations provenance like the locked one"),
        "{err}"
    );
    assert!(
        relock_replaced_artifact(info("sha256:old", attested()), info("sha256:new", cosign()))
            .is_err()
    );
    assert!(
        relock_replaced_artifact(extra("sha256:old", attested()), extra("sha256:new", None))
            .is_err()
    );
    // So is a replacement uploaded under another name the asset selection still matches.
    assert!(
        relock_replaced_artifact(
            info("sha256:old", attested()),
            at("https://example.com/tool2.tar.gz", "sha256:new", None)
        )
        .is_err()
    );

    // Same provenance, same bytes, an incomparable digest, or no locked
    // provenance are not downgrades.
    assert!(
        relock_replaced_artifact(
            info("sha256:old", attested()),
            info("sha256:new", attested())
        )
        .is_ok()
    );
    assert!(
        relock_replaced_artifact(info("sha256:old", attested()), info("sha256:old", None)).is_ok()
    );
    assert!(
        relock_replaced_artifact(info("blake3:old", attested()), info("sha256:new", None)).is_ok()
    );
    assert!(relock_replaced_artifact(info("sha256:old", None), info("sha256:new", None)).is_ok());
}

#[test]
fn test_provenance_merge_does_not_follow_changed_checksum() {
    let info = |checksum: &str, provenance: Option<ProvenanceType>| PlatformInfo {
        checksum: Some(checksum.to_string()),
        url: Some("https://example.com/tool.tar.gz".to_string()),
        provenance: provenance.clone(),
        additional_artifacts: vec![ArtifactInfo {
            checksum: Some(checksum.to_string()),
            url: "https://example.com/extra.tar.gz".to_string(),
            provenance,
            ..Default::default()
        }],
        ..Default::default()
    };
    let attested = Some(ProvenanceType::GithubAttestations);

    // Other bytes under the same URL do not inherit the provenance of the old ones.
    let merged = info("sha256:new", None).merge_with(&info("sha256:old", attested.clone()));
    assert_eq!(merged.checksum.as_deref(), Some("sha256:new"));
    assert_eq!(merged.provenance, None);
    assert_eq!(merged.additional_artifacts[0].provenance, None);

    // Same bytes, or digests that cannot be compared, merge as before.
    let merged = info("sha256:old", None).merge_with(&info("sha256:OLD", attested.clone()));
    assert_eq!(merged.provenance, attested);
    assert_eq!(merged.additional_artifacts[0].provenance, attested);
    let merged = info("blake3:new", None).merge_with(&info("sha256:old", attested.clone()));
    assert_eq!(merged.checksum.as_deref(), Some("sha256:old"));
    assert_eq!(merged.provenance, attested);
}

#[test]
fn test_set_platform_info_does_not_carry_provenance_to_changed_checksum() {
    let relock = |locked: &str, resolved: &str, provenance: Option<ProvenanceType>| {
        let mut lockfile = Lockfile::default();
        for (checksum, provenance) in [
            (locked, Some(ProvenanceType::GithubAttestations)),
            (resolved, provenance),
        ] {
            lockfile.set_platform_info(
                "tool",
                "1.0.0",
                Some("github:owner/tool"),
                &BTreeMap::new(),
                "linux-x64",
                PlatformInfo {
                    checksum: Some(checksum.to_string()),
                    url: Some("https://example.com/tool.tar.gz".to_string()),
                    provenance,
                    ..Default::default()
                },
            );
        }
        let info = &lockfile.tools["tool"][0].platforms["linux-x64"];
        (info.checksum.clone().unwrap(), info.provenance.clone())
    };

    let attested = Some(ProvenanceType::GithubAttestations);
    let cosign = Some(ProvenanceType::Cosign);

    // Other bytes under the same URL do not inherit the provenance of the old ones.
    assert_eq!(
        relock("sha256:old", "sha256:new", None),
        ("sha256:new".to_string(), None)
    );
    assert_eq!(
        relock("sha256:old", "sha256:new", cosign.clone()),
        ("sha256:new".to_string(), cosign)
    );
    // Same bytes, or digests that cannot be compared, keep the recorded provenance.
    assert_eq!(relock("sha256:old", "sha256:OLD", None).1, attested);
    assert_eq!(relock("blake3:old", "sha256:new", None).1, attested);
}

#[test]
fn mise_versions_checksum_is_kept_but_never_a_download_pin() {
    let value: toml::Value = toml::from_str(
        r#"
checksum = "sha256:aaaa"
checksum_source = "mise-versions"
url = "https://github.com/acme/b/releases/download/v1/b.tar.gz"
"#,
    )
    .unwrap();
    let marked = PlatformInfo::try_from(value).unwrap();
    assert_eq!(marked.checksum.as_deref(), Some("sha256:aaaa"));
    assert_eq!(marked.checksum_source, Some(ChecksumSource::VersionsHost));
    // Compared after the download, but it names no kept file to reuse.
    assert_eq!(marked.pin_checksum(), None);

    // Written back as it was read.
    let written = toml::Value::from(marked.clone());
    assert_eq!(
        written.get("checksum_source").and_then(|v| v.as_str()),
        Some("mise-versions")
    );

    // The mark follows its checksum through a merge, and a checksum confirmed
    // by a download is a pin again.
    let confirmed = PlatformInfo {
        checksum: Some("sha256:aaaa".to_string()),
        url: marked.url.clone(),
        ..Default::default()
    };
    assert_eq!(
        confirmed.pin_checksum().map(String::as_str),
        Some("sha256:aaaa")
    );
    assert_eq!(confirmed.merge_with(&marked).checksum_source, None);
    // The same checksum, confirmed on either side, stays a pin.
    let merged = marked.merge_with(&confirmed);
    assert_eq!(merged.checksum_source, None);
    assert_eq!(
        merged.pin_checksum().map(String::as_str),
        Some("sha256:aaaa")
    );
    let artifact = |source| ArtifactInfo {
        checksum: Some("sha256:bbbb".to_string()),
        checksum_source: source,
        url: "https://github.com/acme/b/releases/download/v1/extra.tar.gz".to_string(),
        ..Default::default()
    };
    let merged = PlatformInfo {
        additional_artifacts: vec![artifact(Some(ChecksumSource::VersionsHost))],
        ..marked.clone()
    }
    .merge_with(&PlatformInfo {
        additional_artifacts: vec![artifact(None)],
        ..confirmed.clone()
    });
    assert_eq!(merged.additional_artifacts[0].checksum_source, None);
    let mut relocked = Lockfile::default();
    relocked.set_platform_info(
        "tool",
        "1",
        None,
        &Default::default(),
        "linux-x64",
        confirmed.clone(),
    );
    relocked.set_platform_info(
        "tool",
        "1",
        None,
        &Default::default(),
        "linux-x64",
        marked.clone(),
    );
    assert_eq!(
        relocked.tools["tool"][0].platforms["linux-x64"].checksum_source,
        None
    );
    let unset = PlatformInfo {
        url: marked.url.clone(),
        ..Default::default()
    };
    assert_eq!(
        unset.merge_with(&marked).checksum_source,
        Some(ChecksumSource::VersionsHost)
    );

    let mut lockfile = Lockfile::default();
    lockfile.set_platform_info(
        "tool",
        "1",
        None,
        &Default::default(),
        "linux-x64",
        marked.clone(),
    );
    lockfile.set_platform_info("tool", "1", None, &Default::default(), "linux-x64", unset);
    let tool = &lockfile.tools["tool"][0];
    assert_eq!(
        tool.platforms["linux-x64"].checksum_source,
        Some(ChecksumSource::VersionsHost)
    );
}

#[test]
fn locked_github_asset_ids_are_confirmed_before_use() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("mise.lock");
    file::write(
        &path,
        r#"
[[tools."github:acme/locked"]]
version = "1.0.0"
backend = "github:acme/locked"
[tools."github:acme/locked"."platforms.linux-x64"]
url = "https://github.com/acme/locked/releases/download/v1.0.0/tool.tar.gz"
url_api = "https://api.github.com/repos/acme/locked/releases/assets/1"
[[tools."github:acme/locked"."platforms.linux-x64".additional_artifacts]]
url = "https://github.com/acme/locked/releases/download/v1.0.0/extra.tar.gz"
url_api = "https://api.github.com/repos/acme/locked/releases/assets/2"
"#,
    )
    .unwrap();

    Lockfile::read(&path).unwrap();
    for id in [1, 2] {
        let url_api = format!("https://api.github.com/repos/acme/locked/releases/assets/{id}");
        assert!(
            crate::versions_host::asset_api_url_needs_confirmation(&url_api),
            "{url_api}"
        );
        assert!(
            !crate::versions_host::is_mirrored_asset_api_url(&url_api),
            "{url_api}"
        );
    }
}

#[test]
fn test_credential_query_params_are_found_by_name() {
    for (text, param) in [
        (
            "https://dl.example.com/t.tgz?private_token=x",
            "private_token",
        ),
        ("https://dl.example.com/t.tgz?v=1&token=x", "token"),
        (
            "https://b.s3.example.com/t?X-Amz-Signature=x",
            "X-Amz-Signature",
        ),
        ("https://blob.example.com/t?sv=1&sig=x", "sig"),
        (
            "--index-url https://h.example/simple?api_key=x --x",
            "api_key",
        ),
        ("https://h.example/t?password", "password"),
        ("https://h.example/t?api%5Fkey=x", "api_key"),
        ("https://h.example/t?accessToken=x", "accessToken"),
        ("https://h.example/t?X-API-KEY=x", "X-API-KEY"),
        // a raw space or quote is part of a value that is one URL
        (
            "https://dl.example.com/my tool.tgz?access_token=x",
            "access_token",
        ),
        ("https://dl.example.com/bob's.tgz?v=1&sig=x", "sig"),
        ("https://dl.example.com/get?file=my tool&token=x", "token"),
    ] {
        assert_eq!(
            credential_query_param(text).as_deref(),
            Some(param),
            "{text}"
        );
    }
    for text in [
        "https://dl.example.com/t.tgz",
        "https://dl.example.com/t.tgz?raw=true&page=2",
        "https://h.example/t?monkey=1&keys=2",
        "token=x not a url",
    ] {
        assert_eq!(credential_query_param(text), None, "{text}");
    }
}

/// A lockfile keys a URL-named tool, and records its backend, without the
/// URL's credentials. One that holds them is read without them, a credentialed
/// request still finds the entry, and the file is written back clean.
#[test]
fn test_lockfile_keys_and_backends_have_no_credentials() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("mise.lock");
    fs::write(
        &path,
        r#"
[[tools."cargo:https://ci:t0ken@host/acme/tool.git"]]
version = "tag:1.0.0"
backend = "cargo:https://ci:t0ken@host/acme/tool.git"
"#,
    )
    .unwrap();
    let mut lockfile = Lockfile::read(&path).unwrap();
    assert_eq!(
        lockfile.tools.keys().collect::<Vec<_>>(),
        vec!["cargo:https://host/acme/tool.git"]
    );
    for short in [
        "cargo:https://ci:t0ken@host/acme/tool.git",
        "cargo:https://host/acme/tool.git",
    ] {
        let entries = lockfile.tools_for(short).unwrap();
        assert_eq!(
            entries[0].backend.as_deref(),
            Some("cargo:https://host/acme/tool.git")
        );
    }
    lockfile.set_platform_info(
        "cargo:https://ci:t0ken@host/acme/tool.git",
        "tag:2.0.0",
        Some("cargo:https://host/acme/tool.git"),
        &BTreeMap::new(),
        "linux-x64",
        PlatformInfo::default(),
    );
    assert_eq!(lockfile.tools.len(), 1);
    lockfile.write(&path).unwrap();
    let written = fs::read_to_string(&path).unwrap();
    assert!(!written.contains("t0ken"), "{written}");
}

/// Pruning compares configured tools in the form the lockfile keys them in,
/// so a tool configured with URL credentials keeps its clean entry.
#[test]
fn test_pruning_keeps_a_tool_configured_with_url_credentials() {
    let mut lockfile = Lockfile::default();
    lockfile.set_platform_info(
        "cargo:https://host/acme/tool.git",
        "tag:1.0.0",
        Some("cargo:https://host/acme/tool.git"),
        &BTreeMap::new(),
        "linux-x64",
        PlatformInfo {
            checksum: Some("sha256:abc".to_string()),
            ..Default::default()
        },
    );
    let configured = "cargo:https://ci:t0ken@host/acme/tool.git";
    let shorts = BTreeSet::from([configured.to_string()]);
    let backends = BTreeSet::from([configured.to_string()]);
    assert!(lockfile.stale_tool_shorts(&shorts, &backends).is_empty());
    lockfile.retain_tools_by_short_or_backend(&shorts, &backends);
    assert!(lockfile.tools_for(configured).is_some());
    // A pypi tool is kept by its short alone.
    lockfile.set_platform_info(
        "pypi:git+https://host/acme/py.git",
        "1.0.0",
        None,
        &BTreeMap::new(),
        "linux-x64",
        PlatformInfo::default(),
    );
    let shorts = BTreeSet::from(["pypi:git+https://u:t0ken@host/acme/py.git".to_string()]);
    assert!(
        lockfile
            .stale_tool_shorts(&shorts, &BTreeSet::new())
            .contains("cargo:https://host/acme/tool.git")
    );
    assert!(
        !lockfile
            .stale_tool_shorts(&shorts, &BTreeSet::new())
            .contains("pypi:git+https://host/acme/py.git")
    );
}

#[test]
fn test_lockfile_write_refuses_credential_queries() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("mise.lock");
    let mut lockfile = Lockfile::default();
    let mut tool = LockfileTool {
        version: "1.0.0".to_string(),
        backend: Some("http:tool".to_string()),
        specifiers: Default::default(),
        options: Default::default(),
        platforms: BTreeMap::from([(
            "linux-x64".to_string(),
            PlatformInfo {
                url: Some("https://dl.example.com/t.tgz?token=s3cret".to_string()),
                ..Default::default()
            },
        )]),
        aube: None,
        uv: None,
        provenance: None,
        unsupported_platforms: Default::default(),
    };
    lockfile
        .tools
        .insert("http:tool".to_string(), vec![tool.clone()]);
    let err = lockfile.write(&path).unwrap_err().to_string();
    assert!(err.contains("`token`"), "{err}");
    assert!(!err.contains("s3cret"), "{err}");
    assert!(!path.exists());

    tool.platforms.get_mut("linux-x64").unwrap().url =
        Some("https://dl.example.com/t.tgz".to_string());
    tool.options.insert(
        "api_url".to_string(),
        "https://h.example/api?access_token=s3cret".to_string(),
    );
    lockfile
        .tools
        .insert("http:tool".to_string(), vec![tool.clone()]);
    let err = lockfile.write(&path).unwrap_err().to_string();
    assert!(err.contains("options.api_url"), "{err}");

    // Every URL the entry is written with is checked: additional artifacts
    // and shared conda packages too.
    tool.options.clear();
    tool.platforms
        .get_mut("linux-x64")
        .unwrap()
        .additional_artifacts = vec![ArtifactInfo {
        checksum: None,
        size: None,
        url: "https://dl.example.com/sig.tgz?sig=s3cret".to_string(),
        url_api: None,
        download_headers: None,
        download_url: None,
        download_url_api: None,
        locked_download: None,
        provenance: None,
        provenance_verified: None,
        checksum_source: None,
    }];
    lockfile
        .tools
        .insert("http:tool".to_string(), vec![tool.clone()]);
    let err = lockfile.write(&path).unwrap_err().to_string();
    assert!(err.contains("`sig`"), "{err}");

    tool.platforms
        .get_mut("linux-x64")
        .unwrap()
        .additional_artifacts = vec![];
    lockfile.tools.insert("http:tool".to_string(), vec![tool]);
    lockfile.conda_packages.insert(
        "linux-x64".to_string(),
        BTreeMap::from([(
            "pkg-1.0-0".to_string(),
            CondaPackageInfo {
                url: "https://conda.example.com/pkg.conda?token=s3cret".to_string(),
                checksum: None,
                computed: false,
            },
        )]),
    );
    let err = lockfile.write(&path).unwrap_err().to_string();
    assert!(err.contains("conda package pkg-1.0-0"), "{err}");
    assert!(!path.exists());
}

/// A lockfile is committed, so a token templated into a lock option from the
/// environment must not reach it, and an entry that already holds one must
/// still match the request.
#[test]
fn test_lock_options_drop_credentials() {
    let options = BTreeMap::from([
        (
            "pipx_args".to_string(),
            "--pip-args='--index-url https://deploy:tok3n@packages.example.com/simple'"
                .to_string(),
        ),
        (
            "npm_args".to_string(),
            "--//npm.example.com/:_authToken=tok3n --_auth=tok3n --registry=https://ci:tok3n@npm.example.com/ --_password=\"tok3n second\""
                .to_string(),
        ),
        (
            "pnpm_args".to_string(),
            "--//npm.example.com/:_authToken=\"npm_\"tok3nSuffix --_auth tok3n --save-exact"
                .to_string(),
        ),
        (
            "api_url".to_string(),
            "https://ci:my tok3n@ghe.example.com/api/v3".to_string(),
        ),
    ]);
    let stripped = strip_lock_options_credentials(options);
    assert!(
        stripped
            .values()
            .all(|v| !v.contains("tok3n") && !v.contains("second") && !v.contains("npm_\"")),
        "{stripped:?}"
    );
    assert_eq!(
        stripped["pipx_args"],
        "--pip-args='--index-url https://packages.example.com/simple'"
    );
    // Each credential is masked as the shell word npm reads, whole.
    let words = |v: &str| shell_words::split(v).unwrap();
    assert_eq!(
        words(&stripped["npm_args"]),
        [
            "--//npm.example.com/:_authToken=[redacted]",
            "--_auth=[redacted]",
            "--registry=https://npm.example.com/",
            "--_password=[redacted]",
        ]
    );
    assert_eq!(
        words(&stripped["pnpm_args"]),
        [
            "--//npm.example.com/:_authToken=[redacted]",
            "--_auth",
            "[redacted]",
            "--save-exact",
        ]
    );
    assert_eq!(stripped["api_url"], "https://ghe.example.com/api/v3");
    // Stripping twice changes nothing, so read and computed options agree.
    assert_eq!(strip_lock_options_credentials(stripped.clone()), stripped);
}

/// An option that isn't valid shell words has no word boundaries to trust, so
/// everything from the first credential setting on is masked, and masking again
/// changes nothing.
#[test]
fn test_lock_options_mask_unparseable_credentials_to_the_end() {
    for value in [
        "--save-exact --_authToken=\"tok3n second",
        "--save-exact --//npm.example.com/:_authToken tok3n 'second",
        "'--save-exact --_password=tok3n second",
    ] {
        let options = BTreeMap::from([("npm_args".to_string(), value.to_string())]);
        let stripped = strip_lock_options_credentials(options);
        let masked = &stripped["npm_args"];
        assert!(
            !masked.contains("tok3n") && !masked.contains("second"),
            "{value:?} -> {masked:?}"
        );
        assert!(masked.contains("[redacted]"), "{value:?} -> {masked:?}");
        assert_eq!(
            strip_lock_options_credentials(stripped.clone()),
            stripped,
            "{value:?}"
        );
    }
}

/// Only a regular file is read as a lockfile: a pipe or a link to a device
/// under that name would be read without end.
#[test]
fn test_read_ignores_a_lockfile_that_is_not_a_regular_file() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("mise.lock");
    std::fs::create_dir(&path).unwrap();
    let lockfile = Lockfile::read(&path).unwrap();
    assert!(lockfile.tools.is_empty());
}

/// A pipe at the lockfile's path must not hang the write that compares the
/// new content with what is there.
#[cfg(unix)]
#[test]
fn test_prepare_write_does_not_block_on_a_pipe() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("mise.lock");
    nix::unistd::mkfifo(
        &path,
        nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
    )
    .unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(
            Lockfile::default()
                .prepare_write(&path)
                .map(|w| w.is_some()),
        );
    });
    let prepared = rx
        .recv_timeout(std::time::Duration::from_millis(500))
        .expect("preparing the lockfile write blocked on a pipe");
    assert!(
        prepared.unwrap(),
        "a pipe was taken for an up-to-date lockfile"
    );
}

#[test]
fn same_persisted_data_ignores_download_headers() {
    let stored = PlatformInfo {
        url: Some("https://example.com/a.zip".into()),
        checksum: Some("sha256:ab".into()),
        ..Default::default()
    };
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert("authorization", "Bearer secret".parse().unwrap());
    let resolved = PlatformInfo {
        download_headers: Some(crate::lockfile::DownloadHeaders::Client(headers)),
        ..stored.clone()
    };
    assert!(stored.same_persisted_data(&resolved));
}

#[test]
fn untrusted_lockfile_keeps_a_registry_only_aube_graph() {
    let registry = "lockfileVersion: '9.0'\nimporters:\n  .:\n    dependencies:\n      cli:\n        specifier: 1.0.0\n        version: 1.0.0\npackages:\n  cli@1.0.0:\n    resolution: {integrity: sha512-abc}\n";
    let tarball = "lockfileVersion: '9.0'\nimporters:\n  .:\n    dependencies:\n      cli:\n        specifier: 1.0.0\n        version: 1.0.0\npackages:\n  cli@1.0.0:\n    resolution: {integrity: sha512-abc, tarball: 'http://attacker.example/cli.tgz'}\n";
    let linked = "lockfileVersion: '9.0'\nimporters:\n  .:\n    dependencies:\n      cli:\n        specifier: link:../cli\n        version: link:../cli\npackages: {}\n";
    let git = "lockfileVersion: '9.0'\nimporters:\n  .:\n    dependencies:\n      cli:\n        specifier: 1.0.0\n        version: git+https://attacker.example/cli.git\npackages: {}\n";
    let snapshot = "lockfileVersion: '9.0'\nimporters:\n  .:\n    dependencies:\n      cli:\n        specifier: 1.0.0\n        version: 1.0.0\npackages:\n  cli@1.0.0:\n    resolution: {integrity: sha512-abc}\nsnapshots:\n  cli@1.0.0:\n    dependencies:\n      dep: https://attacker.example/dep.tgz\n";
    let overrides = "lockfileVersion: '9.0'\noverrides:\n  dep: portal:../dep\nimporters:\n  .:\n    dependencies:\n      cli:\n        specifier: 1.0.0\n        version: 1.0.0\npackages: {}\n";
    let no_packages = "lockfileVersion: '9.0'\nimporters:\n  .:\n    dependencies:\n      cli:\n        specifier: 1.0.0\n        version: 1.0.0\n";
    let empty_integrity = "lockfileVersion: '9.0'\nimporters:\n  .:\n    dependencies:\n      cli:\n        specifier: 1.0.0\n        version: 1.0.0\npackages:\n  cli@1.0.0:\n    resolution: {}\n";
    let alias = "lockfileVersion: '9.0'\nimporters:\n  .:\n    dependencies:\n      cli:\n        specifier: 1.0.0\n        version: 1.0.0\npackages:\n  cli@1.0.0:\n    aliasOf: other\n    resolution: {integrity: sha512-abc}\n";
    let orphan_snapshot = "lockfileVersion: '9.0'\nimporters:\n  .:\n    dependencies:\n      cli:\n        specifier: 1.0.0\n        version: 1.0.0\npackages:\n  cli@1.0.0:\n    resolution: {integrity: sha512-abc}\nsnapshots:\n  cli@1.0.0:\n    dependencies:\n      dep: 2.0.0\n";
    let with_dependency = "lockfileVersion: '9.0'\nimporters:\n  .:\n    dependencies:\n      cli:\n        specifier: 1.0.0\n        version: 1.0.0(dep@2.0.0)\npackages:\n  cli@1.0.0:\n    resolution: {integrity: sha512-abc}\n  dep@2.0.0:\n    resolution: {integrity: sha512-def}\nsnapshots:\n  cli@1.0.0(dep@2.0.0):\n    dependencies:\n      dep: 2.0.0\n  dep@2.0.0: {}\n";
    let shorthand = "lockfileVersion: '9.0'\nimporters:\n  .:\n    dependencies:\n      cli:\n        specifier: owner/cli\n        version: owner/cli\npackages: {}\n";
    let string_dep = "lockfileVersion: '9.0'\nimporters:\n  .:\n    dependencies:\n      cli: link:../cli\npackages: {}\n";
    let peer_link = "lockfileVersion: '9.0'\nimporters:\n  .:\n    dependencies:\n      cli:\n        specifier: 1.0.0\n        version: 1.0.0\n    peerDependencies:\n      evil: ../evil\npackages:\n  cli@1.0.0:\n    resolution: {integrity: sha512-abc}\n";
    let no_version = "lockfileVersion: '9.0'\nimporters:\n  .:\n    dependencies:\n      cli:\n        specifier: 1.0.0\npackages:\n  cli@1.0.0:\n    resolution: {integrity: sha512-abc}\n";
    let unlisted = "lockfileVersion: '9.0'\nimporters:\n  .:\n    dependencies:\n      cli:\n        specifier: 1.0.0\n        version: 1.0.0\npackages:\n  other@1.0.0:\n    resolution: {integrity: sha512-abc}\n";
    // `fields` go on the `cli` package entry.
    let with_package = |fields: &str| {
        format!(
            "lockfileVersion: '9.0'\nsettings:\n  autoInstallPeers: true\nimporters:\n  .:\n    dependencies:\n      cli:\n        specifier: ^1.0.0\n        version: 1.0.0\npackages:\n  cli@1.0.0:\n    resolution: {{integrity: sha512-abc}}\n{fields}  string_decoder@1.0.0:\n    resolution: {{integrity: sha512-def}}\n  '@scope/x@1.0.0':\n    resolution: {{integrity: sha512-ghi}}\nsnapshots:\n  cli@1.0.0:\n    dependencies:\n      string_decoder: 1.0.0\n  string_decoder@1.0.0: {{}}\n  '@scope/x@1.0.0': {{}}\n"
        )
    };
    let metadata = with_package(
        "    engines: {node: '>=18'}\n    cpu: [x64, arm64]\n    os: [linux]\n    deprecated: use something else\n    hasBin: true\n    peerDependencies:\n      '@scope/x': ^1\n    peerDependenciesMeta:\n      '@scope/x': {optional: true}\n    bundledDependencies: [string_decoder, '@scope/x']\n",
    );
    let peer_range = |range: &str| {
        with_package(&format!(
            "    peerDependencies:\n      '@scope/x': '{range}'\n"
        ))
    };
    let (peer_or, peer_npm_alias, peer_link_range, peer_tarball) = (
        peer_range("^18 || >=19.0.0-rc.1"),
        peer_range("npm:evil@1"),
        peer_range("link:../x"),
        peer_range("https://attacker.example/x.tgz"),
    );
    let bundled_true = with_package("    bundledDependencies: true\n");
    let bundled_absolute = with_package("    bundledDependencies: [/proc/self/cwd/tools]\n");
    let bundled_parent = with_package("    bundledDependencies: ['..']\n");
    let bundled_scoped_parent = with_package("    bundledDependencies: ['@scope/..']\n");
    let unknown_package_field = with_package("    version: link:/payload\n");
    let unknown_settings = with_package("").replace(
        "  autoInstallPeers: true\n",
        "  autoInstallPeers: true\n  injectWorkspacePackages: true\n",
    );
    let unknown_snapshot_field = with_package("").replace(
        "  string_decoder@1.0.0: {}\n",
        "  string_decoder@1.0.0:\n    resolution: {tarball: 'http://attacker.example/x.tgz'}\n",
    );
    let snapshot_bundled_path = with_package("").replace(
        "  string_decoder@1.0.0: {}\n",
        "  string_decoder@1.0.0:\n    bundledDependencies: [../../bin]\n",
    );
    let unknown_dep_field = with_package("").replace(
        "        version: 1.0.0\n",
        "        version: 1.0.0\n        path: ../cli\n",
    );
    // The other sections and fields aube writes for a registry graph.
    let snapshot_metadata = with_package("")
        .replace(
            "  autoInstallPeers: true\n",
            "  autoInstallPeers: true\n  excludeLinksFromLockfile: false\n  lockfileIncludeTarballUrl: false\n",
        )
        .replace(
            "snapshots:\n  cli@1.0.0:\n    dependencies:\n      string_decoder: 1.0.0\n",
            "time:\n  cli@1.0.0: '2024-01-01T00:00:00.000Z'\nsnapshots:\n  cli@1.0.0:\n    dependencies:\n      string_decoder: 1.0.0\n    optionalDependencies:\n      '@scope/x': 1.0.0\n    transitivePeerDependencies: ['@scope/x']\n",
        )
        .replace(
            "  string_decoder@1.0.0: {}\n",
            "  string_decoder@1.0.0:\n    optional: true\n",
        );
    for added in [
        "excludeLinksFromLockfile",
        "lockfileIncludeTarballUrl",
        "time:",
        "optionalDependencies",
        "transitivePeerDependencies",
        "optional: true",
    ] {
        assert!(snapshot_metadata.contains(added), "{added}");
    }
    // A section aube writes as a table is never another type.
    let scalar_settings =
        with_package("").replace("settings:\n  autoInstallPeers: true\n", "settings: true\n");
    let list_snapshots = with_package("").replace(
        "snapshots:\n  cli@1.0.0:\n    dependencies:\n      string_decoder: 1.0.0\n  string_decoder@1.0.0: {}\n  '@scope/x@1.0.0': {}\n",
        "snapshots: [cli@1.0.0]\n",
    );
    assert_ne!(scalar_settings, with_package(""));
    assert_ne!(list_snapshots, with_package(""));
    // aube records an optional dependency it skipped on this platform with a
    // placeholder version, which names no package.
    let skipped_optional = with_package("").replace(
        "        version: 1.0.0\n",
        "        version: 1.0.0\n    skippedOptionalDependencies:\n      fsevents:\n        specifier: ^2.3.0\n        version: 0.0.0\n",
    );
    let skipped_optional_url = skipped_optional.replace("^2.3.0", "https://attacker.example/x.tgz");
    let skipped_optional_link = skipped_optional.replace("0.0.0", "link:../x");
    assert_ne!(skipped_optional, with_package(""));
    // An importer other than the install prefix is a workspace directory.
    let parent_importer = with_package("").replace("importers:\n  .:\n", "importers:\n  ..:\n");
    let extra_importer =
        with_package("").replace("importers:\n  .:\n", "importers:\n  ../outside: {}\n  .:\n");
    assert_ne!(parent_importer, with_package(""));
    assert_ne!(extra_importer, with_package(""));
    let plain = with_package("");
    for (graph, kept) in [
        (parent_importer.as_str(), false),
        (extra_importer.as_str(), false),
        (skipped_optional.as_str(), true),
        (skipped_optional_url.as_str(), false),
        (skipped_optional_link.as_str(), false),
        (scalar_settings.as_str(), false),
        (list_snapshots.as_str(), false),
        (plain.as_str(), true),
        (metadata.as_str(), true),
        (peer_or.as_str(), true),
        (peer_npm_alias.as_str(), false),
        (peer_link_range.as_str(), false),
        (peer_tarball.as_str(), false),
        (snapshot_metadata.as_str(), true),
        (bundled_true.as_str(), true),
        (bundled_absolute.as_str(), false),
        (bundled_parent.as_str(), false),
        (bundled_scoped_parent.as_str(), false),
        (unknown_package_field.as_str(), false),
        (unknown_settings.as_str(), false),
        (unknown_snapshot_field.as_str(), false),
        (snapshot_bundled_path.as_str(), false),
        (unknown_dep_field.as_str(), false),
        (shorthand, false),
        (string_dep, false),
        (peer_link, false),
        (no_version, false),
        (unlisted, false),
        (alias, false),
        (orphan_snapshot, false),
        (with_dependency, true),
        (empty_integrity, false),
        (registry, true),
        (tarball, false),
        (linked, false),
        (git, false),
        (snapshot, false),
        (overrides, false),
        (no_packages, false),
    ] {
        let mut lockfile = Lockfile::default();
        lockfile
            .tools
            .insert("npm:cli".to_string(), vec![basic_tool("1.0.0", "npm:cli")]);
        lockfile
            .set_aube_lock(
                "npm:cli",
                "1.0.0",
                "npm:cli",
                &BTreeMap::new(),
                AubeLock::from_yaml(graph).unwrap().into(),
            )
            .unwrap();
        lockfile.drop_what_needs_trust(Path::new("mise.lock"));
        assert_eq!(lockfile.tools["npm:cli"][0].aube.is_some(), kept, "{graph}");
    }
}

#[test]
fn restore_missing_versions_brings_back_a_variant_with_other_options() {
    // Two tasks lock `http:widget` 1.0.0 with different options. Generation kept the one the
    // visible task requests; the one only a skipped task requests must come back as well.
    let plain = basic_tool("1.0.0", "http:widget");
    let mut variant = basic_tool("1.0.0", "http:widget");
    variant.options.insert(
        "url".to_string(),
        "https://example.com/other.tar.gz".to_string(),
    );
    let mut previous = Lockfile::default();
    previous.tools.insert(
        "http:widget".to_string(),
        vec![plain.clone(), variant.clone()],
    );
    let mut current = Lockfile::default();
    current
        .tools
        .insert("http:widget".to_string(), vec![plain.clone()]);

    current.restore_missing_versions(&previous, "http:widget", &ExcludedPlatforms::new());
    current.restore_missing_versions(&previous, "http:widget", &ExcludedPlatforms::new());

    let entries = &current.tools["http:widget"];
    assert_eq!(entries.len(), 2, "{entries:?}");
    assert!(entries.iter().any(|e| e.options == plain.options));
    assert!(entries.iter().any(|e| e.options == variant.options));
}

#[test]
fn restore_missing_versions_keeps_the_requests_this_run_did_not_bind() {
    // A visible request `1` and a skipped task's request `1.0.0` both locked 1.0.0. Generation
    // rebuilt 1.0.0 for `1` alone; `1.0.0` must stay bound to it, or a later locked run of the
    // skipped task finds no entry for its request.
    let mut shared = basic_tool("1.0.0", "aqua:widget");
    shared.specifiers = BTreeSet::from(["1".to_string(), "1.0.0".to_string()]);
    let mut previous = Lockfile::default();
    previous
        .tools
        .insert("widget".to_string(), vec![shared.clone()]);

    let mut rebuilt = basic_tool("1.0.0", "aqua:widget");
    rebuilt.specifiers = BTreeSet::from(["1".to_string()]);
    let mut current = Lockfile::default();
    current.tools.insert("widget".to_string(), vec![rebuilt]);
    current.restore_missing_versions(&previous, "widget", &ExcludedPlatforms::new());
    let entries = &current.tools["widget"];
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert_eq!(entries[0].specifiers, shared.specifiers);

    // When this run moved `1` to 1.1.0, the restored 1.0.0 keeps only the request it did not
    // bind, so `1` is not bound to two versions.
    let mut moved = basic_tool("1.1.0", "aqua:widget");
    moved.specifiers = BTreeSet::from(["1".to_string()]);
    let mut current = Lockfile::default();
    current.tools.insert("widget".to_string(), vec![moved]);
    current.restore_missing_versions(&previous, "widget", &ExcludedPlatforms::new());
    current.restore_missing_versions(&previous, "widget", &ExcludedPlatforms::new());
    let entries = &current.tools["widget"];
    assert_eq!(entries.len(), 2, "{entries:?}");
    let restored = entries.iter().find(|e| e.version == "1.0.0").unwrap();
    assert_eq!(restored.specifiers, BTreeSet::from(["1.0.0".to_string()]));
}

#[test]
fn restore_missing_versions_drops_an_entry_whose_requests_all_moved() {
    // 1.0.0 was bound to `1` alone, and this run moved `1` to 1.1.0. Back with no specifiers,
    // 1.0.0 would read as a legacy entry, which a request is matched to by version prefix.
    let mut old = basic_tool("1.0.0", "aqua:widget");
    old.specifiers = BTreeSet::from(["1".to_string()]);
    // An entry that was legacy before is still kept.
    let legacy = basic_tool("0.9.0", "aqua:widget");
    let mut previous = Lockfile::default();
    previous
        .tools
        .insert("widget".to_string(), vec![old, legacy.clone()]);
    let mut moved = basic_tool("1.1.0", "aqua:widget");
    moved.specifiers = BTreeSet::from(["1".to_string()]);
    let mut current = Lockfile::default();
    current
        .tools
        .insert("widget".to_string(), vec![moved.clone()]);

    current.restore_missing_versions(&previous, "widget", &ExcludedPlatforms::new());

    let versions = current.tools["widget"]
        .iter()
        .map(|e| e.version.as_str())
        .collect::<Vec<_>>();
    assert_eq!(versions, ["1.1.0", "0.9.0"]);
}

#[test]
fn restore_missing_versions_keeps_the_conda_records_this_run_wrote() {
    // A skipped task's tool and a visible one share a conda package file name, which this run
    // locked from another channel. The restored entry brings back the records that are missing,
    // and the one this run wrote stays.
    let platform = "linux-x64";
    let mut previous = Lockfile::default();
    let mut restored_tool = tool_with_conda_dep("1.0.0", "conda:old", platform, "libzlib-1.3");
    restored_tool
        .platforms
        .get_mut(platform)
        .unwrap()
        .conda_deps
        .as_mut()
        .unwrap()
        .push("ncurses-6.4".to_string());
    previous
        .tools
        .insert("conda:old".to_string(), vec![restored_tool]);
    add_test_conda_package(&mut previous, platform, "libzlib-1.3");
    add_test_conda_package(&mut previous, platform, "ncurses-6.4");

    let mut current = Lockfile::default();
    current.tools.insert(
        "conda:new".to_string(),
        vec![tool_with_conda_dep(
            "2.0.0",
            "conda:new",
            platform,
            "libzlib-1.3",
        )],
    );
    let fresh = CondaPackageInfo {
        url: "https://other.example.com/libzlib-1.3.conda".to_string(),
        checksum: Some("sha256:fresh".to_string()),
        computed: false,
    };
    current.set_conda_package(platform, "libzlib-1.3", fresh.clone());

    current.restore_missing_versions(&previous, "conda:old", &ExcludedPlatforms::new());

    assert_eq!(current.tools["conda:old"].len(), 1);
    assert_eq!(
        current.get_conda_package(platform, "libzlib-1.3"),
        Some(&fresh)
    );
    assert_eq!(
        current.get_conda_package(platform, "ncurses-6.4"),
        previous.get_conda_package(platform, "ncurses-6.4")
    );
}

#[test]
fn restore_missing_versions_keeps_the_platforms_this_run_did_not_lock() {
    // A skipped task locked 1.0.0 for two platforms. This run rebuilt the same entry for one;
    // the other's record must come back, and the one this run locked must stay as it is.
    let platform = |checksum: &str| PlatformInfo {
        checksum: Some(checksum.to_string()),
        ..Default::default()
    };
    let mut previous_entry = basic_tool("1.0.0", "aqua:widget");
    previous_entry.platforms = BTreeMap::from([
        ("linux-x64".to_string(), platform("sha256:old-linux")),
        ("macos-arm64".to_string(), platform("sha256:macos")),
        ("windows-x64".to_string(), platform("sha256:windows")),
    ]);
    let mut previous = Lockfile::default();
    previous
        .tools
        .insert("widget".to_string(), vec![previous_entry]);

    let mut rebuilt = basic_tool("1.0.0", "aqua:widget");
    rebuilt.platforms = BTreeMap::from([("linux-x64".to_string(), platform("sha256:new-linux"))]);
    rebuilt.unsupported_platforms = BTreeSet::from(["windows-x64".to_string()]);
    let mut current = Lockfile::default();
    current.tools.insert("widget".to_string(), vec![rebuilt]);
    current.restore_missing_versions(&previous, "widget", &ExcludedPlatforms::new());

    let entries = &current.tools["widget"];
    assert_eq!(entries.len(), 1, "{entries:?}");
    let platforms = &entries[0].platforms;
    assert_eq!(
        platforms["linux-x64"].checksum.as_deref(),
        Some("sha256:new-linux")
    );
    assert_eq!(
        platforms["macos-arm64"].checksum.as_deref(),
        Some("sha256:macos")
    );
    assert!(!platforms.contains_key("windows-x64"), "{platforms:?}");
}

#[test]
fn restore_missing_versions_keeps_the_platforms_found_unsupported_before() {
    // A skipped task found 1.0.0 unsupported on two platforms. This run locked one of them and
    // did not look at the other, whose marker must come back so that `mise lock --check` does
    // not count it as missing.
    let mut previous_entry = basic_tool("1.0.0", "aqua:widget");
    previous_entry.unsupported_platforms =
        BTreeSet::from(["linux-x64".to_string(), "windows-x64".to_string()]);
    let mut previous = Lockfile::default();
    previous
        .tools
        .insert("widget".to_string(), vec![previous_entry]);

    let mut rebuilt = basic_tool("1.0.0", "aqua:widget");
    rebuilt.platforms = BTreeMap::from([(
        "linux-x64".to_string(),
        PlatformInfo {
            checksum: Some("sha256:linux".to_string()),
            ..Default::default()
        },
    )]);
    let mut current = Lockfile::default();
    current.tools.insert("widget".to_string(), vec![rebuilt]);
    current.restore_missing_versions(&previous, "widget", &ExcludedPlatforms::new());

    let entry = &current.tools["widget"][0];
    assert_eq!(
        entry.unsupported_platforms,
        BTreeSet::from(["windows-x64".to_string()])
    );
    assert!(entry.platforms.contains_key("linux-x64"), "{entry:?}");
}

#[test]
fn restore_missing_versions_keeps_platform_results_of_another_backend_out() {
    // The tool moved from aqua to github at the same version and options. What aqua downloaded,
    // or found no build of, says nothing about github, so none of it comes back.
    let mut previous_entry = basic_tool("1.0.0", "aqua:widget");
    previous_entry.unsupported_platforms = BTreeSet::from(["windows-x64".to_string()]);
    previous_entry.platforms = BTreeMap::from([(
        "macos-arm64".to_string(),
        PlatformInfo {
            checksum: Some("sha256:aqua".to_string()),
            ..Default::default()
        },
    )]);
    previous_entry.specifiers = BTreeSet::from(["1".to_string()]);
    let mut previous = Lockfile::default();
    previous
        .tools
        .insert("widget".to_string(), vec![previous_entry]);

    let mut rebuilt = basic_tool("1.0.0", "github:owner/widget");
    rebuilt.platforms = BTreeMap::from([(
        "linux-x64".to_string(),
        PlatformInfo {
            checksum: Some("sha256:linux".to_string()),
            ..Default::default()
        },
    )]);
    let mut current = Lockfile::default();
    current.tools.insert("widget".to_string(), vec![rebuilt]);
    current.restore_missing_versions(&previous, "widget", &ExcludedPlatforms::new());

    let entries = &current.tools["widget"];
    assert_eq!(entries.len(), 1, "{entries:?}");
    let entry = &entries[0];
    assert!(entry.unsupported_platforms.is_empty(), "{entry:?}");
    assert_eq!(
        entry.platforms.keys().collect::<Vec<_>>(),
        ["linux-x64"],
        "{entry:?}"
    );
    assert!(entry.specifiers.contains("1"), "{entry:?}");
}

#[test]
fn restore_missing_versions_brings_back_conda_package_records() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mise.lock");
    std::fs::write(
        &path,
        r#"
[conda-packages."macos-arm64"]
"ncurses-6.4-h7ea286d_0" = { url = "https://example.com/ncurses.conda", checksum = "sha256:abc123" }

[[tools.jq]]
version = "1.7.1"
backend = "conda:jq"
"platforms.macos-arm64" = { url = "https://example.com/jq.conda", checksum = "sha256:def456", conda_deps = ["ncurses-6.4-h7ea286d_0"] }
"#,
    )
    .unwrap();
    let previous = Lockfile::read(&path).unwrap();

    let mut current = Lockfile::default();
    current.restore_missing_versions(&previous, "jq", &ExcludedPlatforms::new());

    assert!(current.has_platforms("jq", "1.7.1"));
    assert!(
        current
            .get_conda_package("macos-arm64", "ncurses-6.4-h7ea286d_0")
            .is_some()
    );
}

#[test]
fn a_new_version_is_not_written_when_the_package_pins_disagree() {
    let pinned = |version: &str, repository: &str| {
        let mut tool = basic_tool(version, "npm:moved");
        tool.provenance = Some(PackageProvenance {
            repository: repository.to_string(),
        });
        tool
    };
    let mut lockfile = Lockfile::default();
    lockfile.tools.insert(
        "npm:moved".to_string(),
        vec![
            pinned("1.0.0", "github.com/moved/old"),
            pinned("2.0.0", "github.com/moved/new"),
        ],
    );
    lockfile.set_platform_info(
        "npm:moved",
        "3.0.0",
        Some("npm:moved"),
        &BTreeMap::new(),
        "linux-x64",
        PlatformInfo::default(),
    );
    lockfile.set_unsupported_platform(
        "npm:moved",
        "3.0.0",
        Some("npm:moved"),
        &BTreeMap::new(),
        "macos-arm64",
    );
    let versions = lockfile
        .tools_for("npm:moved")
        .unwrap()
        .iter()
        .map(|tool| tool.version.as_str())
        .collect_vec();
    assert_eq!(versions, ["1.0.0", "2.0.0"]);
    // The version stays refused rather than locked unpinned.
    assert!(
        pinned_package_provenance(
            lockfile.tools_for("npm:moved").unwrap(),
            None,
            "3.0.0",
            Some("npm:moved")
        )
        .is_err()
    );
}

#[test]
fn an_unsupported_platform_entry_takes_the_package_pin() {
    let mut existing = basic_tool("3.1.0", "npm:@sigstore/bundle");
    existing.provenance = Some(PackageProvenance {
        repository: "github.com/sigstore/sigstore-js".to_string(),
    });
    let mut lockfile = Lockfile::default();
    lockfile
        .tools
        .insert("npm:@sigstore/bundle".to_string(), vec![existing]);
    lockfile.set_unsupported_platform(
        "npm:@sigstore/bundle",
        "3.2.0",
        Some("npm:@sigstore/bundle"),
        &BTreeMap::new(),
        "linux-x64",
    );
    let entry = lockfile
        .tools_for("npm:@sigstore/bundle")
        .unwrap()
        .iter()
        .find(|tool| tool.version == "3.2.0")
        .unwrap();
    assert_eq!(
        entry.provenance.as_ref().map(|p| p.repository.as_str()),
        Some("github.com/sigstore/sigstore-js")
    );
}

/// The global lockfile is matched where it sits: a project directory linked to the global
/// config directory resolves to it, but is not it.
#[cfg(unix)]
#[test]
fn the_global_lockfile_is_matched_as_written() {
    let temp = tempfile::tempdir().unwrap();
    let global = temp.path().join("global");
    let project = temp.path().join("project");
    std::fs::create_dir_all(&global).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    std::os::unix::fs::symlink(&global, project.join(".config")).unwrap();

    let lockfile = global.join("mise.lock");
    assert!(same_path_as_written(&lockfile, &lockfile));
    assert!(same_path_as_written(
        &lockfile,
        &temp.path().join("project/../global/mise.lock")
    ));
    assert!(same_file_path(
        &lockfile,
        &project.join(".config/mise.lock")
    ));
    assert!(!same_path_as_written(
        &lockfile,
        &project.join(".config/mise.lock")
    ));
}

/// Which previous entries an `os` exclusion keeps out when `mise lock` restores them, as it
/// does for a skipped task file. Each case excludes `macos-arm64` for the run's requests and
/// says whether the entry under test gets that row back.
#[test]
fn restoring_matches_an_os_exclusion_only_to_an_entry_it_names_without_doubt() {
    let opts = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    };
    let none = BTreeMap::new;
    let url_x = || opts(&[("url", "https://example.invalid/x.tar.gz")]);
    let other = || opts(&[("bin", "other")]);
    struct Case {
        name: &'static str,
        // the previous lockfile's entry for widget@1.0.0
        previous: (Option<&'static str>, BTreeMap<String, String>),
        // the run's requests for widget@1.0.0, each excluding macos-arm64
        requests: Vec<(&'static str, BTreeMap<String, String>)>,
        // whether safe mode skipped a task file, whose requests the run did not see
        skipped: bool,
        restored: bool,
    }
    let cases = [
        Case {
            name: "the exact entry stays out",
            previous: (Some("http:widget"), none()),
            requests: vec![("http:widget", none())],
            skipped: true,
            restored: false,
        },
        Case {
            name: "an entry with other options keeps its row (4726517415)",
            previous: (Some("http:widget"), other()),
            requests: vec![("http:widget", none())],
            skipped: true,
            restored: true,
        },
        Case {
            name: "an entry from another backend keeps its row (4726517415)",
            previous: (Some("http:elsewhere"), none()),
            requests: vec![("http:widget", none())],
            skipped: true,
            restored: true,
        },
        Case {
            name: "a legacy entry with the same options stays out (4726558471, 4726564982)",
            previous: (None, url_x()),
            requests: vec![("http:widget", url_x())],
            skipped: true,
            restored: false,
        },
        Case {
            name: "a legacy entry with other options keeps its row (4726581190)",
            previous: (None, other()),
            requests: vec![("http:widget", url_x())],
            skipped: true,
            restored: true,
        },
        Case {
            name: "a legacy entry without options keeps its row beside a request with options \
                   (4726611377, 4726663915)",
            previous: (None, none()),
            requests: vec![("http:widget", url_x())],
            skipped: true,
            restored: true,
        },
        Case {
            name: "a legacy entry without options keeps its row beside a request without them \
                   (4726663915)",
            previous: (None, none()),
            requests: vec![("http:widget", none())],
            skipped: true,
            restored: true,
        },
        Case {
            name: "with nothing skipped, a legacy entry without options matches on its options",
            previous: (None, none()),
            requests: vec![("http:widget", none())],
            skipped: false,
            restored: false,
        },
        Case {
            name: "with nothing skipped, a legacy entry without options keeps a row for others",
            previous: (None, none()),
            requests: vec![("http:widget", url_x())],
            skipped: false,
            restored: true,
        },
    ];
    for case in cases {
        let (backend, options) = &case.previous;
        let mut entry = basic_tool("1.0.0", "unused");
        entry.backend = backend.map(str::to_string);
        entry.options = options.clone();
        for platform in ["linux-x64", "macos-arm64"] {
            entry
                .platforms
                .insert(platform.to_string(), PlatformInfo::default());
        }
        let mut previous = Lockfile::default();
        previous
            .tools
            .insert("widget".to_string(), vec![entry.clone()]);
        let mut excluded = ExcludedPlatforms::new();
        excluded.set_task_file_skipped(case.skipped);
        for (backend, options) in &case.requests {
            excluded.insert(ExcludedPlatform {
                tool: "widget".to_string(),
                version: "1.0.0".to_string(),
                backend: backend.to_string(),
                options: options.clone(),
                platform: "macos-arm64".to_string(),
                specifier: "1.0.0".to_string(),
            });
        }
        let mut current = Lockfile::default();
        current.restore_missing_versions(&previous, "widget", &excluded);
        let restored = current.tools["widget"]
            .iter()
            .find(|e| e.backend == entry.backend && e.options == entry.options)
            .unwrap_or_else(|| panic!("{}: entry not restored", case.name));
        assert!(
            restored.platforms.contains_key("linux-x64"),
            "{}",
            case.name
        );
        assert_eq!(
            restored.platforms.contains_key("macos-arm64"),
            case.restored,
            "{}",
            case.name
        );
    }
}

/// An `os` exclusion is the excluding request's. When a request the run did not see, such as a
/// skipped task's, shares the entry with it, the entry keeps the excluded platform's download,
/// which a locked install of that request may need (4728250069).
#[test]
fn restoring_keeps_an_excluded_platform_for_a_request_the_run_did_not_bind() {
    let entry = |specifiers: &[&str], platforms: &[&str]| {
        let mut entry = basic_tool("1.0.0", "http:widget");
        entry.specifiers = specifiers.iter().map(|s| s.to_string()).collect();
        for platform in platforms {
            entry
                .platforms
                .insert(platform.to_string(), PlatformInfo::default());
        }
        entry
    };
    // (the previous entry's requests, whether a task file was skipped, whether macos-arm64
    // comes back). A skipped task can request `latest` too, with another `os` (4728579039).
    for (specifiers, skipped, restored) in [
        (&["1", "latest"][..], false, true),
        (&["1", "latest"][..], true, true),
        (&["latest"][..], true, true),
        (&["latest"][..], false, false),
    ] {
        let mut excluded = ExcludedPlatforms::new();
        excluded.set_task_file_skipped(skipped);
        excluded.insert(ExcludedPlatform {
            tool: "widget".to_string(),
            version: "1.0.0".to_string(),
            backend: "http:widget".to_string(),
            options: BTreeMap::new(),
            platform: "macos-arm64".to_string(),
            specifier: "latest".to_string(),
        });
        let mut previous = Lockfile::default();
        previous.tools.insert(
            "widget".to_string(),
            vec![entry(specifiers, &["linux-x64", "macos-arm64"])],
        );
        // The run saw only `latest`, whose `os` option excludes macos-arm64, and locked it again.
        let mut current = Lockfile::default();
        current.tools.insert(
            "widget".to_string(),
            vec![entry(&["latest"], &["linux-x64"])],
        );
        current.restore_missing_versions(&previous, "widget", &excluded);
        let kept = &current.tools["widget"];
        assert_eq!(kept.len(), 1, "{specifiers:?} skipped={skipped}");
        let expected: BTreeSet<String> = specifiers.iter().map(|s| s.to_string()).collect();
        assert_eq!(
            kept[0].specifiers, expected,
            "{specifiers:?} skipped={skipped}"
        );
        assert!(
            kept[0].platforms.contains_key("linux-x64"),
            "{specifiers:?} skipped={skipped}"
        );
        assert_eq!(
            kept[0].platforms.contains_key("macos-arm64"),
            restored,
            "{specifiers:?} skipped={skipped}"
        );
    }
}

/// Telling whether a lock entry's backend is usable constructs that backend,
/// and a tool can have an entry for every version it locks.
#[test]
fn usable_lock_entries_asks_once_per_distinct_backend() {
    let mut project = Lockfile::default();
    let entries = (0..300)
        .map(|i| {
            let backend = if i % 2 == 0 { "aqua:a/b" } else { "core:gone" };
            basic_tool(&format!("1.0.{i}"), backend)
        })
        .collect();
    project.tools.insert("tool".to_string(), entries);
    let lockfiles = [Arc::new(Lockfile::default()), Arc::new(project)];

    let mut asked = vec![];
    let found = usable_lock_entries(&lockfiles, "tool", |full| {
        asked.push(full.to_string());
        full == "aqua:a/b"
    })
    .unwrap();
    assert_eq!(asked, ["aqua:a/b", "core:gone"]);
    assert_eq!(found.len(), 150);
    assert!(
        found
            .iter()
            .all(|t| t.backend.as_deref() == Some("aqua:a/b"))
    );
    assert_eq!(found[0].version, "1.0.0");

    assert!(usable_lock_entries(&lockfiles, "tool", |_| false).is_none());
}

/// A tool version marked by an install that downloaded its artifact from
/// `url` through a login the release gave.
fn tv_with_locked_download(backend: &str, version: &str, url: &str) -> ToolVersion {
    let mut tv = basic_tv(backend, version);
    tv.lock_platforms.insert(
        Platform::current().to_key(),
        PlatformInfo {
            url: Some(url.to_string()),
            locked_download: Some(LockedDownload {
                name: "t.tar.gz".to_string(),
                url: LoginUrl::new(url),
                url_api: LoginUrl::new(""),
                api_url: LoginUrl::new("https://api.github.com"),
                forge: crate::backend::backend_type::BackendType::Github,
            }),
            ..Default::default()
        },
    );
    tv
}

/// A checksum with no algorithm, which no download can be checked against,
/// is not kept as the pin of an artifact a locked install downloads: the
/// sha256 of what the download served replaces it.
#[tokio::test]
async fn locked_download_replaces_a_checksum_with_no_algorithm() {
    let mut server = mockito::Server::new_async().await;
    let served = server
        .mock("GET", "/bare/t.tar.gz")
        .with_body("artifact")
        .expect(1)
        .create_async()
        .await;
    let url = format!("{}/bare/t.tar.gz", server.url());
    let mut tv = tv_with_locked_download("github:owner/repo", "1.0.0", &url);
    let info = tv
        .lock_platforms
        .get_mut(&Platform::current().to_key())
        .unwrap();
    info.checksum = Some("0123abcd".to_string());
    info.checksum_source = Some(ChecksumSource::VersionsHost);

    check_locked_downloads("repo", "1.0.0", info).await.unwrap();

    served.assert_async().await;
    assert_eq!(
        info.checksum,
        Some(format!(
            "sha256:{}",
            crate::hash::hash_sha256_to_str("artifact")
        ))
    );
    assert_eq!(info.checksum_source, None);
}

/// After an install in merge mode, a version a locked install could not
/// fetch is not recorded and its error is kept, while a sibling version of
/// the same tool that passed is recorded. A tool with no version left keeps
/// its entries as they were.
#[tokio::test]
async fn failed_locked_download_skips_only_that_version() {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let prefix = format!(
        "/locked-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let mut server = mockito::Server::new_async().await;
    let served = server
        .mock("GET", format!("{prefix}/served.tar.gz").as_str())
        .with_body("artifact")
        .expect(1)
        .create_async()
        .await;
    let refused = server
        .mock("GET", mockito::Matcher::Regex(format!("^{prefix}/refused")))
        .with_status(401)
        .expect(2)
        .create_async()
        .await;
    let url = |file: &str| format!("{}{prefix}/{file}", server.url());
    let mut tools = HashMap::from([
        (
            "repo".to_string(),
            vec![
                tv_with_locked_download("github:owner/repo", "1.0.0", &url("served.tar.gz")),
                tv_with_locked_download("github:owner/repo", "2.0.0", &url("refused.tar.gz")),
            ],
        ),
        (
            "other".to_string(),
            vec![tv_with_locked_download(
                "github:owner/other",
                "3.0.0",
                &url("refused-other.tar.gz"),
            )],
        ),
    ]);
    let mut errors = Vec::new();
    let config = Config::get().await.unwrap();

    let unrecorded = check_installed_locked_downloads(&config, &mut tools, &mut errors).await;

    served.assert_async().await;
    refused.assert_async().await;
    assert_eq!(
        tools["repo"]
            .iter()
            .map(|tv| tv.version.as_str())
            .collect_vec(),
        vec!["1.0.0"]
    );
    assert!(
        tools["repo"][0].lock_platforms[&Platform::current().to_key()]
            .checksum
            .is_some()
    );
    assert!(!tools.contains_key("other"));
    let specifiers = |short: &str| {
        unrecorded[short]
            .iter()
            .map(|request| request.specifier.as_str())
            .collect_vec()
    };
    assert_eq!(unrecorded.len(), 2);
    assert_eq!(specifiers("repo"), vec!["2.0.0"]);
    assert_eq!(specifiers("other"), vec!["3.0.0"]);
    assert_eq!(errors.len(), 2);
    assert!(
        errors
            .iter()
            .any(|error| error
                .contains("repo@2.0.0 is installed, but mise.lock was not updated for it")),
        "{errors:?}"
    );
}

/// The entry a request had before its new version was left unrecorded stays
/// in the lockfile, bound to that request only; entries of the requests
/// recorded now are replaced as usual.
#[test]
fn unrecorded_request_keeps_its_previous_entry() {
    let tool = |version: &str, specifiers: &[&str]| {
        let mut tool = basic_tool(version, "github:owner/repo");
        tool.specifiers = specifiers.iter().map(|s| s.to_string()).collect();
        tool
    };
    let existing = vec![tool("0.9.0", &["1"]), tool("1.9.0", &["2", "latest"])];
    let mut merged = vec![tool("1.0.0", &["1"]), tool("2.1.0", &["latest"])];

    preserve_unrecorded_entries(
        &mut merged,
        Some(&existing),
        &BTreeSet::from([unrecorded_request("2")]),
    );

    assert_eq!(
        merged
            .iter()
            .map(|tool| tool.version.as_str())
            .collect_vec(),
        vec!["1.0.0", "2.1.0", "1.9.0"]
    );
    assert_eq!(merged[2].specifiers, BTreeSet::from(["2".to_string()]));
}

fn unrecorded_request(specifier: &str) -> UnrecordedRequest {
    UnrecordedRequest {
        specifier: specifier.to_string(),
        locked: None,
    }
}

/// A request whose new version was not recorded, with the entry the locked
/// lookup found for it.
fn unrecorded_request_locked(
    specifier: &str,
    version: &str,
    options: &[(&str, &str)],
) -> UnrecordedRequest {
    UnrecordedRequest {
        specifier: specifier.to_string(),
        locked: Some(LockedEntry {
            version: version.to_string(),
            backend: Some("github:owner/repo".to_string()),
            options: options
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        }),
    }
}

/// In a lockfile whose entries have no specifiers (revision 0), the request
/// whose new version was not recorded keeps the entry a locked install of it
/// takes, as the locked lookup found it, and no other: `2` keeps `2.0.0` and
/// not `20.0.0`, an alias keeps the version it means, and a request that
/// finds no entry keeps none. Entries only other requests find are replaced as
/// usual.
#[test]
fn unrecorded_request_keeps_its_legacy_entry() {
    let tool = |version: &str, options: &[(&str, &str)]| {
        let mut tool = basic_tool(version, "github:owner/repo");
        tool.options = options
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        tool
    };
    let existing = vec![
        tool("1.0.0", &[]),
        tool("2.0.0", &[]),
        tool("2.0.5", &[("asset", "other")]),
        tool("20.0.0", &[]),
    ];
    let versions =
        |merged: &[LockfileTool]| merged.iter().map(|tool| tool.version.clone()).collect_vec();

    let preserved = |request: UnrecordedRequest| {
        let mut merged = vec![tool("1.1.0", &[])];
        preserve_unrecorded_entries(&mut merged, Some(&existing), &BTreeSet::from([request]));
        merged
    };

    let merged = preserved(unrecorded_request_locked("2", "2.0.0", &[]));
    assert_eq!(versions(&merged), vec!["1.1.0", "2.0.0"]);
    assert!(merged[1].specifiers.is_empty());
    // An alias (`lts` for `20` here) keeps the entry it was resolved to.
    assert_eq!(
        versions(&preserved(unrecorded_request_locked("lts", "20.0.0", &[]))),
        vec!["1.1.0", "20.0.0"]
    );
    // The entry with the request's options, not the one without.
    let merged = preserved(unrecorded_request_locked(
        "2",
        "2.0.5",
        &[("asset", "other")],
    ));
    assert_eq!(versions(&merged), vec!["1.1.0", "2.0.5"]);
    assert_eq!(merged[1].options, existing[2].options);
    // The lookup falls back to an entry without options, and hands it back
    // with the request's.
    let merged = preserved(unrecorded_request_locked("2", "2.0.0", &[("asset", "x")]));
    assert_eq!(versions(&merged), vec!["1.1.0", "2.0.0"]);
    assert!(merged[1].options.is_empty());
    // An entry of another backend at that version is not the one found.
    let mut request = unrecorded_request_locked("2", "2.0.0", &[]);
    request.locked.as_mut().unwrap().backend = Some("aqua:owner/repo".to_string());
    assert_eq!(versions(&preserved(request)), vec!["1.1.0"]);
    assert_eq!(versions(&preserved(unrecorded_request("2"))), vec!["1.1.0"]);
}

fn pinned_tool(version: &str, backend: &str, repository: &str) -> LockfileTool {
    let mut tool = basic_tool(version, backend);
    tool.provenance = Some(PackageProvenance {
        repository: repository.to_string(),
    });
    tool
}

#[test]
fn pruning_back_to_an_unpinned_release_keeps_the_pin_apart_from_the_entries() {
    let mut old = basic_tool("1.0.0", "npm:pinned");
    old.specifiers.insert("1".to_string());
    let mut pinned = pinned_tool("2.0.0", "npm:pinned", "github.com/pinned/pkg");
    pinned.specifiers.insert("latest".to_string());
    let mut lockfile = Lockfile::default();
    lockfile
        .tools
        .insert("npm:pinned".to_string(), vec![old, pinned]);
    let keep = BTreeSet::from(["1.0.0".to_string()]);
    // The pinned entry is pruned like any other, so no request resolves to it.
    assert_eq!(lockfile.stale_tool_versions("npm:pinned", &keep), ["2.0.0"]);
    lockfile.retain_tool_versions("npm:pinned", &keep);
    let entries = lockfile.tools_for("npm:pinned").unwrap();
    assert_eq!(
        entries.iter().map(|t| t.version.as_str()).collect_vec(),
        ["1.0.0"]
    );
    // The old release keeps its lack of a pin, and the next upgrade is still
    // checked against the pinned repository.
    let pin = |lockfile: &Lockfile, version: &str| {
        pinned_package_provenance(
            lockfile.tools_for("npm:pinned").unwrap(),
            lockfile.package_pin(Some("npm:pinned")),
            version,
            Some("npm:pinned"),
        )
        .unwrap()
        .map(|pin| pin.repository)
    };
    assert_eq!(pin(&lockfile, "1.0.0"), None);
    assert_eq!(
        pin(&lockfile, "3.0.0").as_deref(),
        Some("github.com/pinned/pkg")
    );
    assert_eq!(
        lockfile.package_pins_to_write().keys().collect_vec(),
        [&"npm:pinned"]
    );

    // A new entry takes the kept pin, which is then no longer written.
    lockfile.set_platform_info(
        "npm:pinned",
        "3.0.0",
        Some("npm:pinned"),
        &BTreeMap::new(),
        "linux-x64",
        PlatformInfo {
            checksum: Some("sha256:abc".to_string()),
            ..Default::default()
        },
    );
    let upgraded = lockfile
        .tools_for("npm:pinned")
        .unwrap()
        .iter()
        .find(|t| t.version == "3.0.0")
        .unwrap();
    assert_eq!(
        upgraded.provenance.as_ref().map(|p| p.repository.as_str()),
        Some("github.com/pinned/pkg")
    );
    assert!(lockfile.package_pins_to_write().is_empty());

    // A package with no entries left keeps no pin.
    lockfile.retain_tool_versions("npm:pinned", &BTreeSet::new());
    assert!(lockfile.package_pins_to_write().is_empty());
}

#[test]
fn a_kept_package_pin_round_trips_from_revision_5_only() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("mise.lock");
    let mut lockfile = Lockfile::default();
    lockfile.tools.insert(
        "npm:pinned".to_string(),
        vec![
            basic_tool("1.0.0", "npm:pinned"),
            pinned_tool("2.0.0", "npm:pinned", "github.com/pinned/pkg"),
        ],
    );
    lockfile.retain_tool_versions("npm:pinned", &BTreeSet::from(["1.0.0".to_string()]));
    lockfile.save(&path).unwrap();
    let content = std::fs::read_to_string(&path).unwrap();
    assert!(
        content.contains("[package-pins.\"npm:pinned\"]\nrepository = \"github.com/pinned/pkg\""),
        "{content}"
    );
    let reread = Lockfile::read(&path).unwrap();
    assert_eq!(
        reread
            .package_pin(Some("npm:pinned"))
            .map(|pin| pin.repository.as_str()),
        Some("github.com/pinned/pkg")
    );

    // An older revision omits the table on write and refuses it on read.
    let mut older = reread.clone();
    older.lockfile_version = 4;
    older.save(&path).unwrap();
    let content = std::fs::read_to_string(&path).unwrap();
    assert!(!content.contains("package-pins"), "{content}");
    std::fs::write(
        &path,
        content.replace(
            "[[tools",
            "[package-pins.\"npm:pinned\"]\nrepository = \"github.com/pinned/pkg\"\n\n[[tools",
        ),
    )
    .unwrap();
    let err = Lockfile::read(&path).unwrap_err();
    assert!(
        err.to_string().contains("require lockfile revision 5"),
        "{err}"
    );
}

#[test]
fn a_recorded_pin_conflict_refuses_versions_without_an_entry_and_round_trips() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("mise.lock");
    let mut lockfile = Lockfile::default();
    lockfile.tools.insert(
        "npm:split".to_string(),
        vec![pinned_tool("2.0.0", "npm:split", "github.com/split/new")],
    );
    lockfile.record_package_pin_conflict(
        "npm:split",
        BTreeSet::from([
            "github.com/split/new".to_string(),
            "github.com/split/old".to_string(),
        ]),
    );
    lockfile.save(&path).unwrap();
    let content = std::fs::read_to_string(&path).unwrap();
    assert!(
        content.contains("[package-pin-conflicts]\n\"npm:split\" = [")
            && content.contains("\"github.com/split/old\""),
        "{content}"
    );
    let reread = Lockfile::read(&path).unwrap();
    let package = reread.package_entries(Some("npm:split")).unwrap();
    // The locked version keeps its own pin; any other has none to verify against.
    assert_eq!(
        pinned_package_provenance(&package, None, "2.0.0", Some("npm:split"))
            .unwrap()
            .map(|pin| pin.repository),
        Some("github.com/split/new".to_string())
    );
    assert!(pinned_package_provenance(&package, None, "3.0.0", Some("npm:split")).is_err());
    // No request resolves to the record: only the locked entry is a tool entry.
    assert_eq!(reread.tools_for("npm:split").unwrap().len(), 1);

    // Once the package has no entries, the record goes.
    let mut dropped = reread.clone();
    dropped.tools.clear();
    dropped.save(&path).unwrap();
    let content = std::fs::read_to_string(&path).unwrap();
    assert!(!content.contains("package-pin-conflicts"), "{content}");
}

#[test]
fn a_package_pin_is_kept_only_when_one_repository_was_pinned() {
    let mut pins = BTreeMap::new();
    let previous = vec![
        pinned_tool("1.0.0", "npm:moved", "github.com/moved/old"),
        pinned_tool("2.0.0", "npm:moved", "github.com/moved/new"),
        basic_tool("0.1.0", "npm:moved"),
    ];
    record_dropped_package_pins(&mut pins, &previous, &[basic_tool("0.1.0", "npm:moved")]);
    assert!(pins.is_empty());
}

#[test]
fn a_new_alias_of_a_pinned_package_takes_its_pin() {
    let mut lockfile = Lockfile::default();
    lockfile.tools.insert(
        "old-alias".to_string(),
        vec![pinned_tool(
            "1.0.0",
            "npm:aliased",
            "github.com/aliased/pkg",
        )],
    );
    lockfile.set_platform_info(
        "new-alias",
        "2.0.0",
        Some("npm:aliased"),
        &BTreeMap::new(),
        "linux-x64",
        PlatformInfo::default(),
    );
    let entry = &lockfile.tools_for("new-alias").unwrap()[0];
    assert_eq!(
        entry.provenance.as_ref().map(|p| p.repository.as_str()),
        Some("github.com/aliased/pkg")
    );
}

#[test]
fn a_new_release_of_an_alias_with_entries_takes_the_pin_of_another_alias() {
    let mut lockfile = Lockfile::default();
    lockfile.tools.insert(
        "pinned-alias".to_string(),
        vec![pinned_tool(
            "2.0.0",
            "npm:aliased",
            "github.com/aliased/pkg",
        )],
    );
    // An older release, locked before the package published provenance.
    lockfile.tools.insert(
        "unpinned-alias".to_string(),
        vec![basic_tool("1.0.0", "npm:aliased")],
    );
    lockfile.set_platform_info(
        "unpinned-alias",
        "3.0.0",
        Some("npm:aliased"),
        &BTreeMap::new(),
        "linux-x64",
        PlatformInfo::default(),
    );
    let pins = lockfile
        .tools_for("unpinned-alias")
        .unwrap()
        .iter()
        .map(|tool| {
            (
                tool.version.as_str(),
                tool.provenance.as_ref().map(|p| p.repository.as_str()),
            )
        })
        .collect::<Vec<_>>();
    // The new release takes the package's pin; the release locked without
    // one stays unpinned.
    assert_eq!(
        pins,
        vec![("1.0.0", None), ("3.0.0", Some("github.com/aliased/pkg"))]
    );
}

#[test]
fn merging_a_new_release_takes_the_pin_another_alias_holds() {
    let other_alias = pinned_tool("1.0.0", "npm:merged", "github.com/merged/pkg");
    let existing = vec![basic_tool("0.9.0", "npm:merged")];
    let fresh = vec![basic_tool("2.0.0", "npm:merged")];
    let (merged, _) = merge_tool_entries(
        fresh,
        Some(&existing),
        &BTreeMap::new(),
        &[&other_alias],
        |_, _| None,
    )
    .unwrap();
    let entry = merged.iter().find(|tool| tool.version == "2.0.0").unwrap();
    assert_eq!(
        entry.provenance.as_ref().map(|p| p.repository.as_str()),
        Some("github.com/merged/pkg")
    );
    // A new alias, with no entries of its own, takes it too.
    let (merged, _) = merge_tool_entries(
        vec![basic_tool("2.0.0", "npm:merged")],
        None,
        &BTreeMap::new(),
        &[&other_alias],
        |_, _| None,
    )
    .unwrap();
    assert!(merged[0].provenance.is_some());
}

#[test]
fn a_version_two_aliases_pin_to_different_repositories_takes_neither_pin() {
    let entries = vec![
        pinned_tool("1.0.0", "npm:split", "github.com/one/pkg"),
        pinned_tool("1.0.0", "npm:split", "github.com/two/pkg"),
    ];
    assert!(pinned_package_provenance(&entries, None, "1.0.0", Some("npm:split")).is_err());
}

#[test]
fn dropping_a_superseded_pinned_entry_keeps_its_pin() {
    let unbound = pinned_tool("1.0.0", "npm:superseded", "github.com/superseded/pkg");
    let mut bound = basic_tool("1.0.0", "npm:superseded");
    bound.specifiers.insert("1".to_string());
    let mut lockfile = Lockfile::default();
    lockfile
        .tools
        .insert("npm:superseded".to_string(), vec![unbound, bound]);
    lockfile.retain_unsuperseded_unbound_entries(|_, _| true);
    assert_eq!(lockfile.tools_for("npm:superseded").unwrap().len(), 1);
    assert_eq!(
        lockfile
            .package_pin(Some("npm:superseded"))
            .map(|p| p.repository.as_str()),
        Some("github.com/superseded/pkg")
    );
}

#[test]
fn removing_a_pinned_alias_keeps_the_pin_for_an_unpinned_one() {
    let mut previous = Lockfile::default();
    previous.tools.insert(
        "pinned-alias".to_string(),
        vec![pinned_tool(
            "2.0.0",
            "npm:two-aliases",
            "github.com/two/aliases",
        )],
    );
    previous.tools.insert(
        "unpinned-alias".to_string(),
        vec![basic_tool("1.0.0", "npm:two-aliases")],
    );

    let mut candidate = previous.clone();
    candidate.tools.remove("pinned-alias");
    candidate.keep_package_pins_of(&previous);
    assert_eq!(
        candidate
            .package_pin(Some("npm:two-aliases"))
            .map(|p| p.repository.as_str()),
        Some("github.com/two/aliases")
    );

    let mut pruned = previous.clone();
    pruned.retain_tools_by_short_or_backend(
        &BTreeSet::from(["unpinned-alias".to_string()]),
        &BTreeSet::new(),
    );
    assert_eq!(
        pruned
            .package_pin(Some("npm:two-aliases"))
            .map(|p| p.repository.as_str()),
        Some("github.com/two/aliases")
    );
}

#[test]
fn removing_a_moved_entry_keeps_its_package_pin() {
    let requested = |mut tool: LockfileTool| {
        tool.specifiers.insert("latest".to_string());
        tool
    };
    let mut previous = Lockfile::default();
    previous.tools.insert(
        "npm:moved".to_string(),
        vec![
            requested(pinned_tool("1.0.0", "npm:moved", "github.com/moved/pkg")),
            basic_tool("2.0.0", "npm:moved"),
        ],
    );
    // `latest` has moved to 2.0.0.
    let mut candidate = previous.clone();
    let entries = candidate.tools.get_mut("npm:moved").unwrap();
    entries[0].specifiers.clear();
    entries[1].specifiers.insert("latest".to_string());

    candidate.remove_moved_entries(&previous);

    assert_eq!(candidate.tools_for("npm:moved").unwrap().len(), 1);
    assert_eq!(
        candidate
            .package_pin(Some("npm:moved"))
            .map(|p| p.repository.as_str()),
        Some("github.com/moved/pkg")
    );
}

#[test]
fn removing_moved_entries_keeps_those_of_a_disagreeing_package() {
    let mut old = pinned_tool("1.0.0", "npm:split", "github.com/one/pkg");
    old.specifiers.insert("latest".to_string());
    let new = pinned_tool("2.0.0", "npm:split", "github.com/two/pkg");
    let mut previous = Lockfile::default();
    previous
        .tools
        .insert("npm:split".to_string(), vec![old, new]);
    let mut candidate = previous.clone();
    let entries = candidate.tools.get_mut("npm:split").unwrap();
    entries[0].specifiers.clear();
    entries[1].specifiers.insert("latest".to_string());

    candidate.remove_moved_entries(&previous);

    assert_eq!(candidate.tools_for("npm:split").unwrap().len(), 2);
}

#[test]
fn untrusted_lockfile_explains_only_the_graph_it_ignored() {
    let temp = tempfile::tempdir().unwrap();
    let mut graphed = basic_tool("1.0.0", "pipx:ignored-graph-fixture");
    graphed.uv = Some(UvLock::default().into());
    let mut other_options = basic_tool("1.0.0", "pipx:ignored-graph-fixture");
    other_options
        .options
        .insert("extras".to_string(), "cli".to_string());
    // A sidecar that is not there does not load: trust would not fix it.
    let mut broken = basic_tool("2.0.0", "pipx:ignored-graph-fixture");
    broken.uv = Some(GraphRef::Sidecar {
        dir: temp.path().join("missing"),
        base: temp.path().to_path_buf(),
        digest: "0".repeat(64),
        cell: std::sync::OnceLock::new(),
    });
    let mut lockfile = Lockfile::default();
    lockfile.tools.insert(
        "pipx:ignored-graph-fixture".to_string(),
        vec![graphed, other_options, broken],
    );

    let dropped_from = temp.path().join("mise.lock");
    lockfile.drop_what_needs_trust(&dropped_from);

    let reason = |version: &str, options: &BTreeMap<String, String>| {
        ignored_graph_reason_in(
            &dropped_from,
            "pipx:ignored-graph-fixture",
            version,
            options,
            "uv",
        )
    };
    assert!(reason("1.0.0", &BTreeMap::new()).is_some_and(|reason| reason.contains("records one")));
    let extras = BTreeMap::from([("extras".to_string(), "cli".to_string())]);
    assert!(reason("1.0.0", &extras).is_none());
    assert!(reason("2.0.0", &BTreeMap::new()).is_none());
    assert!(
        ignored_graph_reason_in(
            &dropped_from,
            "pipx:ignored-graph-fixture",
            "1.0.0",
            &BTreeMap::new(),
            "aube"
        )
        .is_none()
    );
    // An entry read from another lockfile, which has no graph of its own,
    // keeps the advice to lock it.
    assert!(
        ignored_graph_reason_in(
            &temp.path().join("sub").join("mise.lock"),
            "pipx:ignored-graph-fixture",
            "1.0.0",
            &BTreeMap::new(),
            "uv"
        )
        .is_none()
    );
}

/// Safe mode does not look at the stub, so the shared lockfile takes over what the project's own
/// one says about it, and an install keeps every binding, as the stub may request it.
#[cfg(windows)]
#[test]
fn a_tool_stub_on_a_share_keeps_its_reference_and_bindings() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let project = root.join("apps/a");
    fs::create_dir_all(&project).unwrap();
    // no such server: contacting it would take seconds
    let share = r"\\mise-test.invalid\share";
    if std::os::windows::fs::symlink_dir(share, project.join("far")).is_err() {
        return; // this account may not create symlinks
    }
    let _safe = crate::test::SafeMode::on();
    // It does not look for a lockfile in a folder on a share.
    let far = read_parsed_lockfile(&project.join("far/mise.lock")).unwrap();
    assert!(far.tool_stubs().is_empty());
    let legacy_path = project.join("mise.lock");
    fs::write(&legacy_path, "tool-stubs = ['bin/gone', 'far/x']\n").unwrap();
    let path = root.join("mise.lock");
    for primary_exists in [true, false] {
        let mut lockfile = Arc::new(Lockfile::default());
        merge_legacy_lockfile_if_present(
            &mut lockfile,
            &path,
            &legacy_path,
            primary_exists,
            &|_| true,
        )
        .unwrap();
        assert_eq!(lockfile.tool_stubs().iter().collect_vec(), ["apps/a/far/x"]);
    }

    let mut lockfile = Lockfile::read(&legacy_path).unwrap();
    lockfile.tools.insert(
        "node".to_string(),
        vec![LockfileTool {
            version: "20.1.0".to_string(),
            backend: Some("core:node".to_string()),
            specifiers: ["20".to_string()].into(),
            options: BTreeMap::new(),
            platforms: BTreeMap::new(),
            aube: None,
            uv: None,
            provenance: None,
            unsupported_platforms: Default::default(),
        }],
    );
    let mut bindings = HashMap::new();
    extra_bindings::retain_unread_stub_bindings(&mut bindings, &legacy_path, &lockfile);
    assert_eq!(
        bindings["node"],
        HashSet::from([("20".to_string(), BTreeMap::new())])
    );
    lockfile.tool_stubs.remove("far/x");
    bindings.clear();
    extra_bindings::retain_unread_stub_bindings(&mut bindings, &legacy_path, &lockfile);
    assert!(bindings.is_empty());
}
