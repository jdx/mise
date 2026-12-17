//! Listing an artifact as it arrives, for a caller that receives it in chunks
//! and cannot block on [`Read`], such as mise-versions' Worker reading a
//! streamed download in WebAssembly.
//!
//! [`Lister`] hashes every chunk for the artifact's sha256 and, for tar and
//! single-file formats, decodes it at once: the decompressor is driven chunk
//! by chunk and the tar stream goes through jdx-tar's push reader, which
//! runs the same parser as the pull reader [`list`](crate::list) uses. Only
//! the decoders' own state is held, never the artifact, so an artifact can be
//! larger than the memory of whoever lists it.
//!
//! A zip names its entries in a central directory at its end, so a zip is
//! held until [`Lister::finish`] and read then as [`list`](crate::list)
//! reads it, up to [`MAX_ZIP_BYTES`].
//!
//! The list is the one [`list_checked`](crate::list_checked) makes of the
//! whole artifact, under the same limits. lzma-rust2's push decoder cannot
//! read an xz block that chains more than one filter before LZMA2 (such as
//! `xz --x86 --delta`), so when the first block is one, the xz is held and
//! read with its pull decoder at the end instead, as a zip is, up to
//! [`MAX_ZIP_BYTES`]. A block of that kind found in a chunk fed after the
//! first 64 KiB is refused with [`Error::Unstreamable`].

use std::io::{self, Read, Seek, SeekFrom};

use sha2::{Digest, Sha256};

use crate::{
    APPLEDOUBLE_MAGIC, ArchiveList, Budget, Entry, Error, Format, Kind, VERSION, ZSTD_MAX_WINDOW,
    invalid, is_appledouble_name, list_decoded, list_zip, os_bytes, past_ratio, utf8_path,
};

/// The largest zip a [`Lister`] holds to read its central directory, and the
/// largest xz it holds when it has to read one whole.
pub const MAX_ZIP_BYTES: u64 = 64 * 1024 * 1024;

/// How much of the start of an xz is kept, in case its first block needs the
/// pull decoder. That block's header follows the 12-byte stream header, so
/// it is in the first chunk that takes the input past this, if not before.
const XZ_HEAD: usize = 64 * 1024;

/// How much decoded data a decoder hands on at a time.
const OUT_CHUNK: usize = 64 * 1024;

/// Lists an artifact fed to it in chunks; see the [module docs](self).
///
/// Errors wait for [`finish`](Self::finish): until the whole artifact has
/// been hashed, an archive that does not read may only be the wrong bytes,
/// and [`Error::ChecksumMismatch`] says so. After an error the rest of the
/// input is only hashed.
pub struct Lister {
    format: Format,
    expected: String,
    declared: Option<u64>,
    /// Replaces the decoding budget [`Budget::for_artifact`] gives, for tests.
    fixed_bytes: Option<u64>,
    hasher: Sha256,
    fed: u64,
    failed: Option<Error>,
    body: Body,
    /// The input before the chunk being fed, while it is the start of an xz
    /// no longer than [`XZ_HEAD`].
    xz_head: Option<Vec<u8>>,
}

enum Body {
    Tar(Box<Decoder>, Box<TarSink>),
    File(Box<Decoder>, FileHash),
    Zip(ZipBuffer),
    /// An xz held to be read whole at the end.
    HeldXz(ZipBuffer),
    /// After an error.
    Done,
}

/// Whether a decoder should go on: a tar ends at its end-of-archive marker,
/// and what follows is not decoded, as the pull reader never reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Flow {
    More,
    Stop,
}

impl Lister {
    /// Starts listing an artifact read as `format` whose sha256 should be
    /// `expected` (hex, either case). `size` is its length when known, such
    /// as a download's Content-Length.
    ///
    /// The archive may unpack to 100 times its size (and always to 256 MiB),
    /// as for [`list`](crate::list). Without `size` that is checked against
    /// the bytes fed so far, so an archive whose start unpacks to far more
    /// than the rest can be refused where [`list`](crate::list) lists it.
    pub fn new(format: Format, expected: &str, size: Option<u64>) -> Self {
        let mut lister = Self {
            format,
            expected: expected.to_ascii_lowercase(),
            declared: size,
            fixed_bytes: None,
            hasher: Sha256::new(),
            fed: 0,
            failed: None,
            xz_head: matches!(format, Format::TarXz | Format::Xz).then(Vec::new),
            body: match format {
                Format::Zip => Body::Zip(ZipBuffer::default()),
                format if format.is_tar() => Body::Tar(
                    Box::new(Decoder::new(format)),
                    Box::new(TarSink::new(Budget::for_artifact(0))),
                ),
                format => Body::File(Box::new(Decoder::new(format)), FileHash::default()),
            },
        };
        if format == Format::Zip && size.is_some_and(|size| size > MAX_ZIP_BYTES) {
            lister.fail(zip_too_large());
        }
        lister
    }

