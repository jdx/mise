use super::*;
use std::error::Error as _;
use std::io::Read;

const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;

fn unlimited(_received: u64) -> u64 {
    u64::MAX
}

/// `extract_max_ratio` at its default, with a floor small enough to reach.
fn hundredfold(received: u64) -> u64 {
    received.saturating_mul(100).max(256 * KIB)
}

fn budget(in_memory: u64, decoded: fn(u64) -> u64) -> Arc<DecodeBudget> {
    DecodeBudget::new(DecodeLimits { in_memory, decoded })
}

fn meter(layers: &[Compression], in_memory: bool, budget: &Arc<DecodeBudget>) -> Meter {
    let url = url::Url::parse("https://conda.example/t/secret/linux-64/data").unwrap();
    let plan = DecodePlan {
        layers: layers.to_vec(),
        in_memory,
        bodiless: false,
    };
    Meter::new(&url, &plan, budget).unwrap()
}

/// Feeds `body` to `meter` in chunks of `chunk` bytes. Returns the bytes a
/// reader would have been given: all of them, or those before the chunk the
/// meter failed on.
fn feed(meter: &mut Meter, body: &[u8], chunk: usize) -> (usize, Result<(), DecodeFailure>) {
    let mut given = 0;
    for chunk in body.chunks(chunk) {
        if let Err(failure) = meter.admit(chunk) {
            return (given, Err(failure));
        }
        given += chunk.len();
    }
    (given, Ok(()))
}

/// A zstd frame of `blocks` blocks that each decode to 128 KiB of `byte` from
/// 4 bytes, and that does not declare how much it decodes to.
fn zstd_rle_frame(byte: u8, blocks: usize) -> Vec<u8> {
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

/// A zstd frame that decodes to nothing.
fn zstd_empty_frame() -> Vec<u8> {
    zstd::encode_all(&[][..], 3).unwrap()
}

fn gzip(data: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

fn bzip2(data: &[u8]) -> Vec<u8> {
    let mut encoder = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::best());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

fn zstd(data: &[u8]) -> Vec<u8> {
    zstd::encode_all(data, 3).unwrap()
}

fn compress(layer: Compression, data: &[u8]) -> Vec<u8> {
    match layer {
        Compression::Gzip => gzip(data),
        Compression::Zstd => zstd(data),
        Compression::Bzip2 => bzip2(data),
    }
}

/// How much of `compressed`, which may stop short, a reader gets out of it.
fn decodes_to(layer: Compression, compressed: &[u8]) -> u64 {
    let mut reader: Box<dyn Read> = match layer {
        Compression::Gzip => Box::new(flate2::read::MultiGzDecoder::new(compressed)),
        Compression::Zstd => Box::new(zstd::stream::read::Decoder::new(compressed).unwrap()),
        Compression::Bzip2 => Box::new(bzip2::read::MultiBzDecoder::new(compressed)),
    };
    let mut total = 0;
    let mut buf = vec![0; 64 * 1024];
    loop {
        match reader.read(&mut buf) {
            Ok(0) | Err(_) => return total,
            Ok(n) => total += n as u64,
        }
    }
}

/// Bytes that compress to about half their size, as text does.
fn sample(len: usize) -> Vec<u8> {
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            b"0123456789abcdef"[(state >> 32) as usize % 16]
        })
        .collect()
}

const ALL: [Compression; 3] = [Compression::Gzip, Compression::Zstd, Compression::Bzip2];

#[test]
fn hand_built_zstd_frame_decodes_to_its_blocks() {
    let frame = zstd_rle_frame(b' ', 3);
    assert_eq!(frame.len(), 6 + 3 * 4);
    let decoded = zstd::decode_all(&frame[..]).unwrap();
    assert_eq!(decoded.len(), 3 * 128 * 1024);
    assert!(decoded.iter().all(|byte| *byte == b' '));
}

