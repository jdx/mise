//! Bounds what a response decompresses to when another library reads it.
//!
//! [`buffer_body`](super::buffer_body) bounds a body mise reads itself. A
//! library that is handed a client reads its own responses and decompresses
//! some of them: rattler unpacks conda repodata that is zstd or bzip2 on the
//! server, and gzip on the wire. [`bound_decoding`] decompresses the same
//! bytes as they arrive, throws the output away, and fails the body before the
//! reader is given the chunk that takes it past the limit.
//!
//! The client has to be one that leaves `Content-Encoding` alone
//! ([`Client::undecoded`](super::Client::undecoded)): the limit on what the
//! responses decompress to is a multiple of the bytes received, which a
//! client that inflates them itself does not report.

use std::io::{self, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use futures_util::{StreamExt, future};
use jdx_err::Result;
use reqwest::{Body, Response, ResponseBuilderExt};

use super::{MAX_BODY_BYTES, log_url};

/// A format the reader of a response decompresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compression {
    Gzip,
    Zstd,
    Bzip2,
}

impl Compression {
    fn name(self) -> &'static str {
        match self {
            Self::Gzip => "gzip",
            Self::Zstd => "zstd",
            Self::Bzip2 => "bzip2",
        }
    }
}

/// What the reader of a response does with its body.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DecodePlan {
    /// The formats the reader decompresses, outermost first: what the body
    /// was sent in, then what the file it holds is in.
    pub layers: Vec<Compression>,
    /// Whether the reader holds the body and what it decompresses to in
    /// memory, rather than streaming them to a file.
    pub in_memory: bool,
    /// Whether the response has no body whatever its headers say: the answer
    /// to a HEAD, or a 304. Its `Content-Length` is that of the body it
    /// stands for, which over HTTP/2 is reported as the length of this one,
    /// so it is not held to the limit. Bytes that arrive all the same are.
    pub bodiless: bool,
}

/// The limits one [`DecodeBudget`] holds its responses to.
#[derive(Debug, Clone, Copy)]
pub struct DecodeLimits {
    /// The most bytes of one response its reader may hold in memory: as they
    /// were sent, and after each layer of decompression.
    pub in_memory: u64,
    /// The most bytes all the responses together may decompress to, for the
    /// bytes received of the ones that are compressed.
    pub decoded: fn(received: u64) -> u64,
}

impl Default for DecodeLimits {
    /// [`MAX_BODY_BYTES`] in memory, as for a body mise reads itself, and what
    /// `extract_max_ratio` lets an archive of the size received unpack to.
    fn default() -> Self {
        Self {
            in_memory: MAX_BODY_BYTES as u64,
            decoded: crate::file::extract_limit_for_size,
        }
    }
}

/// What the responses of one client have decompressed to so far. They share
/// one limit, as the archives of one install do, because the server chooses
/// how many of them there are: a hundred responses that each stay under a
/// limit of their own are a hundred times that limit.
///
/// A response whose download fails is taken out of the count again. Its
/// reader is given the error and keeps nothing of it, and asking for it a
/// second time must not count the same file twice.
#[derive(Debug, Default)]
pub struct DecodeBudget {
    limits: DecodeLimits,
    /// Bytes received of the responses that are decompressed.
    received: AtomicU64,
    /// Bytes those responses decompressed to.
    decoded: AtomicU64,
    failure: OnceLock<DecodeFailure>,
}

impl DecodeBudget {
    pub fn new(limits: DecodeLimits) -> Arc<Self> {
        Arc::new(Self {
            limits,
            ..Default::default()
        })
    }

    /// The first response that went over a limit, if one has. The reader's own
    /// error for that body may not say why it failed, and once one has failed
    /// there is no use in asking the same server for more.
    pub fn failure(&self) -> Option<&DecodeFailure> {
        self.failure.get()
    }

    /// Records `failure` as the one [`Self::failure`] returns, unless a
    /// response failed before, and hands it back.
    pub fn fail(&self, failure: DecodeFailure) -> DecodeFailure {
        self.failure.get_or_init(|| failure.clone());
        failure
    }
}

/// Why [`bound_decoding`] failed a response body.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DecodeFailure {
    #[error("response body from {url} is larger than {}", iec(*.limit))]
    TooLarge { url: String, limit: u64 },
    #[error("response body from {url} decompresses to more than {}", iec(*.limit))]
    DecodesTooLarge { url: String, limit: u64 },
    #[error(
        "response body from {url} decompresses to more than the {} that the extract_max_ratio setting allows",
        iec(*.limit)
    )]
    OverRatio { url: String, limit: u64 },
    #[error("response body from {url} is not valid {format} data: {reason}")]
    Invalid {
        url: String,
        format: String,
        reason: String,
    },
    #[error("response from {url} has Content-Encoding {encoding:?}, which was not asked for")]
    UnrequestedEncoding { url: String, encoding: String },
}