    /// As [`new`](Self::new), with a fixed decoding budget.
    #[cfg(test)]
    pub(crate) fn within(format: Format, expected: &str, budget: Budget) -> Self {
        let mut lister = Self::new(format, expected, None);
        lister.fixed_bytes = Some(budget.bytes);
        if let Body::Tar(_, tar) = &mut lister.body {
            tar.budget = budget;
        }
        lister
    }

    /// Feeds the next `chunk` of the artifact. Chunks may split it anywhere.
    pub fn feed(&mut self, chunk: &[u8]) {
        self.hasher.update(chunk);
        self.fed = self.fed.saturating_add(chunk.len() as u64);
        if self.failed.is_some() {
            return;
        }
        if let Some(declared) = self.declared
            && self.fed > declared
        {
            return self.fail(invalid(format!("it is longer than {declared} bytes")));
        }
        let limit = self.byte_limit();
        let result = match &mut self.body {
            Body::Tar(decoder, tar) => {
                if tar.ended {
                    Ok(())
                } else {
                    decoder
                        .feed(chunk, &mut |bytes| tar.feed(bytes, limit))
                        .map(drop)
                }
            }
            Body::File(decoder, file) => decoder
                .feed(chunk, &mut |bytes| file.update(bytes, limit))
                .map(drop),
            Body::Zip(zip) | Body::HeldXz(zip) => zip.push(chunk),
            Body::Done => Ok(()),
        };
        match result {
            Ok(()) => {
                if let Some(head) = &mut self.xz_head {
                    if head.len() + chunk.len() <= XZ_HEAD {
                        head.extend_from_slice(chunk);
                    } else {
                        self.xz_head = None;
                    }
                }
            }
            Err(err) if needs_pull_xz(&err) => match self.xz_head.take() {
                // The head and this chunk are all of the input so far: hold
                // them, and the rest as it comes.
                Some(head) => {
                    let mut held = ZipBuffer::default();
                    match held.push(&head).and_then(|()| held.push(chunk)) {
                        Ok(()) => self.body = Body::HeldXz(held),
                        Err(err) => self.fail(err),
                    }
                }
                None => self.fail(unstreamable(err)),
            },
            Err(err) => self.fail(err),
        }
    }

    /// Ends the artifact: checks its sha256, then finishes reading it.
    pub fn finish(mut self) -> Result<ArchiveList, Error> {
        let actual = hex::encode(std::mem::take(&mut self.hasher).finalize());
        if actual != self.expected {
            return Err(Error::ChecksumMismatch {
                expected: self.expected,
                actual,
            });
        }
        if let Some(declared) = self.declared
            && self.fed != declared
        {
            return Err(invalid(format!(
                "it is {} bytes, not the {declared} declared",
                self.fed
            )));
        }
        let limit = self.byte_limit();
        if let Some(err) = self.failed {
            return Err(err);
        }
        let entries = match self.body {
            Body::Tar(mut decoder, mut tar) => {
                if !tar.ended {
                    decoder
                        .finish(&mut |bytes| tar.feed(bytes, limit))
                        .map_err(unstreamable)?;
                }
                tar.finish(limit)?
            }
            Body::File(mut decoder, mut file) => {
                decoder
                    .finish(&mut |bytes| file.update(bytes, limit))
                    .map_err(unstreamable)?;
                vec![Entry {
                    path: String::new(),
                    kind: Kind::File,
                    mode: None,
                    target: None,
                    sha256: Some(hex::encode(file.hasher.finalize())),
                    appledouble: false,
                }]
            }
            Body::Zip(zip) => {
                let len = zip.len;
                let mut budget = Budget::for_artifact(0);
                budget.bytes = self.fixed_bytes.unwrap_or(Budget::bytes_for(len));
                list_zip(zip.reader(), &mut budget)?
            }
            Body::HeldXz(held) => {
                let mut budget = Budget::for_artifact(0);
                budget.bytes = self.fixed_bytes.unwrap_or(Budget::bytes_for(held.len));
                let stream = lzma_rust2::XzReader::new(held.reader(), false);
                list_decoded(self.format, stream, budget)?
            }
            // Only after an error, returned above.
            Body::Done => return Err(invalid("the listing stopped")),
        };
        Ok(ArchiveList {
            v: VERSION,
            format: self.format.name().to_string(),
            sha256: actual,
            entries,
        })
    }