#[test]
fn zstd_bomb_that_declares_no_size_fails_the_memory_limit() {
    let budget = budget(MIB, unlimited);
    let mut meter = meter(&[Compression::Zstd], true, &budget);
    // 262 bytes that decode to 8 MiB.
    let bomb = zstd_rle_frame(0, 64);
    let (given, result) = feed(&mut meter, &bomb, usize::MAX);
    let failure = result.unwrap_err();
    assert_eq!(given, 0);
    assert_eq!(
        failure.to_string(),
        "response body from https://conda.example/t/[redacted]/linux-64/data decompresses to more than 1.0 MiB"
    );
    assert_eq!(budget.failure(), Some(&failure));
}

#[test]
fn bomb_in_each_format_fails_the_memory_limit() {
    for layer in ALL {
        let budget = budget(MIB, unlimited);
        let mut meter = meter(&[layer], true, &budget);
        let bomb = compress(layer, &vec![0; 2 * MIB as usize]);
        assert!(bomb.len() < 16 * KIB as usize, "{layer:?}: {}", bomb.len());
        let (_, result) = feed(&mut meter, &bomb, usize::MAX);
        assert!(
            matches!(result, Err(DecodeFailure::DecodesTooLarge { limit, .. }) if limit == MIB),
            "{layer:?}: {result:?}"
        );
    }
}

#[test]
fn bomb_in_each_format_fails_the_ratio_limit() {
    for layer in ALL {
        let budget = budget(u64::MAX, hundredfold);
        let mut meter = meter(&[layer], false, &budget);
        let bomb = compress(layer, &vec![b' '; 2 * MIB as usize]);
        let allowed = hundredfold(bomb.len() as u64);
        assert!(allowed < 2 * MIB, "{layer:?}: {}", bomb.len());
        let (_, result) = feed(&mut meter, &bomb, usize::MAX);
        let failure = result.unwrap_err();
        assert_eq!(
            failure,
            DecodeFailure::OverRatio {
                url: "https://conda.example/t/[redacted]/linux-64/data".into(),
                limit: allowed
            },
            "{layer:?}"
        );
        assert!(
            failure
                .to_string()
                .ends_with("that the extract_max_ratio setting allows"),
            "{failure}"
        );
    }
}

/// The reader decompresses whatever it is given, so the chunk that crosses
/// the limit must not reach it, however the body is cut into chunks.
#[test]
fn reader_is_not_given_more_than_decodes_to_the_limit() {
    for layer in ALL {
        let bomb = compress(layer, &vec![0; 2 * MIB as usize]);
        for chunk in [1, 3, 64, 1000, usize::MAX] {
            let budget = budget(MIB, unlimited);
            let mut meter = meter(&[layer], true, &budget);
            let (given, result) = feed(&mut meter, &bomb, chunk);
            assert!(result.is_err(), "{layer:?} in chunks of {chunk}");
            let decoded = decodes_to(layer, &bomb[..given]);
            assert!(
                decoded <= MIB,
                "{layer:?} in chunks of {chunk}: the reader got {decoded} bytes"
            );
        }
    }
    // The frame made by hand has blocks of 128 KiB that are 4 bytes each.
    let bomb = zstd_rle_frame(0, 64);
    for chunk in [1, 3, 4, 5, 64] {
        let budget = budget(MIB, unlimited);
        let mut meter = meter(&[Compression::Zstd], true, &budget);
        let (given, result) = feed(&mut meter, &bomb, chunk);
        assert!(result.is_err(), "chunks of {chunk}");
        assert!(decodes_to(Compression::Zstd, &bomb[..given]) <= MIB);
    }
}

#[test]
fn honest_body_passes_and_is_counted_in_full() {
    let data = sample(100_000);
    for layer in ALL {
        let body = compress(layer, &data);
        for chunk in [1, 7, 4096, usize::MAX] {
            let budget = budget(MIB, hundredfold);
            let mut meter = meter(&[layer], true, &budget);
            let (given, result) = feed(&mut meter, &body, chunk);
            assert_eq!(result, Ok(()), "{layer:?} in chunks of {chunk}");
            assert_eq!(given, body.len());
            assert_eq!(
                budget.decoded.load(Ordering::Relaxed),
                data.len() as u64,
                "{layer:?} in chunks of {chunk}"
            );
            assert_eq!(budget.received.load(Ordering::Relaxed), body.len() as u64);
            assert_eq!(budget.failure(), None);
        }
    }
}

