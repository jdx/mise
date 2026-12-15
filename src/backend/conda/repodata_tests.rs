//! What a conda channel can make rattler's repodata gateway decompress.
//! Each test serves a channel from a local server and queries it through
//! [`RepodataGateway`], so the requests, the decoding and the caching are
//! rattler's own.

use super::{RepodataGateway, repodata_decode_plan};
use crate::http::decode_limit::{Compression, DecodeFailure, DecodeLimits, DecodePlan};
use http::Method;
use mockito::{Matcher, Mock, ServerGuard};
use rattler_conda_types::{Channel, MatchSpec, PackageName, Subdir};
use reqwest::ResponseBuilderExt;
use sha2::Digest;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use url::Url;

const KIB: u64 = 1024;

/// The limits of a release build, scaled down so that a test has little to
/// compress and parse: 256 KiB for what rattler holds in memory instead of
/// 128 MiB, and a floor of 384 KiB under the ratio instead of 256 MiB.
fn limits() -> DecodeLimits {
    DecodeLimits {
        in_memory: 256 * KIB,
        decoded: |received| received.saturating_mul(100).max(384 * KIB),
    }
}

/// A zstd frame of `blocks` blocks that each decode to 128 KiB of `byte` from
/// 4 bytes, and that does not declare how much it decodes to.
fn zstd_bomb(byte: u8, blocks: usize) -> Vec<u8> {
    // Magic number, a frame header descriptor with no flags, and a window
    // descriptor for 128 KiB, the largest block there is.
    let mut frame = vec![0x28, 0xB5, 0x2F, 0xFD, 0x00, 0x38];
    for block in 0..blocks {
        let last = u32::from(block + 1 == blocks);
        // Block header: the size in the high 21 bits, type 1 (RLE), last flag.
        let header = ((128 * 1024) << 3) | (1 << 1) | last;
        frame.extend_from_slice(&header.to_le_bytes()[..3]);
        frame.push(byte);
    }
    frame
}

fn zstd(data: &[u8]) -> Vec<u8> {
    zstd::encode_all(data, 3).unwrap()
}

fn gzip(data: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

/// `bzip2 -9` of 4 MiB of spaces. mise itself has no bzip2 encoder to make
/// one with; the tests of `decode_limit` build theirs.
const BZIP2_OF_4_MIB_OF_SPACES: &[u8] = &[
    0x42, 0x5a, 0x68, 0x39, 0x31, 0x41, 0x59, 0x26, 0x53, 0x59, 0xbb, 0xb0, 0x5f, 0x35, 0x00, 0x20,
    0x20, 0x18, 0x00, 0xc0, 0x00, 0x00, 0x04, 0x00, 0x08, 0x20, 0x00, 0x30, 0xcc, 0x05, 0x29, 0xa6,
    0x02, 0x01, 0xb1, 0x02, 0x01, 0xe2, 0xee, 0x48, 0xa7, 0x0a, 0x12, 0x17, 0x76, 0x0b, 0xe6, 0xa0,
];

/// msgpack bytes, as rattler writes the hash of a shard.
struct Bin([u8; 32]);

impl serde::Serialize for Bin {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bytes(&self.0)
    }
}

/// The shard index of the `noarch` subdir, with one shard for each of `shards`.
fn shard_index(shards: &[(&str, &[u8])]) -> Vec<u8> {
    #[derive(serde::Serialize)]
    struct Info {
        subdir: &'static str,
        base_url: &'static str,
        shards_base_url: &'static str,
    }
    #[derive(serde::Serialize)]
    struct Index<'a> {
        info: Info,
        shards: BTreeMap<&'a str, Bin>,
    }
    let index = Index {
        info: Info {
            subdir: "noarch",
            base_url: "./",
            shards_base_url: "./shards/",
        },
        shards: shards
            .iter()
            .map(|(name, shard)| (*name, Bin(sha2::Sha256::digest(shard).into())))
            .collect(),
    };
    zstd(&rmp_serde::to_vec_named(&index).unwrap())
}

fn shard_path(shard: &[u8]) -> String {
    format!(
        "/channel/noarch/shards/{}.msgpack.zst",
        hex::encode(sha2::Sha256::digest(shard))
    )
}