    /// How much the archive may unpack to: by its declared size, or by what
    /// has been fed so far.
    fn byte_limit(&self) -> u64 {
        self.fixed_bytes
            .unwrap_or_else(|| Budget::bytes_for(self.declared.unwrap_or(self.fed)))
    }

    fn fail(&mut self, err: Error) {
        self.failed.get_or_insert(err);
        self.body = Body::Done;
    }
}

fn zip_too_large() -> Error {
    Error::TooLarge(format!(
        "a zip, or an xz whose blocks chain filters, is read whole, and this one is over {MAX_ZIP_BYTES} bytes"
    ))
}

/// `err`, or [`Error::Unstreamable`] if it is lzma-rust2's push decoder
/// refusing chained filters when it is too late to read the xz whole.
fn unstreamable(err: Error) -> Error {
    if needs_pull_xz(&err) {
        Error::Unstreamable(format!(
            "an xz block past the first {XZ_HEAD} bytes chains more than one filter before LZMA2, which only a whole-artifact list reads"
        ))
    } else {
        err
    }
}

/// Whether `err` is lzma-rust2's push decoder refusing a block that chains
/// more than one filter before LZMA2, which its pull decoder reads.
fn needs_pull_xz(err: &Error) -> bool {
    matches!(err, Error::Invalid(why) if why.contains("multiple non-LZMA2 filters"))
}

/// Where decoded bytes go: the tar reader, or a single file's hash.
type Sink<'a> = dyn FnMut(&[u8]) -> Result<Flow, Error> + 'a;

/// A decompressor driven by the input it is given, reading what the pull
/// reader's decoders read: one gzip, xz or bzip2 stream, with what follows
/// it ignored, and every zstd frame.
struct Decoder {
    kind: DecoderKind,
    out: Vec<u8>,
    /// The stream has ended, so later input is ignored.
    ended: bool,
}

enum DecoderKind {
    Plain,
    Gz(Box<flate2::write::GzDecoder<Vec<u8>>>),
    Xz(Box<lzma_rust2::XzStream>),
    Bz2(bzip2::Decompress),
    Zst(Box<ZstdFrames>),
}

impl Decoder {
    fn new(format: Format) -> Self {
        let kind = match format {
            Format::TarGz | Format::Gz => {
                DecoderKind::Gz(Box::new(flate2::write::GzDecoder::new(Vec::new())))
            }
            Format::TarXz | Format::Xz => {
                DecoderKind::Xz(Box::new(lzma_rust2::XzStream::new(false)))
            }
            Format::TarBz2 | Format::Bz2 => DecoderKind::Bz2(bzip2::Decompress::new(false)),
            Format::TarZst | Format::Zst => DecoderKind::Zst(Box::default()),
            Format::Tar | Format::Raw | Format::Zip => DecoderKind::Plain,
        };
        let out = match kind {
            DecoderKind::Plain | DecoderKind::Gz(_) => Vec::new(),
            _ => vec![0; OUT_CHUNK],
        };
        Self {
            kind,
            out,
            ended: false,
        }
    }