/// A reader that stops after the first member, frame or stream decodes no
/// more than is counted here, and one that goes on decodes exactly this.
#[test]
fn every_member_of_a_body_is_counted() {
    let (first, second) = (sample(70_000), sample(50_000));
    for layer in ALL {
        let mut body = compress(layer, &first);
        body.extend(compress(layer, &second));
        for chunk in [1, 11, usize::MAX] {
            let budget = budget(MIB, unlimited);
            let mut meter = meter(&[layer], true, &budget);
            assert_eq!(feed(&mut meter, &body, chunk).1, Ok(()), "{layer:?}");
            assert_eq!(budget.decoded.load(Ordering::Relaxed), 120_000, "{layer:?}");
        }
        // The second member is the one that goes over.
        let budget = budget(100_000, unlimited);
        let mut meter = meter(&[layer], true, &budget);
        let (given, result) = feed(&mut meter, &body, 1000);
        assert!(
            matches!(result, Err(DecodeFailure::DecodesTooLarge { .. })),
            "{layer:?}: {result:?}"
        );
        assert!(given >= compress(layer, &first).len() - 1000, "{layer:?}");
    }
}

#[test]
fn layers_are_undone_outermost_first() {
    let data = sample(200_000);
    let file = zstd(&data);
    let body = gzip(&file);
    for chunk in [1, 100, usize::MAX] {
        let budget = budget(MIB, hundredfold);
        let mut meter = meter(&[Compression::Gzip, Compression::Zstd], true, &budget);
        assert_eq!(feed(&mut meter, &body, chunk).1, Ok(()));
        // Only what the reader ends up with counts against the budget.
        assert_eq!(budget.decoded.load(Ordering::Relaxed), data.len() as u64);
        assert_eq!(budget.received.load(Ordering::Relaxed), body.len() as u64);
    }

    // A zstd bomb sent as gzip is caught at the layer that inflates it.
    let body = gzip(&zstd_rle_frame(0, 64));
    let budget = budget(MIB, unlimited);
    let mut meter = meter(&[Compression::Gzip, Compression::Zstd], true, &budget);
    assert!(matches!(
        feed(&mut meter, &body, usize::MAX).1,
        Err(DecodeFailure::DecodesTooLarge { .. })
    ));
}

/// gzip that inflates to megabytes of zstd frames which decode to nothing:
/// the reader would end up with no bytes, having decompressed all of them.
#[test]
fn layer_in_between_is_bounded_too() {
    let frames = zstd_empty_frame().repeat(400_000);
    assert!(frames.len() as u64 > 2 * MIB);
    assert_eq!(zstd::decode_all(&frames[..]).unwrap().len(), 0);
    let body = gzip(&frames);
    assert!((body.len() as u64) < 64 * KIB, "{}", body.len());

    let layers = [Compression::Gzip, Compression::Zstd];
    let in_memory = budget(MIB, unlimited);
    assert!(matches!(
        feed(&mut meter(&layers, true, &in_memory), &body, usize::MAX).1,
        Err(DecodeFailure::DecodesTooLarge { .. })
    ));
    let on_disk = budget(u64::MAX, |_| MIB);
    assert!(matches!(
        feed(&mut meter(&layers, false, &on_disk), &body, usize::MAX).1,
        Err(DecodeFailure::OverRatio { .. })
    ));
    assert_eq!(on_disk.decoded.load(Ordering::Relaxed), 0);
}

#[test]
fn body_that_is_not_the_format_fails() {
    for layer in ALL {
        let budget = budget(MIB, unlimited);
        let mut meter = meter(&[layer], true, &budget);
        let (_, result) = feed(&mut meter, b"<!DOCTYPE html><html>not found</html>", 5);
        let failure = result.unwrap_err();
        assert!(
            matches!(&failure, DecodeFailure::Invalid { format, .. } if format == layer.name()),
            "{layer:?}: {failure:?}"
        );
        assert!(
            failure.to_string().starts_with(&format!(
                "response body from https://conda.example/t/[redacted]/linux-64/data is not valid {} data: ",
                layer.name()
            )),
            "{failure}"
        );
    }
}