/// The record of `foo` 1.0, as a shard and as a `repodata.json`.
fn foo_record() -> serde_json::Value {
    serde_json::json!({
        "name": "foo",
        "version": "1.0",
        "build": "0",
        "build_number": 0,
        "depends": [],
        "subdir": "noarch",
        "sha256": "0".repeat(64),
        "size": 1,
    })
}

fn foo_shard() -> Vec<u8> {
    let shard = serde_json::json!({
        "packages": {},
        "packages.conda": { "foo-1.0-0.conda": foo_record() },
    });
    zstd(&rmp_serde::to_vec_named(&shard).unwrap())
}

fn foo_repodata(padding: usize) -> Vec<u8> {
    let repodata = serde_json::json!({
        "info": { "subdir": "noarch" },
        "packages": {},
        "packages.conda": { "foo-1.0-0.conda": foo_record() },
        "repodata_version": 1,
    });
    let mut json = serde_json::to_vec(&repodata).unwrap();
    json.extend(std::iter::repeat_n(b' ', padding));
    json
}

/// A channel whose `linux-64` subdir does not exist, so that each test serves
/// `noarch` alone, and whose `noarch` has no file a test does not serve.
async fn channel() -> (ServerGuard, Vec<Mock>) {
    let mut server = mockito::Server::new_async().await;
    let mut mocks = vec![];
    for method in ["GET", "HEAD"] {
        for subdir in ["linux-64", "noarch"] {
            let path = Matcher::Regex(format!("^/channel/{subdir}/"));
            // Expecting no request keeps mockito from preferring this mock
            // to the ones a test adds for a file of the subdir.
            mocks.push(
                server
                    .mock(method, path)
                    .with_status(404)
                    .expect_at_least(0)
                    .create_async()
                    .await,
            );
        }
    }
    (server, mocks)
}

/// The versions of `foo` the channel lists, or why the query failed.
async fn versions_of_foo(server: &ServerGuard, cache: &Path) -> Result<Vec<String>, String> {
    let gateway = RepodataGateway::new(cache, limits()).unwrap();
    let channel = Channel::from_url(Url::parse(&format!("{}/channel/", server.url())).unwrap());
    let spec = MatchSpec::from(PackageName::new_unchecked("foo"));
    let repodata = gateway
        .gateway
        .query([channel], [Subdir::Linux64, Subdir::NoArch], [spec])
        .await
        .map_err(|err| gateway.failure(err))?;
    Ok(repodata
        .iter()
        .flat_map(|subdir| subdir.iter())
        .map(|record| record.package_record.version.to_string())
        .collect())
}

/// The size of the largest file under `dir`.
fn largest_file(dir: &Path) -> u64 {
    walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_map(|entry| entry.ok()?.metadata().ok())
        .filter(|metadata| metadata.is_file())
        .map(|metadata| metadata.len())
        .max()
        .unwrap_or(0)
}

fn response(status: u16, headers: &[(&str, &str)]) -> reqwest::Response {
    let mut response = http::Response::builder()
        .status(status)
        .url(Url::parse("https://mirror.example/t/secret/linux-64/answer").unwrap());
    for (name, value) in headers {
        response = response.header(*name, *value);
    }
    response.body("").unwrap().into()
}

fn plan_for(
    method: Method,
    name: &str,
    status: u16,
    headers: &[(&str, &str)],
) -> Result<DecodePlan, DecodeFailure> {
    let requested = Url::parse(&format!("https://conda.example/channel/linux-64/{name}")).unwrap();
    repodata_decode_plan(&method, &requested, &response(status, headers))
}

fn plan(name: &str, status: u16, headers: &[(&str, &str)]) -> Result<DecodePlan, DecodeFailure> {
    plan_for(Method::GET, name, status, headers)
}

fn in_memory(layers: &[Compression]) -> Result<DecodePlan, DecodeFailure> {
    Ok(DecodePlan {
        layers: layers.to_vec(),
        in_memory: true,
        bodiless: false,
    })
}