    /// Decodes `input`, handing the output to `sink`.
    fn feed(&mut self, mut input: &[u8], sink: &mut Sink<'_>) -> Result<Flow, Error> {
        if self.ended {
            return Ok(Flow::More);
        }
        let out = &mut self.out;
        match &mut self.kind {
            DecoderKind::Plain => {
                if input.is_empty() {
                    return Ok(Flow::More);
                }
                sink(input)
            }
            DecoderKind::Gz(gz) => {
                while !input.is_empty() {
                    // The decoder keeps its last output until the next write
                    // or a flush, and that may be the end of the tar. What a
                    // failing write decoded still goes on first, as with xz:
                    // the pull reader stops at the end of the tar before it
                    // reads past it.
                    let written = io::Write::write(gz, input);
                    let flushed = io::Write::flush(gz);
                    if drain(gz.get_mut(), sink)? == Flow::Stop {
                        return Ok(Flow::Stop);
                    }
                    let n = written.map_err(invalid)?;
                    flushed.map_err(invalid)?;
                    if n == 0 {
                        // The member and its trailer are complete.
                        self.ended = true;
                        break;
                    }
                    input = &input[n..];
                }
                Ok(Flow::More)
            }
            DecoderKind::Xz(xz) => loop {
                // What a failing call decoded still goes on first: it may
                // hold the end of the tar, after which the error is moot.
                let before = xz.total_out();
                let result = xz.process(input, out, lzma_rust2::Action::Run);
                let produced = usize::try_from(xz.total_out() - before).map_err(invalid)?;
                if produced > 0 && sink(&out[..produced])? == Flow::Stop {
                    return Ok(Flow::Stop);
                }
                let step = result.map_err(invalid)?;
                input = &input[step.bytes_consumed..];
                if step.status == lzma_rust2::Status::StreamEnd {
                    self.ended = true;
                    return Ok(Flow::More);
                }
                if step.bytes_produced < out.len() {
                    if input.is_empty() {
                        return Ok(Flow::More);
                    }
                    if step.bytes_consumed == 0 && step.bytes_produced == 0 {
                        return Err(invalid("the xz decoder stopped taking input"));
                    }
                }
            },
            DecoderKind::Bz2(bz2) => loop {
                let (before_in, before_out) = (bz2.total_in(), bz2.total_out());
                let result = bz2.decompress(input, out);
                let consumed = usize::try_from(bz2.total_in() - before_in).map_err(invalid)?;
                let produced = usize::try_from(bz2.total_out() - before_out).map_err(invalid)?;
                // As for xz: what a failing call decoded goes on first.
                if produced > 0 && sink(&out[..produced])? == Flow::Stop {
                    return Ok(Flow::Stop);
                }
                let status = result.map_err(invalid)?;
                input = &input[consumed..];
                if status == bzip2::Status::StreamEnd {
                    self.ended = true;
                    return Ok(Flow::More);
                }
                if produced < out.len() {
                    if input.is_empty() {
                        return Ok(Flow::More);
                    }
                    if consumed == 0 && produced == 0 {
                        return Err(invalid("the bzip2 decoder stopped taking input"));
                    }
                }
            },
            DecoderKind::Zst(zst) => {
                // In pieces, so what is held is at most a piece and a block
                // (128 KiB), not the whole chunk.
                for piece in input.chunks(ZSTD_PIECE) {
                    zst.push(piece);
                    if zst.pump(out, sink, false)? == Flow::Stop {
                        return Ok(Flow::Stop);
                    }
                }
                Ok(Flow::More)
            }
        }
    }

    /// Ends the input: decodes what is left, and fails if the stream is cut
    /// short.
    fn finish(&mut self, sink: &mut Sink<'_>) -> Result<(), Error> {
        let out = &mut self.out;
        match &mut self.kind {
            DecoderKind::Plain => {}
            DecoderKind::Gz(gz) => {
                // What was decoded comes first: a tar that ends in it does
                // not need the rest, as the pull reader never reads it.
                io::Write::flush(gz).map_err(invalid)?;
                if drain(gz.get_mut(), sink)? == Flow::Stop {
                    return Ok(());
                }
                // Then the trailer, whether or not the stream ended.
                gz.try_finish().map_err(invalid)?;
                drain(gz.get_mut(), sink)?;
            }
            DecoderKind::Xz(xz) => {
                while !self.ended {
                    let step = xz
                        .process(&[], out, lzma_rust2::Action::Finish)
                        .map_err(invalid)?;
                    if step.bytes_produced > 0 && sink(&out[..step.bytes_produced])? == Flow::Stop {
                        return Ok(());
                    }
                    if step.status == lzma_rust2::Status::StreamEnd {
                        self.ended = true;
                    } else if step.bytes_produced == 0 {
                        return Err(invalid("the xz stream is cut short"));
                    }
                }
            }
            DecoderKind::Bz2(bz2) => {
                while !self.ended {
                    let before = bz2.total_out();
                    let status = bz2.decompress(&[], out).map_err(invalid)?;
                    let produced = usize::try_from(bz2.total_out() - before).map_err(invalid)?;
                    if produced > 0 && sink(&out[..produced])? == Flow::Stop {
                        return Ok(());
                    }
                    if status == bzip2::Status::StreamEnd {
                        self.ended = true;
                    } else if produced == 0 {
                        return Err(invalid("decompression not finished but EOF reached"));
                    }
                }
            }
            DecoderKind::Zst(zst) => {
                zst.pump(out, sink, true)?;
            }
        }
        Ok(())
    }
}

/// Hands what a writer-style decoder wrote to `sink`, and empties it.
fn drain(written: &mut Vec<u8>, sink: &mut Sink<'_>) -> Result<Flow, Error> {
    let flow = if written.is_empty() {
        Flow::More
    } else {
        sink(written)?
    };
    written.clear();
    Ok(flow)
}

/// The zstd magic number, little endian.
const ZSTD_MAGIC: u32 = 0xFD2F_B528;
/// Skippable frames have magic numbers `0x184D2A50` to `0x184D2A5F`.
const ZSTD_SKIPPABLE: u32 = 0x184D_2A50;