/// A reader that stops at the end of the first member would take what
/// follows it or leave it. What this cannot decompress it cannot count, so it
/// fails rather than guess.
#[test]
fn bytes_after_the_last_member_fail() {
    for layer in ALL {
        let mut body = compress(layer, &sample(10_000));
        body.extend_from_slice(b"trailing bytes that are not a member");
        let budget = budget(MIB, unlimited);
        let mut meter = meter(&[layer], true, &budget);
        let (_, result) = feed(&mut meter, &body, usize::MAX);
        assert!(
            matches!(result, Err(DecodeFailure::Invalid { .. })),
            "{layer:?}: {result:?}"
        );
    }
}

/// A body that stops short is the reader's to report: nothing more was
/// decompressed than was counted, and a response with no body at all, such
/// as a `304`, is not an error.
#[test]
fn truncated_or_empty_body_passes() {
    for layer in ALL {
        let body = compress(layer, &sample(100_000));
        let budget = budget(MIB, unlimited);
        let mut meter = meter(&[layer], true, &budget);
        assert_eq!(feed(&mut meter, &body[..body.len() / 2], 100).1, Ok(()));
        assert!(budget.decoded.load(Ordering::Relaxed) <= 100_000);

        let mut meter = self::meter(&[layer], true, &budget);
        assert_eq!(feed(&mut meter, b"", 1).1, Ok(()));
    }
}

#[test]
fn responses_of_one_budget_share_the_ratio_limit() {
    let data = vec![b' '; 100_000];
    let budget = budget(MIB, |_| 250_000);
    for _ in 0..2 {
        let mut meter = meter(&[Compression::Zstd], true, &budget);
        assert_eq!(feed(&mut meter, &zstd(&data), usize::MAX).1, Ok(()));
    }
    // Each is under the limit, and the third takes them over it together.
    let mut meter = meter(&[Compression::Bzip2], true, &budget);
    let (_, result) = feed(&mut meter, &bzip2(&data), usize::MAX);
    assert!(
        matches!(result, Err(DecodeFailure::OverRatio { limit: 250_000, .. })),
        "{result:?}"
    );

    // The bytes received raise it for all of them.
    let budget = self::budget(MIB, hundredfold);
    let mut honest = self::meter(&[Compression::Zstd], true, &budget);
    let body = zstd(&sample(900_000));
    assert!(body.len() > 9_000, "{}", body.len());
    assert_eq!(feed(&mut honest, &body, usize::MAX).1, Ok(()));
    let mut small = self::meter(&[Compression::Zstd], true, &budget);
    assert_eq!(
        feed(&mut small, &zstd(&vec![0; 200_000]), usize::MAX).1,
        Ok(())
    );
}

#[test]
fn body_held_in_memory_is_bounded_as_sent() {
    let budget = budget(100_000, unlimited);
    let mut meter = meter(&[], true, &budget);
    let (given, result) = feed(&mut meter, &vec![b'x'; 150_000], 30_000);
    assert_eq!(given, 90_000);
    assert_eq!(
        result.unwrap_err().to_string(),
        "response body from https://conda.example/t/[redacted]/linux-64/data is larger than 97.7 KiB"
    );
    // One that goes to a file is as large as the server makes it, like any
    // download, and what was not compressed is not counted as decompressed.
    let mut meter = self::meter(&[], false, &self::budget(100_000, |_| 0));
    assert_eq!(feed(&mut meter, &vec![b'x'; 150_000], 30_000).1, Ok(()));
}

#[test]
fn failed_body_stays_failed() {
    let budget = budget(MIB, unlimited);
    let mut meter = meter(&[Compression::Zstd], true, &budget);
    let failure = meter.admit(&zstd_rle_frame(0, 64)).unwrap_err();
    assert_eq!(meter.admit(b""), Err(failure.clone()));
    assert_eq!(meter.admit(&zstd(b"fine")), Err(failure.clone()));

    // The budget keeps the first failure of its responses.
    let mut other = self::meter(&[Compression::Gzip], true, &budget);
    assert!(matches!(
        other.admit(b"not gzip at all"),
        Err(DecodeFailure::Invalid { .. })
    ));
    assert_eq!(budget.failure(), Some(&failure));
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .no_gzip()
        .no_zstd()
        .build()
        .unwrap()
}