fn streamed(layers: &[Compression]) -> Result<DecodePlan, DecodeFailure> {
    Ok(DecodePlan {
        layers: layers.to_vec(),
        in_memory: false,
        bodiless: false,
    })
}

/// The plan for a response that has no body: any bytes it does send are held
/// to the limit of a body read into memory.
fn bodiless(layers: &[Compression]) -> Result<DecodePlan, DecodeFailure> {
    Ok(DecodePlan {
        layers: layers.to_vec(),
        in_memory: true,
        bodiless: true,
    })
}

/// One line for each thing rattler_repodata_gateway 0.38 does with a body.
#[test]
fn decode_plan_follows_what_rattler_does_with_each_response() {
    use Compression::{Bzip2, Gzip, Zstd};
    let gzip = [("content-encoding", "gzip")];

    // sharded_subdir: `zstd::decode_all` of a body read into memory.
    assert_eq!(
        plan("repodata_shards.msgpack.zst", 200, &[]),
        in_memory(&[Zstd])
    );
    let shard = format!("{}.msgpack.zst", "ab".repeat(32));
    assert_eq!(plan(&shard, 200, &[]), in_memory(&[Zstd]));
    // run_exports_extractor: the same for the `.zst`, the plain file as it is.
    assert_eq!(plan("run_exports.json.zst", 200, &[]), in_memory(&[Zstd]));
    assert_eq!(plan("run_exports.json", 200, &[]), in_memory(&[]));
    // channel_notices
    assert_eq!(plan("notices.json", 200, &[]), in_memory(&[]));

    // fetch::with_cache: streamed to a file through the decoder for the
    // suffix, and before that through a gzip decoder if the response says so.
    for name in [
        "repodata.json",
        "repodata_from_packages.json",
        "current_repodata.json",
    ] {
        assert_eq!(plan(name, 200, &[]), streamed(&[]));
        assert_eq!(plan(name, 200, &gzip), streamed(&[Gzip]));
        let zst = format!("{name}.zst");
        assert_eq!(plan(&zst, 200, &[]), streamed(&[Zstd]));
        assert_eq!(plan(&zst, 200, &gzip), streamed(&[Gzip, Zstd]));
        let bz2 = format!("{name}.bz2");
        assert_eq!(plan(&bz2, 200, &[]), streamed(&[Bzip2]));
        assert_eq!(plan(&bz2, 200, &gzip), streamed(&[Gzip, Bzip2]));
    }
    // rattler reads `Transfer-Encoding` the same way.
    assert_eq!(
        plan("repodata.json", 200, &[("transfer-encoding", "gzip")]),
        streamed(&[Gzip])
    );
    assert_eq!(
        plan("repodata.json", 200, &[("content-encoding", "identity")]),
        streamed(&[])
    );
    // A status that is neither a success nor an error, such as a redirect
    // with nowhere to go: rattler quotes the body where it expected the index
    // of a subdir or the shard index, and decompresses it as a shard.
    for status in [300, 302, 307] {
        for name in ["repodata.json", "repodata.json.zst", "repodata.json.bz2"] {
            assert_eq!(plan(name, status, &gzip), in_memory(&[]), "{status} {name}");
        }
        assert_eq!(plan(&shard, status, &[]), in_memory(&[Zstd]), "{status}");
    }

    // A 304 and the answer to a HEAD have no body, and their headers are
    // those of the body they stand for: neither the length nor the encoding
    // they name is held against them.
    let zstd = [("content-encoding", "zstd")];
    for headers in [&[][..], &gzip, &zstd] {
        for name in ["repodata.json", "repodata.json.zst", "repodata.json.bz2"] {
            assert_eq!(plan(name, 304, headers), bodiless(&[]), "{name}");
            let head = plan_for(Method::HEAD, name, 200, headers);
            assert_eq!(head, bodiless(&[]), "{name}");
        }
        // What rattler would decompress of one that had a body is counted.
        let index = "repodata_shards.msgpack.zst";
        assert_eq!(plan(index, 304, headers), bodiless(&[Zstd]));
        assert_eq!(plan(&shard, 304, headers), bodiless(&[Zstd]));
    }
    assert_eq!(
        plan_for(Method::HEAD, "repodata.json.zst", 404, &zstd),
        bodiless(&[])
    );

    // The body of an error status is quoted in rattler's message, not decoded.
    for status in [401, 404, 500, 501] {
        assert_eq!(plan("repodata.json.zst", status, &gzip), in_memory(&[]));
        assert_eq!(
            plan("repodata_shards.msgpack.zst", status, &gzip),
            in_memory(&[])
        );
    }

    // An encoding that neither rattler nor mise's client ever decoded is
    // rattler's to read as it was sent, such as the `x-bzip2` Apache adds to
    // a `.bz2` on Debian.
    for (name, encoding, expected) in [
        ("repodata.json.bz2", "x-bzip2", streamed(&[Bzip2])),
        ("repodata.json.zst", "deflate", streamed(&[Zstd])),
        ("repodata.json", "br", streamed(&[])),
        ("repodata.json", "GZIP", streamed(&[])),
        ("repodata.json", "gzip, gzip", streamed(&[])),
        ("repodata_shards.msgpack.zst", "x-zstd", in_memory(&[Zstd])),
    ] {
        let headers = [("content-encoding", encoding)];
        assert_eq!(plan(name, 200, &headers), expected, "{name} {encoding}");
    }

    // mise's client decoded gzip and zstd for rattler before. rattler decodes
    // gzip for a subdir's index only, and could not read these.
    for (name, encoding) in [
        ("repodata_shards.msgpack.zst", "gzip"),
        ("repodata_shards.msgpack.zst", "zstd"),
        ("run_exports.json", "gzip"),
        ("repodata.json", "zstd"),
        ("repodata.json.zst", "zstd"),
    ] {
        let failure = plan(name, 200, &[("content-encoding", encoding)]).unwrap_err();
        assert_eq!(
            failure.to_string(),
            format!(
                "response from https://mirror.example/t/[redacted]/linux-64/answer has Content-Encoding {encoding:?}, which was not asked for"
            ),
            "{name}"
        );
    }
}