/// Every frame of a zstd stream, as the pull reader's `ZstdFrames` decodes
/// them, fed in chunks. ruzstd decodes a whole block at a time, so input is
/// held until a frame header or a whole block (at most 128 KiB) is in.
/// How much zstd input [`ZstdFrames`] is given at a time.
const ZSTD_PIECE: usize = 128 * 1024;

#[derive(Default)]
struct ZstdFrames {
    decoder: ruzstd::decoding::FrameDecoder,
    /// Input not yet decoded, from `start`.
    pending: Vec<u8>,
    start: usize,
    frame_open: bool,
    /// The open frame ends with a 4-byte checksum.
    checksum: bool,
    /// Bytes of a skippable frame still to skip.
    skip: u64,
    frames: usize,
}

impl ZstdFrames {
    fn push(&mut self, input: &[u8]) {
        if self.start > 0 && self.start * 2 >= self.pending.len() {
            self.pending.drain(..self.start);
            self.start = 0;
        }
        self.pending.extend_from_slice(input);
    }

    fn available(&self) -> &[u8] {
        &self.pending[self.start..]
    }

    fn consume(&mut self, n: usize) {
        self.start += n;
        if self.start == self.pending.len() {
            self.pending.clear();
            self.start = 0;
        }
    }

    /// Decodes every frame header and block that is complete. At the end of
    /// the input (`last`), what is left is handed to ruzstd anyway, for the
    /// error it gives.
    fn pump(&mut self, out: &mut [u8], sink: &mut Sink<'_>, last: bool) -> Result<Flow, Error> {
        use ruzstd::decoding::errors::{FrameDecoderError, ReadFrameHeaderError};
        loop {
            if self.skip > 0 {
                let n = usize::try_from(self.skip)
                    .unwrap_or(usize::MAX)
                    .min(self.available().len());
                self.consume(n);
                self.skip -= n as u64;
                if self.skip > 0 {
                    return if last {
                        Err(invalid("truncated skippable zstd frame"))
                    } else {
                        Ok(Flow::More)
                    };
                }
            }
            if !self.frame_open {
                let available = &self.pending[self.start..];
                if available.is_empty() {
                    if last && self.frames == 0 {
                        return Err(invalid("no zstd frame"));
                    }
                    return Ok(Flow::More);
                }
                let complete = zstd_header_len(available).is_some_and(|len| len <= available.len());
                if !complete && !last {
                    return Ok(Flow::More);
                }
                let mut source = available;
                // A fresh decoder for each frame, as the pull reader makes:
                // resetting a used one reserves the new frame's whole window
                // up front, before any of it is decoded.
                self.decoder = ruzstd::decoding::FrameDecoder::new();
                self.decoder.set_max_window_size(ZSTD_MAX_WINDOW);
                match self.decoder.reset(&mut source) {
                    Ok(()) => {
                        // The descriptor's checksum flag.
                        self.checksum = available[4] & 0x04 != 0;
                        let used = available.len() - source.len();
                        self.consume(used);
                        self.frame_open = true;
                        self.frames += 1;
                    }
                    Err(FrameDecoderError::ReadFrameHeaderError(
                        ReadFrameHeaderError::SkipFrame { length, .. },
                    )) => {
                        // A 4-byte magic number and a 4-byte length, then data.
                        self.consume(8);
                        self.skip = u64::from(length);
                        continue;
                    }
                    Err(err) => return Err(invalid(err)),
                }
            }
            // Decode whole blocks of the open frame.
            loop {
                if self.decoder.is_finished() {
                    if self.collect(out, sink)? == Flow::Stop {
                        return Ok(Flow::Stop);
                    }
                    self.frame_open = false;
                    break;
                }
                let available = &self.pending[self.start..];
                let need = zstd_block_len(available, self.checksum);
                let take = match need {
                    Some(need) if need <= available.len() => need,
                    _ if last => available.len(),
                    _ => return Ok(Flow::More),
                };
                let mut source = &available[..take];
                self.decoder
                    .decode_blocks(
                        &mut source,
                        ruzstd::decoding::BlockDecodingStrategy::UptoBlocks(1),
                    )
                    .map_err(invalid)?;
                let used = take - source.len();
                self.consume(used);
                if self.collect(out, sink)? == Flow::Stop {
                    return Ok(Flow::Stop);
                }
                if used == 0 {
                    return Err(invalid("the zstd decoder stopped taking input"));
                }
            }
        }
    }