#[tokio::test]
async fn bounded_response_keeps_its_url_status_headers_and_body() {
    let mut server = mockito::Server::new_async().await;
    let body = zstd(&sample(200_000));
    let mock = server
        .mock("GET", "/linux-64/repodata_shards.msgpack.zst")
        .with_status(203)
        .with_header("etag", "\"abc\"")
        .with_header("cache-control", "public, max-age=30")
        .with_body(&body)
        .create_async()
        .await;
    let url = format!("{}/linux-64/repodata_shards.msgpack.zst", server.url());
    let response = client().get(&url).send().await.unwrap();

    let budget = budget(MIB, hundredfold);
    let plan = DecodePlan {
        layers: vec![Compression::Zstd],
        in_memory: true,
        bodiless: false,
    };
    let bounded = bound_decoding(response, &plan, &budget).unwrap();
    assert_eq!(bounded.url().as_str(), url);
    assert_eq!(bounded.status(), 203);
    assert_eq!(bounded.headers()["etag"], "\"abc\"");
    assert_eq!(bounded.headers()["cache-control"], "public, max-age=30");
    assert_eq!(
        bounded.headers()["content-length"],
        body.len().to_string().as_str()
    );
    assert_eq!(bounded.bytes().await.unwrap(), body);
    assert_eq!(budget.decoded.load(Ordering::Relaxed), 200_000);
    assert_eq!(budget.failure(), None);
    mock.assert_async().await;
}

#[tokio::test]
async fn bounded_response_fails_its_body_with_the_limit() {
    let mut server = mockito::Server::new_async().await;
    let _mock = server
        .mock("GET", "/noarch/repodata.json.bz2")
        .match_query(mockito::Matcher::Any)
        .with_body(bzip2(&vec![b' '; 2 * MIB as usize]))
        .create_async()
        .await;
    let url = format!("{}/noarch/repodata.json.bz2?token=secret", server.url());
    let response = client().get(&url).send().await.unwrap();

    let budget = budget(MIB, hundredfold);
    let plan = DecodePlan {
        layers: vec![Compression::Bzip2],
        in_memory: false,
        bodiless: false,
    };
    let bounded = bound_decoding(response, &plan, &budget).unwrap();
    let err = bounded.bytes().await.unwrap_err();
    let failure = budget.failure().expect("the budget records the failure");
    assert_eq!(
        failure.to_string(),
        format!(
            "response body from {}/noarch/repodata.json.bz2?token=[redacted] decompresses to more than the 256.0 KiB that the extract_max_ratio setting allows",
            server.url()
        )
    );
    // The reader's error carries it too, for a reader that reports its source.
    let mut source = err.source();
    let mut found = false;
    while let Some(cause) = source {
        found |= cause.downcast_ref::<DecodeFailure>() == Some(failure);
        source = cause.source();
    }
    assert!(found, "{err:?}");
}