impl DecodeFailure {
    /// For the response from `url` whose `Content-Encoding` header holds
    /// `encoding`, which the request did not ask for and nothing decodes for
    /// the reader of the body.
    pub fn unrequested_encoding(url: &url::Url, encoding: &reqwest::header::HeaderValue) -> Self {
        Self::UnrequestedEncoding {
            url: log_url(url).into_owned(),
            encoding: String::from_utf8_lossy(encoding.as_bytes()).into_owned(),
        }
    }
}

fn iec(bytes: u64) -> String {
    bytesize::ByteSize::b(bytes).display().iec().to_string()
}

/// The response a body belongs to, for the counters of its layers.
#[derive(Clone)]
struct Scope {
    url: Arc<str>,
    in_memory: bool,
    budget: Arc<DecodeBudget>,
    /// What this response has added to the budget's `decoded`.
    decoded: Arc<AtomicU64>,
}

impl Scope {
    /// Fails when a layer that has produced `produced` bytes for this
    /// response, `added` of them just now, has produced too much.
    fn admit(&self, produced: u64, added: u64, last: bool) -> Result<(), DecodeFailure> {
        let limits = &self.budget.limits;
        if self.in_memory && produced > limits.in_memory {
            return Err(DecodeFailure::DecodesTooLarge {
                url: self.url.to_string(),
                limit: limits.in_memory,
            });
        }
        let limit = (limits.decoded)(self.budget.received.load(Ordering::Relaxed));
        // What the reader ends up with counts against the budget. A layer in
        // between is never kept, so it only has to fit the budget on its own.
        let total = if last {
            self.decoded.fetch_add(added, Ordering::Relaxed);
            self.budget
                .decoded
                .fetch_add(added, Ordering::Relaxed)
                .saturating_add(added)
        } else {
            produced
        };
        if total > limit {
            return Err(DecodeFailure::OverRatio {
                url: self.url.to_string(),
                limit,
            });
        }
        Ok(())
    }
}

/// Counts what one layer decompresses to, and passes it on to the next layer.
struct Gauge {
    produced: u64,
    scope: Scope,
    /// `None` for the last layer, whose output nothing reads.
    next: Option<Box<dyn Write + Send>>,
}

impl Write for Gauge {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let added = buf.len() as u64;
        self.produced = self.produced.saturating_add(added);
        self.scope
            .admit(self.produced, added, self.next.is_none())
            .map_err(io::Error::other)?;
        if let Some(next) = &mut self.next {
            next.write_all(buf)?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        match &mut self.next {
            Some(next) => next.flush(),
            None => Ok(()),
        }
    }
}

/// bzip2 as a writer that has passed on everything its input decompresses to
/// by the time `write` returns, and that goes on to the streams that follow
/// the first. `bzip2::write::BzDecoder` holds output back until it is given
/// more input, and takes nothing after the first stream.
struct Bunzip<W> {
    stream: bzip2::Decompress,
    /// The stream ended, so the next input starts another.
    ended: bool,
    scratch: Vec<u8>,
    next: W,
}

impl<W> Bunzip<W> {
    fn new(next: W) -> Self {
        Self {
            stream: bzip2::Decompress::new(false),
            ended: false,
            scratch: vec![0; 64 * 1024],
            next,
        }
    }
}

impl<W: Write> Write for Bunzip<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut input = buf;
        loop {
            if self.ended {
                if input.is_empty() {
                    break;
                }
                self.stream = bzip2::Decompress::new(false);
                self.ended = false;
            }
            let (read, written) = (self.stream.total_in(), self.stream.total_out());
            let status = self
                .stream
                .decompress(input, &mut self.scratch)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
            let read = (self.stream.total_in() - read) as usize;
            let written = (self.stream.total_out() - written) as usize;
            self.next.write_all(&self.scratch[..written])?;
            input = &input[read..];
            match status {
                bzip2::Status::StreamEnd => self.ended = true,
                // Nothing read and nothing written: the rest of the stream is
                // in input that has not arrived.
                _ if read == 0 && written == 0 => {
                    if input.is_empty() {
                        break;
                    }
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "the decoder stopped before the end of its input",
                    ));
                }
                _ => {}
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.next.flush()
    }
}

/// The decoders of `layers`, each writing through a [`Gauge`] into the next.
/// `None` when the reader decompresses nothing.
fn decoder(layers: &[Compression], scope: &Scope) -> io::Result<Option<Box<dyn Write + Send>>> {
    let mut next = None;
    for layer in layers.iter().rev() {
        let gauge = Gauge {
            produced: 0,
            scope: scope.clone(),
            next: next.take(),
        };
        // Each of these decompresses every member, frame or stream of its
        // input, which is at least as much as a reader that stops after the
        // first, and fails on input that is not one.
        next = Some(match layer {
            Compression::Gzip => {
                Box::new(flate2::write::MultiGzDecoder::new(gauge)) as Box<dyn Write + Send>
            }
            Compression::Zstd => Box::new(zstd::stream::write::Decoder::new(gauge)?),
            Compression::Bzip2 => Box::new(Bunzip::new(gauge)),
        });
    }
    Ok(next)
}

/// Counts a body as it arrives, and what it decompresses to.
struct Meter {
    scope: Scope,
    received: u64,
    /// What this response has added to the budget's `received`.
    counted: u64,
    format: String,
    decoder: Option<Box<dyn Write + Send>>,
    failure: Option<DecodeFailure>,
}