#[tokio::test]
async fn shard_index_that_decompresses_to_too_much_fails() {
    let (mut server, _mocks) = channel().await;
    // 70 bytes that decode to 2 MiB.
    let index = server
        .mock("GET", "/channel/noarch/repodata_shards.msgpack.zst")
        .match_header("accept-encoding", "identity")
        .with_body(zstd_bomb(0, 16))
        .expect(1)
        .create_async()
        .await;
    let cache = tempfile::tempdir().unwrap();

    let err = versions_of_foo(&server, cache.path()).await.unwrap_err();
    assert_eq!(
        err,
        format!(
            "response body from {}/channel/noarch/repodata_shards.msgpack.zst decompresses to more than 256.0 KiB",
            server.url()
        )
    );
    index.assert_async().await;
    // rattler opens its cache file for the index before it asks for it, and
    // records in another that `linux-64` has none.
    assert!(largest_file(cache.path()) < 4096);
}

#[tokio::test]
async fn shard_that_decompresses_to_too_much_fails() {
    let (mut server, _mocks) = channel().await;
    let shard = zstd_bomb(0, 16);
    let _index = server
        .mock("GET", "/channel/noarch/repodata_shards.msgpack.zst")
        .with_body(shard_index(&[("foo", &shard)]))
        .create_async()
        .await;
    let bomb = server
        .mock("GET", shard_path(&shard).as_str())
        .match_header("accept-encoding", "identity")
        .with_body(&shard)
        .expect(1)
        .create_async()
        .await;
    let cache = tempfile::tempdir().unwrap();

    let err = versions_of_foo(&server, cache.path()).await.unwrap_err();
    assert_eq!(
        err,
        format!(
            "response body from {}{} decompresses to more than 256.0 KiB",
            server.url(),
            shard_path(&shard)
        )
    );
    bomb.assert_async().await;
    // The index is cached, as it is honest. The shard is not.
    assert!(largest_file(cache.path()) < 4096);
    assert_eq!(largest_file(&cache.path().join("shards-v1")), 0);
}