    /// Hands what the decoder can give up to `sink`.
    fn collect(&mut self, out: &mut [u8], sink: &mut Sink<'_>) -> Result<Flow, Error> {
        while self.decoder.can_collect() > 0 {
            let n = self.decoder.read(out).map_err(invalid)?;
            if n == 0 {
                break;
            }
            if sink(&out[..n])? == Flow::Stop {
                return Ok(Flow::Stop);
            }
        }
        Ok(Flow::More)
    }
}

/// The length of the zstd frame header (or skippable frame header) at the
/// start of `bytes`, once enough of it is in to tell. Input that is not a
/// frame gives its magic number's length, so ruzstd reports it.
fn zstd_header_len(bytes: &[u8]) -> Option<usize> {
    let magic = u32::from_le_bytes(bytes.get(..4)?.try_into().ok()?);
    if magic & !0xF == ZSTD_SKIPPABLE {
        return Some(8);
    }
    if magic != ZSTD_MAGIC {
        return Some(4);
    }
    let descriptor = *bytes.get(4)?;
    let single_segment = descriptor & 0x20 != 0;
    let dictionary_id = [0, 1, 2, 4][usize::from(descriptor & 0x03)];
    let content_size = match descriptor >> 6 {
        0 => usize::from(single_segment),
        1 => 2,
        2 => 4,
        _ => 8,
    };
    Some(5 + usize::from(!single_segment) + dictionary_id + content_size)
}

/// The length of the zstd block at the start of `bytes`, header included,
/// and the frame's checksum after it when it is the last block.
fn zstd_block_len(bytes: &[u8], checksum: bool) -> Option<usize> {
    let header = bytes.get(..3)?;
    let header = u32::from(header[0]) | u32::from(header[1]) << 8 | u32::from(header[2]) << 16;
    let last = header & 1 != 0;
    let size = (header >> 3) as usize;
    let content = match (header >> 1) & 0x03 {
        // An RLE block stores one byte, repeated `size` times.
        1 => 1,
        // Raw and compressed blocks store `size` bytes. The reserved type is
        // refused by ruzstd from the header alone.
        0 | 2 => size,
        _ => 0,
    };
    Some(3 + content + if last && checksum { 4 } else { 0 })
}

/// The tar side: jdx-tar's push reader, and the list it makes.
struct TarSink {
    archive: jdx_tar::PushArchive,
    listing: TarListing,
    /// Decoded tar stream so far, headers and padding included, as the pull
    /// reader's `Limited` counts it.
    stream: u64,
    budget: Budget,
    ended: bool,
}

struct TarListing {
    entries: Vec<Entry>,
    /// File contents hashed so far, as the pull reader's `hash` counts them.
    contents: u64,
    file: Option<FileInProgress>,
}

struct FileInProgress {
    path: String,
    mode: Option<u32>,
    hash: FileHash,
    sidecar: bool,
}

impl TarSink {
    fn new(budget: Budget) -> Self {
        Self {
            archive: jdx_tar::PushArchive::new(),
            listing: TarListing {
                entries: Vec::new(),
                contents: 0,
                file: None,
            },
            stream: 0,
            budget,
            ended: false,
        }
    }

    fn feed(&mut self, bytes: &[u8], limit: u64) -> Result<Flow, Error> {
        if self.ended {
            return Ok(Flow::Stop);
        }
        // Only what fits the budget goes to the parser. Bytes after the
        // end-of-archive marker are never read by the pull reader, so they
        // are not charged: past the budget is refused only if the tar has
        // not ended by then.
        let room = usize::try_from(limit.saturating_sub(self.stream)).unwrap_or(usize::MAX);
        let (bytes, over) = bytes.split_at(bytes.len().min(room));
        self.stream += bytes.len() as u64;
        let Self {
            archive,
            listing,
            budget,
            ended,
            ..
        } = self;
        let mut failure = None;
        let result = archive.feed(bytes, |event| {
            listing
                .on_event(event, budget, ended, limit)
                .map_err(|err| stop(&mut failure, err))
        });
        result.map_err(|err| failure.unwrap_or_else(|| invalid(err)))?;
        if self.ended {
            Ok(Flow::Stop)
        } else if !over.is_empty() {
            Err(past_ratio())
        } else {
            Ok(Flow::More)
        }
    }

    fn finish(mut self, limit: u64) -> Result<Vec<Entry>, Error> {
        if !self.ended {
            let Self {
                archive,
                listing,
                budget,
                ended,
                ..
            } = &mut self;
            let mut failure = None;
            let result = archive.finish(|event| {
                listing
                    .on_event(event, budget, ended, limit)
                    .map_err(|err| stop(&mut failure, err))
            });
            result.map_err(|err| failure.unwrap_or_else(|| invalid(err)))?;
        }
        Ok(self.listing.entries)
    }
}