impl Meter {
    fn new(url: &url::Url, plan: &DecodePlan, budget: &Arc<DecodeBudget>) -> io::Result<Self> {
        let scope = Scope {
            url: log_url(url).into(),
            in_memory: plan.in_memory,
            budget: budget.clone(),
            decoded: Arc::default(),
        };
        Ok(Self {
            decoder: decoder(&plan.layers, &scope)?,
            format: plan
                .layers
                .iter()
                .map(|layer| layer.name())
                .collect::<Vec<_>>()
                .join("+"),
            scope,
            received: 0,
            counted: 0,
            failure: None,
        })
    }

    /// Fails if `chunk` takes the body, or what it decompresses to, past a
    /// limit. A body that has failed stays failed.
    fn admit(&mut self, chunk: &[u8]) -> Result<(), DecodeFailure> {
        if let Some(failure) = &self.failure {
            return Err(failure.clone());
        }
        let measured = self.measure(chunk);
        if let Err(failure) = &measured {
            self.failure = Some(self.scope.budget.fail(failure.clone()));
            // The decoder may be mid-write, and is not used again.
            self.decoder = None;
        }
        measured
    }

    /// Takes what this response added out of the budget: its download
    /// failed, so its reader keeps none of it and may ask for it again.
    fn release(&mut self) {
        let budget = &self.scope.budget;
        let counted = std::mem::take(&mut self.counted);
        budget.received.fetch_sub(counted, Ordering::Relaxed);
        let decoded = self.scope.decoded.swap(0, Ordering::Relaxed);
        budget.decoded.fetch_sub(decoded, Ordering::Relaxed);
        self.decoder = None;
    }

    fn measure(&mut self, chunk: &[u8]) -> Result<(), DecodeFailure> {
        let budget = &self.scope.budget;
        let added = chunk.len() as u64;
        self.received = self.received.saturating_add(added);
        if self.scope.in_memory && self.received > budget.limits.in_memory {
            return Err(DecodeFailure::TooLarge {
                url: self.scope.url.to_string(),
                limit: budget.limits.in_memory,
            });
        }
        let Some(decoder) = &mut self.decoder else {
            return Ok(());
        };
        budget.received.fetch_add(added, Ordering::Relaxed);
        self.counted = self.counted.saturating_add(added);
        // The flush makes each decoder hand over what it was keeping, so the
        // count is of everything `chunk` and the chunks before it hold.
        decoder
            .write_all(chunk)
            .and_then(|()| decoder.flush())
            .map_err(|err| {
                let over_limit = err
                    .get_ref()
                    .and_then(|inner| inner.downcast_ref::<DecodeFailure>());
                match over_limit {
                    Some(failure) => failure.clone(),
                    None => DecodeFailure::Invalid {
                        url: self.scope.url.to_string(),
                        format: self.format.clone(),
                        reason: err.to_string(),
                    },
                }
            })
    }
}

/// `response` with a body that fails, with a [`DecodeFailure`], before it
/// yields the chunk that takes it past a limit of `budget`: the body itself
/// if its reader holds it in memory, and what the layers of `plan` decompress
/// it to. The URL, status and headers are those of `response`.
///
/// Fails without reading a body its reader would hold in memory that says it
/// is larger than the limit, as [`buffer_body`](super::buffer_body) does,
/// unless `plan` says the response has no body.
///
/// The body also fails when it is not what `plan` says it is, since a reader
/// that could decompress what this could not would do so unchecked.
pub fn bound_decoding(
    mut response: Response,
    plan: &DecodePlan,
    budget: &Arc<DecodeBudget>,
) -> Result<Response> {
    type BoxError = Box<dyn std::error::Error + Send + Sync>;

    let url = response.url().clone();
    let limit = budget.limits.in_memory;
    if plan.in_memory
        && !plan.bodiless
        && response
            .content_length()
            .is_some_and(|length| length > limit)
    {
        let url = log_url(&url).into_owned();
        return Err(budget.fail(DecodeFailure::TooLarge { url, limit }).into());
    }
    let meter = Meter::new(&url, plan, budget)?;
    let status = response.status();
    let version = response.version();
    let headers = std::mem::take(response.headers_mut());
    // The body ends with its first error: the one the server's stream ended
    // on, or the chunk that took it past a limit.
    let chunks = response
        .bytes_stream()
        .scan((meter, false), |(meter, over), chunk| {
            if *over {
                return future::ready(None);
            }
            let chunk = match chunk {
                Ok(chunk) => meter.admit(&chunk).map(|()| chunk).map_err(BoxError::from),
                Err(err) => {
                    meter.release();
                    Err(BoxError::from(err))
                }
            };
            *over = chunk.is_err();
            future::ready(Some(chunk))
        });
    let body = Body::wrap_stream(chunks);
    let mut bounded = ::http::Response::builder()
        .status(status)
        .version(version)
        .url(url)
        .body(body)?;
    *bounded.headers_mut() = headers;
    Ok(bounded.into())
}

#[cfg(test)]
mod tests;