/// The shards of one query share a budget: each of these is under the limit
/// for one response, and a channel can list as many as it likes.
#[tokio::test]
async fn shards_that_decompress_to_too_much_between_them_fail() {
    let (mut server, _mocks) = channel().await;
    // `foo` needs four packages. The shard of each is an empty shard and,
    // after it, 128 KiB that rattler decompresses and does not read: half of
    // what one response may hold, and between the four more than the floor.
    let mut record = foo_record();
    record["depends"] = serde_json::json!(["dep-a", "dep-b", "dep-c", "dep-d"]);
    let foo = serde_json::json!({
        "packages": {},
        "packages.conda": { "foo-1.0-0.conda": record },
    });
    let foo = zstd(&rmp_serde::to_vec_named(&foo).unwrap());
    let empty = serde_json::json!({ "packages": {}, "packages.conda": {} });
    let empty = zstd(&rmp_serde::to_vec_named(&empty).unwrap());
    // Each shard has to differ, or the index names one shard four times.
    let deps: Vec<Vec<u8>> = (1..=4)
        .map(|byte| [&empty[..], &zstd_bomb(byte, 1)].concat())
        .collect();
    assert!(deps.iter().all(|shard| shard.len() < 128));
    let mut shards = vec![("foo", &foo[..])];
    for (name, shard) in ["dep-a", "dep-b", "dep-c", "dep-d"].iter().zip(&deps) {
        shards.push((name, shard));
    }
    let _index = server
        .mock("GET", "/channel/noarch/repodata_shards.msgpack.zst")
        .with_body(shard_index(&shards))
        .create_async()
        .await;
    let mut mocks = vec![];
    for shard in deps.iter().chain([&foo]) {
        mocks.push(
            server
                .mock("GET", shard_path(shard).as_str())
                .with_body(shard)
                .create_async()
                .await,
        );
    }
    let cache = tempfile::tempdir().unwrap();

    let gateway = RepodataGateway::new(cache.path(), limits()).unwrap();
    let channel = Channel::from_url(Url::parse(&format!("{}/channel/", server.url())).unwrap());
    let spec = MatchSpec::from(PackageName::new_unchecked("foo"));
    let err = gateway
        .gateway
        .query([channel], [Subdir::Linux64, Subdir::NoArch], [spec])
        .recursive(true)
        .await
        .map_err(|err| gateway.failure(err))
        .unwrap_err();
    assert!(
        err.ends_with(
            ".msgpack.zst decompresses to more than the 384.0 KiB that the extract_max_ratio setting allows"
        ),
        "{err}"
    );
}

/// The index of a subdir that decompresses to too much fails and leaves
/// nothing in the cache. It is streamed to a file there, and rattler asks
/// again for a download that failed, after a wait of up to a second.
async fn subdir_index_that_decompresses_to_too_much_fails(name: &str, body: &[u8], as_gzip: bool) {
    assert!(body.len() < 8192, "{}", body.len());
    let (mut server, _mocks) = channel().await;
    let path = format!("/channel/noarch/{name}");
    let _head = server.mock("HEAD", path.as_str()).create_async().await;
    let mut get = server
        .mock("GET", path.as_str())
        .match_header("accept-encoding", "gzip")
        .with_body(body);
    if as_gzip {
        get = get.with_header("content-encoding", "gzip");
    }
    // Once: the retry rattler makes is not sent.
    let get = get.expect(1).create_async().await;
    let cache = tempfile::tempdir().unwrap();

    let err = versions_of_foo(&server, cache.path()).await.unwrap_err();
    assert_eq!(
        err,
        format!(
            "response body from {}{path} decompresses to more than the 384.0 KiB that the extract_max_ratio setting allows",
            server.url()
        )
    );
    get.assert_async().await;
    // No repodata, and no record that would have a later run trust one.
    let left: Vec<String> = std::fs::read_dir(cache.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|file| file.ends_with(".json"))
        .collect();
    assert_eq!(left, Vec::<String>::new());
    assert!(largest_file(cache.path()) < 4096);
}