/// Keeps `err` for the caller, and gives jdx-tar an error that stops it.
fn stop(failure: &mut Option<Error>, err: Error) -> io::Error {
    let stopped = io::Error::other(err.to_string());
    *failure = Some(err);
    stopped
}

impl TarListing {
    fn on_event(
        &mut self,
        event: jdx_tar::Event<'_>,
        budget: &mut Budget,
        ended: &mut bool,
        limit: u64,
    ) -> Result<(), Error> {
        match event {
            jdx_tar::Event::Entry(entry) => {
                budget.entry()?;
                let path = utf8_path(entry.path_bytes().to_vec(), "an entry's path")?;
                let mode = Some(entry.header().mode());
                let link = |kind| -> Result<Entry, Error> {
                    let target = entry
                        .header()
                        .link_name()
                        .ok_or_else(|| invalid(format!("link {path} has no target")))?;
                    Ok(Entry {
                        kind,
                        mode,
                        target: Some(utf8_path(os_bytes(&target), "a link's target")?),
                        sha256: None,
                        appledouble: false,
                        path: path.clone(),
                    })
                };
                match entry.entry_type() {
                    jdx_tar::EntryType::File => {
                        self.file = Some(FileInProgress {
                            sidecar: is_appledouble_name(&path),
                            path,
                            mode,
                            hash: FileHash::default(),
                        });
                    }
                    jdx_tar::EntryType::Directory => {
                        let dir = Entry {
                            kind: Kind::Dir,
                            mode,
                            target: None,
                            sha256: None,
                            appledouble: false,
                            path,
                        };
                        self.entries.push(budget.keep(dir)?);
                    }
                    jdx_tar::EntryType::Symlink => {
                        let listed = link(Kind::Symlink)?;
                        self.entries.push(budget.keep(listed)?);
                    }
                    jdx_tar::EntryType::Hardlink => {
                        let listed = link(Kind::Hardlink)?;
                        self.entries.push(budget.keep(listed)?);
                    }
                    other => {
                        return Err(Error::Unsupported(format!("{path} is a {other:?} entry")));
                    }
                }
            }
            jdx_tar::Event::Data(bytes) => {
                // Only a file's contents are read and counted.
                if let Some(file) = &mut self.file {
                    self.contents = self.contents.saturating_add(bytes.len() as u64);
                    if self.contents > limit {
                        return Err(past_ratio());
                    }
                    file.hash.update_unbudgeted(bytes);
                }
            }
            jdx_tar::Event::EntryEnd => {
                if let Some(file) = self.file.take() {
                    let appledouble = file.sidecar && file.hash.head == APPLEDOUBLE_MAGIC;
                    let listed = Entry {
                        kind: Kind::File,
                        mode: file.mode,
                        target: None,
                        sha256: Some(hex::encode(file.hash.hasher.finalize())),
                        appledouble,
                        path: file.path,
                    };
                    self.entries.push(budget.keep(listed)?);
                }
            }
            jdx_tar::Event::End => *ended = true,
            _ => {}
        }
        Ok(())
    }
}

/// The sha256 of a file's contents, and their first four bytes.
#[derive(Default)]
struct FileHash {
    hasher: Sha256,
    head: Vec<u8>,
    len: u64,
}

impl FileHash {
    /// Hashes the next `bytes` of a single-file artifact's contents.
    fn update(&mut self, bytes: &[u8], limit: u64) -> Result<Flow, Error> {
        self.len = self.len.saturating_add(bytes.len() as u64);
        if self.len > limit {
            return Err(past_ratio());
        }
        self.update_unbudgeted(bytes);
        Ok(Flow::More)
    }

    fn update_unbudgeted(&mut self, bytes: &[u8]) {
        if self.head.len() < 4 {
            let take = (4 - self.head.len()).min(bytes.len());
            self.head.extend_from_slice(&bytes[..take]);
        }
        self.hasher.update(bytes);
    }
}

/// How much of a zip each block holds.
const ZIP_BLOCK: usize = 1024 * 1024;

/// A zip held in blocks as it arrives, so it is never copied to grow.
#[derive(Default)]
pub(crate) struct ZipBuffer {
    blocks: Vec<Vec<u8>>,
    len: u64,
}