/// A body its reader would hold in memory is not read when it says it is too
/// large, and one that is streamed to a file is not held to that limit.
#[tokio::test]
async fn bounded_response_that_declares_too_much_is_not_read() {
    let mut server = mockito::Server::new_async().await;
    let _mock = server
        .mock("GET", "/noarch/repodata_shards.msgpack.zst")
        .with_body(vec![0; 2 * MIB as usize])
        .create_async()
        .await;
    let url = format!("{}/noarch/repodata_shards.msgpack.zst", server.url());

    let budget = budget(MIB, hundredfold);
    let held = DecodePlan {
        layers: vec![],
        in_memory: true,
        bodiless: false,
    };
    let response = client().get(&url).send().await.unwrap();
    assert_eq!(response.content_length(), Some(2 * MIB));
    let err = bound_decoding(response, &held, &budget).unwrap_err();
    let expected = format!("response body from {url} is larger than 1.0 MiB");
    assert_eq!(err.to_string(), expected);
    let failure = budget.failure().map(ToString::to_string);
    assert_eq!(failure, Some(expected.clone()));

    let streamed = DecodePlan::default();
    let response = client().get(&url).send().await.unwrap();
    let bounded = bound_decoding(response, &streamed, &budget).unwrap();
    assert_eq!(bounded.bytes().await.unwrap().len(), 2 * MIB as usize);

    // The answer to a HEAD, or a 304, says how long the body it stands for
    // is, and has none: what it says is not held against it. Bytes that
    // arrive all the same are.
    let budget = self::budget(MIB, hundredfold);
    let bodiless = DecodePlan {
        bodiless: true,
        ..held
    };
    let response = client().get(&url).send().await.unwrap();
    let bounded = bound_decoding(response, &bodiless, &budget).unwrap();
    assert_eq!(budget.failure(), None);
    bounded.bytes().await.unwrap_err();
    let failure = budget.failure().map(ToString::to_string);
    assert_eq!(failure, Some(expected));
}

/// A download that fails is not counted: its reader is given the error and
/// asks again, and the second copy of the file is the only one there is.
#[test]
fn download_that_fails_is_taken_out_of_the_budget() {
    // 200 KiB from a few bytes, which the floor of 256 KiB allows once.
    let body = zstd(&vec![0; 200 * KIB as usize]);
    let budget = budget(MIB, hundredfold);
    fn counted(budget: &DecodeBudget) -> (u64, u64) {
        (
            budget.received.load(Ordering::Relaxed),
            budget.decoded.load(Ordering::Relaxed),
        )
    }

    let mut first = meter(&[Compression::Zstd], false, &budget);
    assert_eq!(feed(&mut first, &body, usize::MAX).1, Ok(()));
    assert_eq!(counted(&budget), (body.len() as u64, 200 * KIB));
    first.release();
    assert_eq!(counted(&budget), (0, 0));
    // Releasing twice takes nothing more.
    first.release();
    assert_eq!(counted(&budget), (0, 0));

    let mut again = meter(&[Compression::Zstd], false, &budget);
    assert_eq!(feed(&mut again, &body, usize::MAX).1, Ok(()));
    assert_eq!(counted(&budget), (body.len() as u64, 200 * KIB));

    // A download that succeeded stays counted, so a third copy is too much.
    let mut third = meter(&[Compression::Zstd], false, &budget);
    let (_, result) = feed(&mut third, &body, usize::MAX);
    assert!(
        matches!(result, Err(DecodeFailure::OverRatio { .. })),
        "{result:?}"
    );
}

/// The same through a response whose body ends in an error, as one does
/// when the connection drops: nothing of it stays counted, no failure is
/// recorded for the budget, and the body ends there.
#[tokio::test]
async fn bounded_response_whose_download_fails_is_not_counted() {
    let body = zstd(&vec![0; 200 * KIB as usize]);
    let dropped = futures_util::stream::iter([
        Ok(body.clone()),
        Err(io::Error::new(io::ErrorKind::ConnectionReset, "dropped")),
        Ok(body.clone()),
    ]);
    let response = ::http::Response::builder()
        .url(url::Url::parse("https://conda.example/noarch/repodata.json.zst").unwrap())
        .body(Body::wrap_stream(dropped))
        .unwrap();

    let budget = budget(MIB, hundredfold);
    let plan = DecodePlan {
        layers: vec![Compression::Zstd],
        ..Default::default()
    };
    let bounded = bound_decoding(response.into(), &plan, &budget).unwrap();
    let mut chunks = bounded.bytes_stream();
    assert_eq!(chunks.next().await.unwrap().unwrap(), body);
    assert_eq!(budget.decoded.load(Ordering::Relaxed), 200 * KIB);
    chunks.next().await.unwrap().unwrap_err();
    assert_eq!(budget.received.load(Ordering::Relaxed), 0);
    assert_eq!(budget.decoded.load(Ordering::Relaxed), 0);
    assert_eq!(budget.failure(), None);
    assert!(chunks.next().await.is_none());
}