#[tokio::test]
async fn subdir_index_that_decompresses_to_too_much_fails_as_zst() {
    let bomb = zstd_bomb(b' ', 8);
    subdir_index_that_decompresses_to_too_much_fails("repodata.json.zst", &bomb, false).await;
}

#[tokio::test]
async fn subdir_index_that_decompresses_to_too_much_fails_as_bz2() {
    let bomb = BZIP2_OF_4_MIB_OF_SPACES;
    subdir_index_that_decompresses_to_too_much_fails("repodata.json.bz2", bomb, false).await;
}

#[tokio::test]
async fn subdir_index_that_decompresses_to_too_much_fails_as_gzip() {
    let bomb = gzip(&vec![b' '; 1024 * KIB as usize]);
    subdir_index_that_decompresses_to_too_much_fails("repodata.json", &bomb, true).await;
}

/// A file that is honest, sent in gzip that is not.
#[tokio::test]
async fn subdir_index_that_decompresses_to_too_much_fails_as_zst_in_gzip() {
    let bomb = gzip(&zstd_bomb(b' ', 8));
    subdir_index_that_decompresses_to_too_much_fails("repodata.json.zst", &bomb, true).await;
}

/// A body rattler would hold in memory is refused by the size it says it has,
/// before any of it is read.
#[tokio::test]
async fn shard_index_that_is_too_large_as_sent_fails() {
    let (mut server, _mocks) = channel().await;
    let _index = server
        .mock("GET", "/channel/noarch/repodata_shards.msgpack.zst")
        .with_body(vec![0; 512 * KIB as usize])
        .create_async()
        .await;
    let cache = tempfile::tempdir().unwrap();
    let err = versions_of_foo(&server, cache.path()).await.unwrap_err();
    assert_eq!(
        err,
        format!(
            "response body from {}/channel/noarch/repodata_shards.msgpack.zst is larger than 256.0 KiB",
            server.url()
        )
    );
}

/// rattler reads the body of a status it does not expect into memory, for its
/// message: a redirect with nowhere to go, where the index of a subdir would
/// have been streamed to a file.
#[tokio::test]
async fn body_of_an_unexpected_status_is_bounded() {
    let (mut server, _mocks) = channel().await;
    let path = "/channel/noarch/repodata.json.zst";
    let _head = server.mock("HEAD", path).create_async().await;
    let _get = server
        .mock("GET", path)
        .with_status(302)
        .with_body(vec![b' '; 512 * KIB as usize])
        .create_async()
        .await;
    let cache = tempfile::tempdir().unwrap();
    let err = versions_of_foo(&server, cache.path()).await.unwrap_err();
    assert_eq!(
        err,
        format!(
            "response body from {}{path} is larger than 256.0 KiB",
            server.url()
        )
    );
}

#[tokio::test]
async fn encoding_that_was_not_asked_for_fails() {
    let (mut server, _mocks) = channel().await;
    let _index = server
        .mock("GET", "/channel/noarch/repodata_shards.msgpack.zst")
        .with_header("content-encoding", "gzip")
        .with_body(gzip(&shard_index(&[("foo", &foo_shard())])))
        .create_async()
        .await;
    let cache = tempfile::tempdir().unwrap();
    let err = versions_of_foo(&server, cache.path()).await.unwrap_err();
    assert_eq!(
        err,
        format!(
            "response from {}/channel/noarch/repodata_shards.msgpack.zst has Content-Encoding \"gzip\", which was not asked for",
            server.url()
        )
    );
}