impl ZipBuffer {
    pub(crate) fn push(&mut self, mut chunk: &[u8]) -> Result<(), Error> {
        if self.len.saturating_add(chunk.len() as u64) > MAX_ZIP_BYTES {
            return Err(zip_too_large());
        }
        self.len += chunk.len() as u64;
        while !chunk.is_empty() {
            let block = match self.blocks.last_mut() {
                Some(block) if block.len() < ZIP_BLOCK => block,
                _ => {
                    self.blocks.push(Vec::with_capacity(ZIP_BLOCK));
                    self.blocks.last_mut().expect("just pushed")
                }
            };
            let take = (ZIP_BLOCK - block.len()).min(chunk.len());
            block.extend_from_slice(&chunk[..take]);
            chunk = &chunk[take..];
        }
        Ok(())
    }

    fn reader(&self) -> ZipReader<'_> {
        ZipReader {
            blocks: &self.blocks,
            len: self.len,
            pos: 0,
        }
    }
}

struct ZipReader<'a> {
    blocks: &'a [Vec<u8>],
    len: u64,
    pos: u64,
}

impl Read for ZipReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.len || buf.is_empty() {
            return Ok(0);
        }
        let block =
            &self.blocks[usize::try_from(self.pos / ZIP_BLOCK as u64).map_err(io::Error::other)?];
        let offset = usize::try_from(self.pos % ZIP_BLOCK as u64).map_err(io::Error::other)?;
        let n = (block.len() - offset).min(buf.len());
        buf[..n].copy_from_slice(&block[offset..offset + n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for ZipReader<'_> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let pos = match to {
            SeekFrom::Start(pos) => Some(pos),
            SeekFrom::End(delta) => self.len.checked_add_signed(delta),
            SeekFrom::Current(delta) => self.pos.checked_add_signed(delta),
        };
        self.pos = pos
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek before the start"))?;
        Ok(self.pos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The largest piece `format`'s decoder hands on, fed `artifact` whole.
    fn largest_piece(format: Format, artifact: &[u8]) -> (usize, u64) {
        let mut decoder = Decoder::new(format);
        let (mut largest, mut total) = (0, 0u64);
        let mut sink = |bytes: &[u8]| {
            largest = largest.max(bytes.len());
            total += bytes.len() as u64;
            Ok(Flow::More)
        };
        decoder.feed(artifact, &mut sink).unwrap();
        decoder.finish(&mut sink).unwrap();
        (largest, total)
    }

    /// The case `Lister` reads whole: lzma-rust2's push decoder still
    /// refuses chained filters, with the message `needs_pull_xz` looks for.
    #[test]
    fn the_push_xz_decoder_refuses_chained_filters() {
        use lzma_rust2::{FilterType, XzOptions, XzWriter};
        let mut options = XzOptions::with_preset(0);
        options.prepend_pre_filter(FilterType::Delta, 4);
        options.prepend_pre_filter(FilterType::BcjX86, 0);
        let mut writer = XzWriter::new(Vec::new(), options).unwrap();
        io::Write::write_all(&mut writer, b"contents").unwrap();
        let xz = writer.finish().unwrap();
        let err = Decoder::new(Format::Xz)
            .feed(&xz, &mut |_| Ok(Flow::More))
            .unwrap_err();
        assert!(needs_pull_xz(&err), "{err}");
    }

    /// However large a chunk, zstd holds about a piece and a block of it.
    #[test]
    fn zstd_holds_a_bounded_part_of_a_chunk() {
        let noise: Vec<u8> = (0..300_000u32)
            .flat_map(|n| n.wrapping_mul(2_654_435_761).to_le_bytes())
            .collect();
        let zst = crate::tests::compress_for_test(Format::Zst, &noise);
        assert!(zst.len() > 1024 * 1024, "{}", zst.len());
        let mut decoder = Decoder::new(Format::Zst);
        decoder.feed(&zst, &mut |_| Ok(Flow::More)).unwrap();
        let DecoderKind::Zst(frames) = &decoder.kind else {
            unreachable!()
        };
        assert!(
            frames.pending.capacity() <= 384 * 1024,
            "{}",
            frames.pending.capacity()
        );
    }

    /// However compressible a chunk, each decoder hands its output on in
    /// bounded pieces, so the budget is checked before more is decoded.
    #[test]
    fn decoders_hand_output_on_in_bounded_pieces() {
        let zeros = vec![0; 4 * 1024 * 1024];
        for format in [Format::Gz, Format::Xz, Format::Bz2, Format::Zst] {
            let compressed = crate::stand_in::compress_bytes(format, zeros.clone()).unwrap();
            let (largest, total) = largest_piece(format, &compressed);
            assert_eq!(total, zeros.len() as u64, "{format:?}");
            assert!(
                largest <= 128 * 1024,
                "{format:?} handed on {largest} bytes at once"
            );
        }
    }
}