/// An honest sharded channel is read as before, and what rattler cached of
/// it is used again: the index after the server says it has not changed,
/// which rattler asks with the validator of the response it cached, and the
/// shard without a request.
#[tokio::test]
async fn sharded_channel_is_read_and_cached() {
    let (mut server, _mocks) = channel().await;
    let shard = foo_shard();
    let index = server
        .mock("GET", "/channel/noarch/repodata_shards.msgpack.zst")
        .match_header("if-none-match", Matcher::Missing)
        .with_header("etag", "\"index-1\"")
        .with_header("cache-control", "no-cache")
        .with_body(shard_index(&[("foo", &shard)]))
        .expect(1)
        .create_async()
        .await;
    let unchanged = server
        .mock("GET", "/channel/noarch/repodata_shards.msgpack.zst")
        .match_header("if-none-match", "\"index-1\"")
        .with_status(304)
        // As a server does that sends the headers of the file with its 304.
        .with_header("content-encoding", "zstd")
        .with_header("etag", "\"index-1\"")
        .with_header("cache-control", "no-cache")
        .expect(1)
        .create_async()
        .await;
    let shard = server
        .mock("GET", shard_path(&shard).as_str())
        .with_body(&shard)
        .expect(1)
        .create_async()
        .await;
    let cache = tempfile::tempdir().unwrap();

    assert_eq!(
        versions_of_foo(&server, cache.path()).await,
        Ok(vec!["1.0".to_string()])
    );
    index.assert_async().await;
    assert_eq!(
        versions_of_foo(&server, cache.path()).await,
        Ok(vec!["1.0".to_string()])
    );
    unchanged.assert_async().await;
    shard.assert_async().await;
}

/// The same for a channel with no shards: the index of the subdir is read,
/// and what rattler cached of it is used again once the server says it has
/// not changed.
async fn subdir_index_is_read_and_cached(name: &str, body: &[u8], as_gzip: bool) {
    let (mut server, _mocks) = channel().await;
    let path = format!("/channel/noarch/{name}");
    let _head = server.mock("HEAD", path.as_str()).create_async().await;
    let mut get = server
        .mock("GET", path.as_str())
        .match_header("accept-encoding", "gzip")
        .match_header("if-none-match", Matcher::Missing)
        .with_header("etag", "\"repodata-1\"")
        .with_body(body);
    if as_gzip {
        get = get.with_header("content-encoding", "gzip");
    }
    let get = get.expect(1).create_async().await;
    let unchanged = server
        .mock("GET", path.as_str())
        .match_header("if-none-match", "\"repodata-1\"")
        .with_status(304)
        // As a server does that sends the headers of the file with its 304:
        // they say nothing of a body, which a 304 does not have.
        .with_header("content-encoding", "zstd")
        .expect(1)
        .create_async()
        .await;
    let cache = tempfile::tempdir().unwrap();

    let found = versions_of_foo(&server, cache.path()).await;
    assert_eq!(found, Ok(vec!["1.0".to_string()]));
    get.assert_async().await;
    let found = versions_of_foo(&server, cache.path()).await;
    assert_eq!(found, Ok(vec!["1.0".to_string()]));
    unchanged.assert_async().await;
}

/// An index of 512 KiB, which is over the 384 KiB that any response may
/// decompress to and far under 100 times what is sent of it: the ratio is
/// what allows it.
fn padded_repodata() -> Vec<u8> {
    let mut padded = foo_repodata(0);
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    padded.extend((0..512 * KIB as usize).map(|_| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        b" \n\t\r"[(state >> 32) as usize % 4]
    }));
    padded
}

#[tokio::test]
async fn subdir_index_is_read_and_cached_as_zst() {
    let body = zstd(&padded_repodata());
    subdir_index_is_read_and_cached("repodata.json.zst", &body, false).await;
}

#[tokio::test]
async fn subdir_index_is_read_and_cached_as_gzip() {
    let body = gzip(&padded_repodata());
    subdir_index_is_read_and_cached("repodata.json", &body, true).await;
}

#[tokio::test]
async fn subdir_index_is_read_and_cached_as_it_is() {
    subdir_index_is_read_and_cached("repodata.json", &padded_repodata(), false).await;
}

#[tokio::test]
async fn subdir_index_is_read_and_cached_as_zst_in_gzip() {
    let body = gzip(&zstd(&padded_repodata()));
    subdir_index_is_read_and_cached("repodata.json.zst", &body, true).await;
}

/// A small index that is nearly all padding, which the floor allows whatever
/// its ratio.
#[tokio::test]
async fn subdir_index_under_the_floor_is_read_whatever_its_ratio() {
    let body = zstd(&foo_repodata(256 * KIB as usize));
    assert!(body.len() < 1024, "{}", body.len());
    subdir_index_is_read_and_cached("repodata.json.zst", &body, false).await;
}
